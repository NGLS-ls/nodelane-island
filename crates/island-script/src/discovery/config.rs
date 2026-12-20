use super::{
    OverrideDiagnostic, PluginSpec, ReadError,
    header::{Section, decode, field_span, line_at},
    setting_from_toml, setting_to_toml,
};
use island_core::{
    DockPosition, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy,
    activity::{ChannelPolicy, HOST_ALERT_CHANNEL, InterruptionLevel, Residency},
    arbiter::ChannelOverride,
    hotkey::Bindings,
    prefs::{ChannelMeta, SettingValue, SettingValues, SettingsSchema, ValidationError},
    stage::{HidePolicy, ReducedMotionPolicy},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use toml::{Spanned, Table, Value};
use toml_edit::{ImDocument, Item};
use tracing::warn;

#[derive(Default, Deserialize)]
pub(super) struct Config {
    #[serde(default)]
    pub auto_hide_dock: bool,
    pub avoid_close_buttons: Option<bool>,
    #[serde(default)]
    pub expand_on_hover: bool,
    #[serde(default, deserialize_with = "monitor_policy")]
    pub monitor_policy: MonitorPolicy,
    #[serde(default, deserialize_with = "dock_position")]
    pub dock_position: DockPosition,
    #[serde(default, rename = "scale_percent", deserialize_with = "fixed_scale")]
    pub scale: IslandScale,
    #[serde(
        default,
        rename = "minimal_threshold_percent",
        deserialize_with = "minimal_threshold"
    )]
    pub minimal_threshold: MinimalThreshold,
    #[serde(default, with = "MotionPolicy")]
    pub reduced_motion: ReducedMotionPolicy,
    pub fullscreen_hide: Option<bool>,
    #[serde(default)]
    pub maximized_hide: bool,
    #[serde(default)]
    pub screenshot_hide: bool,
    #[serde(default, deserialize_with = "allowlist")]
    pub fullscreen_allowlist: Arc<[String]>,
    #[serde(default, deserialize_with = "allowlist")]
    pub maximized_allowlist: Arc<[String]>,
    #[serde(skip)]
    notification_sources: Option<Item>,
    #[serde(skip)]
    local_plugins: Option<Item>,
    #[serde(skip)]
    shortcuts: Option<Spanned<Value>>,
    #[serde(skip)]
    plugins: Option<Item>,
    #[serde(skip)]
    source: String,
}

// Keep the config spelling in the TOML layer and island-core free of Serde.
fn allowlist<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Arc<[String]>, D::Error> {
    let mut names = Vec::<String>::deserialize(input)?;
    for name in &mut names {
        *name = HidePolicy::app_name(name).ok_or_else(|| {
            serde::de::Error::custom("白名单应填写应用文件名（如 example.exe），不含路径")
        })?;
    }
    names.sort_unstable();
    names.dedup();
    Ok(names.into())
}

pub fn monitor_policy_to_toml(policy: MonitorPolicy) -> Value {
    match policy {
        MonitorPolicy::Primary => "primary".into(),
        MonitorPolicy::Cursor => "cursor".into(),
        MonitorPolicy::Foreground => "foreground".into(),
        MonitorPolicy::Monitor(id) => format!("monitor:{id:08x}").into(),
    }
}

