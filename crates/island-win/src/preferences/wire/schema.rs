use super::{Down, Input, Output, Up, Wire, put_bytes};
use island_core::{
    DockPosition, Hotkey, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy,
    ReducedMotionPolicy,
    activity::*,
    arbiter::{ChannelOverride, PluginPolicy},
    clock::ProgressBinding,
    prefs::{
        store::Action as StoreAction,
        store::{Catalog, Item, Screenshot, Source, Status},
        window::*,
        *,
    },
    stage::{HidePolicy, WindowMode},
    view::*,
};
use std::sync::Arc;

// 对称读写，结构体解构和枚举匹配均不留通配符。契约新增字段时编译器会要求同步协议。
macro_rules! record {
    ($ty:ty, $($field:ident),+) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Output) {
                let Self { $($field),+ } = self;
                $($field.put(out);)+
            }
            fn get(input: &mut Input<'_>) -> Option<Self> {
                Some(Self { $($field: Wire::get(input)?),+ })
            }
        }
    };
}

macro_rules! variants {
    ($ty:ty, $($name:ident $(($($arg:ident),+))? $({$($field:ident),+})?),+ $(,)?) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Output) {
                enum Tag { $($name),+ }
                match self {
                    $(Self::$name $(($($arg),+))? $({$($field),+})? => {
                        (Tag::$name as u8).put(out);
                        $($($arg.put(out);)+)?
                        $($($field.put(out);)+)?
                    }),+
                }
            }
            fn get(input: &mut Input<'_>) -> Option<Self> {
                enum Tag { $($name),+ }
                input.depth = input.depth.checked_sub(1)?;
                let value = match u8::get(input)? {
                    $(i if i == Tag::$name as u8 => Self::$name $(( $(variants!(@read input $arg)),+ ))? $({$($field: Wire::get(input)?),+})?,)+
                    _ => return None,
                };
                input.depth += 1;
                Some(value)
            }
        }
    };
    (@read $input:ident $arg:ident) => { Wire::get($input)? };
}

