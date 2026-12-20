use super::{
    ConfigEdit, SyntaxError, Validate, apply, apply_batch, draft, effective_settings, parse,
    read_file, render_config, setting_override, settings, update_config, utf8, values,
};
use anyhow::{Context, Result, ensure};
use island_core::{
    hotkey::{Bindings, HOST_COMMANDS},
    prefs::window::SecretSlot,
};
use island_script::{
    Credentials, PluginRouter, PreferenceDraft, bindings_from_overrides, setting_from_toml,
};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use toml::{Table, Value};

const LIVE_INTERVAL: Duration = Duration::from_millis(120);
const DISK_DEBOUNCE: Duration = Duration::from_millis(400);

enum Command {
    Edit(
        Vec<ConfigEdit>,
        Option<ConfigEdit>,
        Sender<Result<Option<Value>>>,
    ),
    Shortcuts(Vec<ConfigEdit>, Bindings, Sender<Result<Bindings>>),
    #[cfg(test)]
    Settings(String, Sender<Result<Table>>),
    Secret {
        plugin: Arc<str>,
        key: String,
        expected_slot: SecretSlot,
        value: Option<String>,
        reply: Sender<Result<()>>,
    },
    Overrides(Sender<Result<Table>>),
    NotificationSource(
        String,
        String,
        bool,
        BTreeMap<String, bool>,
        Sender<Result<()>>,
    ),
    Policy(Option<String>, Sender<Result<Option<String>>>),
    Scanned,
    Commit(Box<PreferenceDraft>, Sender<Result<Table>>),
    Undo(u64, Sender<Result<()>>),
    Flush(Sender<Result<bool>>),
    Stop,
}

pub struct ConfigWriter {
    tx: Sender<Command>,
    worker: Option<JoinHandle<()>>,
    after_scan: Mutex<Option<Box<dyn Fn() + Send>>>,
}

/// 只有 effective 可交给插件。保留原始覆盖值，供目标代次按自己的 Header 复验和核对凭据引用。
pub struct LiveSettings {
    pub effective: Table,
    pub overrides: Table,
    pub touched: Vec<String>,
}

impl ConfigWriter {
    #[cfg(test)]
    pub(super) fn start(
        path: PathBuf,
        validate: impl Fn(&str, &Table, &[&str]) -> Result<Table> + Send + 'static,
        on_live: impl Fn(&str, LiveSettings) + Send + 'static,
        on_error: impl Fn(anyhow::Error) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with_router(
            PluginRouter::default(),
            path,
            None,
            validate,
            on_live,
            on_error,
        )
    }

    /// validate 校验本次修改的键（含复原），只合并 Header 声明的覆盖值，空输入返回默认值。
    /// on_live 向监听中的代次推送快照；事务失效、定时处理或退出失败由 on_error 报告。
    /// 回调在写入线程运行，不能等待该线程或进入 Lua。
    pub(crate) fn start_with_router(
        router: PluginRouter,
        path: PathBuf,
        cleanup: Option<PathBuf>,
        validate: impl Fn(&str, &Table, &[&str]) -> Result<Table> + Send + 'static,
        on_live: impl Fn(&str, LiveSettings) + Send + 'static,
        on_error: impl Fn(anyhow::Error) + Send + 'static,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("Island preferences writer".into())
            .spawn(move || {
                run(
                    &path,
                    rx,
                    &validate,
                    on_live,
                    on_error,
                    &router,
                    cleanup.as_deref(),
                )
            })?;
        Ok(Self {
            tx,
            worker: Some(worker),
            after_scan: Mutex::default(),
        })
    }

    /// Validate and accept a group in one worker command. Related keys may change together.
    pub fn submit(&self, edits: Vec<ConfigEdit>) -> Result<()> {
        self.edit(edits, None).map(drop)
    }

    /// 只在受理时核对该键的原值；原来缺失的键也不能覆盖刚写入的值。
    pub(crate) fn submit_if_current(
        &self,
        edit: ConfigEdit,
        original: Option<Value>,
    ) -> Result<()> {
        let expected = ConfigEdit {
            keys: edit.keys.clone(),
            value: original,
        };
        self.edit(vec![edit], Some(expected)).map(drop)
    }

