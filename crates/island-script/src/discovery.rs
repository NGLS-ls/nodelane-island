//! Discover plugins and read their Header and Settings before starting any VM.
mod config;
mod header;
mod packages;
mod schema;

use config::Config;
pub(crate) use config::validate_edits;
pub use config::{bindings_from_overrides, dock_position_to_toml, monitor_policy_to_toml};
use island_core::{
    DockPosition, IslandScale, MinimalThreshold, MonitorPolicy,
    arbiter::PluginPolicy,
    hotkey::Bindings,
    prefs::{PluginIcon, SettingValue, SettingsSchema},
    stage::{HidePolicy, ReducedMotionPolicy},
};
use mlua::{IntoLua, Lua, Table, Value};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs,
    io::{self, Read},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;
use tracing::warn;

/// Header 只描述插件自定义操作，Activity 的展开入口由宿主从发布信息生成。
#[derive(Clone, Debug)]
pub struct PluginCommand {
    pub key: Arc<str>,
    pub id: Arc<str>,
    pub label: Arc<str>,
    pub description: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct PluginSpec {
    pub id: String,
    /// 来源与 @id 共同标识凭据空间：受管包按签名公钥，开发插件按入口路径。
    pub origin: Arc<str>,
    pub name: String,
    pub version: String,
    pub api: u32,
    pub author: Option<String>,
    pub description: Option<String>,
    pub icon: Option<PluginIcon>,
    /// 签名保留语义名，不能从已解析的字形反推原文。
    pub(crate) icon_text: Option<String>,
    pub min_host: Option<String>,
    pub license: Option<String>,
    pub tags: Vec<String>,
    pub source_url: Option<String>,
    pub schema: SettingsSchema,
    pub commands: Arc<[PluginCommand]>,
    pub settings_diagnostics: Vec<OverrideDiagnostic>,
    id_line: usize,
    /// Absolute path of the single file or directory plugin's init.lua.
    pub source: PathBuf,
    /// Original configured path in `local_plugins` when loaded as a user local plugin.
    pub local_entry: Option<PathBuf>,
    /// True for a directory plugin whose entry point is init.lua.
    pub directory_plugin: bool,
    /// The exact source whose Header was accepted by discovery.
    pub(crate) script: Arc<str>,
    pub settings: toml::Table,
    pub policy: PluginPolicy,
}

impl PluginSpec {
    /// 来源只含前缀和摘要；斜杠把活动与同名的自定义操作隔开。
    pub fn activity_key_prefix(&self) -> String {
        format!("{}.activity@{}/", self.id, self.origin)
    }

    /// 换签或移动开发入口后，不能沿用同 ID 的通知来源。
    pub fn notification_key(&self) -> String {
        format!("{}@{}", self.id, self.origin)
    }

    pub(crate) fn managed(&self) -> bool {
        self.origin.starts_with(crate::managed::ORIGIN)
    }

    pub fn source_kind(&self) -> island_core::prefs::window::PluginSource {
        use island_core::prefs::window::PluginSource;
        if self.managed() {
            PluginSource::Managed
        } else if let Some(entry) = &self.local_entry {
            PluginSource::Local(entry.clone())
        } else {
            PluginSource::Development
        }
    }
}

#[derive(Debug)]
pub struct Discovery {
    /// Includes disabled plugins so their Settings and Channel policies remain available.
    pub plugins: Vec<PluginSpec>,
    pub auto_hide_dock: bool,
    pub avoid_close_buttons: bool,
    pub expand_on_hover: bool,
    pub monitor_policy: MonitorPolicy,
    pub dock_position: DockPosition,
    pub scale: IslandScale,
    pub minimal_threshold: MinimalThreshold,
    pub reduced_motion: ReducedMotionPolicy,
    pub hide_policy: HidePolicy,
    pub(crate) notification_sources: Option<crate::notifications::Grants>,
    pub(crate) notification_error_line: Option<usize>,
    pub local_plugins: Vec<PathBuf>,
    pub(crate) local_plugins_error_line: Option<usize>,
    /// 快捷键单独校验，错误不阻断其他偏好和插件发现。
    pub hotkey: Result<Bindings, DiscoveryError>,
    pub rejected: Vec<RejectedEntry>,
}

/// A malformed Settings override on an otherwise usable plugin. Values are never logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideDiagnostic {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub key: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedEntry {
    /// Exact file that needs repair, including init.lua or config.toml.
    pub path: PathBuf,
    /// One-based source line. Filesystem errors have no source line.
    pub line: Option<usize>,
    pub reason: String,
    retain: Option<PathBuf>,
}