variants!(
    Down,
    Start(version, target, monitor, bounds),
    Data(data),
    Activate(id, target),
    Stop,
    Bye
);
variants!(Up, Batch(serial, commands), Activated(id), Closed(bounds));
variants!(
    Target,
    Home,
    About,
    Import(path),
    Channel(id),
    Diagnostic(id),
    Settings(id),
    Welcome,
    PluginUpdates
);
variants!(
    Command,
    Store(action),
    Resume,
    Reload(id),
    Retry(id),
    Enable(id, enabled),
    AddLocalPlugin(path),
    RemoveLocalPlugin(path),
    NotificationSource(generation, source, enabled),
    Priorities(items),
    Return(ids),
    Prune(ids),
    Channel(id, edit),
    VisibleChannels(ids),
    TestAlert(id),
    Inspect(id),
    Select(id),
    Action { session, event },
    Setting { plugin, key, value },
    Secret {
        plugin,
        key,
        expected_slot,
        value
    },
    Undo(id),
    Monitor(policy),
    DockPosition(position),
    Scale(scale),
    AutoHideDock(value),
    ExpandOnHover(value),
    Motion(policy),
    WindowHide(mode, value),
    ScreenshotHide(value),
    Autostart(value),
    Hotkey {
        target,
        next,
        replace
    },
    Accessibility,
    Open(location),
    CheckUpdate,
    DownloadUpdate(installer),
    CancelDownload(id),
    UpdateOnExit(installer, enabled),
    InstallUpdate(installer),
    MinimalThreshold(threshold),
    AllowApp(mode, name, enabled),
    AvoidCloseButtons(value)
);
variants!(Open, Config, Logs, State, Source(path));
variants!(
    ChannelEdit,
    Resident(value),
    Level(value),
    Enabled(value),
    BreakFullscreen(value),
    Reset
);
record!(SecretSlot, origin, name);
record!(
    Snapshot,
    store,
    dev_root,
    local_plugins,
    plugins,
    detail,
    rejected,
    placements,
    scanning,
    hidden,
    config_error,
    error,
    environment,
    session,
    actions_pending,
    previews,
    trial_error,
    undo
);
record!(Session, plugin, id, page, error);
record!(MonitorInfo, id, name, primary);
record!(
    Environment,
    monitor_policy,
    monitors,
    dock_position,
    scale,
    minimal_threshold,
    auto_hide_dock,
    avoid_close_buttons,
    expand_on_hover,
    reduced_motion,
    hide_policy,
    autostart,
    shortcuts,
    hotkey_input,
    captured_hotkey,
    hotkey_error,
    notification_error,
    local_plugins_error,
    log_failed,
    version,
    luajit,
    update
);
variants!(WindowMode, Fullscreen, Maximized);
record!(
    HidePolicy,
    fullscreen,
    maximized,
    screenshot,
    fullscreen_allowlist,
    maximized_allowlist
);
record!(Installer, version, size, sha256);
variants!(
    AppUpdate,
    Disabled,
    Idle,
    Checking,
    Unpublished,
    Current,
    Available(installer, notes, stage),
    Installing,
    Failed(error)
);
variants!(
    UpdateStage,
    Offered,
    Downloading {
        id,
        received,
        bytes_per_second
    },
    Verifying,
    Ready,
    OnExit
);
variants!(MonitorPolicy, Primary, Cursor, Foreground, Monitor(id));
variants!(
    DockPosition,
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    LeftCenter,
    RightCenter,
    Custom { edge, offset },
    TaskbarLeft,
    TaskbarRight
);
variants!(island_core::DockEdge, Top, Bottom, Left, Right);
variants!(ReducedMotionPolicy, System, Reduced, Full);
record!(HotkeyConfig, enabled, binding);
record!(
    Shortcut,
    key,
    plugin,
    label,
    description,
    binding,
    active,
    error,
    removed
);
record!(ActivityId, plugin, id);
record!(ChannelId, plugin, channel);
record!(Placement, monitor, edge, fx, fy, taskbar);
record!(DetachedGroup, members, placement);
record!(Activity, id, channel, presentation, detached);
variants!(Presentation, Compact, Minimal, Expanded);
variants!(Residency, Always, OnDemand, Off);
variants!(InterruptionLevel, Peek, Banner, Prominent);
variants!(
    ChannelPolicy,
    Activity { resident },
    Alert { level, enabled }
);
variants!(PluginSource, Managed, Local(path), Development);
record!(
    Plugin,
    id,
    origin,
    name,
    version,
    author,
    description,
    source,
    source_kind,
    directory_plugin,
    icon,
    image,
    policy,
    schema,
    settings,
    secrets,
    notification_sources,
    reported_priority,
    activities,
    health,
    generation,
    listens_to_settings,
    dynamic_preferences,
    preview,
    settings_revision,
    log
);
record!(
    PluginPolicy,
    name,
    enabled,
    priority,
    channels,
    channel_meta,
    overrides
);
record!(ChannelMeta, label, description);
record!(ChannelOverride, resident, level, enabled, break_fullscreen);
variants!(PluginIcon, Symbol(id), Asset(path));
variants!(
    PluginHealth,
    Running,
    Disabled,
    Warning {
        recent_errors,
        watchdog_hits,
        abandoned_generations
    },
    SafeMode {
        reason,
        module_path
    },
    Fatal { error },
    Unloaded { path, reason }
);

record!(Source, name, url, enabled);
variants!(
    Status,
    Install,
    Update,
    Installed,
    Conflict,
    Incompatible,
    Busy
);
record!(Screenshot, alt, image, failed);
record!(
    Item,
    id,
    name,
    author,
    description,
    icon,
    image,
    version,
    installed,
    tags,
    license,
    repository,
    downloads,
    published,
    size,
    source,
    sources,
    selected_url,
    status,
    error,
    screenshots,
    readme,
    ticket
);
record!(
    Catalog,
    sources,
    source_errors,
    search_errors,
    check_errors,
    filter,
    items,
    updates,
    update_count,
    auto_update,
    managed,
    detail,
    last_install,
    more,
    busy,
    error
);
variants!(
    StoreAction,
    Discover(query, filter),
    More,
    Refresh,
    RefreshAll,
    Filter(url),
    SaveSource { previous, source },
    EnableSource(url, enabled),
    RemoveSource(url),
    Visible(ids),
    Detail(id),
    Choose { id, url },
    Screenshot(index),
    CloseDetail,
    Import(path),
    Install(ticket),
    Uninstall(id),
    UpdateAll(tickets),
    AutoUpdate(enabled),
    InstallSelected(tickets)
);

