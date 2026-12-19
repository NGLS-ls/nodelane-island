//! Each watched directory has one outstanding ReadDirectoryChangesW. Both completion
//! and cancellation wake its worker; the lifecycle thread sleeps until an edit settles.
use crate::mailbox::{event, signal};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    Storage::FileSystem::{
        FILE_ACTION_MODIFIED, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, ReadDirectoryChangesW,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{INFINITE, WaitForMultipleObjects},
    },
};

const DEBOUNCE: Duration = Duration::from_millis(150);
const MAX_PATHS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// Size or last-write time, including the timestamp on a file's parent directory.
    Modified,
    /// An entry was added, removed or renamed, or its watch was lost.
    Entry,
}

pub(crate) enum Changes {
    Paths(BTreeMap<PathBuf, Change>),
    Overflow,
}

impl Default for Changes {
    fn default() -> Self {
        Self::Paths(BTreeMap::new())
    }
}

impl Changes {
    fn insert(&mut self, path: PathBuf, change: Change) {
        if let Self::Paths(paths) = self {
            // A later timestamp write must not hide replacement of a watched directory.
            if change == Change::Entry {
                paths.insert(path, change);
            } else {
                paths.entry(path).or_insert(change);
            }
            if paths.len() > MAX_PATHS {
                *self = Self::Overflow;
            }
        }
    }

    pub fn merge(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::Paths(paths), incoming) if paths.is_empty() => *self = incoming,
            (Self::Paths(_), Self::Paths(paths)) => {
                for (path, change) in paths {
                    self.insert(path, change);
                }
            }
            _ => *self = Self::Overflow,
        }
    }

    /// Once the path list overflows, every watched path may have changed.
    pub fn affects(&self, mut matches: impl FnMut(&Path, Change) -> bool) -> bool {
        match self {
            Self::Paths(paths) => paths.iter().any(|(path, &change)| matches(path, change)),
            Self::Overflow => true,
        }
    }
}

#[derive(Default)]
struct Pending {
    stop: bool,
    preferences: bool,
    retry: Option<String>,
    reload_all: bool,
    reload_plugins: BTreeSet<Arc<str>>,
    changes: Changes,
    first_edit: Option<Instant>,
    due: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Notifications {
    pending: Mutex<Pending>,
    wake: Condvar,
}

pub(crate) enum Wake {
    Stop,
    Retry(String),
    Healthy,
    Rescan {
        changes: Changes,
        preferences: bool,
        reload_all: bool,
        reload_plugins: BTreeSet<Arc<str>>,
    },
}

impl Notifications {
    pub fn refresh_preferences(&self) {
        self.pending.lock().expect("file notifications").preferences = true;
        self.wake.notify_one();
    }

    pub fn retry(&self, plugin: &str) {
        self.pending.lock().expect("file notifications").retry = Some(plugin.to_owned());
        self.wake.notify_one();
    }

    pub fn reload_plugin(&self, plugin: Arc<str>) {
        self.pending
            .lock()
            .expect("file notifications")
            .reload_plugins
            .insert(plugin);
        self.wake.notify_one();
    }

    pub fn reload_all(&self) {
        self.pending.lock().expect("file notifications").reload_all = true;
        self.wake.notify_one();
    }

    pub fn stop(&self) {
        self.pending.lock().expect("file notifications").stop = true;
        self.wake.notify_one();
    }

    pub fn stopped(&self) -> bool {
        self.pending.lock().expect("file notifications").stop
    }

    fn changed(&self, changes: Changes) {
        if matches!(&changes, Changes::Paths(paths) if paths.is_empty()) {
            return;
        }
        let mut p = self.pending.lock().expect("file notifications");
        p.changes.merge(changes);
        let now = Instant::now();
        let first = *p.first_edit.get_or_insert(now);
        // Use the trailing edge for a normal save; continuous writes in an unrelated
        // directory cannot indefinitely postpone other plugins' completed saves.
        if p.due
            .replace((now + DEBOUNCE).min(first + Duration::from_millis(225)))
            .is_none()
        {
            self.wake.notify_one();
        }
    }

    pub fn changed_path(&self, path: PathBuf) {
        self.changed(Changes::Paths(BTreeMap::from([(path, Change::Entry)])));
    }

