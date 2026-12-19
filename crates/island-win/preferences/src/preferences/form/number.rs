use super::*;
use Number::{Float, Integer};
use controls::Control;
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use island_core::prefs::{NumberBounds, NumericConstraints};

#[derive(Clone, Copy)]
pub(super) struct Scale {
    min: Option<Number>,
    max: Option<Number>,
    step: Option<Number>,
    low: Number,
    high: Option<Number>,
}

pub(super) fn parse(text: &str) -> Result<Number, String> {
    let text = text.trim();
    if let Ok(n) = text.parse() {
        return Ok(Integer(n));
    }
    // 溢出的整数字面量不能退化为丢失低位的浮点数。
    if text.contains(['.', 'e', 'E'])
        && let Ok(n) = text.parse::<f64>()
        && n.is_finite()
    {
        return Ok(Float(n));
    }
    Err("请输入有效数字".into())
}

pub(super) fn value(n: Number) -> Value {
    match n {
        Integer(n) => Value::Integer(n),
        Float(n) => Value::Float(n),
    }
}

fn display(n: Number) -> String {
    match n {
        Integer(n) => n.to_string(),
        Float(n) => n.to_string(),
    }
}

impl Scale {
    pub(super) fn managed<B: Copy + Into<Option<Number>>>(
        low: Number,
        c: &NumericConstraints<B>,
    ) -> Self {
        Self {
            min: c.min.into(),
            max: c.max.into(),
            step: c.step,
            low,
            high: None,
        }
    }

    pub(super) fn dynamic(low: f64, high: Option<f64>, c: &NumberBounds) -> Self {
        Self {
            min: c.min.map(Float),
            max: c.max.map(Float),
            step: c.step.map(Float),
            low: Float(low),
            high: high.map(Float),
        }
    }

    pub(super) fn with_value(mut self, pending: Option<&Value>) -> Self {
        if let Some(Value::Table(pair)) = pending {
            if let (Some(low), Some(high)) = (
                pair.get("low").and_then(Value::as_number),
                pair.get("high").and_then(Value::as_number),
            ) {
                self.low = low;
                self.high = Some(high);
            }
        } else if let Some(n) = pending.and_then(Value::as_number) {
            self.low = n;
        }
        self
    }

    fn accepts(self, n: Number) -> bool {
        n.validate_range(self.min, self.max, self.step).is_ok()
    }

    pub(super) fn edit(self, text: &str, upper: bool) -> Result<Value, String> {
        let n = parse(text)?;
        if self
            .high
            .is_some_and(|h| if upper { n < self.low } else { n > h })
        {
            return Err("下限不能高于上限".into());
        }
        if !self.accepts(n) {
            let mut hint = match (self.min, self.max) {
                (Some(a), Some(b)) => format!("范围 {} – {}", display(a), display(b)),
                (Some(a), None) => format!("最小值 {}", display(a)),
                (None, Some(b)) => format!("最大值 {}", display(b)),
                _ => "请输入有效数字".into(),
            };
            if let Some(step) = self.step {
                hint.push_str(&format!("，步长 {}", display(step)));
            }
            return Err(hint);
        }
        Ok(self.replace(n, upper).payload())
    }

    fn replace(mut self, n: Number, upper: bool) -> Self {
        let n = if matches!(self.low, Float(_)) && n == Float(n.as_f64()) {
            Float(n.as_f64())
        } else {
            n
        };
        if upper {
            self.high = Some(n);
        } else {
            self.low = n;
        }
        self
    }

    fn payload(self) -> Value {
        match self.high {
            Some(high) => Value::Table(
                [
                    ("low".into(), value(self.low)),
                    ("high".into(), value(high)),
                ]
                .into(),
            ),
            None => value(self.low),
        }
    }

    // 滑条只存归一化位置；省略端点时只扩展可视量程，不给手动输入增加限制。
    fn domain(self) -> (f64, f64) {
        let low = self.low.as_f64();
        let high = self.high.unwrap_or(self.low).as_f64();
        let extra = (high - low).max(self.step.unwrap_or(Integer(1)).as_f64());
        (
            self.min
                .map_or((low - extra).clamp(f64::MIN, 0.), Number::as_f64),
            self.max
                .map_or((high + extra).clamp(1., f64::MAX), Number::as_f64),
        )
    }