    pub(crate) fn save_shortcuts(
        &self,
        edits: Vec<ConfigEdit>,
        original: Bindings,
    ) -> Result<Bindings> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Shortcuts(edits, original, tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    /// Validate against the latest file plus pending edits, accept and return this key's
    /// effective value. No disk write or live delivery takes place on the calling thread.
    pub fn set_setting(
        &self,
        plugin: &str,
        key: &str,
        default: &Value,
        value: Option<&Value>,
    ) -> Result<Value> {
        self.edit(vec![ConfigEdit::setting(plugin, key, default, value)], None)?
            .context("missing effective Setting")
    }

    fn edit(&self, edits: Vec<ConfigEdit>, expected: Option<ConfigEdit>) -> Result<Option<Value>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Edit(edits, expected, tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    #[cfg(test)]
    pub fn settings_overrides(&self, plugin: &str) -> Result<Table> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Settings(plugin.to_owned(), tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    pub(crate) fn secret(
        &self,
        plugin: Arc<str>,
        key: String,
        expected_slot: SecretSlot,
        value: Option<String>,
    ) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::Secret {
            plugin,
            key,
            expected_slot,
            value,
            reply,
        })?;
        rx.recv().context("preferences writer stopped")?
    }

    /// 同一次读取包含手写覆盖与可合并的未落盘事务。
    pub fn overrides(&self) -> Result<Table> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Overrides(tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    pub fn notification_source(
        &self,
        key: String,
        source: String,
        enabled: bool,
        defaults: BTreeMap<String, bool>,
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::NotificationSource(
            key, source, enabled, defaults, tx,
        ))?;
        rx.recv().context("preferences writer stopped")?
    }

    pub(crate) fn policy_source(&self, retry: Option<&str>) -> Result<Option<String>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Policy(retry.map(str::to_owned), tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    pub(crate) fn scanned(&self) {
        let _ = self.send(Command::Scanned);
        if let Some(notify) = self.after_scan.lock().expect("scan callback").as_ref() {
            notify();
        }
    }

    /// 复用运行时的配置目录监听；回调在插件生命周期线程上，只能投递唤醒。
    pub(crate) fn on_scan(&self, notify: impl Fn() + Send + 'static) {
        *self.after_scan.lock().expect("scan callback") = Some(Box::new(notify));
    }

    pub(crate) fn commit(&self, draft: PreferenceDraft) -> Result<Table> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Commit(Box::new(draft), tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    pub fn undo(&self, id: u64) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Undo(id, tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    /// Flush independent transactions together. Obsolete transactions are reported to on_error.
    /// An external conflict remains pending and is returned even if other changes reached disk.
    pub fn flush(&self) -> Result<bool> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Flush(tx))?;
        rx.recv().context("preferences writer stopped")?
    }

    fn send(&self, command: Command) -> Result<()> {
        self.tx
            .send(command)
            .map_err(|_| anyhow::anyhow!("preferences writer stopped"))
    }
}

impl Drop for ConfigWriter {
    fn drop(&mut self) {
        let _ = self.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// A transaction-local diagnostic. The original paths identify every member of the submission.
#[derive(Debug)]
pub enum TransactionError {
    SchemaChanged {
        paths: Vec<String>,
        reason: anyhow::Error,
    },
    ExternalConflict {
        paths: Vec<String>,
        reason: anyhow::Error,
    },
}

impl fmt::Display for TransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (action, paths, reason) = match self {
            Self::SchemaChanged { paths, reason } => {
                ("discarded after schema change", paths, reason)
            }
            Self::ExternalConflict { paths, reason } => {
                ("retained after external edit", paths, reason)
            }
        };
        write!(
            f,
            "pending configuration {action} [{}]: {reason:#}",
            paths.join(", ")
        )
    }
}

impl std::error::Error for TransactionError {}

// 改绑不是连续输入。交接系统注册前直接原子写盘，避免延迟重放已失效的转让。
fn save_shortcuts(
    path: &Path,
    router: &PluginRouter,
    edits: &[ConfigEdit],
    original: Bindings,
) -> Result<Bindings> {
    let mut saved = None;
    update_config(path, |table| {
        // 外部保存触发重读时，重新核对整张绑定表。
        ensure!(
            bindings_from_overrides(table).map_err(anyhow::Error::msg)? == original,
            "快捷键已变更，请重新确认"
        );
        apply_batch(table, edits)?;
        let bindings = bindings_from_overrides(table).map_err(anyhow::Error::msg)?;
        // 静态操作可离线设置；活动须仍在发布。清除失效项不要求命令存在。
        for edit in edits {
            if let [section, key] = edit.keys.as_slice()
                && section == "shortcuts"
                && edit.value.is_some()
                && !HOST_COMMANDS.iter().any(|(id, _)| id == key)
            {
                ensure!(
                    router.has_command(key),
                    "命令已移除或活动暂未发布，请重新选择"
                );
            }
        }
        saved = Some(bindings);
        Ok(())
    })?;
    Ok(saved.expect("写入成功前已复验快捷键"))
}

struct Transaction {
    edits: Vec<ConfigEdit>,
    // The exact inputs that passed validation at acceptance. Rechecking them against the
    // current Header separates a schema change from an incompatible external disk edit.
    accepted: BTreeMap<String, (Table, BTreeSet<String>)>,
    delivered: BTreeSet<String>,
}

impl Transaction {
    fn paths(&self) -> impl Iterator<Item = String> + '_ {
        self.edits.iter().map(|e| {
            e.keys
                .iter()
                .map(|k| toml_edit::Key::new(k).to_string())
                .collect::<Vec<_>>()
                .join(".")
        })
    }

    fn recheck(&self, index: usize, plugin: &str, validate: &Validate<'_>) -> Option<Conflict> {
        let (overrides, keys) = self.accepted.get(plugin)?;
        let reason = effective_settings(plugin, overrides, keys, validate).err()?;
        Some(if is_temporary(&reason) {
            Conflict::Temporary(reason)
        } else {
            Conflict::Schema(index, reason)
        })
    }
}

fn overlap(a: &[String], b: &[String]) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn related(a: &[String], b: &[String]) -> bool {
    overlap(a, b)
        || (a.len() >= 3 && b.starts_with(&a[..3]) && a[0] == "plugins" && a[2] == "settings")
}

#[derive(Default)]
struct Pending {
    transactions: Vec<Transaction>,
    disk_due: Option<Instant>,
    // 期限为 None 表示已到期但读取失败；即使提前写盘，仍要保留待推送的键。
    live: BTreeMap<String, (Option<Instant>, BTreeSet<String>)>,
}

fn read_document(path: &Path) -> Result<Table> {
    let bytes = read_file(path)?.unwrap_or_default();
    values(parse(path, utf8(path, &bytes)?)?)
}

impl Pending {
    fn settings_overrides(&self, path: &Path, plugin: &str) -> Result<Table> {
        let scope = [
            "plugins".to_owned(),
            plugin.to_owned(),
            "settings".to_owned(),
        ];
        let mut table = read_document(path)?;
        self.overlay(&mut table, |_, e| overlap(&scope, &e.keys))?;
        Ok(settings(&table, plugin)?.cloned().unwrap_or_default())
    }

