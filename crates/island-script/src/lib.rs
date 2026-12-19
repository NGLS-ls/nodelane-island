//! Headless host for trusted Island plugins. Discovery and lifecycle management run off
//! the UI thread. The UI routes Stage events, waits for output, and consumes snapshots.

mod clock;
mod crash;
mod diagnostics;
mod discovery;
mod fs_retry;
mod host;
mod http;
mod mailbox;
pub mod managed;
mod native;
mod notifications;
pub mod package;
mod prefs;
mod publication;
pub mod publisher;
mod pump;
mod secrets;
mod shadow;
mod subscriptions;
mod supervisor;
mod ui;
mod watch;
mod watchdog;

pub use diagnostics::{
    ConfigDiagnostic, DiagnosticsSnapshot, DiagnosticsSubscription, GlobalPreferences, LogLevel,
    PluginDiagnostics, PluginLogEntry, UndoNotice,
};
pub use discovery::{
    Discovery, DiscoveryError, OverrideDiagnostic, PluginSpec, RejectedEntry, discover,
    dock_position_to_toml, same_toml, setting_from_toml, setting_to_toml, validate_local_plugin,
    dock_position_to_toml, monitor_policy_to_toml, same_toml, setting_from_toml, setting_to_toml,
};
pub use host::{
    HostAction, HostError, PluginEvent, PluginHost, PluginRouter, SettingsUpdate, UnloadResult,
};
pub use island_core::prefs::window::Activity as ActivityStatus;
pub use mailbox::{diagnostic_banner, host_alert, host_banner, preview_alert};
pub use native::{GenerationState, ISLAND_API, IslandApi};
pub use prefs::{
    PendingPreview, PreferenceDraft, PrefsCapabilities, PrefsSession, PrefsSessionId, PrefsUpdate,
    PreviewJob, Removal,
};
pub use secrets::{CredentialError, Credentials};
pub use supervisor::{RuntimePaths, Supervisor};
pub use ui::decode_image;

use mlua::{Lua, LuaOptions, StdLib};

/// Creates a VM on the calling thread with all LuaJIT libraries, including FFI.
///
/// # Safety
/// Only run trusted code that upholds Rust's memory safety, including any native modules it loads.
pub unsafe fn trusted_vm() -> Lua {
    // SAFETY: The caller takes responsibility for code loaded into this VM.
    unsafe { Lua::unsafe_new_with(StdLib::ALL, LuaOptions::default()) }
}

/// Returns the version reported by the linked LuaJIT DLL.
pub fn verify_runtime() -> mlua::Result<String> {
    // SAFETY: The VM only reads LuaJIT's built-in version string on this thread.
    unsafe { trusted_vm() }.load("return jit.version").eval()
}
