# Patched GStreamer MSE plugin for Foxium

GStreamer 1.24.2 ships the Media Source Extensions backend that Foxium uses.
Several defects in it stop real web players, and all are fixed here in a copy of
the library, not worked around in Foxium.

The patch touches the MSE library only. It adds no API and changes no public
type, so the Rust bindings keep working unchanged.

## 0001 source buffer quota

`gst-libs/gst/mse/gstsourcebuffer.c` limits one source buffer to 16 MiB
(`DEFAULT_BUFFER_SIZE`). Web players buffer more: YouTube keeps 30 to 60
seconds of video ahead of the play position, which is more than 16 MiB at 720p.
When the quota is reached, `gst_source_buffer_append_buffer()` fails with
`GST_MEDIA_SOURCE_ERROR_QUOTA_EXCEEDED` ("buffer is full"). Foxium reports the
failed append to the page, and YouTube reacts by stopping the player and
reloading the stream. Measured in the app before the patch: the append failed
after 18 s and the page built a new media source 0.2 s later.

The quota is a private constant with no setter, in 1.24.2 and in current
upstream. The patch raises it to 128 MiB. The library still evicts media more
than 5 seconds behind the play position on every append, so memory stays
bounded by the quota.

## 0002 msesrc ready state

`gst-libs/gst/mse/gstmsesrc.c` raises the ready state to `HAVE_METADATA` only
when **all** source buffers have an init segment. A page that adds its buffers
one after the other (YouTube: audio first, video later) delivers samples in
that window. Every sample calls `update_ready_state_for_sample()`, whose guard
needs `HAVE_METADATA`, so the guard fails and the ready state update is
skipped:

```
update_ready_state_for_sample: assertion
'self->ready_state >= GST_MSE_SRC_READY_STATE_HAVE_METADATA' failed
```

The transition is wrong; the guard is right. One source buffer with an init
segment already defines streams that msesrc creates and feeds, so the metadata
is known at that point. The patch raises the state at the first ready buffer,
which is before the first sample can arrive. Measured in the app on a two
buffer test page: 50 assertion lines before, 0 after.

## 0003 msesrc detached guard

`update_ready_state_for_sample()` asserts that a media source is attached.
Samples still arrive while the page replaces its media source. GStreamer 1.24
makes this a normal check; 1.24.2 asserts and returns. Measured in the app:
816 assertion lines in one 45 s YouTube run, 0 after the patch.

## 0004 sample map range

`gst_media_source_sample_map_remove_range()` loops over an end iterator
forever. `GSequence` has one end iterator, `g_sequence_get()` on it prints
`g_sequence_get: assertion '!is_end (iter)' failed`, and
`g_sequence_iter_next()` on it returns the same iterator. The loop accepted the
end iterator as a sample, so it never stopped. `GstSourceBuffer` calls the
function on every append that grows past the quota, to drop media that is more
than 5 s behind the play position. Any range that ends past the last sample
reaches the end iterator, and so does an empty map.

Measured in the app: at 181 s of YouTube playback the loop started, position
updates stopped, and the host wrote 38.6 million lines (3.9 GB) until it was
killed. After the patch the same page played past 7 minutes with no critical.

The patch also fixes `get_highest_end_time()`: it returned
`GST_CLOCK_TIME_NONE` for a map with exactly one sample, because the only
sample is the begin iterator.

`tests/run-sample-map-test.sh` builds a small C test against the library
sources and runs both cases with `G_DEBUG=fatal-criticals`. Before the patch
the test stops on the first case with the critical; after it, all checks pass.

## 0005 remove a range

`gst_source_buffer_remove()` in 1.24.2 is a stub: it returns `TRUE` and removes
nothing. Browsers call it to free buffered ranges the user has passed, and
players such as YouTube call it around a seek. The patch gives it the body the
1.24 branch and newer releases have: it rejects a removed or updating buffer,
removes the requested range from every track buffer with
`gst_media_source_track_buffer_remove_range()`, and updates the buffer size.
The sample map is what `gst_source_buffer_get_buffered()` reads, so the DOM
`buffered` ranges follow the removal.

## 0007 later initialization segments and faster seek resume

Two narrow fixes in the same MSE library files.

**Later initialization segments.** `on_received_init_segment()` in
`gstsourcebuffer.c` only created track buffers while
`processed_init_segment` was `FALSE` and threw every later initialization
segment away. A page that changes the video resolution or adds a track
mid-stream (YouTube does both) got no track buffer for the new track and no
reconfiguration at all: the samples of a new track were dropped with a
`g_return_val_if_fail` critical.

The patch processes every initialization segment. Tracks that are already
known keep their buffered samples and their timeline position
(`add_track_buffer()` matches tracks by their id); a new track gets its track
buffer, its feed task, the append mode and the timestamp offset of the source
buffer. `update_track_buffer_modes()` still runs only for the first segment,
because it resets the timestamps of a buffer that already holds data.

**Faster seek resume.** Each seek stops and joins the two track feed tasks.
A feed task waits for new data with a one second deadline
(`gst_media_source_track_buffer_await_eos_until`), so the join of each task
waited up to a second after its cancellation flag was set. Measured in the
app before the patch: about 1.5 s between setting `currentTime` and the first
new position. The patch adds `gst_media_source_track_buffer_wake()` and calls
it from `stop_track_feed()`; the wait now returns as soon as it is woken and
the task sees its cancellation flag. Measured after the patch: about 0.5 s to
0.75 s.

## Build

```
vendor/gst-mse-patch/build.sh
```

The script fetches `gst-plugins-bad-1.24.2.tar.xz` (checksum verified), applies
the patches, builds `libgstmse-1.0.so` and `libgstmse.so` with Meson and Ninja,
and copies them to `out/`. Meson is installed into `.cache/venv` when it is
missing. The build needs `cc`, `ninja`, `python3` and the GStreamer
development headers.

## Test

```
vendor/gst-mse-patch/tests/run-sample-map-test.sh
```

It builds against the sources in `.cache` (run the build script once first)
and needs no running browser. It stops on the first GLib critical.

## Use

`crates/foxium-engine/src/host_client.rs` gives the engine process
`LD_LIBRARY_PATH` and `GST_PLUGIN_PATH` pointing at `out/` when the plugin was
built, so the app loads the patched library and not the system one. Set
`FOXIUM_GST_MSE_DIR` to use a build from another directory.

## 0006 buffered ranges after a removal

`gst_source_buffer_get_buffered()` builds its first range from the first
buffered sample but never copies that sample's start time, so the leading
range always claimed to begin at 0 even after the data at the start of the
buffer was removed or evicted. The patch sets the start of the first range
from the first sample, and makes a removal whose range ends before the sample
it starts in remove nothing instead of one whole sample.