    fn positions(self, current: Scale) -> SliderValue {
        let (min, max) = self.domain();
        let ratio = |n: Number| {
            let t = if max <= min {
                0.
            } else if (max - min).is_finite() {
                (n.as_f64() - min) / (max - min)
            } else {
                // 两端均有限时，跨过零点的总跨度仍可能溢出。
                (n.as_f64() / 2. - min / 2.) / (max / 2. - min / 2.)
            };
            t.clamp(0., 1.) as f32
        };
        let low = ratio(current.low);
        match current.high {
            Some(high) => SliderValue::Range(low, ratio(high)),
            None => SliderValue::Single(low),
        }
    }

    fn endpoint(self, upper: bool) -> Number {
        if upper {
            self.high.unwrap_or(self.low)
        } else {
            self.low
        }
    }

    fn stepped(self, delta: i64, upper: bool) -> Number {
        // NumberInput 仅报告方向，整数步进绕开 f64，保留 2^53 以上的相邻刻度。
        match (self.endpoint(upper), self.step.unwrap_or(Integer(1))) {
            (Integer(n), Integer(s)) => Integer(n.saturating_add(delta * s)),
            (n, s) => Float(n.as_f64() + delta as f64 * s.as_f64()),
        }
    }

    fn moved(
        self,
        target: Number,
        upper: bool,
        b: &Binding,
        snapshot: &Snapshot,
        fields: &Fields,
    ) -> Self {
        let (mut min, mut max) = (self.min, self.max);
        if let Some(high) = self.high {
            if upper {
                min = Some(self.low)
            } else {
                max = Some(high)
            }
        }
        if let Some((plugin, name)) = b.managed(snapshot) {
            // 关联端和双阈值只收窄可动区间，不移动 Header 定义的刻度原点。
            for (peer, invalid) in plugin.schema.numeric_peers(name) {
                let Some(v) = fields.peer_value(plugin, peer) else {
                    return self;
                };
                match invalid {
                    Ordering::Greater if max.is_none_or(|x| v < x) => max = Some(v),
                    Ordering::Less if min.is_none_or(|x| v > x) => min = Some(v),
                    _ => {}
                }
            }
        }
        let current = self.endpoint(upper);
        let mut n = target;
        if let Some(step) = self.step {
            let base = self.min.unwrap_or(Integer(0));
            let (origin, size) = (base.as_f64(), step.as_f64());
            let position = |x: Number| (x.as_f64() - origin) / size;
            let tick = |i: f64| {
                if let (Integer(b), Integer(s), Integer(_)) = (base, step, current) {
                    let v = i128::from(b).saturating_add((i as i128).saturating_mul(s.into()));
                    return Integer(v.clamp(i64::MIN.into(), i64::MAX.into()) as i64);
                }
                // 将常用十进制刻度放大到精确整数再换回，避免显示 0.30000000000000004。
                let mut factor = 1.;
                for _ in 0..f64::DIGITS {
                    let (s, b) = (size * factor, origin * factor);
                    if s.fract() == 0.
                        && b.fract() == 0.
                        && (i * s + b).abs() < (1_u64 << 53) as f64
                    {
                        return Float((i * s + b) / factor);
                    }
                    factor *= 10.;
                }
                Float(i.mul_add(size, origin))
            };
            if !matches!((target, step, base), (Integer(_), Integer(_), Integer(_))) {
                n = tick(position(target).round());
            }
            if let Some(x) = min.filter(|&x| n < x) {
                n = if self.accepts(x) {
                    x
                } else {
                    tick(position(x).ceil())
                };
            }
            if let Some(x) = max.filter(|&x| n > x) {
                n = if self.accepts(x) {
                    x
                } else {
                    tick(position(x).floor())
                };
            }
        } else if matches!(current, Integer(_)) && matches!(target, Float(_)) {
            n = Integer(target.as_f64().round() as i64);
        }
        if let Some(x) = min.filter(|&x| n < x) {
            n = x;
        }
        if let Some(x) = max.filter(|&x| n > x) {
            n = x;
        }
        if !self.accepts(n) {
            return self;
        }
        self.replace(n, upper)
    }
}

pub(super) struct Track {
    state: Entity<SliderState>,
    _events: Subscription,
    scale: Scale,
    dragging: Option<Drag>,
}

#[derive(Clone, Copy)]
struct Drag {
    value: Scale,
    sent: (Number, Option<Number>),
}

impl Drag {
    fn changed(self) -> bool {
        (self.value.low, self.value.high) != self.sent
    }
}

impl Track {
    pub(super) fn dragging(&self) -> bool {
        self.dragging.is_some()
    }
}

impl Binding {
    fn live_slider(&self, snapshot: &Snapshot) -> bool {
        match &self.source {
            Source::Action(_, action) => matches!(action, ActionId::Named(_)),
            Source::Managed(..) => self
                .managed(snapshot)
                .is_some_and(|(p, _)| p.listens_to_settings),
        }
    }
}