variants!(
    SettingValue,
    Bool(v),
    Integer(v),
    Float(v),
    String(v),
    Datetime(v),
    Array(v),
    Table(v)
);
variants!(Number, Integer(v), Float(v));
record!(NumericConstraints, min, max, step, unit, lte, gte);
record!(NumericConstraints<Number>, min, max, step, unit, lte, gte);
variants!(SelectValue, String(v), Integer(v));
record!(SelectOption, value, label);
variants!(SelectStyle, Segmented, Dropdown);
variants!(TagItemType, Int, Float, String);
variants!(
    SettingType,
    Toggle,
    Number(v),
    Slider(v),
    Select { options, style },
    Color { presets },
    Text {
        placeholder,
        max_length,
        pattern
    },
    Tags {
        item_type,
        unit,
        unique,
        min,
        max,
        max_items
    },
    SecretRef { placeholder },
    Custom
);
record!(SettingSpec, label, description, group, default, kind);
record!(PrefsPage, tabs, subview);
record!(Subpage, id, title, actions, children);
record!(Subview, draft_id, title, on_close, children, footer_actions);
variants!(
    ActionId,
    Named(id),
    Inline(id),
    File { field, revision },
    FileAfter {
        field,
        revision,
        pending
    },
    SecretNamed(id),
    SecretInline(id),
    ClearNamed(id),
    ClearInline(id)
);
record!(PrefsActionEvent, id, payload);
variants!(PrefsTone, Neutral, Accent, Positive, Warning, Destructive);
variants!(ActionStyle, Primary, Secondary, Subtle, Destructive);
record!(Action, id, label, icon, style, loading, disabled, on_click);
record!(Badge, text, tone, icon);
record!(SummaryMetric, label, value, sub, tone, icon);
record!(Meter, value, max, text, sub, tone, markers);
record!(Empty, icon, title, description, primary_action, quick_picks);
record!(
    EntityItem,
    id,
    disabled,
    icon,
    title,
    subtitle,
    badges,
    meter,
    status_tone,
    enabled,
    on_toggle,
    on_edit,
    on_delete,
    quick_actions
);
record!(PrefsTemplate, id, title, description, icon);
variants!(PrefsAxis, Vertical, Horizontal);
variants!(PrefsGap, Xs, Sm, Md, Lg);
record!(PrefsImage, source, alt);
variants!(PrefsChartKind, Sparkline, Line, Bar);
record!(PrefsChart, kind, label, values, labels, unit, tone);
variants!(
    PrefsNode,
    With { id, disabled, node },
    Stack {
        axis,
        gap,
        children
    },
    Grid {
        columns,
        gap,
        children
    },
    Card {
        title,
        gap,
        children
    },
    Tree { title, children },
    Divider,
    Link { label, url },
    ActionGroup(items),
    Menu { label, actions },
    Dialog {
        label,
        title,
        message,
        actions
    },
    Section {
        title,
        description,
        collapsible,
        actions,
        children
    },
    Row {
        title,
        description,
        icon,
        badge,
        modified,
        on_reset,
        trailing
    },
    Empty(v),
    SummaryStrip(items),
    Table { columns, rows },
    Chart(v),
    Meter(v),
    Badge(v),
    Callout {
        tone,
        title,
        message,
        action
    },
    IslandPreview(v),
    Image(v),
    Avatar(v),
    QrCode(v),
    Collection {
        items,
        empty,
        reorderable,
        on_reorder
    },
    EntityItem(v),
    TemplatePicker { items, on_select },
    ManagedSetting { key },
    ManagedSettingsSection { keys, title },
    Action(v),
    SecretInput {
        label,
        has_value,
        masked_hint,
        placeholder,
        on_change,
        on_clear
    },
    RangePair {
        low,
        high,
        bounds,
        on_change,
        on_reset
    },
    Input {
        label,
        field,
        on_change
    }
);
record!(NumberBounds, min, max, step, unit);
variants!(PrefsTag, String(v), Integer(v), Float(v));
variants!(
    PrefsInput,
    Toggle(v),
    Slider { value, bounds },
    Number { value, bounds },
    Select { value, options },
    SearchSelect {
        value,
        options,
        searchable
    },
    MultiSelect {
        value,
        options,
        searchable
    },
    Text {
        value,
        placeholder,
        validation_error
    },
    Tags(v),
    Color { value, presets },
    Textarea { value, placeholder },
    TimePicker { value, placeholder },
    FilePicker { value, placeholder }
);

