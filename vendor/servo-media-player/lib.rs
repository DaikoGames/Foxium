/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;
use std::time::Duration;

extern crate servo_media_streams as streams;
extern crate servo_media_traits;

pub mod audio;
pub mod context;
pub mod metadata;
pub mod video;

use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericSender};
use servo_media_traits::MediaInstance;
use streams::registry::MediaStreamId;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlaybackState {
    Stopped,
    Buffering,
    Paused,
    Playing,
}

#[derive(Debug, PartialEq)]
pub enum PlayerError {
    /// Backend specific error.
    Backend(String),
    /// Could not push buffer contents to the player.
    BufferPushFailed,
    /// The player cannot consume more data.
    EnoughData,
    /// Setting End Of Stream failed.
    EOSFailed,
    /// The media stream is not seekable.
    NonSeekableStream,
    /// Tried to seek out of range.
    SeekOutOfRange,
    /// Setting an audio or video stream failed.
    /// Possibly because the type of source is not PlayerSource::Stream.
    SetStreamFailed,
    // Setting an audio or video track failed.
    SetTrackFailed,
}

pub type SeekLockMsg = (bool, GenericSender<()>);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SeekLock {
    pub lock_channel: GenericSender<SeekLockMsg>,
}

impl SeekLock {
    pub fn unlock(&self, result: bool) {
        let (ack_sender, ack_recv) =
            generic_channel::channel::<()>().expect("Could not create IPC channel");
        self.lock_channel.send((result, ack_sender)).unwrap();
        ack_recv.recv().unwrap()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlayerEvent {
    EndOfStream,
    /// The player has enough data. The client should stop pushing data into.
    EnoughData,
    Error(String),
    VideoFrameUpdated,
    MetadataUpdated(metadata::Metadata),
    // The `None` value means the duration is unknown, in which case this is likely a live stream.
    DurationChanged(Option<Duration>),
    /// The internal player queue is running out of data. The client should start
    /// pushing more data.
    NeedData,
    PositionChanged(f64),
    /// The player needs the data to perform a seek to the given offset in bytes.
    /// The next push_data should get the buffers from the new offset.
    /// The player will be blocked until the user unlocks it through
    /// the given SeekLock instance.
    /// This event is only received for seekable stream types.
    SeekData(u64, SeekLock),
    /// The player has performed a seek to the given time offset in seconds.
    SeekDone(f64),
    StateChanged(PlaybackState),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum StreamType {
    /// No seeking is supported in the stream, such as a live stream.
    Stream,
    /// The stream is seekable.
    Seekable,
    /// The bytes come from Media Source Extensions source buffers, not from a
    /// single stream. Each source buffer has its own data and timeline.
    MediaSource,
}

pub trait Player: Send + MediaInstance {
    fn play(&self) -> Result<(), PlayerError>;
    fn pause(&self) -> Result<(), PlayerError>;
    fn paused(&self) -> bool;
    fn can_resume(&self) -> bool;
    fn stop(&self) -> Result<(), PlayerError>;
    fn seek(&self, time: f64) -> Result<(), PlayerError>;
    fn seekable(&self) -> Vec<Range<f64>>;
    fn set_mute(&self, muted: bool) -> Result<(), PlayerError>;
    fn muted(&self) -> bool;
    fn set_volume(&self, volume: f64) -> Result<(), PlayerError>;
    fn volume(&self) -> f64;
    fn set_input_size(&self, size: u64) -> Result<(), PlayerError>;
    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError>;
    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError>;
    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError>;
    fn playback_rate(&self) -> f64;
    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError>;
    fn end_of_stream(&self) -> Result<(), PlayerError>;
    /// Get the list of time ranges in seconds that have been buffered.
    fn buffered(&self) -> Vec<Range<f64>>;
    /// Set the stream to be played by the player.
    /// Only a single stream of the same type (audio or video) can be set.
    /// Subsequent calls with a stream of the same type will override the previously
    /// set stream.
    /// This method requires the player to be constructed with StreamType::Stream.
    /// It is important to give the correct value of `only_stream` indicating
    /// that the audio or video stream being set is the only one expected.
    /// Subsequent calls to `set_stream` after the `only_stream` flag has been
    /// set to true will fail.
    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError>;
    /// If player's rendering draws using GL textures
    fn render_use_gl(&self) -> bool;
    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;
    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;

    // Media Source Extensions. The default bodies say "not supported", so a
    // backend without MSE keeps compiling and reports the truth. A backend
    // with MSE (GStreamer) returns a real source buffer for each DOM
    // `SourceBuffer`, so audio and video are independent.

    /// Creates a source buffer for `content_type` and returns its backend id.
    fn create_source_buffer(&self, _content_type: &str) -> Result<u64, PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    /// Queues one media segment for a source buffer. The backend parses it
    /// asynchronously; `source_buffer_updating` says when it is done.
    fn append_source_buffer(&self, _id: u64, _data: Vec<u8>) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    /// Removes the coded frames in `[start, end)` from a source buffer.
    fn remove_source_buffer_range(
        &self,
        _id: u64,
        _start: f64,
        _end: f64,
    ) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    fn set_source_buffer_timestamp_offset(
        &self,
        _id: u64,
        _offset: f64,
    ) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    fn set_source_buffer_append_window(
        &self,
        _id: u64,
        _start: f64,
        _end: f64,
    ) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    /// Replaces the append mode of a source buffer. `sequence` puts segments
    /// one after the other on the timeline of the source buffer.
    fn set_source_buffer_append_mode(
        &self,
        _id: u64,
        _sequence: bool,
    ) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    /// The ranges of media in this source buffer that can be played.
    fn source_buffer_buffered(&self, _id: u64) -> Vec<Range<f64>> {
        Vec::new()
    }

    /// `true` while the backend still processes an append, remove or abort.
    fn source_buffer_updating(&self, _id: u64) -> bool {
        false
    }

    fn remove_source_buffer(&self, _id: u64) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    fn abort_source_buffer(&self, _id: u64) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }

    /// 0 = closed, 1 = open, 2 = ended. The media source is only open after
    /// the backend attached it to its source element, so a page must wait for
    /// `sourceopen` before it adds source buffers.
    fn media_source_ready_state(&self) -> u32 {
        0
    }

    /// The duration of the media source, once the page or the backend set it.
    fn media_source_duration(&self) -> Option<f64> {
        None
    }

    fn set_media_source_duration(&self, _duration: Option<f64>) -> Result<(), PlayerError> {
        Err(PlayerError::Backend(
            "Media Source Extensions are not supported by this backend".to_string(),
        ))
    }
}
