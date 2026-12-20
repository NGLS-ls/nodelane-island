use anyhow::{Context, Result};
use island_core::{prefs::window::Target, stage::Input};
use island_win::{
    InputSender, NotificationEvent, NotificationIcon, NotificationMenuItem, open_text_file,
    preferences::Preferences,
};
use std::{
    fs::{self, File},
    io,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const fn id(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).expect("native menu command IDs start at one")
}
const PREFERENCES: NonZeroU16 = id(1);
const RELOAD: NonZeroU16 = id(2);
const PAUSE: NonZeroU16 = id(3);
const CONFIG: NonZeroU16 = id(6);
const QUIT: NonZeroU16 = id(7);

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Installed,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    Demo,
}

fn menu(paused: bool, mode: Mode) -> Vec<NotificationMenuItem> {
    use NotificationMenuItem::Separator;
    let item = |id, label: &str| NotificationMenuItem::Command {
        id,
        label: label.into(),
        checked: false,
        default: id == PREFERENCES,
    };
    let mut rows = vec![
        item(PREFERENCES, "打开插件与偏好"),
        Separator,
        item(RELOAD, "重载全部插件"),
        item(
            PAUSE,
            if paused {
                "恢复显示"
            } else {
                "暂停显示"
            },
        ),
    ];
    if matches!(mode, Mode::Installed) {
        rows.extend([Separator, item(CONFIG, "编辑 config.toml")]);
    }
    rows.extend([Separator, item(QUIT, "退出 NodeLane Island")]);
    rows
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Preferences,
    Import(PathBuf),
    ReloadAll,
    VisibilityChanged,
}

pub(crate) fn app_dir() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("APPDATA").context("APPDATA missing")?).join("Island"))
}

pub(crate) fn edit_config() -> Result<()> {
    let path = ensure_config(&app_dir()?)?;
    Ok(open_text_file(&path)?)
}

fn ensure_config(dir: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join("config.toml");
    match File::create_new(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_file() => {}
        Err(error) => return Err(error),
    }
    Ok(path)
}

pub(crate) struct Tray {
    pub(crate) ui: InputSender,
    paused: Mutex<bool>,
}

impl Tray {
    pub(crate) fn new(ui: InputSender) -> Self {
        Self {
            ui,
            paused: Mutex::new(false),
        }
    }

    pub(crate) fn paused(&self) -> bool {
        *self.paused.lock().expect("resident controls")
    }

    pub(crate) fn set_paused(&self, value: bool) -> Result<()> {
        self.update_paused(|_| value)
    }

    pub(crate) fn update_paused(&self, change: impl FnOnce(bool) -> bool) -> Result<()> {
        // The tray and Stage menu share the successful send order. Neither callback
        // takes this lock on the Island UI thread.
        let mut paused = self.paused.lock().expect("resident controls");
        let next = change(*paused);
        if next != *paused {
            self.ui.send(Input::Hidden(next))?;
            *paused = next;
        }
        Ok(())
    }

    pub(crate) fn banner(&self, id: &str, message: &str) -> Result<()> {
        Ok(self
            .ui
            .send(Input::Command(island_script::host_banner(id, message)))?)
    }

    pub(crate) fn report(&self, error: anyhow::Error) {
        tracing::warn!(%error, "resident command failed");
        let _ = self.banner("tray-error", &format!("{error:#}"));
    }

    fn dispatch(
        &self,
        event: NotificationEvent,
        action: &impl Fn(Action) -> Result<()>,
    ) -> Result<()> {
        match event {
            NotificationEvent::Activate | NotificationEvent::Menu(PREFERENCES) => {
                action(Action::Preferences)
            }
            NotificationEvent::Import(path) => action(Action::Import(path)),
            NotificationEvent::Menu(RELOAD) => action(Action::ReloadAll),
            NotificationEvent::Menu(PAUSE) => {
                self.update_paused(|paused| !paused)?;
                action(Action::VisibilityChanged)
            }
            NotificationEvent::Menu(CONFIG) => edit_config().context("打开 config.toml 失败"),
            NotificationEvent::Menu(QUIT) => Ok(self.ui.quit()?),
            NotificationEvent::Menu(_) => Ok(()),
        }
    }
}

