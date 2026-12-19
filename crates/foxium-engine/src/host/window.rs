//! X11 plumbing for the engine host window.
//!
//! The host creates one undecorated winit window and reparents it into the GTK
//! toplevel that the application owns. Painting is not done here: winit maps
//! the window and the engine paints into it (G3). G2 only proves that the
//! window attaches, moves, resizes and detaches, and that X errors are turned
//! into protocol errors instead of aborts.
//!
//! Every X request that can fail on bad input is followed by `XSync` and a
//! check of the recorded error, so a bogus `parent_xid` from the app cannot
//! take the host down.

use std::ffi::c_int;
use std::sync::atomic::{AtomicI32, Ordering};

use x11_dl::xfixes::Xlib as Xfixes;
use x11_dl::xlib::{Display, Window, XErrorEvent, XWindowAttributes, Xlib};

/// Error code of the last failed request, 0 for none.
static LAST_ERROR: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn record_error(_display: *mut Display, event: *mut XErrorEvent) -> c_int {
    if !event.is_null() {
        LAST_ERROR.store(unsafe { (*event).error_code as c_int }, Ordering::SeqCst);
    }
    // Never abort: the caller turns the code into a protocol error.
    0
}

/// One X connection that owns the host window.
pub struct HostWindow {
    xlib: Xlib,
    xfixes: Option<Xfixes>,
    display: *mut Display,
    xid: u64,
    root: u64,
    attached: bool,
}

// The window lives on the winit thread only. This is here so the type can be
// stored in the application struct without a marker fight.
unsafe impl Send for HostWindow {}

impl HostWindow {
    /// Opens its own X connection. Returns `None` when no display is reachable.
    pub fn open(xid: u64) -> Result<Self, String> {
        let xlib = Xlib::open().map_err(|error| format!("libX11: {error}"))?;
        let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if display.is_null() {
            return Err("cannot open the X display".into());
        }
        unsafe {
            (xlib.XSetErrorHandler)(Some(record_error));
        }
        let root = unsafe { (xlib.XDefaultRootWindow)(display) };
        Ok(Self {
            xlib,
            xfixes: Xfixes::open().ok(),
            display,
            xid,
            root,
            attached: false,
        })
    }

    pub fn xid(&self) -> u64 {
        self.xid
    }

    pub fn is_attached(&self) -> bool {
        self.attached
    }

    /// Reparents the window into `parent`, sets its rectangle and shows it.
    pub fn attach(
        &mut self,
        parent: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        background: u32,
    ) -> Result<(), String> {
        if parent == 0 {
            return Err("parent xid is 0".into());
        }
        if parent == self.xid {
            return Err("cannot reparent the window into itself".into());
        }
        if parent == self.root {
            return Err("the root window is not a page parent".into());
        }
        if !self.exists(parent) {
            return Err(format!("parent window {parent:#x} does not exist"));
        }

        unsafe {
            (self.xlib.XReparentWindow)(
                self.display,
                self.xid as Window,
                parent as Window,
                x,
                y,
            );
            (self.xlib.XMoveResizeWindow)(
                self.display,
                self.xid as Window,
                x,
                y,
                width,
                height,
            );
            (self.xlib.XSetWindowBackground)(self.display, self.xid as Window, background.into());
            (self.xlib.XClearWindow)(self.display, self.xid as Window);
            (self.xlib.XMapRaised)(self.display, self.xid as Window);
            (self.xlib.XSync)(self.display, 0);
        }
        self.check("attach")?;
        self.attached = true;
        self.clear_input_shape();
        Ok(())
    }

    /// Makes the window transparent to input with an empty XFixes input shape.
    ///
    /// GTK holds the pointer grab on its toplevel and delivers pointer events
    /// to its own widgets, so a child window that takes input would never see
    /// a click. With an empty input region every event goes to GTK, which hands
    /// it to the page box; the app then forwards it over IPC.
    fn clear_input_shape(&mut self) {
        let Some(xfixes) = self.xfixes.as_ref() else {
            tracing::warn!("XFixes is not available: the page cannot take input");
            return;
        };
        const SHAPE_INPUT: std::ffi::c_int = 2;
        unsafe {
            let region = (xfixes.XFixesCreateRegion)(self.display, std::ptr::null_mut(), 0);
            if region == 0 {
                tracing::warn!("cannot create an empty input region");
                return;
            }
            (xfixes.XFixesSetWindowShapeRegion)(
                self.display,
                self.xid as Window,
                SHAPE_INPUT,
                0,
                0,
                region,
            );
            (xfixes.XFixesDestroyRegion)(self.display, region);
            (self.xlib.XSync)(self.display, 0);
        }
        if let Err(message) = self.check("input shape") {
            tracing::warn!(%message, "cannot make the page window input-transparent");
        }
    }