fn monitor_policy<'de, D: serde::Deserializer<'de>>(input: D) -> Result<MonitorPolicy, D::Error> {
    let value = String::deserialize(input)?;
    match value.as_str() {
        "primary" => Ok(MonitorPolicy::Primary),
        "cursor" => Ok(MonitorPolicy::Cursor),
        "foreground" => Ok(MonitorPolicy::Foreground),
        _ => value
            .strip_prefix("monitor:")
            .filter(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(MonitorPolicy::Monitor)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid monitor_policy: {value}"))),
    }
}

// 固定位置在读取与写回时共用拼写，自定义位置单独校验沿边万分比。
const DOCK_NAMES: &[(DockPosition, &str)] = &[
    (DockPosition::TopLeft, "top_left"),
    (DockPosition::TopCenter, "top_center"),
    (DockPosition::TopRight, "top_right"),
    (DockPosition::BottomLeft, "bottom_left"),
    (DockPosition::BottomCenter, "bottom_center"),
    (DockPosition::BottomRight, "bottom_right"),
    (DockPosition::LeftCenter, "left_center"),
    (DockPosition::RightCenter, "right_center"),
    (DockPosition::TaskbarLeft, "taskbar_left"),
    (DockPosition::TaskbarRight, "taskbar_right"),
];

pub fn dock_position_to_toml(position: DockPosition) -> Option<Value> {
    if let DockPosition::Custom { edge, offset } = position {
        return (offset <= 10000).then(|| Value::String(format!("{}:{offset}", edge.name())));
    }
    DOCK_NAMES
        .iter()
        .find(|(p, _)| *p == position)
        .map(|&(_, name)| name.into())
}

fn dock_position<'de, D: serde::Deserializer<'de>>(input: D) -> Result<DockPosition, D::Error> {
    let value = String::deserialize(input)?;
    if let Some(&(position, _)) = DOCK_NAMES.iter().find(|(_, name)| *name == value) {
        return Ok(position);
    }
    value
        .split_once(':')
        .and_then(|(name, n)| {
            let edge = island_core::DockEdge::parse(name)?;
            let offset = n.parse::<u16>().ok()?;
            (offset <= 10000).then_some(DockPosition::Custom { edge, offset })
        })
        .ok_or_else(|| serde::de::Error::custom(format!("invalid dock_position: {value}")))
}

fn fixed_scale<'de, D: serde::Deserializer<'de>>(input: D) -> Result<IslandScale, D::Error> {
    IslandScale::fixed(u8::deserialize(input)?)
        .ok_or_else(|| serde::de::Error::custom("scale_percent 应为 75 到 250 之间的 25 的倍数"))
}

fn minimal_threshold<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<MinimalThreshold, D::Error> {
    MinimalThreshold::fixed(u8::deserialize(input)?).ok_or_else(|| {
        serde::de::Error::custom("minimal_threshold_percent 应为 5 到 95 之间的 5 的倍数")
    })
}

#[derive(Deserialize)]
#[serde(remote = "ReducedMotionPolicy", rename_all = "lowercase")]
enum MotionPolicy {
    System,
    Reduced,
    Full,
}

#[derive(Deserialize)]
struct PluginConfig {
    enabled: Option<bool>,
    priority: Option<i64>,
    settings: Option<toml::Value>,
    #[serde(default)]
    channels: BTreeMap<String, UserChannel>,
}

/// 偏好窗口提交前按文件和待写覆盖共同复核，不能用上一次扫描结果覆盖用户刚编辑的键。
pub fn bindings_from_overrides(table: &Table) -> Result<Bindings, String> {
    bindings(table.get("shortcuts"))
}

fn bindings(field: Option<&Value>) -> Result<Bindings, String> {
    let mut bindings = Bindings::new();
    let Some(field) = field else {
        return Ok(bindings);
    };
    let invalid = |reason| format!("shortcuts: {reason}");
    let items = field.as_table().ok_or_else(|| invalid("应为命令表"))?;
    let mut used = std::collections::BTreeSet::new();
    for (id, value) in items {
        if id.is_empty() || id.contains(char::is_control) {
            return Err(invalid("命令标识无效"));
        }
        let (text, enabled) = match value {
            Value::String(text) => (text.as_str(), true),
            Value::Table(t) if t.len() == 2 => (
                t.get("binding")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("缺少 binding"))?,
                t.get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| invalid("缺少 enabled"))?,
            ),
            _ => return Err(invalid("请填写组合键或包含 binding 和 enabled 的表")),
        };
        let binding = text.parse().map_err(|_| invalid("组合键无效"))?;
        if !used.insert(binding) {
            return Err(invalid("同一组合键只能分配给一个命令"));
        }
        bindings.insert(id.as_str().into(), HotkeyConfig { binding, enabled });
    }
    Ok(bindings)
}

