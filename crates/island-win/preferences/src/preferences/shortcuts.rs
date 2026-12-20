use super::{Command, Panel, panel::Page, ui::*};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable,
    button::ButtonVariants,
    input::{InputEvent, InputState},
    menu::{DropdownMenu, PopupMenuItem},
};
use island_core::{
    Hotkey, HotkeyConfig,
    hotkey::HotkeyError,
    prefs::window::{Plugin, Shortcut, ShortcutSelection},
};
use island_win::preferences::Recording;
use std::sync::{Arc, LazyLock};

static STALE: LazyLock<Arc<str>> = LazyLock::new(|| "快捷键或命令已变更，请重新选择".into());

fn binding(
    stroke: Keystroke,
    map: impl Fn(Keystroke) -> KeybindingKeystroke,
) -> Result<Hotkey, HotkeyError> {
    let mut key = map(stroke);
    // Windows 将 Shift+数字折成布局字符。若基础键也是符号（如法语 ç），
    // 再查同键的 Shift 层取数字，保留用户实际按下的修饰键。
    if !key.key().starts_with(|c: char| c.is_ascii_alphanumeric()) {
        let shifted = map(Keystroke {
            key: key.key().to_owned(),
            modifiers: Modifiers::shift(),
            key_char: None,
        });
        if matches!(shifted.inner().key.as_bytes(), [b'0'..=b'9']) {
            key.set_key(shifted.inner().key.clone());
        }
    }
    key.unparse(OperatingSystem::Windows)
        .replace('-', "+")
        .parse()
}

pub(super) struct Shortcuts {
    search: Entity<InputState>,
    filter: usize,
    focus: FocusHandle,
    // 录制结束后同一行按钮接回焦点，None 对应按键反查按钮。
    target: Option<ShortcutSelection>,
    pub(super) capture: Option<Recording>,
    hint: &'static str,
}

#[derive(Clone, Copy)]
enum Edit {
    Record,
    Set(Option<HotkeyConfig>),
}

impl Shortcuts {
    pub fn new(w: &mut Window, cx: &mut Context<Panel>) -> Self {
        let search = cx.new(|cx| InputState::new(w, cx).placeholder("搜索功能、插件或快捷键"));
        cx.subscribe_in(&search, w, |p, input, event, _, cx| {
            if matches!(event, InputEvent::Change) && !input.read(cx).is_composing() {
                p.scroll.set_offset(Default::default());
                cx.notify();
            }
        })
        .detach();
        let focus = cx.focus_handle();
        let cancel = |p: &mut Panel, cx: &mut Context<Panel>| {
            if p.shortcuts.capture.take().is_some() {
                cx.notify();
            }
        };
        cx.on_blur(&focus, w, move |p, _, cx| cancel(p, cx))
            .detach();
        cx.observe_window_activation(w, move |p, w, cx| {
            if !w.is_window_active() {
                cancel(p, cx);
            }
        })
        .detach();
        Self {
            search,
            filter: 0,
            focus,
            target: None,
            capture: None,
            hint: "",
        }
    }
}

impl Panel {
    fn shortcut_group(&self, row: &Shortcut) -> (&str, Option<&Plugin>) {
        // 诊断快照按插件 ID 升序，分组时不必逐组从头遍历。
        let plugins = &self.snapshot.plugins;
        let plugin = row.plugin.as_ref().and_then(|id| {
            plugins
                .binary_search_by(|p| p.id.cmp(id))
                .ok()
                .map(|i| &plugins[i])
        });
        let name = match plugin {
            Some(plugin) => plugin.name.as_str(),
            None if row.removed => "失效命令",
            None => "NodeLane Island",
        };
        (name, plugin)
    }

    fn shortcuts_locked(&self) -> bool {
        self.snapshot.config_error.is_some() || self.snapshot.environment.hotkey_error.is_some()
    }

    fn current_shortcut(
        &self,
        (key, previous): &ShortcutSelection,
        clear: bool,
    ) -> Option<&Shortcut> {
        if self.shortcuts_locked() {
            return None;
        }
        self.snapshot
            .environment
            .shortcuts
            .iter()
            .find(|s| s.key == *key && s.binding == *previous && (clear || !s.removed))
    }

    fn stale_shortcut(&mut self, cx: &mut Context<Self>) {
        self.shortcuts.capture = None;
        self.error = Some(STALE.clone());
        cx.notify();
    }

