/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/media-source/#mediasource>
//!
//! The object mirrors a real GStreamer media source: every DOM `SourceBuffer`
//! owns one backend source buffer, with its own data, timeline offset and
//! buffered ranges. See `docs/M2_G4_10_INVESTIGATION.md`.

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::ServoMedia;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    MediaSourceEndOfStreamError, MediaSourceMethods, MediaSourceReadyState,
};
use crate::dom::bindings::codegen::Bindings::HTMLMediaElementBinding::HTMLMediaElementMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::embedded_content::htmlmediaelement::HTMLMediaElement;
use crate::dom::media::sourcebuffer::SourceBuffer;
use crate::dom::media::sourcebufferlist::SourceBufferList;
use crate::dom::window::Window;
use crate::tasks::task_source::TaskSource;

#[derive(Clone, Copy, Debug, Eq, JSTraceable, MallocSizeOf, PartialEq)]
pub(crate) enum MediaSourceState {
    Closed,
    Open,
    Ended,
}

#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    ready_state: Cell<MediaSourceState>,
    source_buffers: Dom<SourceBufferList>,
    active_source_buffers: Dom<SourceBufferList>,
    element: MutNullableDom<HTMLMediaElement>,
    duration: Cell<f64>,
}

impl MediaSource {
    fn new_inherited(cx: &mut JSContext, global: &Window) -> MediaSource {
        MediaSource {
            eventtarget: EventTarget::new_inherited(),
            ready_state: Cell::new(MediaSourceState::Closed),
            source_buffers: Dom::from_ref(&*SourceBufferList::new(cx, global)),
            active_source_buffers: Dom::from_ref(&*SourceBufferList::new(cx, global)),
            element: Default::default(),
            duration: Cell::new(f64::NAN),
        }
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

    /// Fire one of the media source events as a media element task.
    fn queue_fire(&self, type_: &'static str) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .to_sendable()
            .queue(task!(fire_media_source_event: move |cx| {
                this.root().fire(cx, type_);
            }));
    }

    /// <https://w3c.github.io/media-source/#can-type-be-supported>
    ///
    /// The answer comes from the GStreamer media source backend, so a type is
    /// only accepted when the backend can parse it.
    pub(crate) fn is_supported(type_: &str) -> bool {
        let media = ServoMedia::get();
        // Two checks, because the media source backend accepts a container it
        // does not know as long as no codec is named. The registry knows which
        // containers and codecs this machine can parse and decode.
        media.supports_media_source_type(type_) &&
            !matches!(
                media.can_play_type(type_),
                servo_media::SupportsMediaType::No
            )
    }

    pub(crate) fn ready_state_is_ended(&self) -> bool {
        self.ready_state.get() == MediaSourceState::Ended
    }

    pub(crate) fn ready_state_is_open(&self) -> bool {
        self.ready_state.get() == MediaSourceState::Open
    }

    pub(crate) fn attached_element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.element.get().map(|element| DomRoot::from_ref(&*element))
    }

    /// The media element tells the object that it is now the media provider.
    /// The element only calls this after the backend reported the media source
    /// as open, so `sourceopen` is never fired too early.
    pub(crate) fn attach(&self, element: &HTMLMediaElement) {
        self.element.set(Some(element));
        if self.ready_state.get() != MediaSourceState::Open {
            self.ready_state.set(MediaSourceState::Open);
            self.queue_fire("sourceopen");
        }
    }

    /// The element went away, or started to load something else.
    pub(crate) fn detach(&self) {
        if self.element.get().is_none() {
            return;
        }
        self.element.set(None);
        self.ready_state.set(MediaSourceState::Closed);
        self.queue_fire("sourceclose");
    }

    /// `SourceBuffer.abort()` on an ended media source moves it back to open.
    pub(crate) fn reopen_after_abort(&self, cx: &mut JSContext) {
        if self.ready_state.get() == MediaSourceState::Ended {
            self.ready_state.set(MediaSourceState::Open);
            self.fire(cx, "sourceopen");
        }
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        let this = MediaSource::new_inherited(cx, global);
        reflect_dom_object_with_proto(cx, Box::new(this), global, proto)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self, _cx: &mut JSContext) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self, _cx: &mut JSContext) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.active_source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> MediaSourceReadyState {
        match self.ready_state.get() {
            MediaSourceState::Closed => MediaSourceReadyState::Closed,
            MediaSourceState::Open => MediaSourceReadyState::Open,
            MediaSourceState::Ended => MediaSourceReadyState::Ended,
        }
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        // The backend keeps the duration of the media source timeline.
        if let Some(element) = self.attached_element() &&
            let Some(duration) = element.media_source_duration()
        {
            return duration;
        }
        self.duration.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, value: f64) -> Fallible<()> {
        if self.ready_state.get() == MediaSourceState::Closed {
            return Err(Error::InvalidState(None));
        }
        if value.is_nan() || value < 0.0 {
            return Err(Error::InvalidState(None));
        }
        let Some(element) = self.attached_element() else {
            return Err(Error::InvalidState(None));
        };
        element.set_media_source_duration(Some(value));
        self.duration.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_global: &Window, type_: DOMString) -> bool {
        MediaSource::is_supported(&type_.str())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        if self.ready_state.get() != MediaSourceState::Open {
            return Err(Error::InvalidState(None));
        }
        if !MediaSource::is_supported(&type_.str()) {
            return Err(Error::NotSupported(Some(format!(
                "{type_} is not a supported media type"
            ))));
        }
        let Some(element) = self.attached_element() else {
            return Err(Error::InvalidState(None));
        };

        // Every DOM source buffer gets its own backend source buffer, so a
        // page can keep audio and video apart.
        let backend_id = element
            .create_media_source_buffer(&type_.str())
            .map_err(|error| Error::NotSupported(Some(error)))?;

        let global = self.global();
        let buffer = SourceBuffer::new(cx, &global, self, type_, backend_id);
        self.source_buffers.add(&buffer);
        self.active_source_buffers.add(&buffer);
        let event = Event::new(
            cx,
            &global,
            Atom::from("addsourcebuffer"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        let target = self.source_buffers.upcast::<EventTarget>();
        event.fire(cx, target);
        Ok(buffer)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, cx: &mut JSContext, source_buffer: &SourceBuffer) -> Fallible<()> {
        if self.ready_state.get() == MediaSourceState::Closed {
            return Err(Error::InvalidState(None));
        }
        if !self.source_buffers.contains(source_buffer) {
            return Err(Error::NotFound(None));
        }
        if source_buffer.is_updating() {
            return Err(Error::InvalidState(None));
        }

        self.source_buffers.remove(source_buffer);
        self.active_source_buffers.remove(source_buffer);
        if let Some(element) = self.attached_element() {
            element.remove_media_source_buffer(source_buffer.backend_id());
        }
        source_buffer.detached_from_media_source();
        let event = Event::new(
            cx,
            &self.global(),
            Atom::from("removesourcebuffer"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        let target = self.source_buffers.upcast::<EventTarget>();
        event.fire(cx, target);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(
        &self,
        cx: &mut JSContext,
        _error: Option<MediaSourceEndOfStreamError>,
    ) -> Fallible<()> {
        if self.ready_state.get() != MediaSourceState::Open {
            return Err(Error::InvalidState(None));
        }
        if let Some(element) = self.attached_element() {
            element.finish_media_source_stream();
        }
        self.ready_state.set(MediaSourceState::Ended);
        self.fire(cx, "sourceended");
        Ok(())
    }

    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}
