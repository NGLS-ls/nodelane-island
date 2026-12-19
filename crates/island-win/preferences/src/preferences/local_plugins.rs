use super::{Command, Panel, ui::*};
use gpui::{prelude::*, *};
use gpui_component::{Disableable, button::ButtonVariants, tooltip::Tooltip};
use island_core::prefs::{
    PluginHealth,
    window::{Open, Plugin, PluginSource},
};
use std::path::{Path, PathBuf};

fn entry_title(path: &Path, loaded: Option<&Plugin>) -> String {
    if let Some(plugin) = loaded {
        return format!("{} {} ({})", plugin.name, plugin.version, plugin.id);
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

fn entry_lua_source(
    path: &Path,
    loaded: Option<&Plugin>,
    rejected: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(plugin) = loaded {
        return plugin
            .source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
            .then(|| plugin.source.clone());
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
    {
        return Some(path.to_path_buf());
    }
    let init = path.join("init.lua");
    if rejected.is_some_and(|p| p == init) {
        return Some(init);
    }
    None
}

impl Panel {
    pub(super) fn local_plugins_drawer(&self, cx: &Context<Self>) -> Drawer {
        let c = self.colors;
        let locked = self.snapshot.config_error.is_some();
        let mut body = column().child(info_bar(
            c,
            Severity::Info,
            "添加即信任。支持单文件（.lua）或含 init.lua 的插件目录，须遵守插件 Header 约定，保存源码后自动热重载。同 ID 时已安装的受管插件优先。",
        ));
        if let Some(error) = &self.snapshot.environment.local_plugins_error {
            body = body.child(info_bar(c, Severity::Warning, error.clone()));
        }
        if self.snapshot.local_plugins.is_empty() {
            body = body.child(empty(c, "\u{e8b7}", "尚未加载本地插件"));
        } else {
            for path in self.snapshot.local_plugins.iter() {
                body = body.child(self.local_plugin_card(path, locked, cx));
            }
        }
        let footer = row()
            .flex_wrap()
            .child(
                button("add-local-file", "添加 .lua 文件")
                    .primary()
                    .disabled(self.picking || locked)
                    .on_click(cx.listener(|p, _, w, cx| p.pick(Pick::LocalFile, w, cx))),
            )
            .child(
                button("add-local-dir", "添加插件目录")
                    .disabled(self.picking || locked)
                    .on_click(cx.listener(|p, _, w, cx| p.pick(Pick::LocalDir, w, cx))),
            )
            .child(
                button("close-local-plugins", "关闭")
                    .on_click(cx.listener(|p, _, w, cx| p.close_drawer(w, cx))),
            );
        Drawer {
            title: "本地插件",
            body,
            footer: Some(footer),
        }
    }

    fn local_plugin_card(&self, path: &Path, locked: bool, cx: &Context<Self>) -> Stateful<Div> {
        let c = self.colors;
        let id = key(path);
        let loaded = self
            .snapshot
            .plugins
            .iter()
            .find(|p| matches!(&p.source_kind, PluginSource::Local(entry) if entry == path));
        let rejected = self
            .snapshot
            .rejected
            .iter()
            .find_map(|health| match health {
                PluginHealth::Unloaded {
                    path: rejected_path,
                    reason,
                } if rejected_path == path || *rejected_path == path.join("init.lua") => {
                    Some((rejected_path.as_path(), reason.as_ref()))
                }
                _ => None,
            });
        let directory = loaded.map_or_else(
            || {
                !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
            },
            |p| p.directory_plugin,
        );
        let kind = if directory {
            "目录插件"
        } else {
            "单文件"
        };
        let (status, ink) = match (loaded, rejected) {
            (Some(plugin), _) => match plugin.health {
                PluginHealth::Running => ("运行中".to_owned(), c.positive),
                PluginHealth::Disabled => ("已停用".to_owned(), c.secondary),
                PluginHealth::Warning { .. } => ("运行有警告".to_owned(), c.warning),
                PluginHealth::SafeMode { .. } => ("已隔离".to_owned(), c.warning),
                _ => ("加载失败".to_owned(), c.danger),
            },
            (None, Some((_, reason))) => (format!("未加载：{reason}"), c.danger),
            (None, None) => ("未加载".to_owned(), c.secondary),
        };
        let path_text = path.display().to_string();
        let tooltip = path_text.clone();
        let mut actions = row().flex_wrap().gap(space::SM);
        if let Some(plugin) = loaded {
            let plugin_id = plugin.id.clone();
            actions = actions.child(button(("open-local-settings", id), "打开设置").on_click(
                cx.listener(move |p, _, w, cx| {
                    p.close_drawer(w, cx);
                    p.go_settings(plugin_id.clone(), None, w, cx);
                }),
            ));
        }
        if let Some(lua_source) = entry_lua_source(path, loaded, rejected.map(|(p, _)| p)) {
            actions = actions.child(self.action(
                ("open-local-source", id),
                "打开源码",
                Command::Open(Open::Source(lua_source)),
                cx,
            ));
        }
        let remove_path = path.to_path_buf();
        let remove_name = entry_title(path, loaded);
        actions = actions.child(
            button(("remove-local-plugin", id), "移除")
                .danger()
                .outline()
                .disabled(locked)
                .on_click(cx.listener(move |p, _, w, cx| {
                    p.confirm(
                        format!("移除本地插件「{remove_name}」？"),
                        "将停止运行并从配置中移除此本地插件路径，不会删除磁盘上的源码文件。设置、渠道策略、停放位置和本机凭据会保留。".into(),
                        "移除",
                        Command::RemoveLocalPlugin(remove_path.clone()),
                        w,
                        cx,
                    );
                })),
        );
        card(c)
            .id(("local-plugin", id))
            .child(
                row()
                    .child(heading(entry_title(path, loaded)).flex_1().truncate())
                    .child(caption(c, kind)),
            )
            .child(
                caption(c, path_text)
                    .truncate()
                    .id(("local-plugin-path", id))
                    .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx)),
            )
            .child(caption(c, status).text_color(ink).whitespace_normal())
            .child(actions)
    }
}