    fn record(
        &mut self,
        target: Option<ShortcutSelection>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shortcuts.capture = None;
        match Recording::begin(self.snapshot.environment.hotkey_input) {
            Ok(recording) => {
                self.shortcuts.target = target;
                self.shortcuts.capture = Some(recording);
                self.shortcuts.hint = "请按组合键，Esc 取消";
                self.shortcuts.focus.focus(w, cx);
            }
            Err(_) => self.error = Some("无法录制快捷键，请重新激活窗口后再试".into()),
        }
        cx.notify();
    }

    pub fn receive_hotkey(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(recording) = &self.shortcuts.capture else {
            return;
        };
        if let Some(row) = &self.shortcuts.target
            && self.current_shortcut(row, false).is_none()
        {
            self.stale_shortcut(cx);
        } else if let Some((serial, key)) = self.snapshot.environment.captured_hotkey
            && serial == recording.1
        {
            self.recorded(key, w, cx);
        }
    }

    fn recorded(&mut self, binding: Hotkey, w: &mut Window, cx: &mut Context<Self>) {
        self.shortcuts.capture = None;
        if let Some(row) = self.shortcuts.target.clone() {
            self.edit_shortcut(
                row,
                Edit::Set(Some(HotkeyConfig {
                    enabled: true,
                    binding,
                })),
                w,
                cx,
            );
        } else {
            self.shortcuts.filter = 0;
            self.shortcuts
                .search
                .update(cx, |s, cx| s.set_value(binding.to_string(), w, cx));
            self.scroll.set_offset(Default::default());
        }
        cx.notify();
    }

    fn edit_shortcut(
        &mut self,
        row: ShortcutSelection,
        edit: Edit,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 重新选择时只撤回本地过期提示，其他错误仍由各自的回执清除。
        self.error.take_if(|shown| Arc::ptr_eq(shown, &STALE));
        let Some(target) = self.current_shortcut(&row, matches!(edit, Edit::Set(None))) else {
            return self.stale_shortcut(cx);
        };
        let Edit::Set(next) = edit else {
            return self.record(Some(row), w, cx);
        };
        let rows = &self.snapshot.environment.shortcuts;
        let conflict = next
            .and_then(|c| {
                c.binding
                    .owner(rows.iter().map(|s| (s, s.binding, s.active)))
            })
            .filter(|s| s.key != target.key);
        let command = Command::Hotkey {
            target: row,
            next,
            replace: conflict.map(Shortcut::selection),
        };
        if let (Some(other), Some(config)) = (conflict, next) {
            let name = |s: &Shortcut| format!("{} · {}", self.shortcut_group(s).0, s.label);
            self.confirm(
                "此快捷键已被使用".into(),
                format!(
                    "{} 当前用于「{}」。将它分配给「{}」后，原功能将不再使用此快捷键。",
                    config.binding,
                    name(other),
                    name(target)
                ),
                "重新分配",
                command,
                w,
                cx,
            );
        } else {
            self.send(command, cx);
        }
    }

    fn recorder(&self, item: Option<&Shortcut>, locked: bool, cx: &Context<Self>) -> Div {
        let selection = item.map(Shortcut::selection);
        let id = selection.as_ref().map(|(id, _)| id);
        let frame = focus_target(row()).justify_end().h(control::HEIGHT);
        let target = self.shortcuts.target.as_ref().map(|(id, _)| id) == id;
        if target && self.shortcuts.capture.is_some() {
            let hint = self.shortcuts.hint;
            return frame.child(
                div()
                    .id("recording")
                    .track_focus(&self.shortcuts.focus)
                    .tab_stop(true)
                    .role(Role::Button)
                    .aria_label(hint)
                    .border(stroke::STRONG)
                    .border_color(self.colors.accent)
                    .rounded(radius::CONTROL)
                    .px(space::MD)
                    .py(space::XS)
                    .child(hint)
                    .on_key_down(cx.listener(|p, event: &KeyDownEvent, w, cx| {
                        let stroke = &event.keystroke;
                        if stroke.key == "tab" || stroke.is_ime_in_progress() {
                            return;
                        }
                        cx.stop_propagation();
                        w.prevent_default();
                        if stroke.key == "escape" {
                            p.shortcuts.capture = None;
                        } else {
                            let map = |k| cx.keyboard_mapper().map_key_equivalent(k, false);
                            match binding(stroke.clone(), map) {
                                Ok(key) => p.recorded(key, w, cx),
                                Err(HotkeyError::Reserved) => {
                                    p.shortcuts.hint = "系统保留组合，请换一个"
                                }
                                Err(HotkeyError::MissingModifier) => {
                                    p.shortcuts.hint = "请同时按 Win、Ctrl 或 Alt"
                                }
                                Err(_) => p.shortcuts.hint = "请用字母、数字、方向键、F 键或空格",
                            }
                        }
                        cx.notify();
                    })),
            );
        }
        let caption = match item {
            None => "按键查找".to_owned(),
            Some(s) => s.binding.map_or_else(
                || "未设置".into(),
                |c| c.binding.to_string().replace('+', " + "),
            ),
        };
        let name = item.map_or_else(
            || caption.clone(),
            |s| format!("{}，更改快捷键，当前为 {caption}", s.label),
        );
        frame.child(
            button(key(("record", &id)), caption)
                .when(target, |b| b.track_focus(&self.shortcuts.focus))
                .disabled(locked)
                .accessibility_label(name)
                .on_click(cx.listener(move |p, _, w, cx| match &selection {
                    Some(row) => p.edit_shortcut(row.clone(), Edit::Record, w, cx),
                    None => p.record(None, w, cx),
                })),
        )
    }