    fn secret(
        &self,
        path: &Path,
        router: &PluginRouter,
        plugin: &str,
        key: &str,
        expected_slot: SecretSlot,
        value: Option<String>,
    ) -> Result<()> {
        // 与草稿、撤销和待写 Settings 串行。核对到写槽之间不能插入同一插件的改指操作。
        let check = || -> Result<()> {
            let overrides = self
                .settings_overrides(path, plugin)
                .map_err(|_| anyhow::anyhow!("无法读取当前凭据引用"))?;
            let spec = router.plugin_spec(plugin).context("插件已移除")?;
            ensure!(
                spec.origin == expected_slot.origin,
                "插件来源已变更，请重新确认后操作"
            );
            let setting = spec.schema.get(key).context("凭据设置项已移除")?;
            let settings = spec
                .validate_settings(&overrides)
                .map_err(|_| anyhow::anyhow!("请先修复插件设置中的无效值"))?;
            let reference = settings
                .get(key)
                .map(setting_from_toml)
                .context("缺少凭据引用")?;
            let slot = setting.secret_slot(key, &reference).context("凭据槽无效")?;
            ensure!(
                slot == expected_slot.name,
                "凭据引用已变更，请重新确认后操作"
            );
            Ok(())
        };
        check()?;
        // 外部编辑和 Header 热更不经过写入队列；发布前再核对，变更则由凭据库回滚。
        let changes = [(expected_slot.name.clone(), value.map(String::into_bytes))].into();
        Credentials::with_prefix(&expected_slot.origin, plugin)?
            .commit(&changes, check)
            .context("无法更新本机凭据，请核对凭据引用和输入长度")?;
        router.notify_diagnostics();
        Ok(())
    }

    fn overrides(&self, path: &Path, validate: &Validate<'_>) -> Result<Table> {
        let mut table = read_document(path)?;
        // 窗口快照也按事务隔离；冲突由重扫和写盘上报，读取诊断时不能再触发新的诊断。
        plan_flush(&mut table, &self.transactions, validate)?;
        Ok(table)
    }

    fn policy_source(
        &mut self,
        path: &Path,
        validate: &Validate<'_>,
        retry: Option<&str>,
        on_conflict: impl Fn(anyhow::Error),
    ) -> Result<Option<String>> {
        // 仍在节流期的 Settings 只呈现上次推送；写保护期间已到期的值必须赶在新 VM 启动前合入。
        let now = Instant::now();
        let include = |i: usize, edit: &ConfigEdit| {
            edit.setting_key().is_none_or(|(id, _)| {
                // 解除隔离时目标还没有 VM，不应等实时推送或写盘才使用刚编辑的值。
                Some(id) == retry
                    || self.transactions[i].delivered.contains(id)
                    || self
                        .live
                        .get(id)
                        .and_then(|(due, _)| *due)
                        .is_none_or(|at| at <= now)
            })
        };
        if !self
            .transactions
            .iter()
            .enumerate()
            .any(|(i, t)| t.edits.iter().any(|e| include(i, e)))
        {
            return Ok(None);
        }
        let bytes = read_file(path)?.unwrap_or_default();
        let mut plan = FlushPlan::default();
        let source = render_config(path, &bytes, |table| {
            // 与写盘共用冲突判定，读取策略不消耗待写事务。
            plan = plan_flush(&mut table.clone(), &self.transactions, validate)?;
            ensure!(
                !retry.is_some_and(|id| plan.blocked_plugins.contains(id)),
                "隔离插件的待写设置存在冲突，请核对配置后重试"
            );
            self.overlay(table, |i, edit| plan.commits(i) && include(i, edit))
        })?;
        if let Some(id) = retry {
            // 重试已把目标的最新值交给启动流程。紧邻的普通重扫也要沿用它，后续编辑仍单独节流。
            self.mark_delivered(id, &plan);
            self.live.remove(id);
        }
        for error in plan.errors {
            if matches!(error, TransactionError::ExternalConflict { .. }) {
                on_conflict(error.into());
            }
        }
        // 即使无需改动也要沿用本次复验的文件，避免发现流程再次读取另一个版本。
        Ok(Some(match source {
            Some(source) => source,
            None => String::from_utf8(bytes)?,
        }))
    }

