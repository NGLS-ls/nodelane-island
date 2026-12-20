use island_core::DockEdge;
use island_core::activity::{ActivityId, DetachedGroup, Placement};
use island_core::stage::Input;
use island_win::{Error, InputSender};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

#[derive(Serialize, Deserialize)]
struct FileState {
    placement: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    members: Vec<Member>,
    monitor: Option<u32>,
    edge: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    taskbar: bool,
    fx: f32,
    fy: f32,
}

#[derive(Serialize, Deserialize)]
struct Member {
    plugin: String,
    id: String,
}

fn load(path: &Path) -> io::Result<Vec<DetachedGroup>> {
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let state: FileState =
        toml::from_str(&source).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut seen = HashSet::new();
    state
        .placement
        .into_iter()
        .map(|entry| {
            let edge = entry
                .edge
                .as_deref()
                .map(|s| {
                    DockEdge::parse(s).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid Placement edge")
                    })
                })
                .transpose()?;
            let members: Vec<_> = entry
                .members
                .into_iter()
                .map(|m| ActivityId::new(&m.plugin, &m.id))
                .collect();
            if !entry.fx.is_finite()
                || !entry.fy.is_finite()
                || entry.taskbar && edge != Some(DockEdge::Bottom)
                || members.is_empty()
                || members.iter().any(|id| !seen.insert(id.clone()))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid or duplicate Placement",
                ));
            }
            let placement = if entry.taskbar {
                Placement::on_taskbar(entry.monitor, entry.fx)
            } else {
                Placement {
                    monitor: entry.monitor,
                    edge,
                    ..Placement::clamped(entry.fx, entry.fy)
                }
            };
            Ok(DetachedGroup { members, placement })
        })
        .collect()
}

