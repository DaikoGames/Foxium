/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/media-source/#mediasource

[Exposed=Window]
interface MediaSource : EventTarget {
  constructor();
  readonly attribute SourceBufferList sourceBuffers;
  readonly attribute SourceBufferList activeSourceBuffers;
  readonly attribute MediaSourceReadyState readyState;
  [SetterThrows] attribute unrestricted double duration;
  static boolean isTypeSupported(DOMString type);
  [NewObject, Throws] SourceBuffer addSourceBuffer(DOMString type);
  [Throws] undefined removeSourceBuffer(SourceBuffer sourceBuffer);
  [Throws] undefined endOfStream(optional MediaSourceEndOfStreamError error);
  attribute EventHandler onsourceopen;
  attribute EventHandler onsourceended;
  attribute EventHandler onsourceclose;
};

enum MediaSourceReadyState {
  "closed",
  "open",
  "ended"
};

enum MediaSourceEndOfStreamError {
  "network",
  "decode"
};

// The Media Source Extensions specification extends `URL` with an overload
// for a `MediaSource` object.
partial interface URL {
  static DOMString createObjectURL(MediaSource mediaSource);
};