    fn overlay(
        &self,
        table: &mut Table,
        include: impl Fn(usize, &ConfigEdit) -> bool,
    ) -> Result<()> {
        for (i, t) in self.transactions.iter().enumerate() {
            for edit in t.edits.iter().filter(|e| include(i, e)) {
                apply(table, &edit.keys, edit.value.as_ref())?;
            }
        }
        Ok(())
    }

    fn accept(
        &mut self,
        path: &Path,
        edits: Vec<ConfigEdit>,
        expected: Option<ConfigEdit>,
        validate: &Validate<'_>,
    ) -> Result<Option<Value>> {
        if edits.is_empty() {
            return Ok(None);
        }
        let document = read_document(path)?;
        let check = |discarded: &BTreeSet<usize>| -> Result<_> {
            let mut table = document.clone();
            self.overlay(&mut table, |i, pending| {
                !discarded.contains(&i) && edits.iter().any(|e| related(&e.keys, &pending.keys))
            })?;
            // 按叠加待写编辑后的值核对；原值不进入事务，受理后同键仍以界面编辑为准。
            if let Some(expected) = &expected {
                let current = value_at(&table, &expected.keys);
                let matches = match (current, expected.value.as_ref()) {
                    (Some(a), Some(b)) => super::same(a, b),
                    (None, None) => true,
                    _ => false,
                };
                ensure!(matches, "配置项已变更，请重试");
            }
            let (changed, plugins) = apply_batch(&mut table, &edits)?;
            let mut accepted = BTreeMap::new();
            let mut readback = None;
            for (id, keys) in plugins {
                let overrides = settings(&table, &id)?.cloned().unwrap_or_default();
                let effective = effective_settings(&id, &overrides, &keys, validate)?;
                if let [one] = edits.as_slice()
                    && let Some((plugin, key)) = one.setting_key()
                    && plugin == id
                {
                    readback = effective.get(key).cloned();
                }
                accepted.insert(id, (overrides, keys));
            }
            Ok((changed, accepted, readback))
        };
        let (changed, accepted, readback) = match check(&BTreeSet::new()) {
            // 有原值约束时必须直接提示重试，不能跳过部分待写事务后再受理旧操作。
            Err(error)
                if expected.is_none() && !is_temporary(&error) && !self.transactions.is_empty() =>
            {
                // A cross-plugin submission may have become obsolete on its other plugin.
                // Keep repairable external conflicts in the overlay for related edits.
                let plan = plan_flush(&mut document.clone(), &self.transactions, validate)?;
                if plan.discarded.is_empty() {
                    return Err(error);
                }
                check(&plan.discarded)?
            }
            result => result?,
        };
        // Reaffirming the same pending value independently must survive retirement of
        // the earlier transaction that supplied it, even though the overlay didn't change.
        let overlaps_pending = self.transactions.iter().any(|t| {
            t.edits
                .iter()
                .any(|prior| edits.iter().any(|e| overlap(&e.keys, &prior.keys)))
        });
        let now = Instant::now();
        for (id, (_, keys)) in &accepted {
            if let Some((due, pending)) = self.live.get_mut(id) {
                due.get_or_insert(now + LIVE_INTERVAL);
                pending.extend(keys.iter().cloned());
            } else if changed || overlaps_pending {
                self.live
                    .insert(id.clone(), (Some(now + LIVE_INTERVAL), keys.clone()));
            }
        }
        if changed || overlaps_pending {
            if let [one] = edits.as_slice()
                && let Some(last) = self.transactions.last()
                && let [previous] = last.edits.as_slice()
                && previous.keys == one.keys
                // 后继尚未推送时，策略重扫仍须能重建已推送值。
                && last.delivered.is_empty()
            {
                self.transactions.pop();
            }
            self.transactions.push(Transaction {
                edits,
                accepted,
                delivered: BTreeSet::new(),
            });
        }
        if changed || (!self.transactions.is_empty() && self.disk_due.is_none()) {
            self.disk_due = Some(now + DISK_DEBOUNCE);
        }
        Ok(readback)
    }