record!(PreviewResponse, views, accent);
variants!(
    PreviewUnavailable,
    NotRunning,
    NotImplemented,
    TimedOut,
    Failed(reason)
);
variants!(ExpandedSize, S, M, L, Xl);
record!(
    ExpandedViews,
    size,
    leading,
    trailing,
    center,
    bottom,
    background
);
record!(
    ActivityViews,
    compact_leading,
    compact_trailing,
    compact_vertical,
    plugin_icon,
    minimal,
    expanded
);
record!(Size, width, height);
record!(Rect, x, y, width, height);
record!(Color, r, g, b, a);
record!(Insets, left, top, right, bottom);
variants!(Width, Intrinsic, Fit, Fixed(v), Fill);
record!(Frame, width, height, min, max);
record!(
    Common,
    key,
    padding,
    frame,
    layout_priority,
    shrink,
    opacity
);
record!(View, common, kind);
variants!(
    ViewKind,
    HStack(v),
    VStack(v),
    ZStack(v),
    Pager {
        pages,
        open_from,
        generation,
        notify,
        initial_page
    },
    PageIndicator { index, count },
    Spacer { min },
    Text(v),
    Image(v),
    AvatarGroup(items),
    Symbol(v),
    Progress(v),
    ProgressBar(v),
    Slider {
        progress,
        generation
    },
    Toggle {
        value,
        color,
        generation
    },
    Segmented {
        value,
        options,
        color,
        generation
    },
    Ring(v),
    Spinner { size, color },
    Series(v),
    Canvas(v),
    Button {
        child,
        options,
        generation
    },
    ScrollText {
        content,
        style,
        color,
        generation
    },
    TextEditor {
        content,
        placeholder,
        options,
        generation
    }
);
record!(ScrollStyle, role, font, size, multiline);
record!(TextSelection, start, length);
record!(
    EditorOptions,
    style,
    color,
    max_length,
    readonly,
    autofocus,
    submit_on_enter,
    selection,
    events
);
record!(
    Button,
    accent,
    disabled,
    loading,
    selected,
    accessible_name,
    hold
);
record!(ButtonHold, long_press, repeat_ms);
variants!(Align, Start, Center, End);
record!(Stack, spacing, align, children);
variants!(ContentTransition, Numeric, Fade, Instant);
variants!(TextStyle, Label, Metric, Title, Subtitle, Kpi, Caption);
variants!(Truncate, Head, Middle, Tail);
variants!(ScrollMode, Once, Loop, Bounce);
variants!(
    TextScroll,
    Auto {
        mode,
        speed,
        duration_ms,
        delay_ms,
        end_delay_ms,
        gap
    },
    Progress(binding)
);
record!(std::ops::Range<u32>, start, end);
variants!(TextReveal, Sweep, Step);
// 重建预览时可以复用同一个文字节点。片段内的绑定必须随本次预览取样，
// 不能按 Arc 地址复用上一份已冻结的读数；整份未变的预览仍可复用。
impl Wire for Arc<[TextSpan]> {
    fn put(&self, out: &mut Output) {
        (self.len() as u32).put(out);
        for TextSpan {
            range,
            color,
            highlight,
            progress,
        } in self.iter()
        {
            range.put(out);
            color.put(out);
            highlight.put(out);
            progress.put(out);
        }
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        (0..input.count::<TextSpan>()?)
            .map(|_| {
                Some(TextSpan {
                    range: Wire::get(input)?,
                    color: Wire::get(input)?,
                    highlight: Wire::get(input)?,
                    progress: Wire::get(input)?,
                })
            })
            .collect()
    }
}
record!(
    Text, content, spans, truncate, scroll, style, color, fill_color, reveal, lines, transition
);
record!(
    DecodedImage,
    natural,
    width,
    height,
    source_hash,
    opaque,
    bgra
);
variants!(ImageFit, Stretch, Cover, Contain, Avatar);
impl Wire for Image {
    fn put(&self, out: &mut Output) {
        let Self {
            source,
            size,
            corner,
            fit,
        } = self;
        out.shared(source, |out| {
            // ui.image 的纹理可达 16384²。为表单、商店截图和其余字段留出空间；
            // 只在首次发送超预算的预览纹理时抽样，原图比例和桌面渲染不变。
            let left = (super::MAX_SNAPSHOT / 4).saturating_sub(out.preview_bytes);
            if source.bgra.len() <= left {
                out.preview_bytes += source.bgra.len();
                source.as_ref().put(out);
                return;
            }
            let (w, h) = (source.width, source.height);
            let mut step = 2;
            let budget = (left / 8).clamp(1, 512 * 512);
            while (w.div_ceil(step) * h.div_ceil(step)) as usize > budget {
                step *= 2;
            }
            let width = w.div_ceil(step);
            let height = h.div_ceil(step);
            let mut bgra = Vec::with_capacity((width * height * 4) as usize);
            for y in 0..height {
                for x in 0..width {
                    let col = (x * step + step / 2).min(w - 1);
                    let row = (y * step + step / 2).min(h - 1);
                    let offset = ((row * w + col) * 4) as usize;
                    bgra.extend_from_slice(&source.bgra[offset..offset + 4]);
                }
            }
            out.preview_bytes += bgra.len();
            DecodedImage {
                natural: source.natural,
                width,
                height,
                source_hash: source.source_hash,
                opaque: source.opaque,
                bgra: bgra.into_boxed_slice(),
            }
            .put(out);
        });
        size.put(out);
        corner.put(out);
        fit.put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Some(Self {
            source: Wire::get(input)?,
            size: Wire::get(input)?,
            corner: Wire::get(input)?,
            fit: Wire::get(input)?,
        })
    }
}
record!(Symbol, id, size, color, badge);
// 单调时间原点不跨进程；偏好只接收静态预览的归一化读数。
impl Wire for ProgressBinding {
    fn put(&self, out: &mut Output) {
        self.sample(out.sample_time).put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        let value = f32::get(input)?;
        (0. ..=1.).contains(&value).then(|| Self::fixed(value))
    }
}
record!(Progress, value, binding, color);
record!(SegmentedOption, key, label, disabled);
variants!(SeriesKind, Waveform, Equalizer, Sparkline);
record!(Series, kind, samples, color, progress, binding, instant);
record!(RingView, ring, center);
record!(
    Ring,
    value,
    binding,
    color,
    width,
    start_angle,
    clockwise,
    round,
    segments,
    gauge
);
record!(
    ProgressBar,
    progress,
    buffer,
    segments,
    track,
    indeterminate
);
variants!(GradientKind, Linear { from, to }, Radial { center, radius });
record!(CanvasGradient, kind, stops);
variants!(CanvasBrush, Solid(color), Gradient(gradient));
variants!(
    CanvasOp,
    Line {
        from,
        to,
        width,
        color
    },
    Rect {
        rect,
        corner,
        color
    },
    Path {
        points,
        width,
        closed,
        fill,
        color
    },
    Arc {
        center,
        radius,
        start,
        sweep,
        width,
        color
    },
    Bezier {
        from,
        control1,
        control2,
        to,
        width,
        color
    },
    Clip { rect, ops }
);
record!(CanvasScroll, vertical, period_ms);
record!(
    Canvas, width, height, ops, scroll, instant, hover, generation
);

