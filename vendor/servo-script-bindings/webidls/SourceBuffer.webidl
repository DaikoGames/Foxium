/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/media-source/#sourcebuffer

[Exposed=Window]
interface SourceBuffer : EventTarget {
  [SetterThrows] attribute double timestampOffset;
  readonly attribute TimeRanges buffered;
  readonly attribute boolean updating;
  [SetterThrows] attribute double appendWindowStart;
  [SetterThrows] attribute double appendWindowEnd;
  [SetterThrows] attribute AppendMode mode;
  attribute EventHandler onupdate;
  attribute EventHandler onupdateend;
  attribute EventHandler onerror;
  attribute EventHandler onabort;
  [Throws] undefined appendBuffer(BufferSource data);
  undefined abort();
  [Throws] undefined remove(double start, double end);
};

enum AppendMode {
  "segments",
  "sequence"
};
