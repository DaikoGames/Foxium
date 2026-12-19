//! Spike: GTK4 toplevel with a Servo page in a reparented child window.
//!
//! Two roles in one binary:
//!
//! - default: the GTK4 application. Owns the toplevel, draws chrome, spawns the
//!   engine host, sends the page rectangle on stdin.
//! - `--engine-host <parent_xid> <x> <y> <w> <h> <scale>`: creates a winit window,
//!   reparents it into the GTK toplevel, renders a Servo page into it.
//!
//! This is an experiment. It is not part of the Foxium workspace.

use std::cell::{Cell, RefCell};
use std::io::{BufRead, Write};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;

use euclid::Scale;
use gtk4::prelude::*;
use servo::{
    Opts, RenderingContext, Servo, ServoBuilder, WebView, WebViewBuilder, WebViewDelegate,
    WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

/// Page that proves it did not reload: a tick counter and the viewport size.
const PAGE: &str = "data:text/html,<body%20style='margin:0;background:%23101318;color:%23e8e8ee;font:20px%20sans-serif'><h1%20style='margin:24px'>Foxium%20spike</h1><p%20id='s'%20style='margin:24px'></p><script>var%20n=0;setInterval(function(){n++;document.getElementById('s').textContent='ticks%20'+n+'%20%20viewport%20'+innerWidth+'x'+innerHeight;},100);</script></body>";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--engine-host") {
        engine_host(&args[2..]);
    } else {
        application();
    }
}

// ---------------------------------------------------------------- application

fn application() {
    let app = gtk4::Application::builder()
        .application_id("org.foxium.spike")
        .build();
    app.connect_activate(build_ui);
    app.run();
}

/// Content rectangle in device pixels, or `None` while the layout is not ready.
fn content_rect(
    window: &gtk4::ApplicationWindow,
    content: &gtk4::Box,
) -> Option<(i32, i32, i32, i32, f32)> {
    let rect = content.compute_bounds(window)?;
    let scale = window.scale_factor() as f32;
    let x = (rect.x() * scale).round() as i32;
    let y = (rect.y() * scale).round() as i32;
    let width = (rect.width() * scale).round() as i32;
    let height = (rect.height() * scale).round() as i32;
    if width < 2 || height < 2 {
        return None;
    }
    Some((x, y, width, height, scale))
}