impl Panel {
    pub(super) fn step_field(
        &mut self,
        id: u64,
        delta: i64,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.fields.edits.get(&id) else {
            return;
        };
        let Entry::Number(scale, upper) = edit.kind else {
            return;
        };
        let b = edit.binding.clone();
        if !self.prepare(&b, w, cx) {
            return;
        }
        let scale = scale.with_value(self.fields.pending(&b));
        let next = scale.moved(
            scale.stepped(delta, upper),
            upper,
            &b,
            &self.snapshot,
            &self.fields,
        );
        if next.endpoint(upper) != scale.endpoint(upper) {
            self.discard(id, w, cx);
            self.submit(&b, Some(next.payload()), cx);
        }
    }

    fn move_slider(&mut self, id: u64, pos: SliderValue, w: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.fields.edits.get(&id) else {
            return;
        };
        let b = edit.binding.clone();
        if !self.fields.current(&self.snapshot, &b) {
            return;
        }
        let Some(track) = self.fields.tracks.get(&id) else {
            return;
        };
        let (scale, dragging) = (track.scale, track.dragging);
        if dragging.is_none() && !self.prepare(&b, w, cx) {
            self.fields.tracks.remove(&id);
            cx.notify();
            return;
        }
        let mut drag = dragging.unwrap_or_else(|| {
            let value = scale.with_value(self.fields.pending(&b));
            Drag {
                value,
                sent: (value.low, value.high),
            }
        });
        let current = drag.value;
        // 只转换移动的一端，另一端不能在 f32 往返中丢失精度。
        let previous = scale.positions(current);
        if pos == previous {
            return;
        }
        let upper = pos.is_range() && pos.end() != previous.end();
        let t = f64::from(if upper { pos.end() } else { pos.start() });
        let (min, max) = scale.domain();
        let next = current.moved(
            Float(min * (1. - t) + max * t),
            upper,
            &b,
            &self.snapshot,
            &self.fields,
        );
        drag.value = next;
        if next.endpoint(upper) != current.endpoint(upper) {
            self.discard(b.edit_id(upper), w, cx);
            // 途中回执可能已清掉 pending。记住最后一次受理的两端，失败后拖回该值不重复投递。
            if !drag.changed() {
                self.fields.errors.remove(&b.id);
            } else if b.live_slider(&self.snapshot) && self.submit(&b, Some(next.payload()), cx) {
                drag.sent = (next.low, next.high);
            }
        }
        self.fields.tracks.get_mut(&id).expect("当前滑条").dragging = Some(drag);
        cx.notify();
    }

    fn release_slider(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let Some(track) = self.fields.tracks.get(&id) else {
            return true;
        };
        let (Some(drag), Some(edit)) = (track.dragging, self.fields.edits.get(&id)) else {
            return true;
        };
        let b = edit.binding.clone();
        // 热重载和内联回调只在松手时提交；实时拖动只补交未入队的终值。
        if drag.changed() && !self.submit(&b, Some(drag.value.payload()), cx) {
            return false;
        }
        self.fields.tracks.get_mut(&id).expect("当前滑条").dragging = None;
        cx.notify();
        true
    }

    pub(super) fn finish_drag(&mut self, cx: &mut Context<Self>) -> bool {
        // 拖动中关窗或切页必须先提交；若队列已满，保留手柄位置等真正松手时重试。
        if let Some((&id, _)) = self.fields.tracks.iter().find(|(_, t)| t.dragging()) {
            return self.release_slider(id, cx);
        }
        true
    }
}

impl Form<'_, '_> {
    pub(super) fn numeric(
        &mut self,
        b: &Binding,
        label: &str,
        scale: Scale,
        unit: Option<&str>,
        slider: bool,
    ) -> Control {
        let c = self.panel.colors;
        let scale = scale.with_value(self.panel.fields.pending(b));
        let current = self
            .panel
            .fields
            .tracks
            .get(&b.id)
            .and_then(|t| t.dragging.map(|d| d.value))
            .unwrap_or(scale);
        let mut inputs = row().flex_wrap().justify_end().max_w_full();
        if slider && current.high.is_none() {
            inputs = inputs.child(self.track(b, label, scale, current).w(field::NUMBER));
        }
        for (upper, n) in [(false, Some(current.low)), (true, current.high)] {
            let Some(n) = n else { continue };
            let side = if upper { "上限" } else { "下限" };
            let name = if current.high.is_some() {
                format!("{label}，{side}")
            } else {
                label.to_owned()
            };
            let spin = self.edit(b, Entry::Number(current, upper), &name, display(n), "");
            inputs = inputs.child(
                column()
                    .w(field::NUMBER)
                    .gap(space::XS)
                    .when(current.high.is_some(), |el| el.child(caption(c, side)))
                    .child(spin),
            );
        }
        let trailing = inputs.children(unit.map(|s| caption(c, s.to_owned())));
        let detail =
            (slider && current.high.is_some()).then(|| self.track(b, label, scale, current));
        Control { trailing, detail }
    }