pub(crate) fn start(
    tray: Arc<Tray>,
    mode: Mode,
    window: Arc<Preferences>,
    reload_all: impl Fn() -> Result<()> + Send + 'static,
) -> Result<NotificationIcon> {
    let menu_state = tray.clone();
    let action = move |action| match action {
        Action::Preferences => Ok(window.open(Target::Home)?),
        Action::Import(path) => Ok(window.open(Target::Import(path))?),
        Action::ReloadAll => reload_all(),
        Action::VisibilityChanged => {
            window.refresh();
            Ok(())
        }
    };
    Ok(NotificationIcon::spawn(
        match mode {
            Mode::Installed => "NodeLane Island",
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            Mode::Demo => "NodeLane Island 演示",
        },
        move || menu(menu_state.paused(), mode),
        move |event| {
            if let Err(error) = tray.dispatch(event, &action) {
                tray.report(error);
            }
        },
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_keeps_separators_default_and_live_state() {
        let demo: Vec<_> = menu(true, Mode::Demo)
            .into_iter()
            .filter_map(|item| match item {
                NotificationMenuItem::Command { id, .. } => Some(id),
                NotificationMenuItem::Separator => None,
            })
            .collect();
        assert_eq!(demo, [PREFERENCES, RELOAD, PAUSE, QUIT]);
        for paused in [false, true] {
            let items = menu(paused, Mode::Installed);
            let rows: Vec<_> = items
                .iter()
                .map(|item| match item {
                    NotificationMenuItem::Separator => None,
                    NotificationMenuItem::Command {
                        id,
                        label,
                        checked,
                        default,
                    } => Some((*id, label.as_str(), *checked, *default)),
                })
                .collect();
            assert_eq!(
                rows,
                [
                    Some((PREFERENCES, "打开插件与偏好", false, true)),
                    None,
                    Some((RELOAD, "重载全部插件", false, false)),
                    Some((
                        PAUSE,
                        if paused {
                            "恢复显示"
                        } else {
                            "暂停显示"
                        },
                        false,
                        false
                    )),
                    None,
                    Some((CONFIG, "编辑 config.toml", false, false)),
                    None,
                    Some((QUIT, "退出 NodeLane Island", false, false)),
                ]
            );
        }
    }

    #[test]
    fn activation_and_default_command_keep_manual_hidden_until_explicit_resume() -> Result<()> {
        use std::cell::RefCell;
        island_win::run(
            island_win::Options {
                skip_global_hotkey: true,
                ..Default::default()
            },
            |ui| {
                let tray = Tray::new(ui.clone());
                let actions = RefCell::new(Vec::new());
                let dispatch = |action| {
                    actions.borrow_mut().push(action);
                    Ok(())
                };
                tray.dispatch(NotificationEvent::Menu(PAUSE), &dispatch)
                    .unwrap();
                for entry in [
                    NotificationEvent::Activate,
                    NotificationEvent::Menu(PREFERENCES),
                    NotificationEvent::Menu(RELOAD),
                ] {
                    tray.dispatch(entry, &dispatch).unwrap();
                    assert!(tray.paused());
                }
                assert_eq!(
                    actions.into_inner(),
                    [
                        Action::VisibilityChanged,
                        Action::Preferences,
                        Action::Preferences,
                        Action::ReloadAll
                    ]
                );
                tray.set_paused(false).unwrap();
                assert!(!tray.paused());
                ui.quit()?;
                Ok(|_| {})
            },
        )?;
        Ok(())
    }

    #[test]
    fn creating_config_preserves_existing_content() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("Island tray config {}", std::process::id()));
        let path = ensure_config(&dir)?;
        assert!(fs::read(&path)?.is_empty());
        let original = "# 用户注释\r\nauto_hide_dock = true\r\n";
        fs::write(&path, original)?;
        assert_eq!(fs::read_to_string(ensure_config(&dir)?)?, original);
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }
}