fn build_ui(app: &gtk4::Application) {
    let window = gtk4::ApplicationWindow::builder()
        .application(app)
        .title("Foxium spike")
        .default_width(1100)
        .default_height(760)
        .build();

    let header = gtk4::HeaderBar::new();
    let title = gtk4::Label::new(Some("Foxium"));
    header.set_title_widget(Some(&title));
    let back = gtk4::Button::with_label("Back");
    let forward = gtk4::Button::with_label("Forward");
    let reload = gtk4::Button::with_label("Reload");
    let restart = gtk4::Button::with_label("Restart engine host");
    let kill = gtk4::Button::with_label("Kill engine host");
    header.pack_start(&back);
    header.pack_start(&forward);
    header.pack_start(&reload);
    header.pack_end(&kill);
    header.pack_end(&restart);
    window.set_titlebar(Some(&header));

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    content.set_vexpand(true);
    content.set_hexpand(true);
    content.add_css_class("page-area");
    window.set_child(Some(&content));

    if let Some(display) = gtk4::gdk::Display::default() {
        let provider = gtk4::CssProvider::new();
        provider.load_from_data(".page-area { background: #101014; }");
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let child: Rc<RefCell<Option<Child>>> = Rc::new(RefCell::new(None));
    let pid = Rc::new(Cell::new(0i32));
    let spawned = Rc::new(Cell::new(false));
    let last = Rc::new(Cell::new((0i32, 0i32, 0i32, 0i32, 0.0f32)));
    // The X11 focus stays on the GTK toplevel (the window manager forces it), so
    // keys are forwarded to the page while it has the focus.
    let page_focused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    {
        let page_focused = page_focused.clone();
        let click = gtk4::GestureClick::new();
        click.connect_pressed(move |_, _, _, _| {
            page_focused.store(false, std::sync::atomic::Ordering::Relaxed);
        });
        header.add_controller(click);
    }

    // Spawn the engine host once, when the content area has a real size.
    let ensure_host = {
        let child = child.clone();
        let pid = pid.clone();
        let spawned = spawned.clone();
        let content = content.clone();
        let title = title.clone();
        let page_focused = page_focused.clone();
        Rc::new(move |window: &gtk4::ApplicationWindow| {
            if spawned.get() {
                return;
            }
            let Some((x, y, width, height, scale)) = content_rect(window, &content) else {
                return;
            };
            let Some(surface) = window.surface() else {
                title.set_text("no surface");
                return;
            };
            let Ok(x11) = surface.downcast::<gdk4_x11::X11Surface>() else {
                title.set_text("not X11");
                return;
            };
            let xid = x11.xid();

            let exe = std::env::current_exe().expect("current exe");
            let mut command = Command::new(exe);
            command
                .args([
                    "--engine-host",
                    &xid.to_string(),
                    &x.to_string(),
                    &y.to_string(),
                    &width.to_string(),
                    &height.to_string(),
                    &scale.to_string(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            match command.spawn() {
                Ok(mut spawned_child) => {
                    pid.set(spawned_child.id() as i32);
                    spawned.set(true);
                    // The host reports "FOCUS" when the page is clicked.
                    if let Some(stdout) = spawned_child.stdout.take() {
                        let page_focused = page_focused.clone();
                        std::thread::spawn(move || {
                            use std::io::BufRead;
                            for line in std::io::BufReader::new(stdout)
                                .lines()
                                .map_while(Result::ok)
                            {
                                if line.trim() == "FOCUS" {
                                    page_focused
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                        });
                    }
                    eprintln!(
                        "spike: engine host pid {} parent xid {xid} rect {x},{y} {width}x{height} scale {scale}",
                        spawned_child.id()
                    );
                    *child.borrow_mut() = Some(spawned_child);
                    title.set_text("Foxium");
                }
                Err(error) => {
                    title.set_text(&format!("spawn failed: {error}"));
                }
            }
        })
    };

    {
        let ensure_host = ensure_host.clone();
        window.connect_map(move |window| ensure_host(window));
    }

    // Send the page rectangle whenever it changes; watch for a dead host.
    {
        let child = child.clone();
        let last = last.clone();
        let content = content.clone();
        let title = title.clone();
        let ensure_host = ensure_host.clone();
        window.add_tick_callback(move |window, _clock| {
            ensure_host(window);

            if let Some(geometry) = content_rect(window, &content) {
                if geometry != last.get() {
                    last.set(geometry);
                    if let Some(spawned) = child.borrow_mut().as_mut() {
                        if let Some(stdin) = spawned.stdin.as_mut() {
                            let _ = writeln!(
                                stdin,
                                "{} {} {} {} {}",
                                geometry.0, geometry.1, geometry.2, geometry.3, geometry.4
                            );
                            let _ = stdin.flush();
                        }
                    }
                }
            }

            let exited = {
                let mut slot = child.borrow_mut();
                match slot.as_mut() {
                    Some(spawned) => match spawned.try_wait() {
                        Ok(Some(status)) => {
                            *slot = None;
                            Some(status.to_string())
                        }
                        Ok(None) => None,
                        Err(error) => {
                            *slot = None;
                            Some(error.to_string())
                        }
                    },
                    None => None,
                }
            };
            if let Some(status) = exited {
                eprintln!("spike: engine host exited: {status}");
                title.set_text(&format!("engine host exited: {status}"));
            }

            gtk4::glib::ControlFlow::Continue
        });
    }

    {
        let pid = pid.clone();
        kill.connect_clicked(move |_| {
            let pid = pid.get();
            if pid > 0 {
                eprintln!("spike: killing engine host {pid}");
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        });
    }

    {
        let spawned = spawned.clone();
        let title = title.clone();
        restart.connect_clicked(move |_| {
            eprintln!("spike: restart requested");
            spawned.set(false);
            title.set_text("restarting");
        });
    }

    {
        let page_focused = page_focused.clone();
        let child = child.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, keyval, _code, _modifiers| {
            if !page_focused.load(std::sync::atomic::Ordering::Relaxed) {
                return gtk4::glib::Propagation::Proceed;
            }
            // Printable keys only in this spike: no shortcuts, no IME, no dead keys.
            let Some(text) = keyval.to_unicode().filter(|text| !text.is_control()) else {
                return gtk4::glib::Propagation::Proceed;
            };
            if let Some(spawned) = child.borrow_mut().as_mut() {
                if let Some(stdin) = spawned.stdin.as_mut() {
                    let _ = writeln!(stdin, "key {text}");
                    let _ = stdin.flush();
                }
            }
            gtk4::glib::Propagation::Stop
        });
        window.add_controller(keys);
    }

    window.present();
}

// ---------------------------------------------------------------- engine host

#[derive(Debug, Clone, Copy)]
struct Geometry {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f32,
}

enum Message {
    Geometry(Geometry),
    Redraw,
    Title(String),
    Key(char),
}

struct Waker(EventLoopProxy<Message>);

impl servo::EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(Self(self.0.clone()))
    }

    fn wake(&self) {
        let _ = self.0.send_event(Message::Redraw);
    }
}

struct Delegate(EventLoopProxy<Message>, std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, _webview: WebView) {
        let count = self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count % 30 == 0 {
            eprintln!("spike: frame ready #{count}");
        }
        let _ = self.0.send_event(Message::Redraw);
    }

    fn notify_load_status_changed(&self, _webview: WebView, status: servo::LoadStatus) {
        eprintln!("spike: load status {status:?}");
        let _ = self.0.send_event(Message::Redraw);
    }

    fn notify_url_changed(&self, _webview: WebView, url: url::Url) {
        eprintln!("spike: url changed {url}");
        let _ = self.0.send_event(Message::Redraw);
    }

    fn notify_page_title_changed(&self, _webview: WebView, title: Option<String>) {
        let _ = self
            .0
            .send_event(Message::Title(title.unwrap_or_default()));
    }
}

struct Host {
    parent: u64,
    geometry: Geometry,
    proxy: EventLoopProxy<Message>,
    xlib: x11_dl::xlib::Xlib,
    display: *mut x11_dl::xlib::Display,
    window: Option<Window>,
    xid: u64,
    servo: Option<Servo>,
    context: Option<Rc<WindowRenderingContext>>,
    webview: Option<WebView>,
    title: String,
    frames: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    painted: usize,
    paint_count: usize,
    last_paint: std::time::Instant,
    cursor: (f32, f32),
}

fn engine_host(args: &[String]) {
    let parent: u64 = args[0].parse().expect("parent xid");
    let geometry = Geometry {
        x: args[1].parse().expect("x"),
        y: args[2].parse().expect("y"),
        width: args[3].parse::<u32>().expect("width").max(2),
        height: args[4].parse::<u32>().expect("height").max(2),
        scale: args[5].parse().expect("scale"),
    };

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let event_loop = EventLoop::<Message>::with_user_event()
        .build()
        .expect("event loop");
    let proxy = event_loop.create_proxy();

    let reader = proxy.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            let values: Vec<f64> = line
                .split_whitespace()
                .filter_map(|value| value.parse().ok())
                .collect();
            if let Some(text) = line.strip_prefix("key ").and_then(|rest| rest.chars().next()) {
                let _ = reader.send_event(Message::Key(text));
                continue;
            }
            if values.len() == 5 {
                let _ = reader.send_event(Message::Geometry(Geometry {
                    x: values[0] as i32,
                    y: values[1] as i32,
                    width: (values[2] as u32).max(2),
                    height: (values[3] as u32).max(2),
                    scale: values[4] as f32,
                }));
            }
        }
    });

    let xlib = x11_dl::xlib::Xlib::open().expect("xlib");
    let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
    assert!(!display.is_null(), "cannot open X display");

    let mut host = Host {
        parent,
        geometry,
        proxy: proxy.clone(),
        xlib,
        display,
        window: None,
        xid: 0,
        servo: None,
        context: None,
        webview: None,
        title: String::new(),
        frames: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        painted: 0,
        paint_count: 0,
        last_paint: std::time::Instant::now(),
        cursor: (0.0, 0.0),
    };
    event_loop.run_app(&mut host).expect("event loop runs");
}