impl Wire for Key {
    fn put(&self, out: &mut Output) {
        self.0.put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Some(Self(Wire::get(input)?))
    }
}

impl Wire for Box<[(f32, Color)]> {
    fn put(&self, out: &mut Output) {
        (self.len() as u32).put(out);
        for stop in self {
            stop.put(out);
        }
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Some(Vec::get(input)?.into())
    }
}

impl Wire for IslandScale {
    fn put(&self, out: &mut Output) {
        self.percent().put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Option::<u8>::get(input)?.map_or(Some(Self::default()), Self::fixed)
    }
}

impl Wire for MinimalThreshold {
    fn put(&self, out: &mut Output) {
        self.percent().put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Option::<u8>::get(input)?.map_or(Some(Self::default()), Self::fixed)
    }
}

impl Wire for Hotkey {
    fn put(&self, out: &mut Output) {
        self.to_string().put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        String::get(input)?.parse().ok()
    }
}

impl Wire for SymbolId {
    fn put(&self, out: &mut Output) {
        (self.glyph() as u32).put(out);
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Self::parse(char::from_u32(u32::get(input)?)?.encode_utf8(&mut [0; 4]))
    }
}

impl Wire for SettingsSchema {
    fn put(&self, out: &mut Output) {
        (self.iter().len() as u32).put(out);
        for (name, spec) in self.iter() {
            put_bytes(out, name.as_bytes());
            spec.put(out);
        }
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        Self::new(Vec::get(input)?).ok()
    }
}

#[derive(Debug)]
struct Pattern(regex::Regex);
impl TextPattern for Pattern {
    fn as_str(&self) -> &str {
        self.0.as_str()
    }
    fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}
impl Wire for Arc<dyn TextPattern> {
    fn put(&self, out: &mut Output) {
        out.shared(self, |out| put_bytes(out, self.as_str().as_bytes()));
    }
    fn get(input: &mut Input<'_>) -> Option<Self> {
        input.shared(|input| {
            Some(Arc::new(Pattern(regex::Regex::new(&String::get(input)?).ok()?)) as Self)
        })
    }
}
