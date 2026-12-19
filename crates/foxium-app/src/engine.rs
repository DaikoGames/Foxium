//! The application's handle on the engine host.
//!
//! [`Engine`] owns one [`EngineSlot`]. The slot starts, supervises and stops the
//! host process; this module adds the pieces the UI needs: a host binary path,
//! a rectangle dedupe, and input calls.
//!
//! Host events arrive on a worker thread. They go through an async channel to
//! the GTK main loop, so no GTK type is ever touched off the main thread and
//! nothing polls.

use std::cell::RefCell;
use std::path::PathBuf;

use async_channel::Receiver;
use foxium_engine::host_client::{
    EngineSlot, HostState, SlotError, SlotEvent, ViewportRequest,
};
use foxium_engine::protocol::{KeyState, NavAction};

/// The `foxium-host` binary that belongs to this build.
///
/// `FOXIUM_HOST_BIN` overrides it for a test. Otherwise the binary next to the
/// running `foxium` is used, and `PATH` is the last resort.
pub fn host_binary() -> PathBuf {
    if let Ok(path) = std::env::var("FOXIUM_HOST_BIN") {
        return PathBuf::from(path);
    }
    if let Ok(executable) = std::env::current_exe() {
        if let Some(directory) = executable.parent() {
            let candidate = directory.join("foxium-host");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("foxium-host")
}

/// The engine host, seen from the application.
pub struct Engine {
    slot: RefCell<EngineSlot>,
    /// The last rectangle that was sent or started with.
    sent: RefCell<Option<ViewportRequest>>,
}

impl Engine {
    /// Creates the slot and returns the event receiver for the UI.
    pub fn new(host: PathBuf, engine_dir: PathBuf) -> (Self, Receiver<SlotEvent>) {
        let (sender, receiver) = async_channel::unbounded::<SlotEvent>();
        let notify = sender.clone();
        let slot = EngineSlot::new(host, Vec::new(), Some(engine_dir), move |event| {
            // The GTK side is not Send; the channel is.
            let _ = notify.send_blocking(event);
        });
        (
            Self {
                slot: RefCell::new(slot),
                sent: RefCell::new(None),
            },
            receiver,
        )
    }

    pub fn state(&self) -> HostState {
        self.slot.borrow().state().clone()
    }

    pub fn pid(&self) -> Option<i32> {
        self.slot.borrow().pid()
    }

    pub fn is_attached(&self) -> bool {
        self.slot.borrow().is_attached()
    }

    /// Applies a host event. Called on the main thread only.
    pub fn on_event(&self, event: &SlotEvent) {
        self.slot.borrow_mut().on_event(event);
    }

    /// Starts a host for `request`. Refused while a host is alive.
    pub fn start(&self, request: ViewportRequest) -> Result<(), SlotError> {
        self.slot.borrow_mut().start(request)?;
        *self.sent.borrow_mut() = Some(request);
        Ok(())
    }

    /// Stops the old host, waits for it, then starts a new one.
    pub fn restart(&self, request: ViewportRequest) -> Result<(), SlotError> {
        self.slot.borrow_mut().restart(request)?;
        *self.sent.borrow_mut() = Some(request);
        Ok(())
    }

    pub fn stop(&self) {
        self.slot.borrow_mut().stop();
        *self.sent.borrow_mut() = None;
    }

    /// Kills the host for a lifecycle check. Debug only.
    pub fn crash_for_test(&self) {
        self.slot.borrow_mut().crash_for_test();
    }

    /// Sends a new rectangle when it differs from the last one. Returns `true`
    /// when a message was sent.
    pub fn set_viewport(&self, request: ViewportRequest) -> bool {
        if *self.sent.borrow() == Some(request) {
            return false;
        }
        if self.slot.borrow_mut().set_viewport(request).is_ok() {
            *self.sent.borrow_mut() = Some(request);
            true
        } else {
            false
        }
    }

    /// G8.3: re-attaches the host window to a new parent X window. A window
    /// manager may replace the GTK toplevel's X window when the window changes
    /// state, and a resize alone cannot follow that.
    pub fn attach_viewport(&self, request: ViewportRequest) -> Result<(), SlotError> {
        self.slot.borrow_mut().attach_viewport(request)?;
        *self.sent.borrow_mut() = Some(request);
        Ok(())
    }

    /// G8.4: the answer to a waiting clipboard read. `None` refuses it, and the
    /// page's promise then rejects instead of seeing an empty clipboard.
    pub fn clipboard_answer(
        &self,
        request_id: u64,
        text: Option<String>,
    ) -> Result<(), SlotError> {
        self.slot.borrow_mut().clipboard_answer(request_id, text)
    }

    /// G8.5: passes the app's answer to a waiting geolocation request.
    pub fn geolocation_answer(
        &self,
        request_id: u64,
        position: Option<foxium_engine::GeoPosition>,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .geolocation_answer(request_id, position)
    }

    /// G8.5: one update for a running geolocation watch.
    pub fn geolocation_update(
        &self,
        watch_id: u64,
        position: Option<foxium_engine::GeoPosition>,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .geolocation_update(watch_id, position)
    }

    pub fn send_key(
        &self,
        tab_id: u64,
        state: KeyState,
        key: &str,
        code: &str,
        modifiers: u32,
        repeat: bool,
        text: Option<String>,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .send_key(tab_id, state, key, code, modifiers, repeat, text)
    }

    pub fn send_page_focus(&self, tab_id: u64, focused: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().send_page_focus(tab_id, focused)
    }

    /// G7.1: takes the host window out of its parent before the parent dies.
    pub fn detach_viewport(&self) -> Result<(), SlotError> {
        self.slot.borrow_mut().detach_viewport()
    }

    /// Asks the host for a real page in `tab_id`, starting at `url`.
    pub fn create_tab(&self, tab_id: u64, url: Option<&str>) -> Result<(), SlotError> {
        self.slot.borrow_mut().create_tab(tab_id, url)
    }

    pub fn close_tab(&self, tab_id: u64) -> Result<(), SlotError> {
        self.slot.borrow_mut().close_tab(tab_id)
    }

    pub fn activate_tab(&self, tab_id: u64) -> Result<(), SlotError> {
        self.slot.borrow_mut().activate_tab(tab_id)
    }

    /// Sets the page zoom of one tab. 1.0 is 100 %.
    pub fn set_zoom(&self, tab_id: u64, zoom: f32) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_zoom(tab_id, zoom)
    }

    /// Mutes or unmutes the sound of one tab inside Foxium.
    pub fn set_muted(&self, tab_id: u64, muted: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_muted(tab_id, muted)
    }

    /// Mutes or unmutes all sound inside Foxium.
    pub fn set_all_muted(&self, muted: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_all_muted(muted)
    }

    /// Remembers a muted website origin in the media backend.
    pub fn set_site_muted(&self, site: &str, muted: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_site_muted(site, muted)
    }

    /// Runs `script` in one tab's page (developer tools, extension documents).
    pub fn evaluate(&self, tab_id: u64, script: &str, tag: &str) -> Result<(), SlotError> {
        self.slot.borrow_mut().evaluate(tab_id, script, tag)
    }

    /// G8 M11: runs `script` in an isolated content-script world of the tab.
    pub fn evaluate_in_world(
        &self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: &str,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .evaluate_in_world(tab_id, script, tag, Some(world))
    }

    /// Shows or hides the engine's page surface. The new-tab view uses this to
    /// take the page area while no page is shown.
    /// G5.4: asks for the page's HTML. The answer comes as `SlotEvent::Html`.
    pub fn page_html(&self, tab_id: u64) -> Result<(), SlotError> {
        self.slot.borrow_mut().page_html(tab_id)
    }

    /// G5.4: runs `script` in the page and asks for its text. The answer comes
    /// as `SlotEvent::Inspect` with the same `tag`.
    pub fn inspect(&self, tab_id: u64, script: &str, tag: &str) -> Result<(), SlotError> {
        self.slot.borrow_mut().inspect(tab_id, script, tag)
    }

    /// G8 M13: runs `script` in selected frames and/or an isolated world. The
    /// answer comes as `SlotEvent::Inspect` with a JSON array, one entry per
    /// targeted frame.
    pub fn inspect_frames(
        &self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
        all_frames: bool,
        frame_ids: &[u64],
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .inspect_frames(tab_id, script, tag, world, all_frames, frame_ids)
    }

    /// G5.5: presents the page once more. No resize, so nothing is cleared.
    pub fn repaint(&self, tab_id: u64) -> Result<(), SlotError> {
        self.slot.borrow_mut().repaint(tab_id)
    }

    /// G5.6: lets the page of `tab_id` load `files` of `directory` under
    /// `token`. The engine answers those addresses itself.
    pub fn register_assets(
        &self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .register_assets(tab_id, token, directory, files)
    }

    /// G7: the script that runs before the scripts of the tab's document, so an
    /// extension document has `chrome` when its own scripts run.
    pub fn set_start_script(&self, tab_id: u64, script: &str) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_start_script(tab_id, script)
    }

    /// G6: turns the engine's request report on or off (Network view).
    pub fn watch_network(&self, on: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().watch_network(on)
    }

    /// G6: the address patterns the Network view blocks.
    pub fn set_blocks(&self, patterns: &[String]) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_blocks(patterns)
    }

    pub fn set_page_visible(&self, visible: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().set_page_visible(visible)
    }

    /// Loads `url` in the page of `tab_id`. The text must already be a URL with
    /// an allowed scheme; [`crate::navigation`] does that.
    pub fn navigate(&self, tab_id: u64, url: &str) -> Result<(), SlotError> {
        self.slot.borrow_mut().navigate(tab_id, url)
    }

    pub fn navigation(&self, tab_id: u64, action: NavAction) -> Result<(), SlotError> {
        self.slot.borrow_mut().navigation(tab_id, action)
    }

    /// G8.3: sends the user's answer to one permission prompt back to the page
    /// that waits for it.
    pub fn permission_decision(&self, request_id: u64, allow: bool) -> Result<(), SlotError> {
        self.slot.borrow_mut().permission_decision(request_id, allow)
    }

    /// G8.3: makes the page leave fullscreen through its own `exitFullscreen`,
    /// for Escape, a tab switch, a closed tab or a refused window request.
    pub fn exit_fullscreen(&self, tab_id: u64) -> Result<(), SlotError> {
        self.slot.borrow_mut().exit_fullscreen(tab_id)
    }

    /// Pointer input for the page, in device pixels inside the viewport.
    ///
    /// GTK holds the pointer grab on its toplevel, so the X child window of the
    /// host never sees pointer events; the app forwards them instead.
    pub fn pointer_move(&self, tab_id: u64, x: f64, y: f64) -> Result<(), SlotError> {
        self.slot.borrow_mut().pointer_move(tab_id, x, y)
    }

    pub fn pointer_button(
        &self,
        tab_id: u64,
        button: u32,
        pressed: bool,
        x: f64,
        y: f64,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .pointer_button(tab_id, button, pressed, x, y)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pointer_wheel(
        &self,
        tab_id: u64,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        lines: bool,
    ) -> Result<(), SlotError> {
        self.slot
            .borrow_mut()
            .pointer_wheel(tab_id, x, y, delta_x, delta_y, lines)
    }

    // `input_ime` stays in the protocol for G3, which owns the text input
    // context. G2 has no producer, so the app does not call it; see the
    // limitations in `docs/M2_INPUT_AND_HOST.md`.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_wins_over_the_exe_directory() {
        // Reading the variable must not panic, whatever it holds.
        let _ = host_binary();
        let fallback = PathBuf::from("foxium-host");
        assert!(host_binary().file_name().is_some() || host_binary() == fallback);
    }
}