    fn flush(
        &mut self,
        path: &Path,
        validate: &Validate<'_>,
        on_live: &impl Fn(&str, LiveSettings),
        on_error: &impl Fn(anyhow::Error),
    ) -> Result<bool> {
        self.disk_due = None;
        if self.transactions.is_empty() {
            return Ok(false);
        }
        let mut plan = FlushPlan::default();
        let wrote = update_config(path, |document| {
            plan = plan_flush(document, &self.transactions, validate)?;
            Ok(())
        })?;
        // If syntax, I/O or a related transaction prevented live delivery, a successful
        // disk retry can now deliver those Settings without arming another timer.
        for (i, t) in self.transactions.iter().enumerate() {
            if plan.commits(i) {
                for id in t.accepted.keys() {
                    if !t.delivered.contains(id)
                        && self.live.get(id).is_none_or(|(due, _)| due.is_none())
                        && let Some(snapshot) = plan.validated.remove(id)
                    {
                        self.live.remove(id);
                        on_live(id, snapshot);
                    }
                }
            }
        }
        // A failed sync/rename or abandoned rebase never consumes an accepted submission.
        self.transactions = std::mem::take(&mut self.transactions)
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| plan.retained.contains(&i).then_some(t))
            .collect();
        for id in &plan.blocked_plugins {
            if let Some(snapshot) = plan.validated.get(id) {
                if let Some((_, pending)) = self.live.get_mut(id) {
                    *pending = snapshot.touched.iter().cloned().collect();
                }
            } else {
                self.live.remove(id);
            }
        }
        let mut conflict = None;
        for error in plan.errors {
            if matches!(error, TransactionError::ExternalConflict { .. }) && conflict.is_none() {
                conflict = Some(error);
            } else {
                on_error(error.into());
            }
        }
        if let Some(error) = conflict {
            return Err(error.into());
        }
        Ok(wrote)
    }

    fn mark_delivered(&mut self, id: &str, plan: &FlushPlan) {
        for (i, t) in self.transactions.iter_mut().enumerate() {
            if plan.commits(i) && t.accepted.contains_key(id) {
                t.delivered.insert(id.to_owned());
            }
        }
    }

    fn deliver_live(
        &mut self,
        path: &Path,
        now: Option<Instant>,
        validate: &Validate<'_>,
        on_live: &impl Fn(&str, LiveSettings),
        on_error: &impl Fn(anyhow::Error),
    ) -> Result<()> {
        // 先撤下到期的唤醒，读文件与复验成功后再取走键，写保护期间不轮询。
        let mut ready = false;
        for (at, _) in self.live.values_mut() {
            if now.is_none_or(|now| at.is_some_and(|at| at <= now)) {
                *at = None;
                ready = true;
            }
        }
        if !ready {
            return Ok(());
        }
        let mut document = read_document(path)?;
        let mut plan = plan_flush(&mut document, &self.transactions, validate)?;
        let due: Vec<_> = self
            .live
            .extract_if(.., |_, (at, _)| at.is_none())
            .collect();
        let mut result = Ok(());
        for (id, (_, mut keys)) in due {
            if let Some(snapshot) = plan.validated.remove(&id) {
                if plan.blocked_plugins.contains(&id)
                    || keys.iter().all(|k| snapshot.touched.contains(k))
                {
                    self.mark_delivered(&id, &plan);
                    on_live(&id, snapshot);
                    continue;
                }
                keys.extend(snapshot.touched);
            } else if plan.blocked_plugins.contains(&id) {
                // The disk deadline reports the reason once the decision is committed.
                continue;
            }
            // 提前写盘后只能重读文件。外部把某个插件的 Settings 改成非表时，单独保留它的键。
            let overrides = match settings(&document, &id) {
                Ok(values) => values.cloned().unwrap_or_default(),
                Err(error) => {
                    self.live.insert(id, (None, keys));
                    result = Err(error);
                    continue;
                }
            };
            match effective_settings(&id, &overrides, &keys, validate) {
                Ok(effective) => {
                    self.mark_delivered(&id, &plan);
                    on_live(
                        &id,
                        LiveSettings {
                            effective,
                            overrides,
                            touched: keys.into_iter().collect(),
                        },
                    );
                }
                Err(e) => on_error(e.context(format!("skipped live Settings for {id}"))),
            }
        }
        // 连续拖动可能长时间达不到写盘静默期。下一次推送完成后丢掉被取代的同键快照。
        self.transactions.dedup_by(|new, old| {
            if !new.delivered.is_empty()
                && !old.delivered.is_empty()
                && let ([a], [b]) = (&new.edits[..], &old.edits[..])
                && a.keys == b.keys
            {
                std::mem::swap(new, old);
                return true;
            }
            false
        });
        result
    }
}

#[derive(Default)]
struct FlushPlan {
    retained: BTreeSet<usize>,
    discarded: BTreeSet<usize>,
    errors: Vec<TransactionError>,
    validated: BTreeMap<String, LiveSettings>,
    blocked_plugins: BTreeSet<String>,
}

impl FlushPlan {
    fn commits(&self, index: usize) -> bool {
        !self.retained.contains(&index) && !self.discarded.contains(&index)
    }
}

enum Conflict {
    Schema(usize, anyhow::Error),
    External(Vec<usize>, anyhow::Error),
    Temporary(anyhow::Error),
}

fn is_temporary(error: &anyhow::Error) -> bool {
    error.is::<io::Error>() || error.is::<SyntaxError>()
}