    fn track(&mut self, b: &Binding, label: &str, scale: Scale, current: Scale) -> Div {
        let id = b.id;
        let locked = self.locked();
        let track = self.panel.fields.tracks.entry(id).or_insert_with(|| {
            let state = self.cx.new(|_| {
                SliderState::new()
                    .max(1.)
                    .step(0.)
                    .default_value(scale.positions(scale))
            });
            let events = self.cx.subscribe_in(
                &state,
                self.window,
                move |p, _, event: &SliderEvent, w, cx| match *event {
                    SliderEvent::Change(pos) => p.move_slider(id, pos, w, cx),
                    SliderEvent::Release(_) => {
                        if !p.release_slider(id, cx) {
                            // 松手后回到最后受理值，显示错误，避免把失败值当作已保存。
                            p.fields.tracks.remove(&id);
                        }
                    }
                },
            );
            Track {
                state,
                _events: events,
                scale,
                dragging: None,
            }
        });
        if !track.dragging() {
            track.scale = scale;
        }
        let pos = track.scale.positions(current);
        if track.state.read(self.cx).value() != pos {
            track
                .state
                .update(self.cx, |s, cx| s.set_value(pos, self.window, cx));
        }
        let high = b.edit_id(true);
        let name = match current.high {
            Some(n) => format!(
                "{label}，{} 至 {}，按住 Shift 调整上限",
                display(current.low),
                display(n)
            ),
            None => format!("{label}，{}", display(current.low)),
        };
        focus_target(row())
            .px(space::INSET)
            .h(control::HEIGHT)
            .capture_key_down(self.cx.listener(move |p, e: &KeyDownEvent, w, cx| {
                let delta = match e.keystroke.key.as_str() {
                    "left" | "down" => -1,
                    "right" | "up" => 1,
                    _ => return,
                };
                let upper = current.high.is_some() && e.keystroke.modifiers.shift;
                p.step_field(if upper { high } else { id }, delta, w, cx);
                cx.stop_propagation();
            }))
            .child(
                Slider::new(&track.state)
                    .disabled(locked)
                    .accessibility_label(name),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActionId, Arc, Binding, Entry, Fields, Float, InputState, Integer, NumberBounds,
        NumberInput, NumberInputEvent, NumericConstraints, Plugin, Scale, SettingType, Snapshot,
        Source, StepAction, Value, parse,
    };
    use gpui::{AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window};
    use island_core::prefs::{PluginHealth, SettingSpec, SettingsSchema};

    #[gpui::test]
    fn number_input_reports_direction_without_applying_its_default_step(cx: &mut TestAppContext) {
        struct Probe {
            state: Entity<InputState>,
            step: Option<StepAction>,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                NumberInput::new(&self.state)
            }
        }
        cx.update(gpui_component::init);
        let (probe, cx) = cx.add_window_view(|w, cx: &mut Context<Probe>| {
            let bounds: NumericConstraints = NumericConstraints {
                step: Some(Float(0.2)),
                ..Default::default()
            };
            let entry = Entry::Number(Scale::managed(Float(0.4), &bounds), false);
            let state = cx.new(|cx| entry.input(w, cx).default_value("0.4"));
            cx.subscribe(&state, |p, _, event: &NumberInputEvent, _| {
                let NumberInputEvent::Step(step) = event;
                p.step = Some(*step);
            })
            .detach();
            Probe { state, step: None }
        });
        cx.update(|w, cx| {
            let state = probe.read(cx).state.clone();
            state.update(cx, |s, cx| s.focus(w, cx));
        });
        cx.simulate_keystrokes("up");
        cx.update(|_, cx| {
            let p = probe.read(cx);
            assert_eq!(p.step, Some(StepAction::Increment));
            assert_eq!(p.state.read(cx).value().as_str(), "0.4");
        });
    }