impl Host {
    fn reparent(&self, xid: u64) {
        unsafe {
            (self.xlib.XReparentWindow)(
                self.display,
                xid as x11_dl::xlib::Window,
                self.parent as x11_dl::xlib::Window,
                self.geometry.x,
                self.geometry.y,
            );
            (self.xlib.XMapRaised)(self.display, xid as x11_dl::xlib::Window);
            (self.xlib.XFlush)(self.display);
        }
    }

    fn move_resize(&self, geometry: Geometry) {
        unsafe {
            (self.xlib.XMoveResizeWindow)(
                self.display,
                self.xid as x11_dl::xlib::Window,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
            );
            (self.xlib.XFlush)(self.display);
        }
    }

    /// The page takes the keyboard when the user clicks in it. X11 input focus
    /// stays on the GTK toplevel, so the application forwards the keys instead.
    fn page_clicked(&self) {
        eprintln!("spike: page clicked, keyboard forwarded from now on");
        println!("FOCUS");
        let _ = std::io::stdout().flush();
    }

    /// Cursor position as a page (CSS pixel) point.
    fn page_point(&self) -> servo::WebViewPoint {
        let scale = self.geometry.scale.max(0.1);
        servo::WebViewPoint::Page(euclid::Point2D::new(
            self.cursor.0 / scale,
            self.cursor.1 / scale,
        ))
    }