fn value_at<'a>(table: &'a Table, path: &[String]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(table.get(first)?, |v, k| v.get(k.as_str()))
}

// Normalize only the paths in this submission. In particular, a nested edit must leave
// a hand-written sibling alone even when that sibling happens to match today's default.
fn prune_defaults(
    document: &mut Table,
    id: &str,
    touched: &BTreeSet<String>,
    edits: &[ConfigEdit],
    validate: &Validate<'_>,
) -> Result<()> {
    let defaults = validate(id, &Table::new(), &[])
        .with_context(|| format!("reading Header defaults for {id}"))?;
    let mut prune = |path: &[String]| -> Result<()> {
        if let Some(value) = value_at(document, path)
            && let Some(default) = value_at(&defaults, &path[3..])
        {
            let value = setting_override(value, Some(default));
            apply(document, path, value.as_ref())?;
        }
        Ok(())
    };
    let section = ["plugins", id, "settings"].map(str::to_owned);
    for edit in edits {
        if edit.setting_key().is_some_and(|(plugin, _)| plugin == id) {
            prune(&edit.keys)?;
        } else if section.starts_with(&edit.keys) {
            for key in touched {
                let mut path = section.to_vec();
                path.push(key.clone());
                prune(&path)?;
            }
        }
    }
    Ok(())
}

/// Rebase the complete candidate on the latest document before checking related keys. This
/// also lets a later submission repair an external conflict in an earlier submission.
fn replay(
    document: &Table,
    transactions: &[Transaction],
    candidates: &[usize],
    validate: &Validate<'_>,
) -> std::result::Result<(Table, BTreeMap<String, LiveSettings>), Conflict> {
    let mut result = document.clone();
    let mut checks = BTreeMap::<String, (BTreeSet<String>, Vec<usize>)>::new();
    let mut latest = BTreeMap::new();
    for &i in candidates {
        let t = &transactions[i];
        let (_, mut touched) = apply_batch(&mut result, &t.edits).map_err(|reason| {
            t.accepted
                .keys()
                .find_map(|id| t.recheck(i, id, validate))
                .unwrap_or_else(|| Conflict::External(vec![i], reason))
        })?;
        // A container reset may already be reflected on disk. Its originally accepted keys
        // still belong to this transaction and must be declared by the current Header.
        for (id, (_, keys)) in &t.accepted {
            touched
                .entry(id.clone())
                .or_default()
                .extend(keys.iter().cloned());
        }
        for (id, keys) in touched {
            let (all_keys, owners) = checks.entry(id.clone()).or_default();
            let pruned = prune_defaults(&mut result, &id, &keys, &t.edits, validate);
            all_keys.extend(keys);
            owners.push(i);
            let empty = Table::new();
            let live = pruned.and_then(|()| settings(&result, &id)).and_then(|s| {
                let overrides = s.unwrap_or(&empty);
                let effective = effective_settings(&id, overrides, all_keys, validate)?;
                Ok(LiveSettings {
                    effective,
                    overrides: overrides.clone(),
                    touched: all_keys.iter().cloned().collect(),
                })
            });
            let live = match live {
                Err(error) if is_temporary(&error) => return Err(Conflict::Temporary(error)),
                Err(error) => {
                    // Test the original inputs only after a failure. Retire this entire submit
                    // before a later edit can mask its invalid key and publish its other fields.
                    if let Some(conflict) = t.recheck(i, &id, validate) {
                        return Err(conflict);
                    }
                    Err(error)
                }
                success => success,
            };
            // A later accepted edit of a related key may resolve an external conflict.
            latest.insert(id, live);
        }
    }
    let validated = latest
        .into_iter()
        .map(|(id, result)| {
            let snapshot = result.map_err(|reason| {
                let (_, owners) = checks.remove(&id).expect("validated plugin has owners");
                Conflict::External(owners, reason)
            })?;
            Ok((id, snapshot))
        })
        .collect::<std::result::Result<_, _>>()?;
    Ok((result, validated))
}

fn plan_flush(
    document: &mut Table,
    transactions: &[Transaction],
    validate: &Validate<'_>,
) -> Result<FlushPlan> {
    let mut candidates: Vec<_> = (0..transactions.len()).collect();
    let mut plan = FlushPlan::default();
    while !candidates.is_empty() {
        let (owners, reason) = match replay(document, transactions, &candidates, validate) {
            Ok((result, validated)) => {
                *document = result;
                plan.validated = validated;
                break;
            }
            Err(Conflict::Temporary(reason)) => return Err(reason),
            Err(Conflict::Schema(i, reason)) => {
                let t = &transactions[i];
                plan.discarded.insert(i);
                plan.blocked_plugins.extend(t.accepted.keys().cloned());
                plan.errors.push(TransactionError::SchemaChanged {
                    paths: t.paths().collect(),
                    reason,
                });
                candidates.retain(|&j| i != j);
                continue;
            }
            Err(Conflict::External(owners, reason)) => (owners, reason),
        };
        // These submissions still pass their original schema checks. Leave them pending for
        // repair, along with later writes to overlapping paths so retries cannot reverse order.
        let mut blocked: BTreeSet<_> = owners.into_iter().collect();
        for &i in &candidates {
            if blocked.range(..i).any(|&j| {
                transactions[j].edits.iter().any(|a| {
                    transactions[i]
                        .edits
                        .iter()
                        .any(|b| overlap(&a.keys, &b.keys))
                })
            }) {
                blocked.insert(i);
            }
        }
        let paths = blocked
            .iter()
            .flat_map(|&i| transactions[i].paths())
            .collect();
        plan.blocked_plugins.extend(
            blocked
                .iter()
                .flat_map(|&i| transactions[i].accepted.keys().cloned()),
        );
        plan.errors
            .push(TransactionError::ExternalConflict { paths, reason });
        candidates.retain(|i| !blocked.contains(i));
        plan.retained.extend(blocked);
    }
    Ok(plan)
}