impl RejectedEntry {
    pub(crate) fn failed_replacement(candidate: &PluginSpec, current: &Path) -> Self {
        Self {
            path: candidate.source.clone(),
            line: None,
            reason: format!(
                "@id {} 接管失败，保留原来源：{}",
                candidate.id,
                current.display()
            ),
            retain: None,
        }
    }

    fn new(path: &Path, error: ReadError) -> Self {
        Self {
            path: path.into(),
            line: error.line(),
            reason: error.reason(),
            retain: Some(path.into()),
        }
    }

    /// A failed read/parse keeps the last accepted source. A valid duplicate does not.
    pub fn retains_source(&self, source: &Path) -> bool {
        self.retain
            .as_ref()
            .is_some_and(|path| source.starts_with(path))
    }
}

impl AsRef<Path> for RejectedEntry {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Error)]
#[error("{path}: {source}")]
pub struct DiscoveryError {
    path: PathBuf,
    #[source]
    source: Box<ReadError>,
}

#[derive(Debug, Error)]
enum ReadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("line {line}: {reason}")]
    Invalid { line: usize, reason: String },
}

impl ReadError {
    fn at(line: usize, reason: impl Into<String>) -> Self {
        Self::Invalid {
            line,
            reason: reason.into(),
        }
    }

    fn line(&self) -> Option<usize> {
        match self {
            Self::Invalid { line, .. } => Some(*line),
            Self::Io(_) => None,
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::Invalid { reason, .. } => reason.clone(),
            Self::Io(error) => error.to_string(),
        }
    }
}

impl DiscoveryError {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn line(&self) -> Option<usize> {
        self.source.line()
    }

    fn at(path: &Path, source: impl Into<ReadError>) -> Self {
        Self {
            path: path.to_owned(),
            source: Box::new(source.into()),
        }
    }
}

/// 无头开发夹具只读取 `config_dir/plugins` 下的插件。
pub fn discover(config_dir: &Path) -> Result<Discovery, DiscoveryError> {
    let dir = config_dir.join("plugins");
    discover_watching(config_dir, None, Some(&dir), None, &[], |_, _| Ok(()))
        .map(|(found, _)| found)
}

/// 供偏好窗口添加本地插件前复用完整校验。
pub fn validate_local_plugin(
    path: &Path,
    packages_root: Option<&Path>,
) -> Result<PluginSpec, DiscoveryError> {
    let managed_root = packages_root.and_then(|p| p.canonicalize().ok());
    read_local_plugin(path, managed_root.as_deref()).map_err(|error| DiscoveryError {
        path: error.path,
        source: Box::new(match error.line {
            Some(line) => ReadError::Invalid {
                line,
                reason: error.reason,
            },
            None => ReadError::Io(io::Error::other(error.reason)),
        }),
    })
}

/// Windows 大小写不敏感路径键，用于 local_plugins 去重与移除匹配。
pub(crate) fn local_plugin_key(path: &Path) -> String {
    let resolved = path
        .canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_lowercase()
}

/// 包内入口与本地发现共用完整 Header 校验；解析时尚未选定安装来源。
pub(crate) fn package_header(script: &str) -> Result<PluginSpec, DiscoveryError> {
    let entry = Path::new("init.lua");
    header::parse(entry, None, script.into(), true)
        .map_err(|error| DiscoveryError::at(entry, error))
}