    fn shortcut_rows(&self, items: &[&Shortcut], cx: &Context<Self>) -> Div {
        let locked = self.shortcuts_locked();
        let c = self.colors;
        let mut list = group(c);
        for (index, &s) in items.iter().enumerate() {
            let mut actions = Vec::new();
            if !s.removed {
                actions.push(("更改快捷键", Edit::Record));
                if let Some(config) = s.binding {
                    let label = if config.enabled {
                        "暂时停用"
                    } else {
                        "启用快捷键"
                    };
                    actions.push((
                        label,
                        Edit::Set(Some(HotkeyConfig {
                            enabled: !config.enabled,
                            ..config
                        })),
                    ));
                }
            }
            if s.binding.is_some() {
                actions.push(("清除快捷键", Edit::Set(None)));
            }
            let selection = s.selection();
            let panel = cx.weak_entity();
            let menu = icon_button(
                key(("shortcut-menu", &s.key)),
                "\u{e712}",
                format!("{}的快捷键选项", s.label),
            )
            .disabled(locked)
            .dropdown_menu(move |mut menu, _, _| {
                for &(label, action) in &actions {
                    let (panel, selection) = (panel.clone(), selection.clone());
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, w, cx| {
                        let _ = panel.update(cx, |p, cx| {
                            p.edit_shortcut(selection.clone(), action, w, cx)
                        });
                    }));
                }
                menu
            });
            let controls = row()
                .child(self.recorder(Some(s), locked || s.removed, cx))
                .child(menu);
            let status = match s.binding {
                Some(config) if !config.enabled => Some("已停用"),
                Some(_) if s.active.is_none() && s.error.is_none() => Some(if s.plugin.is_some() {
                    "插件未运行，恢复后自动启用"
                } else {
                    "当前未注册"
                }),
                _ => s.description.as_deref(),
            };
            list = list
                .when(index != 0, |d| d.child(divider(c)))
                .child(setting(c, s.label.to_string(), status, controls))
                .when_some(s.error.as_ref(), |d, error| {
                    d.child(
                        caption(c, error.clone())
                            .text_color(c.warning)
                            .px(space::CARD_X)
                            .pb(space::CARD_Y),
                    )
                });
        }
        list
    }

    pub fn plugin_shortcuts(&self, plugin: &Plugin, cx: &Context<Self>) -> Option<Div> {
        let items: Vec<_> = self
            .snapshot
            .environment
            .shortcuts
            .iter()
            .filter(|s| s.plugin.as_ref() == Some(&plugin.id))
            .collect();
        if items.is_empty() {
            return None;
        }
        let manage = button("all-shortcuts", "管理所有快捷键")
            .ghost()
            .on_click(cx.listener(|p, _, w, cx| {
                p.shortcuts.filter = 0;
                p.shortcuts
                    .search
                    .update(cx, |s, cx| s.set_value("", w, cx));
                p.navigate(Page::Shortcuts, w, cx);
            }));
        Some(
            column()
                .child(
                    row()
                        .justify_between()
                        .child(heading("快捷键"))
                        .child(manage),
                )
                .when_some(
                    self.snapshot.environment.hotkey_error.as_ref(),
                    |d, error| d.child(info_bar(self.colors, Severity::Warning, error.clone())),
                )
                .child(self.shortcut_rows(&items, cx)),
        )
    }

    pub fn shortcuts_page(&self, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let env = &self.snapshot.environment;
        let query = self
            .shortcuts
            .search
            .read(cx)
            .text()
            .to_string()
            .to_lowercase()
            .replace(' ', "");
        let matches = |s: &str| s.to_lowercase().replace(' ', "").contains(&query);
        // 完整组合键按键值精确反查，避免 Alt+F1 同时命中 Ctrl+Alt+F10。
        let exact = query.parse::<Hotkey>().ok();
        let matches_key = |k: Hotkey| exact.map_or_else(|| matches(&k.to_string()), |v| k == v);
        let mut counts = [0; 3];
        let mut groups = column().gap(space::SECTION);
        let mut shown = false;
        for items in env
            .shortcuts
            .chunk_by(|a, b| a.plugin == b.plugin && (a.plugin.is_some() || a.removed == b.removed))
        {
            let (name, plugin) = self.shortcut_group(&items[0]);
            let all = query.is_empty() || matches(name);
            let mut assigned = 0;
            let rows: Vec<_> = items
                .iter()
                .filter(|s| {
                    assigned += usize::from(s.binding.is_some());
                    let text_match = exact.is_none()
                        && (all
                            || matches(&s.label)
                            || s.description.as_deref().is_some_and(matches));
                    if !text_match
                        && !s.binding.is_some_and(|v| matches_key(v.binding))
                        && !s.active.is_some_and(matches_key)
                    {
                        return false;
                    }
                    let hits = [true, s.binding.is_some(), s.error.is_some()];
                    for (count, hit) in counts.iter_mut().zip(hits) {
                        *count += usize::from(hit);
                    }
                    hits[self.shortcuts.filter]
                })
                .collect();
            if rows.is_empty() {
                continue;
            }
            shown = true;
            let header = row()
                .when_some(plugin, |d, p| {
                    d.child(tile_icon(
                        c,
                        &p.id,
                        p.icon.as_ref(),
                        p.image.as_deref().and_then(|i| self.images.get(i)),
                        space::XL,
                    ))
                })
                .child(heading(name.to_owned()))
                .child(caption(c, format!("{assigned} / {}", items.len())));
            groups = groups.child(column().child(header).child(self.shortcut_rows(&rows, cx)));
        }
        let filter = selector(
            key("shortcut-filter"),
            ["全部", "已设置", "需处理"]
                .into_iter()
                .zip(counts)
                .map(|(name, n)| format!("{name} {n}").into())
                .collect(),
            self.shortcuts.filter,
            cx.processor(|p, i, _, cx| {
                p.shortcuts.filter = i;
                p.scroll.set_offset(Default::default());
                cx.notify();
            }),
        );
        column()
            .gap(space::SECTION)
            .child(
                column()
                    .gap(space::XS)
                    .child(title("快捷键"))
                    .child(caption(
                        c,
                        "点击组合键或「未设置」，为岛和插件的功能设置全局快捷键。",
                    )),
            )
            .when_some(env.hotkey_error.as_ref(), |d, error| {
                d.child(info_bar(c, Severity::Warning, error.clone()))
            })
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .child(
                        row()
                            .child(search_box(&self.shortcuts.search, "搜索功能、插件或快捷键"))
                            .child(self.recorder(None, false, cx)),
                    )
                    .child(div().w(layout::CHANNEL_FILTER).child(filter)),
            )
            .child(if shown {
                groups
            } else {
                empty(c, "\u{e765}", "没有符合条件的功能")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{HotkeyError, KeybindingKeystroke, Keystroke, Modifiers, binding};

    #[test]
    fn windows_binding_uses_the_same_rules_as_config() {
        let read = |s| {
            binding(
                Keystroke::parse(s).unwrap(),
                KeybindingKeystroke::from_keystroke,
            )
        };
        assert_eq!(read("win-alt-i"), "Win+Alt+I".parse());
        assert_eq!(read("ctrl-f12"), Err(HotkeyError::Reserved));
        assert_eq!(read("shift-space"), Err(HotkeyError::MissingModifier));
        assert_eq!(read("ctrl-;"), Err(HotkeyError::InvalidKey));
    }

    #[test]
    fn digit_row_preserves_shift_across_layouts() {
        // 美、德、法三种布局中的同一数字键。仅模拟 GPUI 返回的键面和实际输入字符。
        for (base, shifted) in [("9", "("), ("9", ")"), ("ç", "9")] {
            let map = |mut stroke: Keystroke| {
                assert!(stroke.key == base || stroke.key == shifted);
                let shift = stroke.modifiers.shift || stroke.key == shifted;
                let modifiers = Modifiers {
                    shift,
                    ..stroke.modifiers
                };
                stroke.key = if shift { shifted } else { base }.into();
                stroke.modifiers.shift = false;
                KeybindingKeystroke::new(stroke, modifiers, base.into())
            };
            for (symbol, expected) in [(base, "Ctrl+9"), (shifted, "Ctrl+Shift+9")] {
                let key = Keystroke {
                    key: symbol.into(),
                    modifiers: Modifiers::control(),
                    key_char: None,
                };
                assert_eq!(binding(key, map), expected.parse(), "{symbol}");
            }
        }
    }
}
