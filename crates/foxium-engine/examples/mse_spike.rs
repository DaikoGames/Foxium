//! G4.9 spike: drive GStreamer's `msesrc` (the `mse` plugin) from Rust.
//!
//! This is not part of the browser. It answers one question with a measurement:
//! can Foxium use the GStreamer Media Source implementation that is installed on
//! this machine, with two separate `SourceBuffer`s (video and audio), real
//! `buffered` ranges, `timestampOffset` and `remove()`?
//!
//! ```text
//! cargo run -p foxium-engine --example mse_spike -- \
//!     crates/foxium-engine/tests/fixtures/g4-9
//! ```
//!
//! The files are fragmented MP4: `video.mp4` is H.264 only, `audio.mp4` is AAC
//! only. Both are unencrypted.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gstreamer as gst;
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
#[derive(Clone, Copy)]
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
    fn gst_media_source_end_of_stream(media_source: *mut GstMediaSource) -> glib::ffi::gboolean;
    fn gst_media_source_get_duration(media_source: *mut GstMediaSource) -> u64;
    fn gst_media_source_get_position(media_source: *mut GstMediaSource) -> u64;
    fn gst_media_source_get_ready_state(media_source: *mut GstMediaSource) -> i32;
    fn gst_media_source_is_type_supported(content_type: *const c_char) -> glib::ffi::gboolean;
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
    fn gst_source_buffer_set_timestamp_offset(
        source_buffer: *mut GstSourceBuffer,
        offset: u64,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_remove(
        source_buffer: *mut GstSourceBuffer,
        start: u64,
        end: u64,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
}

fn take_error(error: *mut glib::ffi::GError) -> String {
    if error.is_null() {
        return "no error message".to_string();
    }
    unsafe {
        let message = CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned();
        glib::ffi::g_error_free(error);
        message
    }
}

/// Split a fragmented MP4 into its init segment and its media segments.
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
            return data.split_at(offset);
        }
        if size < 8 {
            break;
        }
        offset += size;
    }
    (data, &[])
}

fn seconds(value: u64) -> f64 {
    value as f64 / 1_000_000_000.0
}