pub(crate) fn discover_watching(
    config_dir: &Path,
    packages: Option<&Path>,
    development: Option<&Path>,
    pending: Option<String>,
    previous: &[PluginSpec],
    watch: impl FnOnce(Option<&Path>, &[PathBuf]) -> io::Result<()>,
) -> Result<(Discovery, Vec<String>), DiscoveryError> {
    let path = std::path::absolute(config_dir)
        .map_err(|e| DiscoveryError::at(config_dir, e))?
        .join("config.toml");
    let config = Config::read(&path, pending).map_err(|e| DiscoveryError::at(&path, e))?;
    // 受管目录及指向其中入口的链接不能作为开发源码或本地插件加载。
    let managed_root = packages.and_then(|p| p.canonicalize().ok());
    let development = development
        .map(|dir| std::path::absolute(dir).map_err(|e| DiscoveryError::at(dir, e)))
        .transpose()?;
    let in_packages = |dir: &Path| {
        managed_root
            .as_ref()
            .is_some_and(|root| dir.canonicalize().is_ok_and(|p| p.starts_with(root)))
    };
    if let Some(dir) = &development
        && in_packages(dir)
    {
        return Err(DiscoveryError::at(
            dir,
            io::Error::other("开发目录不能位于受管插件目录内"),
        ));
    }
    let (raw_locals, local_plugins_error_line) = config.local_plugins();
    let mut seen_locals = BTreeSet::new();
    let mut local_plugins = Vec::with_capacity(raw_locals.len());
    let mut watch_locals = Vec::with_capacity(raw_locals.len());
    for (entry, _) in raw_locals {
        if seen_locals.insert(local_plugin_key(&entry)) {
            if entry.is_absolute() && !in_packages(&entry) {
                watch_locals.push(entry.clone());
            }
            local_plugins.push(entry);
        }
    }
    // 先布防再读取入口，避免丢失发现期间的保存事件。
    watch(development.as_deref(), &watch_locals).map_err(|e| DiscoveryError::at(config_dir, e))?;

    let mut plugins = BTreeMap::new();
    let mut rejected = Vec::new();
    if let Some(dir) = &development {
        let entries = entries(dir).map_err(|e| DiscoveryError::at(dir, e))?;
        scan(
            entries.filter(|entry| !entry.as_ref().is_ok_and(|spec| in_packages(&spec.source))),
            &path,
            &config,
            &mut plugins,
            &mut rejected,
        );
    }
    // 优先级：受管插件 > --dev-plugins > local_plugins。
    if !local_plugins.is_empty() {
        scan(
            local_plugins
                .iter()
                .map(|entry| read_local_plugin(entry, managed_root.as_deref())),
            &path,
            &config,
            &mut plugins,
            &mut rejected,
        );
    }
    if let Some(root) = packages {
        packages::scan(root, &path, &config, &mut plugins, &mut rejected)?;
    }
    let mut removed = Vec::new();
    for old in previous {
        if plugins.contains_key(&old.id) {
            continue;
        }
        if !rejected
            .iter()
            .any(|entry| entry.retains_source(&old.source))
        {
            removed.push(old.id.clone());
        } else if old.policy.enabled && config.explicitly_disabled(&old.id) {
            // 坏 Header 或错误的 Channel 只保留上次有效快照，不能阻止用户停用旧代。
            // 反向启用仍须通过完整发现，绝不拿旧脚本重启。
            let mut disabled = old.clone();
            disabled.policy.enabled = false;
            plugins.insert(disabled.id.clone(), disabled);
        }
    }
    let (notification_sources, notification_error_line) = config.notification_sources();
    let found = Discovery {
        plugins: plugins.into_values().collect(),
        auto_hide_dock: config.auto_hide_dock,
        avoid_close_buttons: config.avoid_close_buttons.unwrap_or(true),
        expand_on_hover: config.expand_on_hover,
        monitor_policy: config.monitor_policy,
        dock_position: config.dock_position,
        scale: config.scale,
        minimal_threshold: config.minimal_threshold,
        reduced_motion: config.reduced_motion,
        hotkey: config
            .hotkey()
            .map_err(|error| DiscoveryError::at(&path, error)),
        hide_policy: HidePolicy {
            fullscreen: config.fullscreen_hide.unwrap_or(true),
            maximized: config.maximized_hide,
            screenshot: config.screenshot_hide,
            fullscreen_allowlist: config.fullscreen_allowlist,
            maximized_allowlist: config.maximized_allowlist,
        },
        notification_sources,
        notification_error_line,
        local_plugins,
        local_plugins_error_line,
        rejected,
    };
    Ok((found, removed))
}

fn entries(dir: &Path) -> io::Result<impl Iterator<Item = Result<PluginSpec, RejectedEntry>>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        match entry {
            Ok(entry) if !entry.file_name().as_encoded_bytes().starts_with(b".") => {
                paths.push(entry.path());
            }
            Ok(_) => {}
            Err(error) => warn!(path = %dir.display(), %error, "reading plugin directory entry"),
        }
    }
    paths.sort_unstable();
    Ok(paths
        .into_iter()
        .filter_map(|path| read_plugin(&path).transpose()))
}

