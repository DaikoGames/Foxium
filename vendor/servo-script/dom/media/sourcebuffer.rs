/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/media-source/#sourcebuffer>
//!
//! One DOM source buffer per backend source buffer. The bytes go straight to
//! the backend, which parses them and keeps the buffered ranges; the DOM only
//! queues the events and reports the state the backend has.

use std::cell::Cell;
use std::time::Duration;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::MediaSourceMethods;
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::Bindings::TimeRangesBinding::TimeRangesMethods;
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::embedded_content::htmlmediaelement::HTMLMediaElement;
use crate::dom::media::mediasource::MediaSource;
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};
use crate::event_loop::timers::OneshotTimerCallback;

#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    media_source: Dom<MediaSource>,
    type_: DomRefCell<DOMString>,
    /// The id of this buffer in the media backend.
    backend_id: Cell<u64>,
    updating: Cell<bool>,
    timestamp_offset: Cell<f64>,
    append_window_start: Cell<f64>,
    append_window_end: Cell<f64>,
    sequence_mode: Cell<bool>,
    /// `false` once the buffer was removed from its media source.
    attached: Cell<bool>,
}

impl SourceBuffer {
    fn new_inherited(
        media_source: &MediaSource,
        type_: DOMString,
        backend_id: u64,
    ) -> SourceBuffer {
        SourceBuffer {
            eventtarget: EventTarget::new_inherited(),
            media_source: Dom::from_ref(media_source),
            type_: DomRefCell::new(type_),
            backend_id: Cell::new(backend_id),
            updating: Cell::new(false),
            timestamp_offset: Cell::new(0.0),
            append_window_start: Cell::new(0.0),
            append_window_end: Cell::new(f64::INFINITY),
            sequence_mode: Cell::new(false),
            attached: Cell::new(true),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        media_source: &MediaSource,
        type_: DOMString,
        backend_id: u64,
    ) -> DomRoot<SourceBuffer> {
        reflect_dom_object(
            cx,
            Box::new(SourceBuffer::new_inherited(media_source, type_, backend_id)),
            global,
        )
    }

    pub(crate) fn backend_id(&self) -> u64 {
        self.backend_id.get()
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.updating.get()
    }

    pub(crate) fn detached_from_media_source(&self) {
        self.attached.set(false);
        self.updating.set(false);
    }

    fn fire(&self, cx: &mut JSContext, type_: &str) {
        let event = Event::new(
            cx,
            &self.global(),
            Atom::from(type_),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        let target = self.upcast::<EventTarget>();
        event.fire(cx, target);
    }

    fn element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.media_source.attached_element()
    }

    fn is_open(&self) -> bool {
        self.attached.get() && self.media_source.ready_state_is_open()
    }

    /// Queues the final `updateend` once the backend is no longer processing.
    /// The backend processes appends asynchronously, so the DOM polls it
    /// instead of guessing when the work is done.
    fn schedule_update_end(&self) {
        let this = Trusted::new(self);
        let callback = OneshotTimerCallback::SourceBufferUpdate(SourceBufferUpdateTimer {
            buffer: this,
        });
        let _ = self
            .global()
            .schedule_callback(callback, Duration::from_millis(10));
    }

    pub(crate) fn poll_backend_update(&self, cx: &mut JSContext) {
        if !self.updating.get() {
            return;
        }
        let id = self.backend_id.get();
        let busy = self
            .element()
            .is_some_and(|element| element.media_source_buffer_updating(id));
        if busy {
            self.schedule_update_end();
        } else {
            self.updating.set(false);
            self.fire(cx, "updateend");
        }
    }

    fn fail(&self, cx: &mut JSContext) {
        self.updating.set(false);
        self.fire(cx, "error");
        self.fire(cx, "updateend");
    }
}

/// Timer callback that checks whether the backend finished the last append,
/// remove or abort of this source buffer.
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct SourceBufferUpdateTimer {
    buffer: Trusted<SourceBuffer>,
}

impl SourceBufferUpdateTimer {
    pub(crate) fn invoke(self, cx: &mut JSContext) {
        self.buffer.root().poll_backend_update(cx);
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.timestamp_offset.get())
    }

    fn SetTimestampOffset(&self, value: Finite<f64>) -> Fallible<()> {
        if self.updating.get() {
            return Err(Error::InvalidState(None));
        }
        if !self.is_open() {
            return Err(Error::InvalidState(None));
        }
        let offset = *value;
        if let Some(element) = self.element() &&
            let Err(error) = element.set_media_source_timestamp_offset(self.backend_id.get(), offset)
        {
            return Err(Error::InvalidState(Some(error)));
        }
        self.timestamp_offset.set(offset);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    fn SetAppendWindowStart(&self, value: Finite<f64>) -> Fallible<()> {
        if self.updating.get() {
            return Err(Error::InvalidState(None));
        }
        let start = *value;
        if start < 0.0 || start >= self.append_window_end.get() {
            return Err(Error::Type(
                c"appendWindowStart must be between zero and appendWindowEnd".to_owned(),
            ));
        }
        if let Some(element) = self.element() &&
            let Err(error) = element.set_media_source_append_window(
                self.backend_id.get(),
                start,
                self.append_window_end.get(),
            )
        {
            return Err(Error::InvalidState(Some(error)));
        }
        self.append_window_start.set(start);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_end.get())
    }