fn save(path: &Path, groups: &[DetachedGroup]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Placement has no directory"))?;
    fs::create_dir_all(parent)?;
    let state = FileState {
        placement: groups
            .iter()
            .map(|g| Entry {
                members: g
                    .members
                    .iter()
                    .map(|id| Member {
                        plugin: id.plugin.to_string(),
                        id: id.id.to_string(),
                    })
                    .collect(),
                monitor: g.placement.monitor,
                edge: g.placement.edge.map(|e| e.name().into()),
                taskbar: g.placement.taskbar,
                fx: g.placement.fx,
                fy: g.placement.fy,
            })
            .collect(),
    };
    let bytes = toml::to_string(&state).map_err(io::Error::other)?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub struct Store {
    pending: Arc<Mutex<Option<Vec<DetachedGroup>>>>,
    wake: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}
impl Store {
    pub fn start(
        out: InputSender,
        observe: impl Fn(&[DetachedGroup]) + Send + 'static,
    ) -> io::Result<(Self, Receiver<()>)> {
        let path = PathBuf::from(
            std::env::var_os("LOCALAPPDATA")
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA missing"))?,
        )
        .join("Island/state/placement.toml");
        Self::open(path, move |group| out.send(Input::Restore(group)), observe)
    }

    fn open(
        path: PathBuf,
        mut restore: impl FnMut(DetachedGroup) -> Result<(), Error> + Send + 'static,
        observe: impl Fn(&[DetachedGroup]) + Send + 'static,
    ) -> io::Result<(Self, Receiver<()>)> {
        let (wake, rx) = mpsc::sync_channel(1);
        let (ready, loaded) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(None::<Vec<DetachedGroup>>));
        let shared = pending.clone();
        let worker = thread::Builder::new()
            .name("Island Placement".into())
            .spawn(move || {
                let result = (|| -> Result<(), Error> {
                    let positions = load(&path).unwrap_or_else(|error| {
                        tracing::warn!(%error, path = %path.display(), "loading Placement, starting with an empty table");
                        if error.kind() == io::ErrorKind::InvalidData
                            && let Err(error) = save(&path, &[])
                        {
                            tracing::error!(%error, path = %path.display(), "replacing invalid Placement");
                        }
                        Vec::new()
                    });
                    observe(&positions);
                    for group in positions {
                        restore(group)?;
                    }
                    let _ = ready.send(());
                    while rx.recv().is_ok() {
                        // Never hold the UI-facing lock while serializing or touching the disk.
                        let Some(positions) = shared.lock().expect("short Placement handoff").take() else {
                            continue;
                        };
                        observe(&positions);
                        if let Err(e) = save(&path, &positions) {
                            tracing::error!(%e, "writing Placement");
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    tracing::error!(%e, "loading Placement");
                }
            })?;
        Ok((
            Self {
                pending,
                wake: Some(wake),
                worker: Some(worker),
            },
            loaded,
        ))
    }
    pub fn update(&self, groups: Vec<DetachedGroup>) {
        *self.pending.lock().expect("short Placement handoff") = Some(groups);
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_placement_survives_restart_and_replaces_a_corrupt_file() -> io::Result<()> {
        let dir =
            std::env::temp_dir().join(format!("Island-group-placement-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("placement.toml");
        let groups = vec![
            DetachedGroup {
                members: vec![
                    ActivityId::new("a.b", "引号 \""),
                    ActivityId::new("another", "one"),
                ],
                placement: Placement {
                    monitor: Some(42),
                    edge: Some(DockEdge::Right),
                    ..Placement::clamped(0.73, 0.51)
                },
            },
            DetachedGroup {
                members: vec![ActivityId::new("a.b", "one")],
                placement: Placement::on_taskbar(None, 1.),
            },
        ];
        let recover = || -> io::Result<Store> {
            assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
            let (store, ready) =
                Store::open(path.clone(), |_| panic!("invalid state restored"), |_| {})?;
            ready.recv().map_err(io::Error::other)?;
            assert!(path.is_file());
            assert!(load(&path)?.is_empty());
            Ok(store)
        };
        fs::write(
            &path,
            "[[placement]]\nmonitor=42\nfx=0.25\nfy=0.75\nmembers=[{plugin='a.b', id='one'}]\n",
        )?;
        let legacy = load(&path)?;
        assert_eq!(legacy[0].placement.monitor, Some(42));
        assert_eq!(legacy[0].placement.edge, None);
        assert!(!legacy[0].placement.taskbar);
        let mut duplicate = groups[1].clone();
        duplicate.members.push(duplicate.members[0].clone());
        let mut wrong_edge = groups[0].clone();
        wrong_edge.placement.taskbar = true;
        for invalid in [
            vec![duplicate],
            vec![groups[1].clone(); 2],
            vec![wrong_edge],
        ] {
            save(&path, &invalid)?;
            drop(recover()?);
        }
        fs::write(
            &path,
            "[[placement]]\nplugin='demo'\nid='old'\nfx=0.25\nfy=0.75\n",
        )?;
        drop(recover()?);
        fs::write(&path, "[[unclosed")?;
        let store = recover()?;
        store.update(vec![]);
        store.update(groups.clone());
        drop(store);

        // A locked file must retain its groups for the next restart.
        let locked = File::open(&path)?;
        locked.lock()?;
        assert_ne!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let (store, ready) = Store::open(path.clone(), |_| panic!("locked file restored"), |_| {})?;
        ready.recv().map_err(io::Error::other)?;
        drop(store);
        drop(locked);

        let (tx, rx) = mpsc::channel();
        let (store, ready) = Store::open(
            path.clone(),
            move |g| {
                tx.send(g)
                    .map_err(|_| Error::Check("restore receiver closed"))
            },
            |_| {},
        )?;
        ready.recv().map_err(io::Error::other)?;
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), groups);
        store.update(vec![]);
        drop(store);
        assert!(load(&path)?.is_empty());
        assert!(save(&dir, &[]).is_err());
        assert!(
            !dir.with_extension(format!("{}.tmp", std::process::id()))
                .exists()
        );
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }
}