impl Config {
    pub(super) fn hotkey(&self) -> Result<Bindings, ReadError> {
        let field = self.shortcuts.as_ref();
        bindings(field.map(Spanned::get_ref)).map_err(|reason| {
            let start = field.map_or(0, |v| v.span().start);
            ReadError::at(line_at(&self.source, 1, start), reason)
        })
    }

    pub(super) fn read(path: &Path, pending: Option<String>) -> Result<Self, ReadError> {
        let mut source = match pending.map_or_else(|| super::read_source(path), Ok) {
            Ok(source) => source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if source.starts_with('\u{feff}') {
            source.drain(..'\u{feff}'.len_utf8());
        }
        let doc = ImDocument::parse(source.as_str()).map_err(|e| {
            ReadError::at(
                line_at(&source, 1, e.span().map_or(0, |r| r.start)),
                e.message(),
            )
        })?;
        let mut globals = doc.into_table();
        // toml_edit 把整张表转成内联值时会清除子表跨度，先取原区段再解码。
        let shortcuts = globals
            .remove("shortcuts")
            .map(|item| {
                let span = item.span().unwrap_or_default();
                decode(item).map(|value| Spanned::new(span, value))
            })
            .transpose()
            .map_err(|e| {
                ReadError::at(
                    line_at(&source, 1, e.span().map_or(0, |r| r.start)),
                    e.message(),
                )
            })?;
        let notification_sources = globals.remove("notification_sources");
        let local_plugins = globals.remove("local_plugins");
        let plugins = globals.remove("plugins");
        if let Some(item) = &plugins
            && item.as_table_like().is_none()
        {
            return Err(ReadError::at(
                line_at(&source, 1, item.span().map_or(0, |r| r.start)),
                "expected a plugins table",
            ));
        }
        let mut config: Self = decode(Item::Table(globals)).map_err(|e| {
            ReadError::at(
                line_at(&source, 1, e.span().map_or(0, |r| r.start)),
                e.message(),
            )
        })?;
        config.plugins = plugins;
        config.shortcuts = shortcuts;
        config.notification_sources = notification_sources;
        config.local_plugins = local_plugins;
        config.source = source;
        Ok(config)
    }

    // 本地插件列表独立校验。无效项不阻断其他配置或插件加载。
    pub(super) fn local_plugins(&self) -> (Vec<(PathBuf, usize)>, Option<usize>) {
        let Some(item) = &self.local_plugins else {
            return (Vec::new(), None);
        };
        let line = |span: Option<std::ops::Range<usize>>| {
            line_at(&self.source, 1, span.map_or(0, |s| s.start))
        };
        let Some(values) = item.as_array() else {
            return (Vec::new(), Some(line(item.span())));
        };
        let mut paths = Vec::new();
        let mut first_error = None;
        for value in values {
            let at = line(value.span());
            let Some(text) = value.as_str() else {
                first_error.get_or_insert(at);
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.contains(char::is_control) {
                first_error.get_or_insert(at);
                continue;
            }
            paths.push((PathBuf::from(trimmed), at));
        }
        (paths, first_error)
    }

    // 通知路由独立校验。无效项不继承旧授权，也不阻断其他来源和插件的装卸。
    pub(super) fn notification_sources(
        &self,
    ) -> (Option<crate::notifications::Grants>, Option<usize>) {
        let mut grants = crate::notifications::Grants::new();
        let Some(item) = &self.notification_sources else {
            return (Some(grants), None);
        };
        let line = |v: &Item| line_at(&self.source, 1, v.span().map_or(0, |s| s.start));
        let Some(table) = item.as_table_like() else {
            return (None, Some(line(item)));
        };
        let mut first_error = None;
        for (key, value) in table.iter() {
            let sources = grants.entry(key.into()).or_default();
            let Some(names) = value.as_array() else {
                first_error.get_or_insert_with(|| line(value));
                continue;
            };
            for name in names {
                if let Some(s) = name.as_str().filter(|s| {
                    *s == crate::notifications::ALL
                        || crate::notifications::valid_source(
                            s.strip_prefix(crate::notifications::EXCEPT).unwrap_or(s),
                        )
                }) {
                    sources.insert(s.into());
                } else {
                    first_error.get_or_insert_with(|| line(value));
                }
            }
        }
        (Some(grants), first_error)
    }

    pub(super) fn explicitly_disabled(&self, id: &str) -> bool {
        self.plugins
            .as_ref()
            .and_then(|p| p.get(id))
            .and_then(|p| p.get("enabled"))
            .and_then(Item::as_bool)
            == Some(false)
    }

    pub(super) fn apply(&self, plugin: &mut PluginSpec, path: &Path) -> Result<(), ReadError> {
        let Some(item) = self.plugins.as_ref().and_then(|p| p.get(&plugin.id)) else {
            return Ok(());
        };
        let config: PluginConfig = decode(item.clone()).map_err(|e| {
            ReadError::at(
                line_at(&self.source, 1, e.span().map_or(0, |r| r.start)),
                format!("plugin {:?}: {}", plugin.id, e.message()),
            )
        })?;
        plugin.policy.enabled = config.enabled.unwrap_or(true);
        plugin.policy.priority = config.priority.map(|p| p.clamp(0, 100) as u8);
        for (name, channel) in config.channels {
            if !valid_channel_name(&name) {
                let span = item
                    .get("channels")
                    .and_then(|c| c.get(&name))
                    .and_then(Item::span);
                return Err(ReadError::at(
                    line_at(&self.source, 1, span.map_or(0, |s| s.start)),
                    format!("invalid Channel name {name:?}"),
                ));
            }
            plugin.policy.overrides.insert(name.into(), channel.into());
        }
        let Some(settings) = config.settings else {
            return Ok(());
        };
        let toml::Value::Table(settings) = settings else {
            let line = item
                .get("settings")
                .and_then(Item::span)
                .map(|s| line_at(&self.source, 1, s.start));
            let reason = "expected a Settings override table";
            warn!(plugin = %plugin.id, path = %path.display(), line, reason, "using Header defaults");
            plugin.settings_diagnostics.push(OverrideDiagnostic {
                path: path.into(),
                line,
                key: "settings".into(),
                reason: reason.into(),
            });
            return Ok(());
        };
        merge_settings(plugin, settings, path, |key, index| {
            let span = item
                .get("settings")
                .and_then(Item::as_table_like)
                .and_then(|t| field_span(t, key, index));
            span.map(|s| line_at(&self.source, 1, s.start))
        });
        Ok(())
    }
}

impl PluginSpec {
    /// 试发前用发现阶段的同一解析规则核对已受理、尚未同步给运行代次的渠道策略。
    pub fn allows_trial(&self, name: &str, requested: ChannelPolicy, file: &Table) -> bool {
        let Some((base, current)) = self.policy.channel_config(name) else {
            return false;
        };
        // 预览返回后路由也可能已经切到新策略；两端一致仍需核对发起时的等级与开关。
        if !self.policy.enabled
            || !matches!(requested, ChannelPolicy::Alert { enabled: true, .. })
            || current.apply(base) != requested
        {
            return false;
        }
        let plugin = file.get("plugins").and_then(|v| v.get(&self.id));
        if plugin
            .and_then(|p| p.get("enabled"))
            .is_some_and(|v| v.as_bool() != Some(true))
        {
            return false;
        }
        let next = match plugin.and_then(|p| p.get("channels")?.get(name)) {
            Some(value) => match value.clone().try_into::<UserChannel>() {
                Ok(channel) => ChannelOverride::from(channel),
                Err(_) => return false,
            },
            None => ChannelOverride::default(),
        };
        next.apply(base) == requested
            && next.break_fullscreen.unwrap_or(false) == current.break_fullscreen.unwrap_or(false)
    }

    /// 按 Header 声明合并并校验覆盖值，返回完整的生效 Settings。
    pub fn validate_settings(&self, overrides: &Table) -> Result<Table, ValidationError> {
        validate_edits(&self.schema, overrides, [])
    }

    /// 写入和复原都必须校验本次涉及的键，即使复原后覆盖表中已没有该键。
    pub fn validate_setting_edits(
        &self,
        overrides: &Table,
        touched: &[&str],
    ) -> Result<Table, ValidationError> {
        validate_edits(&self.schema, overrides, touched.iter().copied())
    }
}

pub(crate) fn validate_edits<'a>(
    schema: &SettingsSchema,
    overrides: &Table,
    touched: impl IntoIterator<Item = &'a str>,
) -> Result<Table, ValidationError> {
    for key in touched {
        if schema.get(key).is_none() {
            return Err(ValidationError {
                key: key.to_owned(),
                field: "",
                index: None,
                related: None,
                reason: "undeclared Settings key".into(),
            });
        }
    }
    let values = merged_values(schema, overrides);
    schema.validate(&values)?;
    pure_table(&values)
}

fn merged_values(schema: &SettingsSchema, overrides: &Table) -> SettingValues {
    let mut values = schema.defaults();
    // Header 决定顶层键；已声明的 custom 表仍可包含任意嵌套字段。
    for (key, _) in schema.iter() {
        if let Some(value) = overrides.get(key) {
            merge_value(&mut values, key.to_owned(), setting_from_toml(value));
        }
    }
    values
}

pub(super) fn pure_table(values: &SettingValues) -> Result<Table, ValidationError> {
    values
        .iter()
        .map(|(key, value)| {
            setting_to_toml(value)
                .map(|v| (key.clone(), v))
                .map_err(|_| ValidationError {
                    key: key.clone(),
                    field: "default",
                    index: None,
                    related: None,
                    reason: "invalid TOML datetime".into(),
                })
        })
        .collect()
}

fn merge_settings(
    plugin: &mut PluginSpec,
    overrides: Table,
    path: &Path,
    line: impl Fn(&str, Option<usize>) -> Option<usize>,
) {
    let mut values = merged_values(&plugin.schema, &overrides);
    let mut report = |key: &str, error: &ValidationError| {
        let line = line(key, error.index);
        let reason = error.to_string();
        warn!(plugin = %plugin.id, path = %path.display(), line, key, reason, "using Header defaults for invalid Settings overrides");
        plugin.settings_diagnostics.push(OverrideDiagnostic {
            path: path.into(),
            key: key.into(),
            line,
            reason,
        });
    };
    let mut invalid = Vec::new();
    for key in overrides.keys() {
        if let Some(spec) = plugin.schema.get(key)
            && let Err(error) = spec.validate_value(key, &values[key])
        {
            report(key, &error);
            invalid.push(key);
        }
    }
    let restore = |values: &mut SettingValues, key: &str| {
        for name in plugin.schema.related_keys(key) {
            let spec = plugin
                .schema
                .get(name)
                .expect("all related keys belong to the schema");
            values.insert(name.into(), spec.default.clone());
        }
    };
    for key in invalid {
        restore(&mut values, key);
    }
    // Evaluate relations after applying the whole edit, then reset only failed groups.
    while let Err(error) = plugin.schema.validate(&values) {
        let other = error
            .related
            .as_ref()
            .expect("individual values were validated");
        let key = if overrides.contains_key(&error.key) {
            &error.key
        } else {
            other
        };
        restore(&mut values, key);
        report(key, &error);
    }
    plugin.settings = pure_table(&values).expect("merged values came from TOML");
}

fn merge_value(values: &mut SettingValues, key: String, patch: SettingValue) {
    match (values.get_mut(&key), patch) {
        (Some(SettingValue::Table(base)), SettingValue::Table(patch)) => {
            for (key, value) in patch {
                merge_value(base, key, value);
            }
        }
        (_, value) => {
            values.insert(key, value);
        }
    }
}

fn valid_channel_name(name: &str) -> bool {
    !name.trim().is_empty() && name != HOST_ALERT_CHANNEL
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Resident {
    Always,
    OnDemand,
    Off,
}

impl From<Resident> for Residency {
    fn from(value: Resident) -> Self {
        match value {
            Resident::Always => Self::Always,
            Resident::OnDemand => Self::OnDemand,
            Resident::Off => Self::Off,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Peek,
    Banner,
    Prominent,
}

impl From<Level> for InterruptionLevel {
    fn from(value: Level) -> Self {
        match value {
            Level::Peek => Self::Peek,
            Level::Banner => Self::Banner,
            Level::Prominent => Self::Prominent,
        }
    }
}

type ChannelPolicies = BTreeMap<Arc<str>, ChannelPolicy>;
type ChannelMetadata = BTreeMap<Arc<str>, ChannelMeta>;

pub(super) fn channels(
    section: Option<&Section<'_>>,
) -> Result<(ChannelPolicies, ChannelMetadata), ReadError> {
    let mut policies = BTreeMap::new();
    let mut metadata = BTreeMap::new();
    let Some(section) = section.filter(|s| !s.doc.is_empty()) else {
        for (name, policy) in ChannelPolicy::IMPLICIT {
            policies.insert(name.into(), policy);
            metadata.insert(
                name.into(),
                ChannelMeta {
                    label: None,
                    description: None,
                },
            );
        }
        return Ok((policies, metadata));
    };
    for (name, item) in section.doc.iter() {
        let d = section.declaration(name, item)?;
        if !valid_channel_name(name) {
            return Err(ReadError::at(
                d.line,
                format!("invalid Channel name {name:?}"),
            ));
        }
        const COMMON: &[&str] = &["kind", "label", "description"];
        let policy = match d.required::<String>("kind")?.as_str() {
            "activity" => {
                d.check_fields(COMMON, &["resident"])?;
                ChannelPolicy::Activity {
                    resident: d
                        .optional::<Resident>("resident")?
                        .map(Into::into)
                        .unwrap_or_default(),
                }
            }
            "alert" => {
                d.check_fields(COMMON, &["level", "enabled"])?;
                ChannelPolicy::Alert {
                    level: d
                        .optional::<Level>("level")?
                        .map(Into::into)
                        .unwrap_or_default(),
                    enabled: d.optional("enabled")?.unwrap_or(true),
                }
            }
            _ => return Err(d.error("kind", "expected activity or alert")),
        };
        let label = d.optional::<String>("label")?;
        if label.as_ref().is_some_and(|v| v.trim().is_empty()) {
            return Err(d.error("label", "expected a nonempty label"));
        }
        policies.insert(name.into(), policy);
        metadata.insert(
            name.into(),
            ChannelMeta {
                label: label.map(Into::into),
                description: d.optional::<String>("description")?.map(Into::into),
            },
        );
    }
    Ok((policies, metadata))
}

#[derive(Deserialize)]
struct UserChannel {
    resident: Option<Resident>,
    level: Option<Level>,
    enabled: Option<bool>,
    break_fullscreen: Option<bool>,
}

impl From<UserChannel> for ChannelOverride {
    fn from(value: UserChannel) -> Self {
        Self {
            resident: value.resident.map(Into::into),
            level: value.level.map(Into::into),
            enabled: value.enabled,
            break_fullscreen: value.break_fullscreen,
        }
    }
}
