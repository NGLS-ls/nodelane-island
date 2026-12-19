mod app;
mod close_buttons;
#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
mod cluster_spike;
mod foreground;
mod hook;
mod keyboard;
mod mailbox;
mod monitor;
pub mod named_objects;
mod native;
mod notification_icon;
pub mod preferences;
#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
mod probe;
mod region;
pub mod registry;
mod render;
#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
mod spike;
mod taskbar;
mod top_bar;

pub use app::run;
pub use keyboard::HotkeyStatus;
pub use mailbox::InputSender;
pub use native::attached_monitors;
pub use notification_icon::{
    NotificationActivation, NotificationEvent, NotificationIcon, NotificationMenuItem,
    launch_and_wait_ready, open_path, open_text_file,
};
#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
pub use {
    cluster_spike::cluster_spike,
    probe::{DesktopProbe, Sample, export_frames, process_cpu},
    spike::{hit_test_spike, spike_backdrop},
};

use island_core::activity::{ActivityId, Presentation};

#[derive(Default)]
pub struct Options<'a> {
    pub stats: bool,
    /// Plugin self-tests run the ordinary host without claiming a desktop-wide shortcut.
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub skip_global_hotkey: bool,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub probe: Option<&'a mut dyn DesktopProbe>,
    /// Receives coalesced Activity Presentation changes on the UI thread.
    pub presentations: Option<&'a mut dyn FnMut(ActivityId, Option<Presentation>)>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Check(&'static str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayCounts {
    pub presents: u64,
    pub refreshes: u64,
    pub misses: u64,
    pub skipped: u64,
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub frame: u64,
    pub interval_ms: f32,
    pub fps: f32,
    pub dropped: u64,
    pub displayed: Option<DisplayCounts>,
}

pub struct Pixels {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}