    pub fn wait(&self, healthy: Option<Instant>) -> Wake {
        let mut p = self.pending.lock().expect("file notifications");
        loop {
            let now = Instant::now();
            if p.stop {
                return Wake::Stop;
            }
            if let Some(id) = p.retry.take() {
                return Wake::Retry(id);
            }
            if healthy.is_some_and(|at| at <= now) {
                return Wake::Healthy;
            }
            // A manual reload wakes an idle coordinator immediately. Preserve a pending
            // save's trailing edge so we don't consume its only notification mid-write.
            if p.due.map_or(
                p.preferences || p.reload_all || !p.reload_plugins.is_empty(),
                |at| at <= now,
            ) {
                p.due = None;
                p.first_edit = None;
                return Wake::Rescan {
                    changes: std::mem::take(&mut p.changes),
                    preferences: std::mem::take(&mut p.preferences),
                    reload_all: std::mem::take(&mut p.reload_all),
                    reload_plugins: std::mem::take(&mut p.reload_plugins),
                };
            }
            p = match [healthy, p.due].into_iter().flatten().min() {
                None => self.wake.wait(p).expect("file notifications"),
                Some(at) => {
                    self.wake
                        .wait_timeout(p, at - now)
                        .expect("file notifications")
                        .0
                }
            };
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Interest {
    subtree: bool,
    entries: BTreeSet<OsString>,
    files: BTreeSet<OsString>,
    sibling_dlls: bool,
}

impl Interest {
    fn accepts(&self, path: &Path, change: Change) -> bool {
        if self.subtree {
            // 递归监听配置目录的祖先时，写临时文件还会改变 Island 目录的时间戳。
            // 无扩展名的修改不涉及 Lua、DLL 或配置；目录创建、移除、改名仍按 Entry 处理。
            if change == Change::Modified && path.extension().is_none() {
                return false;
            }
            if path.file_name().is_some_and(|name| {
                let bytes = name.as_encoded_bytes();
                bytes.starts_with(b".island-write-") && bytes.ends_with(b".tmp")
            }) {
                return false;
            }
            path.components()
                .next()
                .is_some_and(|c| !c.as_os_str().as_encoded_bytes().starts_with(b"."))
        } else {
            let name = path.as_os_str();
            if self
                .files
                .iter()
                .any(|file| name.eq_ignore_ascii_case(file))
            {
                return true;
            }
            if self.sibling_dlls
                && path.components().count() == 1
                && !name.as_encoded_bytes().starts_with(b".")
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
            {
                return true;
            }
            change == Change::Entry
                && self
                    .entries
                    .iter()
                    .any(|entry| name.eq_ignore_ascii_case(entry))
        }
    }
}

fn watch_ancestor(plan: &mut BTreeMap<PathBuf, Interest>, target: &Path) {
    if let Some(parent) = target.ancestors().skip(1).find(|p| p.is_dir())
        && let Some(first) = target
            .strip_prefix(parent)
            .ok()
            .and_then(|p| p.components().next())
    {
        plan.entry(parent.into())
            .or_default()
            .entries
            .insert(first.as_os_str().to_owned());
    }
}

#[derive(Default)]
pub(crate) struct WatchSet(BTreeMap<PathBuf, Watch>);

impl WatchSet {
    /// A nonrecursive parent watch also observes replacement of the watched directory
    /// itself. For a missing development directory or local plugin, watch its nearest
    /// existing ancestor.
    pub fn update(
        &mut self,
        config: &Path,
        development: Option<&Path>,
        local_plugins: &[PathBuf],
        edits: &Changes,
        notifications: &Arc<Notifications>,
    ) -> io::Result<()> {
        let mut plan = BTreeMap::<PathBuf, Interest>::new();
        plan.entry(config.to_owned())
            .or_default()
            .files
            .insert("config.toml".into());
        if let Some(dir) = development {
            if dir.is_dir() {
                plan.entry(dir.to_owned()).or_default().subtree = true;
            }
            watch_ancestor(&mut plan, dir);
        }
        for path in local_plugins {
            if path.is_dir() {
                plan.entry(path.to_owned()).or_default().subtree = true;
                watch_ancestor(&mut plan, path);
            } else if let Some(parent) = path.parent().filter(|p| p.is_dir())
                && let Some(name) = path.file_name()
            {
                let entry = plan.entry(parent.to_owned()).or_default();
                entry.files.insert(name.to_owned());
                entry.sibling_dlls = true;
                watch_ancestor(&mut plan, parent);
            } else {
                watch_ancestor(&mut plan, path);
            }
        }
        self.0.retain(|path, _| plan.contains_key(path));
        for (path, interest) in plan {
            if self.0.get(&path).is_some_and(|watch| {
                watch.worker.as_ref().is_some_and(|w| !w.is_finished())
                    && watch.interest == interest
                    && !edits.affects(|edit, kind| kind == Change::Entry && path.starts_with(edit))
            }) {
                continue;
            }
            // An overflow can require rearming even the config watch. Keep the old
            // registration until its replacement is listening for concurrent saves.
            match Watch::start(&path, interest, notifications.clone()) {
                Ok(watch) => {
                    self.0.insert(path, watch);
                }
                Err(error) if path != config => {
                    tracing::warn!(path = %path.display(), %error, "watching plugin directory")
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

struct Watch {
    interest: Interest,
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
}

impl Watch {
    fn start(
        path: &Path,
        interest: Interest,
        notifications: Arc<Notifications>,
    ) -> io::Result<Self> {
        let dir = File::options()
            .access_mode(FILE_LIST_DIRECTORY.0)
            .custom_flags((FILE_FLAG_OVERLAPPED | FILE_FLAG_BACKUP_SEMANTICS).0)
            .open(path)?;
        let stop = Arc::new(event(true)?);
        let stopped = stop.clone();
        let root = path.to_owned();
        let filter = interest.clone();
        let (armed, ready) = mpsc::sync_channel(1);
        let worker = thread::Builder::new().name("Island directory changes".into()).spawn(move || {
            let mut armed = Some(armed);
            if let Err(error) = listen(dir, &stopped, &root, &filter, &notifications, &mut armed) {
                tracing::warn!(path = %root.display(), %error, "directory notifications stopped");
                if let Some(armed) = armed {
                    let _ = armed.send(Err(error));
                } else {
                    notifications.changed_path(root);
                }
            }
        })?;
        ready.recv().map_err(io::Error::other)??;
        Ok(Self {
            interest,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        signal(&self.stop);
        // Only the coordinator drops registrations. Release the directory handle
        // before a replacement watch or an orderly shutdown returns.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn listen(
    dir: File,
    stop: &OwnedHandle,
    root: &Path,
    interest: &Interest,
    notifications: &Notifications,
    armed: &mut Option<mpsc::SyncSender<io::Result<()>>>,
) -> io::Result<()> {
    let complete = event(true)?;
    let handle = HANDLE(dir.as_raw_handle());
    let waits = [
        HANDLE(stop.as_raw_handle()),
        HANDLE(complete.as_raw_handle()),
    ];
    let mut buffer = [0u32; 4096];
    loop {
        let mut op = OVERLAPPED {
            hEvent: waits[1],
            ..Default::default()
        };
        // SAFETY: The directory was opened for overlapped I/O. The DWORD-aligned buffer,
        // operation, and both owned events stay in place through GetOverlappedResult.
        unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                interest.subtree,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&raw mut op),
                None,
            )?;
        }
        if let Some(armed) = armed.take() {
            let _ = armed.send(Ok(()));
        }
        // SAFETY: Both events and the outstanding request remain live throughout the wait.
        let wake = unsafe { WaitForMultipleObjects(&waits, false, INFINITE) };
        let mut bytes = 0;
        if wake.0 != WAIT_OBJECT_0.0 + 1 {
            let error = io::Error::last_os_error();
            // SAFETY: Cancel only our request and wait for terminal completion even on a race
            // with a successful read. Neither its buffer nor OVERLAPPED can go out of scope early.
            unsafe {
                let _ = CancelIoEx(handle, Some(&raw const op));
                let _ = GetOverlappedResult(handle, &raw const op, &mut bytes, true);
            }
            return if wake == WAIT_OBJECT_0 {
                Ok(())
            } else {
                Err(error)
            };
        }
        // SAFETY: This request completed and owns its reported prefix of the initialized buffer.
        unsafe { GetOverlappedResult(handle, &raw const op, &mut bytes, true)? };
        // SAFETY: The DWORD buffer is initialized and may be inspected as bytes after completion.
        let data =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes as usize) };
        notifications.changed(parse_changes(root, interest, data));
    }
}

fn parse_changes(root: &Path, interest: &Interest, mut bytes: &[u8]) -> Changes {
    let mut changes = Changes::default();
    // FILE_NOTIFY_INFORMATION's variable-length name begins after three DWORDs.
    while let Some(header) = bytes.get(..12) {
        let word =
            |i| u32::from_le_bytes(header[i..i + 4].try_into().expect("complete DWORD")) as usize;
        let next = word(0);
        let length = word(8);
        let Some(name) = bytes[12..]
            .get(..length)
            .filter(|s| s.len().is_multiple_of(2))
        else {
            break;
        };
        let units: Vec<_> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&u| u16::from_le_bytes(u))
            .collect();
        let relative = PathBuf::from(OsString::from_wide(&units));
        let change = if word(4) == FILE_ACTION_MODIFIED.0 as usize {
            Change::Modified
        } else {
            Change::Entry
        };
        if interest.accepts(&relative, change) {
            changes.insert(root.join(relative), change);
        }
        if next == 0 {
            return changes;
        }
        let Some(rest) = bytes.get(next..).filter(|_| next >= 12 + length) else {
            break;
        };
        bytes = rest;
    }
    // Zero bytes means the kernel's change buffer overflowed. Rescan every generation.
    Changes::Overflow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_all_joins_a_pending_save_at_its_existing_deadline() {
        let notifications = Notifications::default();
        let file = Path::new("config.toml");
        notifications.changed_path(file.into());
        let due = notifications.pending.lock().unwrap().due.unwrap();
        notifications.reload_all();
        let Wake::Rescan {
            changes,
            reload_all,
            ..
        } = notifications.wait(None)
        else {
            panic!("expected one combined rescan");
        };
        assert!(Instant::now() >= due);
        assert!(reload_all && changes.affects(|path, _| path == file));
    }

    #[test]
    fn directory_replacement_survives_timestamp_changes_in_either_batch() {
        let dir = Path::new("plugins/dev");
        for (first, next) in [
            (Change::Entry, Change::Modified),
            (Change::Modified, Change::Entry),
        ] {
            let batch = |change| Changes::Paths(BTreeMap::from([(dir.into(), change)]));
            let mut edits = batch(first);
            edits.merge(batch(next));
            assert!(edits.affects(|path, change| path == dir && change == Change::Entry));
        }
    }

    #[test]
    fn merged_batches_count_distinct_paths_and_keep_overflow_until_consumed() {
        let batch = |range: std::ops::Range<usize>| {
            Changes::Paths(
                range
                    .map(|i| (PathBuf::from(i.to_string()), Change::Modified))
                    .collect(),
            )
        };
        let mut edits = batch(0..MAX_PATHS / 2);
        edits.merge(batch(MAX_PATHS / 2..MAX_PATHS));
        edits.merge(batch(0..1));
        assert!(matches!(&edits, Changes::Paths(paths) if paths.len() == MAX_PATHS));
        edits.merge(batch(MAX_PATHS..MAX_PATHS + 1));
        edits.merge(batch(0..1));
        assert!(matches!(std::mem::take(&mut edits), Changes::Overflow));
        assert!(!edits.affects(|_, _| true));

        edits.merge(batch(0..1));
        edits.merge(parse_changes(
            Path::new("plugins"),
            &Interest::default(),
            &[],
        ));
        assert!(matches!(edits, Changes::Overflow));
    }

    #[test]
    fn nonrecursive_interest_filters_local_file_sibling_dlls_and_config() {
        let mut interest = Interest::default();
        interest.files.insert("quota.lua".into());
        interest.files.insert("config.toml".into());
        interest.sibling_dlls = true;
        interest.entries.insert("cpu-meter".into());

        assert!(interest.accepts(Path::new("QUOTA.LUA"), Change::Modified));
        assert!(interest.accepts(Path::new("quota.lua"), Change::Entry));
        assert!(interest.accepts(Path::new("config.toml"), Change::Modified));
        assert!(interest.accepts(Path::new("helper.dll"), Change::Modified));
        assert!(interest.accepts(Path::new("helper.DLL"), Change::Entry));
        assert!(!interest.accepts(Path::new(".hidden.dll"), Change::Modified));
        assert!(!interest.accepts(Path::new("unrelated.lua"), Change::Modified));
        assert!(!interest.accepts(Path::new("unrelated.txt"), Change::Entry));
        assert!(!interest.accepts(Path::new("sub/nested.dll"), Change::Modified));
        assert!(!interest.accepts(Path::new("cpu-meter"), Change::Modified));
        assert!(interest.accepts(Path::new("cpu-meter"), Change::Entry));
    }
}
