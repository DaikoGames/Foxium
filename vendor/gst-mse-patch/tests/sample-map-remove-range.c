/*
 * Test for the GStreamer MSE source buffer sample map (G4.14).
 *
 * The map holds the coded samples of one track. `remove_range()` removes a
 * time range; msesrc and GstSourceBuffer call it when a source buffer grows
 * past its quota, to drop media that is more than 5 s behind the play
 * position.
 *
 * Two cases must not touch the end iterator of the sample sequence:
 *  - an empty map (nothing to remove), and
 *  - a range whose end is past the last sample (drop everything).
 *
 * GSequence has one iterator for "end", and g_sequence_iter_next() on it
 * returns itself. A loop that accepts it as a sample never ends: it prints
 * one GLib critical per turn and grows a GList until the process dies. This
 * test runs the two cases with G_DEBUG=fatal-criticals, so the first critical
 * stops it instead of spinning.
 *
 * Build: vendor/gst-mse-patch/tests/run-sample-map-test.sh
 */
#include <gst/gst.h>

typedef struct _GstMediaSourceSampleMap GstMediaSourceSampleMap;

extern GstMediaSourceSampleMap *gst_media_source_sample_map_new (void);
extern void gst_media_source_sample_map_add (GstMediaSourceSampleMap *self,
    GstSample *sample);
extern gsize gst_media_source_sample_map_remove_range (
    GstMediaSourceSampleMap *self, GstClockTime earliest, GstClockTime latest);
extern GstClockTime gst_media_source_sample_map_get_highest_end_time (
    GstMediaSourceSampleMap *self);
extern guint gst_media_source_sample_map_get_size (
    GstMediaSourceSampleMap *self);

static GstSample *
make_sample (guint index, GstClockTime pts, GstClockTime duration)
{
  GstBuffer *buffer = gst_buffer_new_allocate (NULL, 4096, NULL);
  GST_BUFFER_PTS (buffer) = pts;
  GST_BUFFER_DTS (buffer) = pts;
  GST_BUFFER_DURATION (buffer) = duration;
  GstCaps *caps = gst_caps_new_simple ("video/x-test", "index", G_TYPE_UINT,
      index, NULL);
  GstSample *sample = gst_sample_new (buffer, caps, NULL, NULL);
  gst_buffer_unref (buffer);
  gst_caps_unref (caps);
  return sample;
}

static gboolean
add_sample (GstMediaSourceSampleMap *map, guint index, GstClockTime pts,
    GstClockTime duration)
{
  GstSample *sample = make_sample (index, pts, duration);
  gst_media_source_sample_map_add (map, sample);
  gst_sample_unref (sample);
  return TRUE;
}

static void
check (const char *name, gboolean ok)
{
  g_printerr ("%s: %s\n", ok ? "PASS" : "FAIL", name);
  if (!ok) {
    exit (1);
  }
}

int
main (void)
{
  gst_init (NULL, NULL);

  /* 1. An empty map has nothing to remove. Before the fix this turned into
   * an endless loop of `g_sequence_get: assertion '!is_end (iter)'`. */
  GstMediaSourceSampleMap *empty = gst_media_source_sample_map_new ();
  gsize removed = gst_media_source_sample_map_remove_range (empty, 0,
      100 * GST_SECOND);
  check ("empty map removes nothing", removed == 0);
  check ("empty map stays empty", gst_media_source_sample_map_get_size (empty)
      == 0);
  gst_object_unref (empty);

  /* 2. A range that ends past the last sample removes every sample and
   * stops at the end iterator. */
  GstMediaSourceSampleMap *map = gst_media_source_sample_map_new ();
  for (guint i = 0; i < 5; i++) {
    add_sample (map, i, i * GST_SECOND, GST_SECOND);
  }
  check ("five samples added", gst_media_source_sample_map_get_size (map) == 5);
  removed = gst_media_source_sample_map_remove_range (map, 0, 100 * GST_SECOND);
  check ("range past the end removes all five", removed == 5 * 4096);
  check ("map is empty after the wide range",
      gst_media_source_sample_map_get_size (map) == 0);
  gst_object_unref (map);

  /* 3. A small range removes only the samples inside it. */
  GstMediaSourceSampleMap *partial = gst_media_source_sample_map_new ();
  for (guint i = 0; i < 5; i++) {
    add_sample (partial, i, i * GST_SECOND, GST_SECOND);
  }
  removed = gst_media_source_sample_map_remove_range (partial, 0,
      1500 * GST_MSECOND);
  check ("small range removes two samples", removed == 2 * 4096);
  check ("three samples stay", gst_media_source_sample_map_get_size (partial)
      == 3);
  gst_object_unref (partial);

  /* 4. One sample: its end time is known. Before the fix this returned
   * GST_CLOCK_TIME_NONE. */
  GstMediaSourceSampleMap *single = gst_media_source_sample_map_new ();
  add_sample (single, 0, 2 * GST_SECOND, GST_SECOND);
  GstClockTime highest =
      gst_media_source_sample_map_get_highest_end_time (single);
  check ("one sample reports its end time", highest == 3 * GST_SECOND);
  gst_object_unref (single);

  g_printerr ("all sample map checks passed\n");
  return 0;
}