fn scan(
    entries: impl Iterator<Item = Result<PluginSpec, RejectedEntry>>,
    config_path: &Path,
    config: &Config,
    plugins: &mut BTreeMap<String, PluginSpec>,
    rejected: &mut Vec<RejectedEntry>,
) {
    for entry in entries {
        let mut plugin = match entry {
            Ok(plugin) => plugin,
            Err(error) => {
                warn!(path = %error.path.display(), line = error.line, reason = %error.reason, "skipping plugin");
                rejected.push(error);
                continue;
            }
        };
        if let Err(error) = config.apply(&mut plugin, config_path) {
            warn!(path = %config_path.display(), plugin = %plugin.id, %error, "skipping plugin");
            let mut diagnostic = RejectedEntry::new(config_path, error);
            diagnostic.retain = Some(plugin.source);
            rejected.push(diagnostic);
            continue;
        }
        match plugins.entry(plugin.id.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(plugin);
            }
            Entry::Occupied(entry) => {
                warn!(plugin = %plugin.id, path = %plugin.source.display(),
                    first = %entry.get().source.display(), "skipping duplicate plugin id");
                rejected.push(duplicate(plugin, &entry.get().source));
            }
        }
    }
}

fn duplicate(plugin: PluginSpec, preferred: &Path) -> RejectedEntry {
    RejectedEntry {
        path: plugin.source,
        line: Some(plugin.id_line),
        reason: format!("@id {} 冲突，优先来源：{}", plugin.id, preferred.display()),
        retain: None,
    }
}

fn read_local_plugin(
    path: &Path,
    managed_root: Option<&Path>,
) -> Result<PluginSpec, RejectedEntry> {
    let reject = |p: &Path, reason: String| RejectedEntry {
        path: p.into(),
        line: None,
        reason,
        retain: None,
    };
    if !path.is_absolute() {
        return Err(reject(path, "本地插件路径必须是绝对路径".into()));
    }
    let in_packages = |target: &Path| {
        managed_root.is_some_and(|root| target.canonicalize().is_ok_and(|p| p.starts_with(root)))
    };
    if in_packages(path) {
        return Err(reject(path, "本地插件不能位于受管插件目录内".into()));
    }
    let metadata = fs::metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            reject(path, e.to_string())
        } else {
            RejectedEntry::new(path, e.into())
        }
    })?;
    let (source, directory_plugin) = if metadata.is_dir() {
        let init = path.join("init.lua");
        match fs::metadata(&init) {
            Ok(meta) if meta.is_file() => (init, true),
            Ok(_) => return Err(reject(path, "目录插件缺少 init.lua".into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(reject(path, "目录插件缺少 init.lua".into()));
            }
            Err(error) => return Err(RejectedEntry::new(&init, error.into())),
        }
    } else if metadata.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
    {
        (path.to_path_buf(), false)
    } else {
        return Err(reject(
            path,
            "本地插件仅支持 .lua 文件或包含 init.lua 的目录".into(),
        ));
    };
    if in_packages(&source) {
        return Err(reject(&source, "本地插件不能位于受管插件目录内".into()));
    }
    let script = read_source(&source).map_err(|e| RejectedEntry::new(&source, e.into()))?;
    let origin = crate::Credentials::file_origin(&source)
        .map_err(|error| RejectedEntry::new(&source, error.into()))?;
    let mut spec = header::parse(&source, Some(origin), script.into(), directory_plugin)
        .map_err(|error| RejectedEntry::new(&source, error))?;
    spec.local_entry = Some(path.to_path_buf());
    Ok(spec)
}

fn read_plugin(path: &Path) -> Result<Option<PluginSpec>, RejectedEntry> {
    let metadata = fs::metadata(path).map_err(|e| RejectedEntry::new(path, e.into()))?;
    let source = if metadata.is_dir() {
        let init = path.join("init.lua");
        match fs::metadata(&init) {
            Ok(metadata) if metadata.is_file() => init,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(RejectedEntry::new(&init, error.into())),
        }
    } else if metadata.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
    {
        path.to_owned()
    } else {
        return Ok(None);
    };
    let script = read_source(&source).map_err(|e| RejectedEntry::new(&source, e.into()))?;
    let origin = crate::Credentials::file_origin(&source)
        .map_err(|error| RejectedEntry::new(&source, error.into()))?;
    header::parse(&source, Some(origin), script.into(), metadata.is_dir())
        .map(Some)
        .map_err(|error| RejectedEntry::new(&source, error))
}

/// A reader pins one complete version. Editors may atomically replace its pathname
/// while it is open, but may not modify the bytes under the reader.
fn open_source(path: &Path) -> io::Result<fs::File> {
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    fs::File::options()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .open(path)
}

fn read_source(path: &Path) -> io::Result<String> {
    crate::fs_retry::transient(|| {
        let mut text = String::new();
        open_source(path)?.read_to_string(&mut text)?;
        Ok(text)
    })
}

pub(crate) fn settings_table(lua: &Lua, settings: &toml::Table) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, settings.len())?;
    for (key, value) in settings {
        table.raw_set(key.as_str(), settings_value(lua, value)?)?;
    }
    Ok(table)
}

