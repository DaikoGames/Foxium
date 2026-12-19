//! G4.10 experiment: the exact pipeline shape the browser will use.
//!
//! `playbin3` resolves `mse://`, `source-setup` gives us the `msesrc`, and we
//! attach a `GstMediaSource` after that. The media source is only open once it
//! is attached, so the source buffers and the data come after the attach. This
//! is the order the DOM uses: `sourceopen`, then `addSourceBuffer`, then
//! `appendBuffer`.
//!
//! It also prints the `update`/`updateend`/`error` signals of the source
//! buffer, and shows what `buffered` reports after `remove()`.
//!
//! ```text
//! cargo run -p foxium-engine --example mse_pipeline -- \
//!     crates/foxium-engine/tests/fixtures/g4-9
//! ```

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gstreamer as gst;
// The example must use the same glib as the `gstreamer` crate.
use gstreamer::glib;
use gstreamer::glib::object::ObjectExt as _;
use gstreamer::prelude::*;

#[repr(C)]
struct GstMediaSource {
    _private: [u8; 0],
}

#[repr(C)]
struct GstSourceBuffer {
    _private: [u8; 0],
}

#[repr(C)]
struct GstMseSrc {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GstSourceBufferInterval {
    start: u64,
    end: u64,
}

#[repr(C)]
struct GArray {
    data: *mut c_void,
    len: u32,
}

#[link(name = "gstmse-1.0")]
unsafe extern "C" {
    fn gst_media_source_new() -> *mut GstMediaSource;
    fn gst_media_source_attach(media_source: *mut GstMediaSource, element: *mut GstMseSrc);
    fn gst_media_source_add_source_buffer(
        media_source: *mut GstMediaSource,
        content_type: *const c_char,
        error: *mut *mut glib::ffi::GError,
    ) -> *mut GstSourceBuffer;
    fn gst_media_source_end_of_stream(
        media_source: *mut GstMediaSource,
        eos_error: i32,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_set_duration(
        media_source: *mut GstMediaSource,
        duration: u64,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_get_duration(media_source: *mut GstMediaSource) -> u64;
    fn gst_media_source_get_position(media_source: *mut GstMediaSource) -> u64;
    fn gst_media_source_get_ready_state(media_source: *mut GstMediaSource) -> i32;
    fn gst_buffer_new_allocate(
        allocator: *mut c_void,
        size: usize,
        params: *mut c_void,
    ) -> *mut gstreamer::ffi::GstBuffer;
    fn gst_buffer_fill(
        buffer: *mut gstreamer::ffi::GstBuffer,
        offset: usize,
        src: *const c_void,
        size: usize,
    ) -> usize;
    fn gst_buffer_unref(buffer: *mut gstreamer::ffi::GstBuffer);
    fn gst_source_buffer_append_buffer(
        source_buffer: *mut GstSourceBuffer,
        buffer: *mut gstreamer::ffi::GstBuffer,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_get_updating(source_buffer: *mut GstSourceBuffer) -> glib::ffi::gboolean;
    fn gst_source_buffer_get_buffered(
        source_buffer: *mut GstSourceBuffer,
        error: *mut *mut glib::ffi::GError,
    ) -> *mut GArray;
    fn gst_source_buffer_remove(
        source_buffer: *mut GstSourceBuffer,
        start: u64,
        end: u64,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
}

fn take_error(error: *mut glib::ffi::GError) -> String {
    if error.is_null() {
        return "no error".to_string();
    }
    unsafe {
        let message = CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned();
        glib::ffi::g_error_free(error);
        message
    }
}

fn split(data: &[u8]) -> (&[u8], &[u8]) {
    let mut offset = 0;
    while offset + 8 <= data.len() {
        let size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let kind = &data[offset + 4..offset + 8];
        if kind == b"moof" {
            return (&data[..offset], &data[offset..]);
        }
        if size < 8 {
            break;
        }
        offset += size;
    }
    (data, &[])
}

fn append(buffer: *mut GstSourceBuffer, bytes: &[u8]) {
    unsafe {
        let gst_buffer = gst_buffer_new_allocate(
            std::ptr::null_mut(),
            bytes.len(),
            std::ptr::null_mut(),
        );
        gst_buffer_fill(gst_buffer, 0, bytes.as_ptr() as *const c_void, bytes.len());
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let ok = gst_source_buffer_append_buffer(buffer, gst_buffer, &mut error);
        gst_buffer_unref(gst_buffer);
        println!("append {} bytes = {ok} {}", bytes.len(), take_error(error));
    }
}

fn buffered(buffer: *mut GstSourceBuffer) -> Vec<(f64, f64)> {
    unsafe {
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let array = gst_source_buffer_get_buffered(buffer, &mut error);
        let message = take_error(error);
        if array.is_null() {
            println!("buffered error: {message}");
            return Vec::new();
        }
        let a = &*array;
        let ranges: Vec<(u64, u64)> = if a.data.is_null() {
            Vec::new()
        } else {
            let intervals =
                std::slice::from_raw_parts(a.data as *const GstSourceBufferInterval, a.len as usize);
            intervals.iter().map(|i| (i.start, i.end)).collect()
        };
        ranges
            .into_iter()
            .map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9))
            .collect()
    }
}

fn connect_signals(id: u64, buffer: *mut GstSourceBuffer) {
    unsafe {
        let object: glib::Object =
            glib::translate::from_glib_none(buffer as *mut glib::gobject_ffi::GObject);
        for name in ["on-update-start", "on-update", "on-update-end", "on-error", "on-abort"] {
            let signal = name.to_string();
            object.connect(name, false, move |_| {
                println!("signal {signal} on source buffer {id}");
                None
            });
        }
    }
}

fn wait_until<F: Fn() -> bool>(what: &str, timeout: Duration, check: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("timed out waiting for {what}");
    false
}

fn main() {
    gst::init().expect("gst init");
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("crates/foxium-engine/tests/fixtures/g4-9"));
    let video = std::fs::read(dir.join("video.mp4")).expect("video.mp4");
    let audio = std::fs::read(dir.join("audio.mp4")).expect("audio.mp4");
    let (v_init, v_media) = split(&video);
    let (a_init, a_media) = split(&audio);

    let source = unsafe { gst_media_source_new() };
    assert!(!source.is_null(), "gst_media_source_new");

    let factory = std::env::var("FOXIUM_PLAYER").unwrap_or_else(|_| "playbin3".to_string());
    let pipeline = gst::ElementFactory::make(&factory)
        .build()
        .unwrap_or_else(|_| panic!("{factory}"));
    let bus = pipeline.bus().expect("bus");
    let fakesink = |name: &str| {
        let sink = gst::ElementFactory::make("fakesink")
            .build()
            .expect("fakesink");
        sink.set_property("sync", true);
        sink.set_property("name", name);
        sink
    };
    pipeline.set_property("video-sink", &fakesink("video"));
    pipeline.set_property("audio-sink", &fakesink("audio"));
    pipeline.set_property("uri", "mse://");

    let source_ptr = source as usize;
    let msesrc: std::sync::Arc<std::sync::Mutex<Option<gst::Element>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let msesrc_clone = msesrc.clone();
    pipeline.connect("source-setup", false, move |args| {
        let element = args[1].get::<gst::Element>().unwrap();
        let factory = element
            .factory()
            .map(|f| f.name().to_string())
            .unwrap_or_default();
        println!("source-setup: {factory}");
        *msesrc_clone.lock().unwrap() = Some(element.clone());
        if factory == "msesrc" {
            unsafe {
                gst_media_source_attach(
                    source_ptr as *mut GstMediaSource,
                    element.as_ptr() as *mut GstMseSrc,
                );
            }
            println!("attached");
        }
        None
    });

    pipeline.set_state(gst::State::Paused).expect("paused");
    let open = wait_until("ready state open", Duration::from_secs(5), || unsafe {
        gst_media_source_get_ready_state(source) == 1
    });
    println!("open = {open}");

    let v_type = CString::new("video/mp4").unwrap();
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let video_buffer = unsafe { gst_media_source_add_source_buffer(source, v_type.as_ptr(), &mut error) };
    println!("video buffer = {} {}", !video_buffer.is_null(), take_error(error));
    let a_type = CString::new("audio/mp4").unwrap();
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let audio_buffer = unsafe { gst_media_source_add_source_buffer(source, a_type.as_ptr(), &mut error) };
    println!("audio buffer = {} {}", !audio_buffer.is_null(), take_error(error));

    let append_and_wait = |buffer: *mut GstSourceBuffer, bytes: &[u8], what: &str| {
        append(buffer, bytes);
        wait_until(what, Duration::from_secs(5), || unsafe {
            gst_source_buffer_get_updating(buffer) == 0
        });
    };

    connect_signals(1, video_buffer);
    connect_signals(2, audio_buffer);

    // One append at a time, like the specification asks: the source buffer
    // refuses new data while it is still updating.
    append_and_wait(video_buffer, v_init, "video init");
    append_and_wait(audio_buffer, a_init, "audio init");
    append_and_wait(video_buffer, v_media, "video media");
    append_and_wait(audio_buffer, a_media, "audio media");
    println!("appends done");

    let change = pipeline.set_state(gst::State::Playing);
    println!("playing = {change:?}");
    std::thread::sleep(Duration::from_millis(500));
    let current = pipeline.state(gst::ClockTime::from_seconds(2));
    println!("pipeline state after 500 ms = {current:?}");
    while let Some(message) = bus.pop() {
        use gst::MessageView;
        match message.view() {
            MessageView::Error(error) => {
                println!("bus error: {} {:?}", error.error(), error.debug())
            },
            MessageView::Warning(warning) => println!("bus warning: {}", warning.error()),
            MessageView::Eos(_) => println!("bus eos"),
            MessageView::StateChanged(state) => {
                println!("bus state: {:?} -> {:?}", state.old(), state.current())
            },
            _ => {},
        }
    }
    println!("media source ready state = {}", unsafe {
        gst_media_source_get_ready_state(source)
    });
    if let Some(ref msesrc) = *msesrc.lock().unwrap() {
        println!(
            "msesrc state = {:#?} pads = {:#?}",
            msesrc.current_state(),
            msesrc.pads().iter().map(|p| (p.name().to_string(), p.current_caps().is_some(), p.is_linked())).collect::<Vec<_>>()
        );
    }

    println!("video buffered: {:?}", buffered(video_buffer));
    println!("audio buffered: {:?}", buffered(audio_buffer));

    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_media_source_set_duration(source, 18446744073709551615, &mut error) };
    println!("duration unset = {ok} {}", take_error(error));
    for step in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        let position = unsafe { gst_media_source_get_position(source) } as f64 / 1e9;
        if step % 10 == 0 {
            println!("t = {position:.2}");
        }
    }

    println!("--- remove(0, 1) while playing");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 1_000_000_000, &mut error) };
    println!("remove = {ok} {}", take_error(error));
    for step in 0..10 {
        std::thread::sleep(Duration::from_millis(100));
        println!(
            "  +{}ms updating={} buffered={:?}",
            (step + 1) * 100,
            unsafe { gst_source_buffer_get_updating(video_buffer) },
            buffered(video_buffer)
        );
    }

    println!("--- buffered right after another remove, no wait");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(audio_buffer, 0, 500_000_000, &mut error) };
    println!("remove audio = {ok} {}", take_error(error));
    println!("audio buffered now: {:?}", buffered(audio_buffer));
    std::thread::sleep(Duration::from_millis(300));
    println!("audio buffered after 300 ms: {:?}", buffered(audio_buffer));

    println!("--- eos");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    println!("eos = {}", unsafe {
        gst_media_source_end_of_stream(source, 0, &mut error)
    });
    println!("{}", take_error(error));
    std::thread::sleep(Duration::from_millis(500));
    println!("ready state = {}", unsafe {
        gst_media_source_get_ready_state(source)
    });

    pipeline.set_state(gst::State::Null).expect("null");
}
