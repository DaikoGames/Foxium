//! G4.10 experiment: `msesrc ! decodebin3` with two source buffers.
//!
//! `playbin3` creates the `msesrc` itself through `mse://`, but it does not use
//! a media source that the application attached: the source element stays
//! without pads. This experiment builds the pipeline directly, which is what
//! the GStreamer player will do for Media Source content.
//!
//! ```text
//! cargo run -p foxium-engine --example mse_decode -- \
//!     crates/foxium-engine/tests/fixtures/g4-9
//! ```

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gstreamer as gst;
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
    fn gst_media_source_set_duration(
        media_source: *mut GstMediaSource,
        duration: u64,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_end_of_stream(
        media_source: *mut GstMediaSource,
        eos_error: i32,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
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
        if &data[offset + 4..offset + 8] == b"moof" {
            return (&data[..offset], &data[offset..]);
        }
        if size < 8 {
            break;
        }
        offset += size;
    }
    (data, &[])
}

fn append(buffer: *mut GstSourceBuffer, bytes: &[u8]) -> bool {
    unsafe {
        let gst_buffer =
            gst_buffer_new_allocate(std::ptr::null_mut(), bytes.len(), std::ptr::null_mut());
        gst_buffer_fill(gst_buffer, 0, bytes.as_ptr() as *const c_void, bytes.len());
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let ok = gst_source_buffer_append_buffer(buffer, gst_buffer, &mut error);
        let message = take_error(error);
        if ok == 0 {
            println!("append {} bytes failed: {message}", bytes.len());
        }
        ok != 0
    }
}

fn buffered(buffer: *mut GstSourceBuffer) -> Vec<(f64, f64)> {
    unsafe {
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let array = gst_source_buffer_get_buffered(buffer, &mut error);
        let _ = take_error(error);
        if array.is_null() {
            return Vec::new();
        }
        let a = &*array;
        let ranges: Vec<(u64, u64)> = if a.data.is_null() || a.len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(a.data as *const GstSourceBufferInterval, a.len as usize)
                .iter()
                .map(|i| (i.start, i.end))
                .collect()
        };
        ranges
            .into_iter()
            .map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9))
            .collect()
    }
}

