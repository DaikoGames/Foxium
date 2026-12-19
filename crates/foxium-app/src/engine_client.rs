//! The seam between the GTK chrome and the engine host.
//!
//! G1 computes the page rectangle that stage G3 sends to the engine host as
//! `attach_viewport`. No process is started and no protocol message is sent in
//! G1. The units and the bounds are the ones in `M2_INPUT_AND_HOST.md` §2.5:
//! device pixels, `width`/`height` 1..=16384, `scale` 0.5..=4.0.

use gtk4::prelude::*;

/// Largest width or height the protocol accepts.
pub const MAX_SIZE: u32 = 16_384;

/// The rectangle the engine host must cover, in device pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

impl Viewport {
    /// Converts a logical-pixel rectangle to device pixels.
    ///
    /// Returns `None` for a size or a scale that the protocol rejects. The
    /// caller must then send nothing, not a clamped guess.
    pub fn new(x: f32, y: f32, width: f32, height: f32, scale: f32) -> Option<Self> {
        if !(0.5..=4.0).contains(&scale) || !scale.is_finite() {
            return None;
        }
        if !(width >= 2.0) || !(height >= 2.0) || !width.is_finite() || !height.is_finite() {
            return None;
        }

        let width = (width * scale).round() as u32;
        let height = (height * scale).round() as u32;
        if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE {
            return None;
        }

        Some(Self {
            x: (x * scale).round() as i32,
            y: (y * scale).round() as i32,
            width,
            height,
            scale,
        })
    }

    /// Reads the current rectangle of `widget` inside `window`.
    ///
    /// The position comes from `compute_bounds`; the size comes from the
    /// allocation, so the child window cannot be one pixel off (spike review
    /// S2-2).
    ///
    /// `compute_bounds` is relative to the window's content area, but the host
    /// window is an X child of the whole toplevel surface, which also holds the
    /// client-side decoration shadow. `surface_transform` is GTK's own offset
    /// from the surface origin to the window content, so the two spaces match
    /// exactly; without it the page sits 14 px left and 12 px above the chrome.
    pub fn from_widget(
        widget: &impl IsA<gtk4::Widget>,
        window: &impl IsA<gtk4::Window>,
    ) -> Option<Self> {
        let widget = widget.as_ref();
        let window = window.upcast_ref::<gtk4::Window>();
        let width = widget.allocated_width();
        let height = widget.allocated_height();
        let bounds = widget.compute_bounds(window)?;
        let (offset_x, offset_y) = gtk4::prelude::NativeExt::surface_transform(window);

        Self::new(
            bounds.x() + offset_x as f32,
            bounds.y() + offset_y as f32,
            width as f32,
            height as f32,
            window.scale_factor() as f32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_one_keeps_the_logical_size() {
        let viewport = Viewport::new(0.0, 92.0, 1280.0, 728.0, 1.0).expect("valid");
        assert_eq!(
            viewport,
            Viewport {
                x: 0,
                y: 92,
                width: 1280,
                height: 728,
                scale: 1.0,
            }
        );
    }

    #[test]
    fn scale_two_doubles_every_number() {
        let viewport = Viewport::new(0.0, 92.0, 1280.0, 728.0, 2.0).expect("valid");
        assert_eq!((viewport.y, viewport.width, viewport.height), (184, 2560, 1456));
    }

    #[test]
    fn a_tiny_widget_is_rejected() {
        assert!(Viewport::new(0.0, 0.0, 0.0, 100.0, 1.0).is_none());
        assert!(Viewport::new(0.0, 0.0, 1.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn a_bad_scale_is_rejected() {
        assert!(Viewport::new(0.0, 0.0, 100.0, 100.0, 0.0).is_none());
        assert!(Viewport::new(0.0, 0.0, 100.0, 100.0, 9.0).is_none());
        assert!(Viewport::new(0.0, 0.0, 100.0, 100.0, f32::NAN).is_none());
    }

    #[test]
    fn an_oversized_rectangle_is_rejected() {
        assert!(Viewport::new(0.0, 0.0, 16_385.0, 100.0, 1.0).is_none());
        assert!(Viewport::new(0.0, 0.0, 16_384.0, 100.0, 1.0).is_some());
    }
}