    fn SetAppendWindowEnd(&self, value: Finite<f64>) -> Fallible<()> {
        if self.updating.get() {
            return Err(Error::InvalidState(None));
        }
        let end = *value;
        if end.is_nan() || end <= self.append_window_start.get() {
            return Err(Error::Type(
                c"appendWindowEnd must be after appendWindowStart".to_owned(),
            ));
        }
        if let Some(element) = self.element() &&
            let Err(error) = element.set_media_source_append_window(
                self.backend_id.get(),
                self.append_window_start.get(),
                end,
            )
        {
            return Err(Error::InvalidState(Some(error)));
        }
        self.append_window_end.set(end);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn Buffered(&self, cx: &mut JSContext) -> DomRoot<TimeRanges> {
        let ranges = match self.element() {
            Some(element) => element.media_source_buffer_buffered(self.backend_id.get()),
            None => TimeRangesContainer::default(),
        };
        TimeRanges::new(cx, self.global().as_window(), ranges)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(
        &self,
        cx: &mut JSContext,
        data: ArrayBufferViewOrArrayBuffer,
    ) -> Fallible<()> {
        if self.updating.get() || !self.is_open() {
            return Err(Error::InvalidState(None));
        }
        let Some(element) = self.element() else {
            return Err(Error::InvalidState(None));
        };

        let bytes = get_buffer_source_slice(&data, cx.no_gc()).to_vec();
        self.updating.set(true);
        self.fire(cx, "update");
        match element.append_media_source_data(self.backend_id.get(), bytes) {
            Ok(()) => self.schedule_update_end(),
            Err(error) => {
                debug!("appendBuffer failed: {error}");
                self.fail(cx);
            },
        }
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self, cx: &mut JSContext) {
        if !self.attached.get() {
            return;
        }
        if let Some(element) = self.element() {
            element.abort_media_source_buffer(self.backend_id.get());
        }
        if self.updating.get() {
            self.updating.set(false);
            self.fire(cx, "abort");
            self.fire(cx, "updateend");
        }
        self.media_source.reopen_after_abort(cx);
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, cx: &mut JSContext, start: Finite<f64>, end: Finite<f64>) -> Fallible<()> {
        if self.updating.get() || !self.is_open() {
            return Err(Error::InvalidState(None));
        }
        let mut start = *start;
        let mut end = *end;
        if start.is_nan() || end.is_nan() || start < 0.0 || end < 0.0 || start >= end {
            return Err(Error::Type(
                c"remove needs a start that is smaller than its end and not negative".to_owned(),
            ));
        }
        let duration = self.media_source.Duration();
        if duration.is_finite() {
            start = start.min(duration);
            end = end.min(duration);
        }
        if start >= end {
            // Nothing on the timeline is inside the range.
            return Ok(());
        }
        let Some(element) = self.element() else {
            return Err(Error::InvalidState(None));
        };
        self.updating.set(true);
        self.fire(cx, "updatestart");
        match element.remove_media_source_range(self.backend_id.get(), start, end) {
            Ok(()) => {
                // The backend removes the range in the call itself, so the
                // update finishes at once: update, then updateend.
                self.updating.set(false);
                self.fire(cx, "update");
                self.fire(cx, "updateend");
                Ok(())
            },
            Err(error) => {
                debug!("SourceBuffer.remove failed: {error}");
                self.fail(cx);
                Err(Error::InvalidState(Some(error)))
            },
        }
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        if self.sequence_mode.get() {
            AppendMode::Sequence
        } else {
            AppendMode::Segments
        }
    }

    fn SetMode(&self, value: AppendMode) -> Fallible<()> {
        if self.updating.get() {
            return Err(Error::InvalidState(None));
        }
        let sequence = value == AppendMode::Sequence;
        if let Some(element) = self.element() &&
            let Err(error) = element
                .set_media_source_append_mode(self.backend_id.get(), sequence)
        {
            return Err(Error::InvalidState(Some(error)));
        }
        self.sequence_mode.set(sequence);
        Ok(())
    }

    event_handler!(update, GetOnupdate, SetOnupdate);
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);
    event_handler!(error, GetOnerror, SetOnerror);
    event_handler!(abort, GetOnabort, SetOnabort);
}