fn run(
    path: &Path,
    rx: Receiver<Command>,
    validate: &Validate<'_>,
    on_live: impl Fn(&str, LiveSettings),
    on_error: impl Fn(anyhow::Error),
    router: &PluginRouter,
    cleanup_path: Option<&Path>,
) {
    let mut pending = Pending::default();
    let mut deleted = VecDeque::<draft::Deleted>::new();
    let mut cleanup = draft::Cleanup::default();
    let mut unread = cleanup_path;
    let mut restored = false;
    let mut retry_at = None;
    // 写入错误共用一条横幅。只撤回已恢复的那类错误，不能抹掉后来的 Header 变更等诊断。
    #[derive(Clone, Copy)]
    enum Retry {
        Config,
        Cleanup,
    }
    let failed = Cell::new(None);
    let report = |retry, error| {
        failed.set(retry);
        on_error(error);
    };
    let on_error = |error| report(None, error);
    let cleanup_error = |error| report(Some(Retry::Cleanup), error);
    let accepted = || {
        if failed.get().is_none() {
            router.report_writer_error(None);
        }
        router.notify_diagnostics();
    };
    loop {
        let now = Instant::now();
        if let Err(e) = pending.deliver_live(path, Some(now), validate, &on_live, &on_error)
            && pending.disk_due.is_none()
        {
            report(Some(Retry::Config), e);
        }
        if pending.disk_due.is_some_and(|due| due <= now)
            && let Err(e) = pending.flush(path, validate, &on_live, &on_error)
        {
            report(Some(Retry::Config), e);
        }
        // 删除按单调时钟排序，仅最近一项显示横幅。即使关窗，写入线程也会在各自期限醒来。
        while deleted.front().is_some_and(|d| d.notice.expires <= now) {
            let item = deleted.pop_front().expect("expired deletion");
            if deleted.is_empty() {
                router.set_undo(None);
            }
            cleanup.enqueue(item);
            retry_at = cleanup.deadline();
        }
        if retry_at.is_some_and(|at| at <= Instant::now()) {
            // 失败记录留到下一次成功重扫，不在写保护期间反复唤醒。
            retry_at = None;
            let result = read_document(path).and_then(|disk| {
                let mut live = disk.clone();
                pending.overlay(&mut live, |_, _| true)?;
                cleanup.run(&disk, &live, router)
            });
            if let Err(error) = result {
                cleanup_error(error.context("删除到期凭据失败"));
            }
            if restored && let Some(file) = cleanup_path {
                if let Err(error) = cleanup.save(file) {
                    cleanup_error(error.context("更新待清理凭据记录失败"));
                } else {
                    restored = cleanup.deadline().is_some();
                }
            }
        }

        let recovered = match failed.get() {
            Some(Retry::Config) => pending.transactions.is_empty() && pending.live.is_empty(),
            Some(Retry::Cleanup) => unread.is_none() && !restored && cleanup.deadline().is_none(),
            None => false,
        };
        if recovered {
            failed.set(None);
            router.report_writer_error(None);
        }

        let next = pending
            .live
            .values()
            .filter_map(|(due, _)| *due)
            .chain(pending.disk_due)
            .chain(deleted.front().map(|d| d.notice.expires))
            .chain(retry_at)
            .min();
        let cmd = match next {
            Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => None,
            },
            None => rx.recv().ok(),
        };
        // 首轮扫描完成后才有可用 Header。被占用的记录下次重扫或退出时重读，解析失败禁止覆盖。
        if let Some(file) = unread
            && matches!(cmd, Some(Command::Scanned | Command::Stop) | None)
        {
            match cleanup.restore(file) {
                Ok(found) => {
                    unread = None;
                    restored = found;
                }
                Err(error) => cleanup_error(error.context("无法读取待清理凭据记录")),
            }
        }
        // 显式保存和撤销不能被更早的标量写回覆盖；没有同插件挂起编辑时保留原防抖节奏。
        let flush_related = |plugin: &str, pending: &mut Pending| -> Result<()> {
            if pending
                .transactions
                .iter()
                .any(|t| t.accepted.contains_key(plugin))
            {
                pending.flush(path, validate, &on_live, &on_error)?;
            }
            Ok(())
        };
        match cmd {
            Some(Command::Edit(edits, expected, reply)) => {
                let result = pending.accept(path, edits, expected, validate);
                if result.is_ok() {
                    accepted();
                }
                let _ = reply.send(result);
            }
            Some(Command::Shortcuts(edits, original, reply)) => {
                let _ = reply.send(save_shortcuts(path, router, &edits, original));
            }
            Some(Command::Overrides(reply)) => {
                let _ = reply.send(pending.overrides(path, validate));
            }
            Some(Command::NotificationSource(key, source, enabled, defaults, reply)) => {
                // 授权立即落盘。遇到外部保存时只在最新数组上改一项，不能恢复用户已撤销的其他来源。
                let keys = ["notification_sources".into(), key];
                let result = update_config(path, |table| {
                    let mut values = match value_at(table, &keys) {
                        None => defaults
                            .iter()
                            .filter(|(_, on)| **on)
                            .map(|(s, _)| Value::String(s.clone()))
                            .collect(),
                        Some(v) => v.as_array().context("通知来源应为数组")?.clone(),
                    };
                    let exception = format!("*-{source}");
                    values
                        .retain(|v| v.as_str() != Some(&source) && v.as_str() != Some(&exception));
                    if enabled {
                        values.push(Value::String(source.clone()));
                    }
                    // 开启全应用时记录单列开关的例外，避免插件升级移除专属订阅后重新收到已关闭的来源。
                    if values.iter().any(|v| v.as_str() == Some("*")) {
                        for name in defaults.keys() {
                            let exception = format!("*-{name}");
                            if !values
                                .iter()
                                .any(|v| v.as_str() == Some(name) || v.as_str() == Some(&exception))
                            {
                                values.push(Value::String(exception));
                            }
                        }
                    }
                    // 关闭最后一项也要保留数组及已有例外，删键会恢复插件默认值。
                    apply(table, &keys, Some(&Value::Array(values))).map(drop)
                });
                let _ = reply.send(result.map(drop));
            }
            Some(Command::Policy(retry, reply)) => {
                let _ =
                    reply.send(
                        pending.policy_source(path, validate, retry.as_deref(), |error| {
                            report(Some(Retry::Config), error);
                        }),
                    );
            }
            Some(Command::Scanned) => {
                // 只恢复已到期的工作；正常重扫不能抢在节流或防抖期限之前。
                let now = Instant::now();
                for (due, _) in pending.live.values_mut() {
                    due.get_or_insert(now);
                }
                if !pending.transactions.is_empty() {
                    pending.disk_due.get_or_insert(now);
                }
                // 槽已清空但记录文件删除失败时，已没有凭据期限可唤醒写入线程。
                retry_at = cleanup.deadline().or_else(|| restored.then_some(now));
            }
            Some(Command::Commit(draft, reply)) => {
                let plugin = draft.plugin.clone();
                let result = flush_related(&plugin, &mut pending)
                    .and_then(|()| draft::save(path, *draft, router))
                    .map(|(snapshot, removal)| {
                        let effective = snapshot.effective.clone();
                        on_live(&plugin, snapshot);
                        if let Some(item) = removal {
                            router.set_undo(Some(item.notice.clone()));
                            deleted.push_back(item);
                        }
                        accepted();
                        effective
                    });
                let _ = reply.send(result);
            }
            Some(Command::Undo(id, reply)) => {
                let result = (|| {
                    let item = deleted
                        .back()
                        .filter(|d| d.notice.id == id)
                        .context("撤销请求已过期")?;
                    flush_related(&item.plugin, &mut pending)?;
                    let snapshot = item.undo(path, router)?;
                    on_live(&item.plugin, snapshot);
                    deleted.pop_back();
                    router.set_undo(deleted.back().map(|d| d.notice.clone()));
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            #[cfg(test)]
            Some(Command::Settings(plugin, reply)) => {
                let _ = reply.send(pending.settings_overrides(path, &plugin));
            }
            Some(Command::Secret {
                plugin,
                key,
                expected_slot,
                value,
                reply,
            }) => {
                let _ =
                    reply.send(pending.secret(path, router, &plugin, &key, expected_slot, value));
            }
            Some(Command::Flush(reply)) => {
                let _ = reply.send(pending.flush(path, validate, &on_live, &on_error));
            }
            Some(Command::Stop) | None => {
                if let Err(e) = pending.deliver_live(path, None, validate, &on_live, &on_error) {
                    on_error(e);
                }
                if let Err(e) = pending.flush(path, validate, &on_live, &on_error) {
                    on_error(e);
                }
                for item in deleted {
                    cleanup.enqueue(item);
                }
                if let Some(file) = cleanup_path
                    && unread.is_none()
                    && (restored || cleanup.deadline().is_some())
                    && let Err(error) = cleanup.save(file)
                {
                    on_error(error.context("保存待清理凭据记录失败"));
                }
                return;
            }
        }
    }
}