    fn paint(&mut self) {
        if let (Some(webview), Some(context)) = (&self.webview, &self.context) {
            if let Err(error) = context.make_current() {
                eprintln!("spike: make_current failed: {error:?}");
            }
            webview.paint();
            self.paint_count += 1;
            self.last_paint = std::time::Instant::now();
            if self.paint_count <= 3 {
                let area = servo::DeviceIntRect::from_origin_and_size(
                    servo::DeviceIntPoint::new(0, 0),
                    servo::DeviceIntSize::new(1, 1),
                );
                match context.read_to_image(area) {
                    Some(image) => eprintln!(
                        "spike: paint {} back-buffer pixel {:?}",
                        self.paint_count,
                        image.get_pixel(0, 0).0
                    ),
                    None => eprintln!("spike: pixel unavailable"),
                }
            }
            context.present();
        }
    }
}

impl ApplicationHandler<Message> for Host {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let no_reparent = std::env::var("SPIKE_NO_REPARENT").is_ok();
        let attributes = Window::default_attributes()
            .with_title("Foxium page")
            .with_decorations(false)
            .with_visible(no_reparent)
            .with_inner_size(PhysicalSize::new(self.geometry.width, self.geometry.height));
        let window = event_loop.create_window(attributes).expect("window");

        let window_handle = window.window_handle().expect("window handle");
        let display_handle = window.display_handle().expect("display handle");
        let xid = match window_handle.as_raw() {
            RawWindowHandle::Xlib(handle) => handle.window,
            other => panic!("not an Xlib window: {other:?}"),
        };
        self.xid = xid;
        eprintln!(
            "spike: engine host window xid {xid}, parent {}, rect {}x{}",
            self.parent, self.geometry.width, self.geometry.height
        );

        if no_reparent {
            eprintln!("spike: SPIKE_NO_REPARENT set, window stays a toplevel");
        } else {
            self.reparent(xid);
            window.set_visible(true);
        }