fn main() {
    gst::init().expect("gstreamer starts");
    let root = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "crates/foxium-engine/tests/fixtures/g4-9".into()),
    );
    let video = std::fs::read(root.join("video.mp4")).expect("video fixture");
    let audio = std::fs::read(root.join("audio.mp4")).expect("audio fixture");

    for content_type in [
        "video/mp4",
        "audio/mp4",
        "video/webm",
        "video/ogg",
        "video/mp4; codecs=\"avc1.42E01E\"",
        "video/mp4; codecs=\"av01.0.04M.08\"",
        "video/x-nothing",
        "audio/nonsense",
        "video/mp4; codecs=\"totally-fake\"",
    ] {
        let c_type = CString::new(content_type).unwrap();
        let supported = unsafe { gst_media_source_is_type_supported(c_type.as_ptr()) };
        println!("isTypeSupported({content_type}) = {supported}");
    }

    let pipeline = gst::Pipeline::new();
    let msesrc = gst::ElementFactory::make("msesrc").build().expect("msesrc");
    pipeline.add(&msesrc).unwrap();
    // msesrc creates one src pad per track when source buffers are added, so
    // each pad gets its own decodebin and sink.
    let pipeline_for_src = pipeline.clone();
    msesrc.connect_pad_added(move |_, pad| {
        let pipeline = &pipeline_for_src;
        let decodebin = gst::ElementFactory::make("decodebin").build().unwrap();
        pipeline.add(&decodebin).unwrap();
        let sink = decodebin.static_pad("sink").unwrap();
        pad.link(&sink).unwrap();
        let pipeline_for_decode = pipeline.clone();
        decodebin.connect_pad_added(move |_, pad| {
            let pipeline = &pipeline_for_decode;
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            let structure = caps
                .structure(0)
                .map(|s| s.name().to_string())
                .unwrap_or_default();
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", true)
                .build()
                .unwrap();
            pipeline.add(&sink).unwrap();
            let convert = if structure.starts_with("video") {
                gst::ElementFactory::make("videoconvert").build().unwrap()
            } else {
                gst::ElementFactory::make("audioconvert").build().unwrap()
            };
            pipeline.add(&convert).unwrap();
            gst::Element::link_many([&convert, &sink]).unwrap();
            let sinkpad = convert.static_pad("sink").unwrap();
            pad.link(&sinkpad).unwrap();
            convert.sync_state_with_parent().unwrap();
            sink.sync_state_with_parent().unwrap();
            println!("decoded pad: {structure}");
        });
        decodebin.sync_state_with_parent().unwrap();
        println!("msesrc pad: {}", pad.name());
    });

    let media_source = unsafe { gst_media_source_new() };
    assert!(!media_source.is_null(), "media source created");
    unsafe {
        gst_media_source_attach(media_source, msesrc.as_ptr() as *mut GstMseSrc);
    }
    println!("attached the media source to {}", msesrc.name());

    let add_buffer = |content_type: &str| -> *mut GstSourceBuffer {
        let c_type = CString::new(content_type).unwrap();
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let buffer = unsafe {
            gst_media_source_add_source_buffer(media_source, c_type.as_ptr(), &mut error)
        };
        if buffer.is_null() {
            panic!("add_source_buffer({content_type}) failed: {}", take_error(error));
        }
        buffer
    };

    let video_buffer = add_buffer("video/mp4");
    let audio_buffer = add_buffer("audio/mp4");

    let append = |buffer: *mut GstSourceBuffer, bytes: &[u8]| {
        let gst_buffer = unsafe {
            let gst_buffer = gst_buffer_new_allocate(std::ptr::null_mut(), bytes.len(), std::ptr::null_mut());
            assert!(!gst_buffer.is_null(), "buffer allocated");
            gst_buffer_fill(gst_buffer, 0, bytes.as_ptr() as *const c_void, bytes.len());
            gst_buffer
        };
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let ok = unsafe { gst_source_buffer_append_buffer(buffer, gst_buffer, &mut error) };
        if ok == 0 {
            panic!("append_buffer failed: {}", take_error(error));
        }
    };
    let wait_idle = |buffer: *mut GstSourceBuffer| {
        let start = Instant::now();
        while unsafe { gst_source_buffer_get_updating(buffer) } != 0 {
            if start.elapsed() > Duration::from_secs(10) {
                println!("buffer still updating after 10 s");
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let buffered = |buffer: *mut GstSourceBuffer| -> Vec<(f64, f64)> {
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let array = unsafe { gst_source_buffer_get_buffered(buffer, &mut error) };
        if array.is_null() {
            println!("buffered query failed: {}", take_error(error));
            return Vec::new();
        }
        unsafe {
            let data = (*array).data as *const GstSourceBufferInterval;
            (0..(*array).len as usize)
                .map(|index| {
                    let range = *data.add(index);
                    (seconds(range.start), seconds(range.end))
                })
                .collect()
        }
    };

    // MSE appends an init segment first, then media segments.
    let (video_init, video_media) = split(&video);
    let (audio_init, audio_media) = split(&audio);
    println!(
        "video init {} bytes, media {} bytes; audio init {} bytes, media {} bytes",
        video_init.len(),
        video_media.len(),
        audio_init.len(),
        audio_media.len()
    );
    append(video_buffer, video_init);
    append(audio_buffer, audio_init);
    append(video_buffer, video_media);
    append(audio_buffer, audio_media);
    wait_idle(video_buffer);
    wait_idle(audio_buffer);

    println!("ready state: {}", unsafe { gst_media_source_get_ready_state(media_source) });
    println!("video buffered: {:?}", buffered(video_buffer));
    println!("audio buffered: {:?}", buffered(audio_buffer));
    println!(
        "duration: {:.3} s",
        seconds(unsafe { gst_media_source_get_duration(media_source) })
    );

    // timestampOffset: move the audio timeline by 0.5 s and read it back.
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_set_timestamp_offset(audio_buffer, 500_000_000, &mut error) };
    println!("set timestampOffset(0.5) = {ok} {}", take_error(error));

    if std::env::var("FOXIUM_SPIKE_REMOVE_FIRST").is_ok() {
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 1_000_000_000, &mut error) };
        println!("remove(0, 1) before playback = {ok} {}", take_error(error));
        wait_idle(video_buffer);
        println!("video buffered after early remove: {:?}", buffered(video_buffer));
    }

    pipeline.set_state(gst::State::Paused).expect("paused");
    let _ = pipeline.state(gst::ClockTime::from_seconds(5));
    pipeline.set_state(gst::State::Playing).expect("playing");
    let start = Instant::now();
    let mut samples = Vec::new();
    while start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(300));
        samples.push(seconds(unsafe { gst_media_source_get_position(media_source) }));
    }
    println!("positions: {samples:?}");

    let end = unsafe { gst_media_source_end_of_stream(media_source) };
    println!("end_of_stream = {end}");
    std::thread::sleep(Duration::from_millis(500));

    // remove(): drop the first second of video and read the ranges again.
    let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
    let ok = unsafe { gst_source_buffer_remove(video_buffer, 0, 1_000_000_000, &mut error) };
    println!("remove(0, 1) = {ok} {}", take_error(error));
    wait_idle(video_buffer);
    println!("video buffered after remove: {:?}", buffered(video_buffer));

    let _ = pipeline.set_state(gst::State::Null);
    println!("done");
}