    #[test]
    fn one_way_bound_survives_page_switch_until_last_edit_is_acknowledged() {
        let low = NumericConstraints {
            min: Some(Integer(1)),
            step: Some(Integer(2)),
            lte: Some("high".into()),
            ..Default::default()
        };
        let scale = Scale::managed(Integer(1), &low);
        let spec = |key: &str, n, bounds| {
            (
                key.to_owned(),
                SettingSpec {
                    label: key.into(),
                    description: None,
                    group: None,
                    default: Value::Integer(n),
                    kind: SettingType::Number(bounds),
                },
            )
        };
        let schema = SettingsSchema::new(vec![
            spec("low", 5, low),
            spec("high", 8, NumericConstraints::default()),
        ])
        .unwrap();
        let plugin = Plugin {
            id: "thresholds".into(),
            origin: "test".into(),
            name: String::new(),
            version: String::new(),
            author: None,
            description: None,
            source: Default::default(),
            source_kind: Default::default(),
            directory_plugin: false,
            icon: None,
            image: None,
            policy: Default::default(),
            settings: [
                ("low".into(), Value::Integer(1)),
                ("high".into(), Value::Integer(4)),
            ]
            .into(),
            schema,
            secrets: Default::default(),
            notification_sources: Default::default(),
            reported_priority: None,
            activities: vec![],
            health: PluginHealth::Disabled,
            generation: None,
            listens_to_settings: false,
            dynamic_preferences: false,
            preview: false,
            settings_revision: 0,
            log: String::new(),
        };
        let bind = |id, key: &str| Binding {
            id,
            source: Source::Managed(plugin.id.clone(), key.into(), None),
        };
        let (low, high) = (bind(1, "low"), bind(2, "high"));
        let mut snapshot = Snapshot {
            plugins: [plugin].into(),
            ..Default::default()
        };
        let mut fields = Fields::default();
        // 4 → 8 → 4：原快照虽与终值相同，仍不能提前确认，或被中间快照覆盖。
        fields.begin(1, &snapshot, None, 0);
        fields.submitted(&snapshot, &high, Some(Value::Integer(8)), 1);
        fields.submitted(&snapshot, &high, Some(Value::Integer(4)), 2);
        fields.begin(1, &snapshot, None, 0);
        Arc::make_mut(&mut snapshot.plugins)[0]
            .settings
            .insert("high".into(), Value::Integer(8));
        fields.acknowledge(1);
        fields.reset_page();
        fields.begin(2, &snapshot, None, 1);
        let other = Binding {
            id: 3,
            source: Source::Managed("other".into(), "high".into(), None),
        };
        assert!(fields.pending(&other).is_none());
        // 上限 4 不在下限的奇数刻度上，复原到 5 要拒绝，拖动最多到 3。
        assert!(fields.validate(&snapshot, &low, None).is_err());
        let moved = scale.moved(Integer(9), false, &low, &snapshot, &fields);
        assert_eq!(moved.low, Integer(3));
        fields.submitted(&snapshot, &low, Some(moved.payload()), 3);
        fields.acknowledge(2);
        assert!(fields.pending(&high).is_none());
        assert!(
            fields
                .validate(&snapshot, &high, Some(&Value::Integer(2)))
                .is_err()
        );
        assert!(
            fields
                .validate(&snapshot, &high, Some(&Value::Integer(3)))
                .is_ok()
        );
        fields.acknowledge(3);
        assert!(fields.pending(&low).is_none());
    }

    #[test]
    fn range_edit_uses_pending_peer_and_preserves_decimal_grid() {
        let bounds = NumberBounds {
            min: Some(0.1),
            max: Some(1.),
            step: Some(0.1),
            unit: None,
        };
        let scale = Scale::dynamic(0.2, Some(0.8), &bounds);
        let b = Binding {
            id: 1,
            source: Source::Action(7, ActionId::Named("range".into())),
        };
        let mut fields = Fields::default();
        let snapshot = Snapshot::default();
        let upper = scale.edit("0.3", true).unwrap();
        fields.submitted(&snapshot, &b, Some(upper), 1);
        let current = scale.with_value(fields.pending(&b));
        assert!(current.edit("0.4", false).is_err());
        assert!(current.edit("0.25", false).is_err());
        let moved = current.moved(Float(0.9), false, &b, &snapshot, &fields);
        assert_eq!(
            moved.payload(),
            Value::Table(
                [
                    ("low".into(), Value::Float(0.3)),
                    ("high".into(), Value::Float(0.3)),
                ]
                .into()
            )
        );
    }

    #[test]
    fn integer_steps_never_round_through_float() {
        let n = parse("9007199254740993").unwrap();
        assert_eq!(n, Integer(9_007_199_254_740_993));
        let constraints: NumericConstraints = NumericConstraints::default();
        let scale = Scale::managed(n, &constraints);
        assert_eq!(scale.stepped(1, false), Integer(9_007_199_254_740_994));
        assert!(parse("9223372036854775808").is_err());
        assert!(parse("1e309").is_err());
    }
}