fn wait_idle(buffer: *mut GstSourceBuffer, what: &str) {
    // The backend starts the update asynchronously, so give it a moment to
    // mark the buffer as updating before we poll.
    std::thread::sleep(Duration::from_millis(5));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if unsafe { gst_source_buffer_get_updating(buffer) } == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("timed out waiting for {what}");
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

    let pipeline = gst::Pipeline::new();
    let msesrc = gst::ElementFactory::make("msesrc").build().expect("msesrc");
    let video_convert = gst::ElementFactory::make("videoconvert")
        .build()
        .expect("videoconvert");
    let video_sink = gst::ElementFactory::make("fakesink").build().expect("fakesink");
    video_sink.set_property("sync", true);
    let audio_convert = gst::ElementFactory::make("audioconvert")
        .build()
        .expect("audioconvert");
    let audio_sink = gst::ElementFactory::make("fakesink").build().expect("fakesink");
    audio_sink.set_property("sync", true);
    pipeline
        .add_many([
            &msesrc,
            &video_convert,
            &video_sink,
            &audio_convert,
            &audio_sink,
        ])
        .expect("add elements");
    gst::Element::link_many([&video_convert, &video_sink]).expect("video branch");
    gst::Element::link_many([&audio_convert, &audio_sink]).expect("audio branch");

    // `msesrc` has no source pads until the media source has tracks, so each
    // pad it adds later gets its own `decodebin`.
    let pipeline_clone = pipeline.clone();
    let video_convert_clone = video_convert.clone();
    let audio_convert_clone = audio_convert.clone();
    msesrc.connect_pad_added(move |_, pad| {
        println!("msesrc pad: {}", pad.name());
        let decodebin = gst::ElementFactory::make("decodebin")
            .build()
            .expect("decodebin");
        pipeline_clone.add(&decodebin).expect("add decodebin");
        let sink_pad = decodebin.static_pad("sink").expect("decodebin sink");
        pad.link(&sink_pad).expect("link msesrc pad");
        let video_convert = video_convert_clone.clone();
        let audio_convert = audio_convert_clone.clone();
        decodebin.connect_pad_added(move |_, pad| {
            let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
            let name = caps
                .as_ref()
                .map(|c| c.structure(0).map(|s| s.name().to_string()).unwrap_or_default())
                .unwrap_or_default();
            println!("decodebin pad: {name}");
            let convert = if name.starts_with("video") {
                &video_convert
            } else {
                &audio_convert
            };
            let sink_pad = convert.static_pad("sink").expect("convert sink pad");
            if let Err(error) = pad.link(&sink_pad) {
                println!("link failed: {error:?}");
            }
        });
        decodebin.sync_state_with_parent().expect("decodebin state");
    });

    let media_source = unsafe { gst_media_source_new() };
    unsafe {
        gst_media_source_attach(media_source, msesrc.as_ptr() as *mut GstMseSrc);
    }
    println!(
        "ready state after attach = {}",
        unsafe { gst_media_source_get_ready_state(media_source) }
    );

    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let video_buffer = unsafe {
        gst_media_source_add_source_buffer(
            media_source,
            CString::new("video/mp4").unwrap().as_ptr(),
            &mut error,
        )
    };
    println!("video buffer = {} {}", !video_buffer.is_null(), take_error(error));
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let audio_buffer = unsafe {
        gst_media_source_add_source_buffer(
            media_source,
            CString::new("audio/mp4").unwrap().as_ptr(),
            &mut error,
        )
    };
    println!("audio buffer = {} {}", !audio_buffer.is_null(), take_error(error));

    for (buffer, init, media, what) in [
        (video_buffer, v_init, v_media, "video"),
        (audio_buffer, a_init, a_media, "audio"),
    ] {
        if append(buffer, init) {
            wait_idle(buffer, &format!("{what} init"));
        }
        if append(buffer, media) {
            wait_idle(buffer, &format!("{what} media"));
        }
    }
    println!("video buffered = {:?}", buffered(video_buffer));
    println!("audio buffered = {:?}", buffered(audio_buffer));

    // The duration must be known for remove() to clamp against, like the
    // page's `mediaSource.duration`.
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_media_source_set_duration(media_source, 4_000_000_000, &mut error) };
    println!("set duration 4 s = {ok} {}", take_error(error));

    println!("--- remove(0, 1) before playback");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 1_000_000_000, &mut error) };
    println!("remove before playback = {ok} {}", take_error(error));
    std::thread::sleep(Duration::from_millis(200));
    println!("buffered after early remove = {:?}", buffered(video_buffer));

    println!("pipeline built");

    let bus = pipeline.bus().expect("bus");
    pipeline.set_state(gst::State::Playing).expect("playing");

    let mut last = 0.0;
    for step in 0..60 {
        std::thread::sleep(Duration::from_millis(100));
        let position = unsafe { gst_media_source_get_position(media_source) } as f64 / 1e9;
        if step % 10 == 0 {
            println!(
                "t = {position:.2} buffered v={:?} a={:?}",
                buffered(video_buffer),
                buffered(audio_buffer)
            );
        }
        last = position;
        while let Some(message) = bus.pop() {
            use gst::MessageView;
            match message.view() {
                MessageView::Error(error) => {
                    println!("bus error: {} {:?}", error.error(), error.debug())
                }
                MessageView::Warning(warning) => println!("bus warning: {}", warning.error()),
                MessageView::Eos(_) => println!("bus eos"),
                _ => {},
            }
        }
    }
    println!("final position = {last:.2}");

    unsafe {
        let object: glib::Object =
            glib::translate::from_glib_none(video_buffer as *mut glib::gobject_ffi::GObject);
        for name in ["on-update-start", "on-update", "on-update-end", "on-error", "on-abort"] {
            let signal = name.to_string();
            object.connect(name, false, move |_| {
                println!("  signal {signal}");
                None
            });
        }
    }

    println!("--- remove(0, 1)");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 1_000_000_000, &mut error) };
    println!(
        "remove = {ok} {} updating right after = {}",
        take_error(error),
        unsafe { gst_source_buffer_get_updating(video_buffer) }
    );
    for step in 0..10 {
        std::thread::sleep(Duration::from_millis(20));
        println!(
            "  +{}ms updating={} buffered={:?}",
            (step + 1) * 20,
            unsafe { gst_source_buffer_get_updating(video_buffer) },
            buffered(video_buffer)
        );
    }

    println!("--- remove(0, 4) everything");
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 4_000_000_000, &mut error) };
    println!("remove all = {ok} {}", take_error(error));
    std::thread::sleep(Duration::from_millis(300));
    println!("buffered after remove all = {:?}", buffered(video_buffer));

    pipeline.set_state(gst::State::Null).expect("null");
}
