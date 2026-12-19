/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Media Source Extensions on GStreamer's `mse` plugin.
//!
//! The plugin implements the W3C media source model: one `GstMediaSource`
//! holds independent `GstSourceBuffer`s, each with its own bytes, timeline
//! offset, append window and buffered ranges. The `msesrc` element plays them
//! as one stream, so audio and video share the pipeline clock.
//!
//! The C API is not bound by the `gstreamer` crate, so this module declares
//! the small part of it that the player needs.

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::ops::Range;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;

type GError = glib::ffi::GError;

/// How much of `gst_media_source_ready_state` the caller sees: 0 closed,
/// 1 open, 2 ended. The numbers are the C enum values.
pub const READY_STATE_CLOSED: u32 = 0;
pub const READY_STATE_OPEN: u32 = 1;
pub const READY_STATE_ENDED: u32 = 2;

const NSECONDS: f64 = 1_000_000_000.0;
const APPEND_MODE_SEQUENCE: i32 = 1;

#[repr(C)]
pub struct GstMediaSource {
    _private: [u8; 0],
}

#[repr(C)]
pub struct GstSourceBuffer {
    _private: [u8; 0],
}

#[repr(C)]
pub struct GstMseSrc {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GstSourceBufferInterval {
    start: u64,
    end: u64,
}

#[repr(C)]
struct RawArray {
    data: *mut c_void,
    len: u32,
}

#[link(name = "gstmse-1.0")]
unsafe extern "C" {
    fn gst_media_source_new() -> *mut GstMediaSource;
    fn gst_media_source_attach(media_source: *mut GstMediaSource, element: *mut GstMseSrc);
    fn gst_media_source_detach(media_source: *mut GstMediaSource);
    fn gst_media_source_get_ready_state(media_source: *mut GstMediaSource) -> i32;
    fn gst_media_source_get_duration(media_source: *mut GstMediaSource) -> u64;
    fn gst_media_source_set_duration(
        media_source: *mut GstMediaSource,
        duration: u64,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_add_source_buffer(
        media_source: *mut GstMediaSource,
        content_type: *const c_char,
        error: *mut *mut GError,
    ) -> *mut GstSourceBuffer;
    fn gst_media_source_remove_source_buffer(
        media_source: *mut GstMediaSource,
        buffer: *mut GstSourceBuffer,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_end_of_stream(
        media_source: *mut GstMediaSource,
        eos_error: i32,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_media_source_is_type_supported(content_type: *const c_char) -> glib::ffi::gboolean;

    fn gst_source_buffer_append_buffer(
        buffer: *mut GstSourceBuffer,
        data: *mut gst::ffi::GstBuffer,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_get_updating(buffer: *mut GstSourceBuffer) -> glib::ffi::gboolean;
    fn gst_source_buffer_get_buffered(
        buffer: *mut GstSourceBuffer,
        error: *mut *mut GError,
    ) -> *mut RawArray;
    fn gst_source_buffer_set_timestamp_offset(
        buffer: *mut GstSourceBuffer,
        offset: u64,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_set_append_window_start(
        buffer: *mut GstSourceBuffer,
        start: u64,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_set_append_window_end(
        buffer: *mut GstSourceBuffer,
        end: u64,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_set_append_mode(
        buffer: *mut GstSourceBuffer,
        mode: i32,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_remove(
        buffer: *mut GstSourceBuffer,
        start: u64,
        end: u64,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;
    fn gst_source_buffer_abort(
        buffer: *mut GstSourceBuffer,
        error: *mut *mut GError,
    ) -> glib::ffi::gboolean;

    fn gst_buffer_new_allocate(
        allocator: *mut c_void,
        size: usize,
        params: *mut c_void,
    ) -> *mut gst::ffi::GstBuffer;
    fn gst_buffer_fill(
        buffer: *mut gst::ffi::GstBuffer,
        offset: usize,
        src: *const c_void,
        size: usize,
    ) -> usize;
    fn gst_buffer_unref(buffer: *mut gst::ffi::GstBuffer);
    fn gst_object_unref(object: *mut c_void);
    fn g_array_free(array: *mut RawArray, free_segment: glib::ffi::gboolean) -> *mut c_char;
}

fn take_error(error: *mut GError) -> Option<String> {
    if error.is_null() {
        return None;
    }
    unsafe {
        let message = std::ffi::CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned();
        glib::ffi::g_error_free(error);
        Some(message)
    }
}

fn free_array(array: *mut RawArray) {
    if array.is_null() {
        return;
    }
    // `free_segment = 1` gives the data block back to GLib as well.
    unsafe {
        g_array_free(array, 1);
    }
}

fn append_to(buffer: *mut GstSourceBuffer, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Ok(());
    }
    unsafe {
        let gst_buffer =
            gst_buffer_new_allocate(std::ptr::null_mut(), data.len(), std::ptr::null_mut());
        if gst_buffer.is_null() {
            return Err("could not allocate a GstBuffer".to_string());
        }
        gst_buffer_fill(gst_buffer, 0, data.as_ptr() as *const c_void, data.len());
        let mut error = std::ptr::null_mut();
        // `append_buffer` takes ownership of the buffer (transfer full).
        let ok = gst_source_buffer_append_buffer(buffer, gst_buffer, &mut error);
        match take_error(error) {
            Some(message) => Err(message),
            None if ok == 0 => Err("the source buffer refused the data".to_string()),
            None => Ok(()),
        }
    }
}

fn wait_until_idle(buffer: *mut GstSourceBuffer, timeout_secs: f64) {
    let start = std::time::Instant::now();
    let deadline = start + std::time::Duration::from_secs_f64(timeout_secs);
    let started = std::time::Instant::now();
    // First wait for the update to begin, then for it to end: the backend sets
    // `updating` on its own thread a moment after the append returns.
    while std::time::Instant::now() < started + std::time::Duration::from_millis(500) {
        if unsafe { gst_source_buffer_get_updating(buffer) } != 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    while std::time::Instant::now() < deadline {
        if unsafe { gst_source_buffer_get_updating(buffer) } == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// One media source with its source buffers.
pub struct MseSource {
    media_source: *mut GstMediaSource,
    buffers: HashMap<u64, BufferEntry>,
    next_id: u64,
    attached: bool,
}

struct BufferEntry {
    ptr: *mut GstSourceBuffer,
    content_type: String,
    timestamp_offset: f64,
    /// The media timescale from the init segment, needed to turn `tfdt`
    /// values into seconds.
    timescale: Option<u64>,
    /// The append window. GStreamer 1.24 rejects every value for the window
    /// start (the check is inverted), so Foxium keeps the window and applies
    /// it to whole segments instead.
    append_window_start: f64,
    append_window_end: f64,
    /// The bytes the page appended, with their place on the timeline when it
    /// can be read from the segment. `remove()` needs them: GStreamer 1.24 has
    /// no working range removal, so Foxium rebuilds the source buffer from the
    /// segments the page did not remove.
    segments: Vec<Segment>,
}

struct Segment {
    bytes: Vec<u8>,
    start: Option<f64>,
    end: Option<f64>,
}

/// Finds the first box with `kind`, descending into the boxes that contain
/// other boxes. Returns the payload after the box header.
fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut offset = 0;
    while offset + 8 <= data.len() {
        let mut size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let mut header = 8;
        if size == 1 && offset + 16 <= data.len() {
            size = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]) as usize;
            header = 16;
        }
        if size < header || offset + size > data.len() {
            break;
        }
        let box_type = &data[offset + 4..offset + 8];
        if box_type == kind {
            return Some(&data[offset + header..offset + size]);
        }
        if matches!(
            box_type,
            b"moof" | b"traf" | b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl"
        ) && let Some(found) = find_box(&data[offset + header..offset + size], kind)
        {
            return Some(found);
        }
        offset += size;
    }
    None
}

/// The media timescale of the first track in an init segment.
fn init_timescale(data: &[u8]) -> Option<u64> {
    let mdhd = find_box(data, b"mdhd")?;
    let version = mdhd[0];
    // `find_box` returns the payload after the header: version and flags,
    // then creation and modification times (4 or 8 bytes each).
    let offset = if version == 1 { 20 } else { 12 };
    if mdhd.len() < offset + 4 {
        return None;
    }
    let timescale = u32::from_be_bytes([
        mdhd[offset],
        mdhd[offset + 1],
        mdhd[offset + 2],
        mdhd[offset + 3],
    ]);
    (timescale > 0).then_some(timescale as u64)
}

/// The presentation time of the first sample of a media segment, in seconds.
/// `tfdt` stores it in media timescale units, not in nanoseconds.
fn first_fragment_start(data: &[u8], timescale: u64) -> Option<f64> {
    let tfdt = find_box(data, b"tfdt")?;
    let version = *tfdt.first()?;
    let value = if version == 1 {
        if tfdt.len() < 12 {
            return None;
        }
        u64::from_be_bytes([
            tfdt[4], tfdt[5], tfdt[6], tfdt[7], tfdt[8], tfdt[9], tfdt[10], tfdt[11],
        ])
    } else {
        if tfdt.len() < 8 {
            return None;
        }
        u32::from_be_bytes([tfdt[4], tfdt[5], tfdt[6], tfdt[7]]) as u64
    };
    Some(value as f64 / timescale as f64)
}

// The GStreamer objects are reference counted and thread safe; the pointers
// are only used behind the player's mutex.
unsafe impl Send for MseSource {}

impl MseSource {
    pub fn new() -> Result<MseSource, String> {
        let media_source = unsafe { gst_media_source_new() };
        if media_source.is_null() {
            return Err("gst_media_source_new returned null".to_string());
        }
        Ok(MseSource {
            media_source,
            buffers: HashMap::new(),
            next_id: 1,
            attached: false,
        })
    }

    pub fn is_type_supported(content_type: &str) -> bool {
        let Ok(content_type) = CString::new(content_type) else {
            return false;
        };
        unsafe { gst_media_source_is_type_supported(content_type.as_ptr()) != 0 }
    }

    /// Attaches this media source to the `msesrc` that playbin created. The
    /// ready state only becomes open once this happened.
    pub fn attach(&mut self, element: &gst::Element) {
        if self.attached {
            return;
        }
        unsafe {
            gst_media_source_attach(self.media_source, element.as_ptr() as *mut GstMseSrc);
        }
        self.attached = true;
    }

    pub fn ready_state(&self) -> u32 {
        let state = unsafe { gst_media_source_get_ready_state(self.media_source) };
        (state as u32).min(READY_STATE_ENDED)
    }

    pub fn duration(&self) -> Option<f64> {
        let duration = unsafe { gst_media_source_get_duration(self.media_source) };
        if duration == u64::MAX {
            None
        } else {
            Some(duration as f64 / NSECONDS)
        }
    }

    pub fn set_duration(&mut self, duration: Option<f64>) -> Result<(), String> {
        let value = match duration {
            Some(duration) if duration.is_finite() && duration >= 0.0 => {
                (duration * NSECONDS) as u64
            },
            _ => u64::MAX,
        };
        let mut error = std::ptr::null_mut();
        let ok = unsafe { gst_media_source_set_duration(self.media_source, value, &mut error) };
        match take_error(error) {
            Some(message) => Err(message),
            None if ok == 0 => Err("could not set the media source duration".to_string()),
            None => Ok(()),
        }
    }

    pub fn add_source_buffer(&mut self, content_type: &str) -> Result<u64, String> {
        let ptr = self.create_buffer(content_type)?;
        let id = self.next_id;
        self.next_id += 1;
        self.buffers.insert(
            id,
            BufferEntry {
                ptr,
                content_type: content_type.to_string(),
                timestamp_offset: 0.0,
                timescale: None,
                append_window_start: 0.0,
                append_window_end: f64::INFINITY,
                segments: Vec::new(),
            },
        );
        Ok(id)
    }

    fn create_buffer(&self, content_type: &str) -> Result<*mut GstSourceBuffer, String> {
        let content_type = CString::new(content_type).map_err(|_| "type has a NUL byte")?;
        let mut error = std::ptr::null_mut();
        let buffer = unsafe {
            gst_media_source_add_source_buffer(self.media_source, content_type.as_ptr(), &mut error)
        };
        if buffer.is_null() {
            return Err(take_error(error).unwrap_or_else(|| "no source buffer".to_string()));
        }
        Ok(buffer)
    }

    pub fn remove_source_buffer(&mut self, id: u64) -> Result<(), String> {
        let Some(entry) = self.buffers.remove(&id) else {
            return Ok(());
        };
        let mut error = std::ptr::null_mut();
        let ok = unsafe {
            gst_media_source_remove_source_buffer(self.media_source, entry.ptr, &mut error)
        };
        let message = take_error(error);
        unsafe {
            gst_object_unref(entry.ptr as *mut c_void);
        }
        match message {
            Some(message) => Err(message),
            None if ok == 0 => Err("could not remove the source buffer".to_string()),
            None => Ok(()),
        }
    }

    fn buffer(&self, id: u64) -> Result<*mut GstSourceBuffer, String> {
        self.buffers
            .get(&id)
            .map(|entry| entry.ptr)
            .ok_or_else(|| format!("no source buffer {id}"))
    }

    pub fn append(&mut self, id: u64, data: &[u8]) -> Result<(), String> {
        let buffer = self.buffer(id)?;
        let Some(entry) = self.buffers.get_mut(&id) else {
            return Err(format!("no source buffer {id}"));
        };
        if let Some(timescale) = init_timescale(data) {
            entry.timescale = Some(timescale);
        }
        let timestamp_offset = entry.timestamp_offset;
        let window_start = entry.append_window_start;
        let window_end = entry.append_window_end;
        let start = entry
            .timescale
            .and_then(|timescale| first_fragment_start(data, timescale))
            .map(|start| start + timestamp_offset);
        if data.is_empty() {
            return Ok(());
        }
        // The append window is applied to whole segments: a segment that
        // starts outside the window is not appended at all.
        if let Some(start) = start &&
            (start < window_start || start >= window_end)
        {
            return Ok(());
        }
        unsafe {
            let gst_buffer =
                gst_buffer_new_allocate(std::ptr::null_mut(), data.len(), std::ptr::null_mut());
            if gst_buffer.is_null() {
                return Err("could not allocate a GstBuffer".to_string());
            }
            gst_buffer_fill(
                gst_buffer,
                0,
                data.as_ptr() as *const c_void,
                data.len(),
            );
            let mut error = std::ptr::null_mut();
            // `append_buffer` takes ownership of the buffer (transfer full).
            let ok = gst_source_buffer_append_buffer(buffer, gst_buffer, &mut error);
            let message = take_error(error);
            match message {
                Some(message) => return Err(message),
                None if ok == 0 => {
                    return Err("the source buffer refused the data".to_string());
                },
                None => {}
            }
        }
        if let Some(entry) = self.buffers.get_mut(&id) {
            if let (Some(previous_start), Some(timestamp)) =
                (entry.segments.last().and_then(|segment| segment.start), start)
            {
                if let Some(previous) = entry.segments.last_mut() &&
                    previous.end.is_none() &&
                    timestamp > previous_start
                {
                    previous.end = Some(timestamp);
                }
            }
            entry.segments.push(Segment {
                bytes: data.to_vec(),
                start,
                end: None,
            });
        }
        Ok(())
    }

    /// Removes the coded frames in `[start, end)` from a source buffer.
    ///
    /// Upstream 1.24.2 has a stub for this call: it returns TRUE and removes
    /// nothing. Foxium patch 0005 fills it in for the track buffers that the
    /// library already keeps, so the sample map and `buffered` follow the
    /// removal.
    pub fn remove_range(&mut self, id: u64, start: f64, end: f64) -> Result<(), String> {
        let buffer = self.buffer(id)?;
        if !start.is_finite() || !end.is_finite() || start >= end {
            return Ok(());
        }
        let start = (start.max(0.0) * NSECONDS) as u64;
        let end = (end.max(0.0) * NSECONDS) as u64;
        let mut error = std::ptr::null_mut();
        let ok = unsafe { gst_source_buffer_remove(buffer, start, end, &mut error) };
        match take_error(error) {
            Some(message) => Err(message),
            None if ok == 0 => Err("the source buffer refused the removal".to_string()),
            None => Ok(()),
        }
    }

    pub fn set_timestamp_offset(&mut self, id: u64, offset: f64) -> Result<(), String> {
        let buffer = self.buffer(id)?;
        let mut error = std::ptr::null_mut();
        let ok = unsafe {
            gst_source_buffer_set_timestamp_offset(
                buffer,
                (offset.max(0.0) * NSECONDS) as u64,
                &mut error,
            )
        };
        match take_error(error) {
            Some(message) if ok == 0 => Err(message),
            _ => {
                if let Some(entry) = self.buffers.get_mut(&id) {
                    entry.timestamp_offset = offset.max(0.0);
                }
                Ok(())
            },
        }
    }

    /// The append window is kept by Foxium, not by the plugin.
    ///
    /// GStreamer 1.24 rejects every value for the window start: the check in
    /// `gst_source_buffer_set_append_window_start()` is inverted, so it treats
    /// any start that is smaller than the end as an error. The window is
    /// therefore applied to whole segments when data is appended.
    pub fn set_append_window(&mut self, id: u64, start: f64, end: f64) -> Result<(), String> {
        let Some(entry) = self.buffers.get_mut(&id) else {
            return Err(format!("no source buffer {id}"));
        };
        entry.append_window_start = start.max(0.0);
        entry.append_window_end = if end.is_finite() { end } else { f64::INFINITY };
        Ok(())
    }

    pub fn set_append_mode(&mut self, id: u64, sequence: bool) -> Result<(), String> {
        let buffer = self.buffer(id)?;
        let mut error = std::ptr::null_mut();
        let ok = unsafe {
            gst_source_buffer_set_append_mode(
                buffer,
                if sequence { APPEND_MODE_SEQUENCE } else { 0 },
                &mut error,
            )
        };
        match take_error(error) {
            Some(message) if ok == 0 => Err(message),
            _ => Ok(()),
        }
    }

    pub fn abort(&mut self, id: u64) -> Result<(), String> {
        let buffer = self.buffer(id)?;
        let mut error = std::ptr::null_mut();
        let ok = unsafe { gst_source_buffer_abort(buffer, &mut error) };
        match take_error(error) {
            Some(message) if ok == 0 => Err(message),
            _ => Ok(()),
        }
    }

    pub fn updating(&self, id: u64) -> bool {
        match self.buffers.get(&id) {
            Some(entry) => unsafe { gst_source_buffer_get_updating(entry.ptr) != 0 },
            None => false,
        }
    }

    pub fn buffered(&self, id: u64) -> Vec<Range<f64>> {
        let Ok(buffer) = self.buffer(id) else {
            return Vec::new();
        };
        let mut error = std::ptr::null_mut();
        let array = unsafe { gst_source_buffer_get_buffered(buffer, &mut error) };
        let _ = take_error(error);
        if array.is_null() {
            return Vec::new();
        }
        let ranges = unsafe {
            let raw = &*array;
            if raw.data.is_null() || raw.len == 0 {
                Vec::new()
            } else {
                let intervals = std::slice::from_raw_parts(
                    raw.data as *const GstSourceBufferInterval,
                    raw.len as usize,
                );
                intervals
                    .iter()
                    .map(|interval| Range {
                        start: interval.start as f64 / NSECONDS,
                        end: interval.end as f64 / NSECONDS,
                    })
                    .collect()
            }
        };
        free_array(array);
        ranges
    }

    /// The union of the buffered ranges of all source buffers, merged where
    /// they touch. This is what the media element reports as `buffered`.
    pub fn all_buffered(&self) -> Vec<Range<f64>> {
        let mut ranges: Vec<Range<f64>> = self
            .buffers
            .keys()
            .flat_map(|id| self.buffered(*id))
            .collect();
        ranges.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged: Vec<Range<f64>> = Vec::new();
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end + 0.001 => {
                    last.end = last.end.max(range.end);
                },
                _ => merged.push(range),
            }
        }
        merged
    }

    pub fn end_of_stream(&mut self) -> Result<(), String> {
        let mut error = std::ptr::null_mut();
        let ok = unsafe { gst_media_source_end_of_stream(self.media_source, 0, &mut error) };
        match take_error(error) {
            Some(message) if ok == 0 => Err(message),
            _ => Ok(()),
        }
    }
}

impl Drop for MseSource {
    fn drop(&mut self) {
        if self.attached {
            unsafe {
                gst_media_source_detach(self.media_source);
            }
        }
        for (_, entry) in self.buffers.drain() {
            unsafe {
                gst_object_unref(entry.ptr as *mut c_void);
            }
        }
        unsafe {
            gst_object_unref(self.media_source as *mut c_void);
        }
    }
}
