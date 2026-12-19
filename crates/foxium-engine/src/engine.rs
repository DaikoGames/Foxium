//! Servo behind a small facade: one window, one page, input, painting.
//!
//! Milestone M0. Tabs, isolation and extension hooks come later.

use std::cell::RefCell;
use std::rc::Rc;

use euclid::Scale;
use servo::{
    DevicePoint, InputEvent, Opts, RenderingContext, Servo, ServoBuilder, WebView, WebViewBuilder,
    WebViewDelegate, WheelDelta, WheelEvent, WheelMode, WindowRenderingContext,
};
use url::Url;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::Window;

use crate::EngineConfig;

/// Default window size in logical pixels.
const DEFAULT_WIDTH: f64 = 1280.0;
const DEFAULT_HEIGHT: f64 = 800.0;

/// Tells the application loop that Servo has work to do.
#[derive(Debug)]
pub struct WakerEvent;

/// Wakes the event loop when the engine needs to run.
#[derive(Clone)]
pub struct Waker(EventLoopProxy<WakerEvent>);

impl Waker {
    pub fn new(proxy: EventLoopProxy<WakerEvent>) -> Self {
        Self(proxy)
    }
}

impl servo::EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        if let Err(error) = self.0.send_event(WakerEvent) {
            tracing::warn!(?error, "cannot wake the event loop");
        }
    }
}

/// A scroll step from a mouse wheel or touchpad.
#[derive(Debug, Clone, Copy)]
pub enum Scroll {
    /// Scroll by lines, as a mouse wheel does.
    Lines(f64, f64),
    /// Scroll by device pixels, as a touchpad does.
    Pixels(f64, f64),
}

/// What went wrong while starting the engine.
#[derive(Debug)]
pub enum EngineError {
    Window(String),
    Surface(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(message) => write!(formatter, "cannot create the window: {message}"),
            Self::Surface(message) => {
                write!(formatter, "cannot create the drawing surface: {message}")
            }
        }
    }
}

impl std::error::Error for EngineError {}

/// The engine: the window, the renderer and the page shown in it.
pub struct Engine {
    window: Window,
    servo: Servo,
    rendering_context: Rc<WindowRenderingContext>,
    webview: RefCell<Option<WebView>>,
}

impl WebViewDelegate for Engine {
    fn notify_new_frame_ready(&self, _webview: WebView) {
        self.window.request_redraw();
    }
}

impl Engine {
    /// Starts the engine and loads `url` in a new window.
    pub fn create(
        active: &ActiveEventLoop,
        waker: Waker,
        url: Url,
        title: &str,
        config: &EngineConfig,
    ) -> Result<Rc<Self>, EngineError> {
        // The network stack needs a TLS provider before the first request.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let size = LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT);
        let attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(size);
        let window = active
            .create_window(attributes)
            .map_err(|error| EngineError::Window(error.to_string()))?;

        let display_handle = active
            .display_handle()
            .map_err(|error| EngineError::Surface(error.to_string()))?;
        let window_handle = window
            .window_handle()
            .map_err(|error| EngineError::Surface(error.to_string()))?;

        let rendering_context = Rc::new(
            WindowRenderingContext::new(display_handle, window_handle, window.inner_size())
                .map_err(|error| EngineError::Surface(format!("{error:?}")))?,
        );
        let _ = rendering_context.make_current();

        // Give the engine its own storage directory. Without this Servo uses a
        // temporary directory that it deletes on exit, and its storage thread
        // cannot open `clientstorage/<profile>/reg.sqlite`.
        //
        // `multiprocess` and `sandbox` stay at their Servo defaults (both off)
        // until milestone M1. See docs/ARCHITECTURE_V2.md §4 and decision D7.
        let mut opts = Opts::default();
        opts.config_dir = Some(config.servo_config_dir().to_path_buf());
        tracing::info!(
            config_dir = %config.servo_config_dir().display(),
            "engine storage directory"
        );

        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(crate::platform_preferences())
            .event_loop_waker(Box::new(waker))
            .build();

        let engine = Rc::new(Self {
            window,
            servo,
            rendering_context,
            webview: RefCell::new(None),
        });

        let scale = Scale::new(engine.window.scale_factor() as f32);
        let webview = WebViewBuilder::new(&engine.servo, engine.rendering_context.clone())
            .url(url)
            .hidpi_scale_factor(scale)
            .delegate(engine.clone())
            .build();
        *engine.webview.borrow_mut() = Some(webview);

        Ok(engine)
    }

    /// The platform window. The shell uses it for titles and redraw requests.
    pub fn window(&self) -> &Window {
        &self.window
    }

    /// Lets the engine run pending work. Call it after each event.
    pub fn spin(&self) {
        self.servo.spin_event_loop();
    }

    /// Paints the page and shows it.
    pub fn redraw(&self) {
        if let Some(webview) = self.webview.borrow().as_ref() {
            webview.paint();
        }
        self.rendering_context.present();
    }

    /// Tells the engine that the window changed size.
    pub fn resize(&self, size: PhysicalSize<u32>) {
        if let Some(webview) = self.webview.borrow().as_ref() {
            webview.resize(size);
        }
    }

    /// Sends a scroll step to the page.
    pub fn scroll(&self, scroll: Scroll) {
        let (x, y, mode) = match scroll {
            Scroll::Lines(x, y) => (x * 76.0, y * 76.0, WheelMode::DeltaLine),
            Scroll::Pixels(x, y) => (x, y, WheelMode::DeltaPixel),
        };

        if let Some(webview) = self.webview.borrow().as_ref() {
            webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                WheelDelta {
                    x,
                    y,
                    z: 0.0,
                    mode,
                },
                DevicePoint::default().into(),
            )));
        }
    }

    /// Loads `url` in the current page.
    pub fn load(&self, url: Url) {
        if let Some(webview) = self.webview.borrow().as_ref() {
            webview.load(url);
        }
    }
}