        // Same order as the working M0 engine: surface first, then Servo.
        let context = Rc::new(
            WindowRenderingContext::new(
                display_handle,
                window_handle,
                window.inner_size(),
            )
            .expect("rendering context"),
        );
        let _ = context.make_current();
        eprintln!(
            "spike: context size {:?}, window inner size {:?}",
            context.size(),
            window.inner_size()
        );

        let mut opts = Opts::default();
        opts.config_dir = Some(std::path::PathBuf::from("/tmp/foxium-spike-profile"));
        let _ = std::fs::create_dir_all("/tmp/foxium-spike-profile");

        let servo = ServoBuilder::default()
            .opts(opts)
            .event_loop_waker(Box::new(Waker(self.proxy.clone())))
            .build();

        let page = std::env::var("SPIKE_PAGE").unwrap_or_else(|_| PAGE.to_string());
        let url = Url::parse(&page).expect("page url");
        let webview = WebViewBuilder::new(&servo, context.clone())
            .url(url)
            .hidpi_scale_factor(Scale::new(self.geometry.scale))
            .delegate(Rc::new(Delegate(self.proxy.clone(), self.frames.clone())))
            .build();

        self.servo = Some(servo);
        self.context = Some(context);
        self.webview = Some(webview);
        self.window = Some(window);

        // Start the engine and ask for the first frame.
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A steady tick keeps Servo moving even when no input arrives.
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
        let ready = self.frames.load(std::sync::atomic::Ordering::Relaxed);
        let stale = self.last_paint.elapsed() > std::time::Duration::from_millis(500);
        if ready != self.painted {
            self.painted = ready;
            self.paint();
        } else if stale {
            self.paint();
        }
        event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
            std::time::Instant::now() + std::time::Duration::from_millis(16),
        ));
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: Message) {
        // Servo needs its event loop pumped, as in the M0 shell.
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
        match event {
            Message::Geometry(geometry) => {
                self.geometry = geometry;
                self.move_resize(geometry);
                if let (Some(webview), Some(context)) = (&self.webview, &self.context) {
                    webview.resize(PhysicalSize::new(geometry.width, geometry.height));
                    context.resize(PhysicalSize::new(geometry.width, geometry.height));
                    webview.set_hidpi_scale_factor(Scale::new(geometry.scale));
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            Message::Redraw => {
                self.painted = self.frames.load(std::sync::atomic::Ordering::Relaxed);
                self.paint();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            Message::Key(text) => {
                if let Some(webview) = &self.webview {
                    for state in [servo::KeyState::Down, servo::KeyState::Up] {
                        let event = servo::KeyboardEvent::new_without_event(
                            state,
                            servo::Key::Character(text.to_string()),
                            servo::Code::Unidentified,
                            servo::Location::Standard,
                            servo::Modifiers::empty(),
                            false,
                            false,
                        );
                        webview.notify_input_event(servo::InputEvent::Keyboard(event));
                    }
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            Message::Title(title) => {
                if title != self.title {
                    self.title = title;
                    eprintln!("spike: page title: {}", self.title);
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.paint(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                if let Some(webview) = &self.webview {
                    webview.notify_input_event(servo::InputEvent::MouseMove(
                        servo::MouseMoveEvent::new(self.page_point()),
                    ));
                }
            }
            WindowEvent::MouseInput { state, .. } => {
                let action = if state == winit::event::ElementState::Pressed {
                    servo::MouseButtonAction::Down
                } else {
                    servo::MouseButtonAction::Up
                };
                if let Some(webview) = &self.webview {
                    webview.notify_input_event(servo::InputEvent::MouseButton(
                        servo::MouseButtonEvent::new(
                            action,
                            servo::MouseButton::Primary,
                            self.page_point(),
                        ),
                    ));
                }
                if action == servo::MouseButtonAction::Down {
                    self.page_clicked();
                }
            }
            WindowEvent::Resized(size) => {
                if let (Some(webview), Some(context)) = (&self.webview, &self.context) {
                    webview.resize(size);
                    context.resize(size);
                }
            }
            _ => (),
        }
    }
}