pub(crate) fn settings_value(lua: &Lua, value: &toml::Value) -> mlua::Result<Value> {
    // Lua 空表无法区分 [] 和 {}。仅给空容器加元表，类型随值移动且不混入 Settings 字段。
    let empty = |is_array: bool| {
        let table = lua.create_table()?;
        table.set_metatable(Some(lua.create_table_from([("__island_array", is_array)])?))?;
        Ok(Value::Table(table))
    };
    match value {
        toml::Value::String(s) => s.as_str().into_lua(lua),
        // Beyond LuaJIT's consecutive integer range, an int64_t literal preserves all 64 bits.
        toml::Value::Integer(i) if i.unsigned_abs() > 1 << f64::MANTISSA_DIGITS => {
            lua.load(format!("return 0x{i:x}LL")).eval()
        }
        toml::Value::Integer(i) => i.into_lua(lua),
        toml::Value::Float(f) => f.into_lua(lua),
        toml::Value::Boolean(b) => b.into_lua(lua),
        toml::Value::Datetime(d) => d.to_string().into_lua(lua),
        toml::Value::Array(values) if values.is_empty() => empty(true),
        toml::Value::Table(table) if table.is_empty() => empty(false),
        toml::Value::Array(values) => {
            let array = lua.create_table_with_capacity(values.len(), 0)?;
            for (i, value) in values.iter().enumerate() {
                array.raw_set(i + 1, settings_value(lua, value)?)?;
            }
            Ok(Value::Table(array))
        }
        toml::Value::Table(table) => settings_table(lua, table).map(Value::Table),
    }
}

pub(crate) fn same_settings(a: &toml::Table, b: &toml::Table) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| b.get(k).is_some_and(|v2| same_toml(v, v2)))
}

/// TOML 允许嵌套 NaN，重扫、实时投递与写回必须一致地把未改动的 NaN 视为相同值。
pub fn same_toml(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value;
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a == b || (a.is_nan() && b.is_nan()),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_toml(a, b))
        }
        (Value::Table(a), Value::Table(b)) => same_settings(a, b),
        _ => a == b,
    }
}

pub fn setting_from_toml(value: &toml::Value) -> SettingValue {
    match value {
        toml::Value::Boolean(v) => SettingValue::Bool(*v),
        toml::Value::Integer(v) => SettingValue::Integer(*v),
        toml::Value::Float(v) => SettingValue::Float(*v),
        toml::Value::String(v) => SettingValue::String(v.clone()),
        toml::Value::Datetime(v) => SettingValue::Datetime(v.to_string()),
        toml::Value::Array(v) => SettingValue::Array(v.iter().map(setting_from_toml).collect()),
        toml::Value::Table(v) => SettingValue::Table(
            v.iter()
                .map(|(k, v)| (k.clone(), setting_from_toml(v)))
                .collect(),
        ),
    }
}

pub fn setting_to_toml(
    value: &SettingValue,
) -> Result<toml::Value, toml::value::DatetimeParseError> {
    Ok(match value {
        SettingValue::Bool(v) => toml::Value::Boolean(*v),
        SettingValue::Integer(v) => toml::Value::Integer(*v),
        SettingValue::Float(v) => toml::Value::Float(*v),
        SettingValue::String(v) => toml::Value::String(v.clone()),
        SettingValue::Datetime(v) => toml::Value::Datetime(v.parse()?),
        SettingValue::Array(v) => {
            toml::Value::Array(v.iter().map(setting_to_toml).collect::<Result<_, _>>()?)
        }
        SettingValue::Table(v) => toml::Value::Table(
            v.iter()
                .map(|(k, v)| Ok((k.clone(), setting_to_toml(v)?)))
                .collect::<Result<_, _>>()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_pins_its_snapshot_without_blocking_atomic_config_replacement() -> io::Result<()> {
        let dir =
            std::env::temp_dir().join(format!("Island discovery sharing {}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| {
            let path = dir.join("config.toml");
            let replacement = dir.join("saving.toml");
            fs::write(&path, "auto_hide_dock = false")?;
            fs::write(&replacement, "auto_hide_dock = true")?;
            let mut previous = open_source(&path)?;
            assert!(fs::File::options().write(true).open(&path).is_err());
            fs::rename(&replacement, &path)?;
            let mut text = String::new();
            previous.read_to_string(&mut text)?;
            assert_eq!(text, "auto_hide_dock = false");
            assert_eq!(read_source(&path)?, "auto_hide_dock = true");
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }
}