    /// Maps or unmaps the window, without detaching it.
    ///
    /// G4 shows the Foxium new-tab view in the page area. The engine window
    /// stays where it is and keeps its pages; it is simply not on screen, so
    /// the GTK view below it becomes visible. Mapping it again puts the page
    /// back exactly as it was.
    pub fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        if !self.attached {
            return Err("no viewport is attached".into());
        }
        unsafe {
            if visible {
                (self.xlib.XMapRaised)(self.display, self.xid as Window);
            } else {
                (self.xlib.XUnmapWindow)(self.display, self.xid as Window);
            }
            (self.xlib.XSync)(self.display, 0);
        }
        self.check(if visible { "map" } else { "unmap" })
    }

    /// Moves and resizes an attached window.
    ///
    /// The window is not cleared here. Clearing paints the whole area in the
    /// background colour, so a resize that arrives sixty times per second
    /// flashed black sixty times and stayed black until Servo produced the next
    /// frame. The background colour is set once, when the window is attached;
    /// after a resize the newly exposed strip keeps its previous pixels for the
    /// one frame it takes Servo to paint the new size.
    pub fn resize(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        background: u32,
    ) -> Result<(), String> {
        if !self.attached {
            return Err("no viewport is attached".into());
        }
        unsafe {
            (self.xlib.XSetWindowBackground)(self.display, self.xid as Window, background.into());
            (self.xlib.XMoveResizeWindow)(
                self.display,
                self.xid as Window,
                x,
                y,
                width,
                height,
            );
            (self.xlib.XSync)(self.display, 0);
        }
        self.check("resize")
    }

    /// Takes the window out of the page and hides it.
    pub fn detach(&mut self) -> Result<(), String> {
        if !self.attached {
            return Ok(());
        }
        unsafe {
            (self.xlib.XUnmapWindow)(self.display, self.xid as Window);
            (self.xlib.XReparentWindow)(
                self.display,
                self.xid as Window,
                self.root as Window,
                0,
                0,
            );
            (self.xlib.XSync)(self.display, 0);
        }
        self.attached = false;
        self.check("detach")
    }

    /// Closes the X connection. X destroys every window of this client, so no
    /// child window outlives the host.
    pub fn close(&mut self) {
        if self.display.is_null() {
            return;
        }
        unsafe {
            if self.attached {
                (self.xlib.XUnmapWindow)(self.display, self.xid as Window);
            }
            (self.xlib.XCloseDisplay)(self.display);
        }
        self.display = std::ptr::null_mut();
        self.attached = false;
    }

    fn exists(&self, window: u64) -> bool {
        LAST_ERROR.store(0, Ordering::SeqCst);
        // X11 fills every field; no Rust-side default exists for this C struct.
        let mut attributes: XWindowAttributes = unsafe { std::mem::zeroed() };
        let found = unsafe {
            (self.xlib.XGetWindowAttributes)(
                self.display,
                window as Window,
                &mut attributes as *mut XWindowAttributes,
            )
        };
        unsafe {
            (self.xlib.XSync)(self.display, 0);
        }
        found != 0 && LAST_ERROR.load(Ordering::SeqCst) == 0
    }

    fn check(&self, operation: &str) -> Result<(), String> {
        match LAST_ERROR.swap(0, Ordering::SeqCst) {
            0 => Ok(()),
            code => Err(format!("X error {code} during {operation}")),
        }
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        self.close();
    }
}

/// True when the process has an X display to open. Used to fail fast with a
/// clear message instead of a null display later.
pub fn display_available() -> bool {
    match Xlib::open() {
        Ok(xlib) => {
            let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
            if display.is_null() {
                return false;
            }
            unsafe {
                (xlib.XCloseDisplay)(display);
            }
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_parent_is_refused_before_any_x_request() {
        // No display is opened here: `attach` rejects 0 and the root first.
        let mut window = HostWindow {
            xlib: Xlib::open().expect("libX11"),
            xfixes: None,
            display: std::ptr::null_mut(),
            xid: 7,
            root: 0x42,
            attached: false,
        };
        assert!(window.attach(0, 0, 0, 10, 10, 0).is_err());
        assert!(window.attach(7, 0, 0, 10, 10, 0).is_err());
        assert!(window.attach(0x42, 0, 0, 10, 10, 0).is_err());
        assert!(!window.is_attached());
    }
}
