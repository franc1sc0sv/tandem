//! Tandem UI (Tauri 2).
//!
//! - [`session`]: the live connection to `tandemd` that feeds the main scene.
//! - [`status`]: what the window shows of the agent, requested from `tandemd` over the local IPC.
//! - [`shortcuts`]: the global shortcuts, their canonical form and `ui.toml`.
//! - [`tray`]: the menu bar / tray icon menu and the mini scene.
//! - [`launch_agent`]: the macOS LaunchAgent that starts `tandemd` at login.
//! - [`setup`]: the first launch on macOS (permissions guide).
//! - [`update`]: updating both machines (versions, plan and "Update automatically").
//! - [`single_instance`]: one UI per user; a second launch shows the first one's window.
//! - [`wake`]: notices the machine waking up, to refresh the session (T-371).
//! - `app` (feature `app`): the Tauri app and its commands.

pub mod admin_service;
pub mod files;
pub mod launch_agent;
pub mod session;
pub mod setup;
pub mod shortcuts;
pub mod single_instance;
pub mod status;
pub mod tray;
pub mod tunnels;
pub mod update;
pub mod wake;

#[cfg(feature = "app")]
pub mod app;
#[cfg(feature = "app")]
pub mod updater;

#[cfg(test)]
mod tests {
    #[test]
    fn the_bundle_never_shows_its_processes_in_the_dock_by_itself() {
        // `tandemd` runs from the bundle and reads this Info.plist: without `LSUIElement` it
        // checked in as a second "Tandem" in the Dock. The UI makes itself a regular app.
        let plist = include_str!("../Info.plist");
        let compact: String = plist.split_whitespace().collect();
        assert!(compact.contains("<key>LSUIElement</key><true/>"), "{plist}");
    }
}
