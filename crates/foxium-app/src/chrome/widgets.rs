//! Small widgets that the chrome shares.
//!
//! The brand identity lives in [`crate::brand`]: the approved logo is embedded
//! as a transparent PNG. Nothing here draws a logo by hand.

use gtk4::prelude::*;

use crate::model::Rgb;

/// Converts an 8-bit colour to Cairo components.
pub fn rgb(color: Rgb) -> (f64, f64, f64) {
    (
        f64::from(color.0) / 255.0,
        f64::from(color.1) / 255.0,
        f64::from(color.2) / 255.0,
    )
}

/// A label with one CSS class. An empty class adds nothing.
pub fn label(text: &str, class: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(text));
    if !class.is_empty() {
        label.add_css_class(class);
    }
    label
}

/// A flat icon button with a CSS class and a tooltip.
pub fn icon_button_sized(icon: &str, tooltip: &str, size: i32) -> gtk4::Button {
    let image = gtk4::Image::from_icon_name(icon);
    image.set_pixel_size(size);

    let button = gtk4::Button::new();
    button.set_child(Some(&image));
    button.add_css_class("icon-button");
    button.set_tooltip_text(Some(tooltip));
    button
}

/// A flat icon button with an 18 px icon.
pub fn icon_button(icon: &str, tooltip: &str) -> gtk4::Button {
    icon_button_sized(icon, tooltip, 18)
}

/// A small rounded colour square, the placeholder for a favicon.
pub fn color_square(color: (f64, f64, f64), size: i32) -> gtk4::DrawingArea {
    let area = gtk4::DrawingArea::new();
    area.set_content_width(size);
    area.set_content_height(size);
    area.set_halign(gtk4::Align::Center);
    area.set_valign(gtk4::Align::Center);
    area.set_draw_func(move |_, context, width, height| {
        let side = f64::from(width.min(height));
        if side <= 0.0 {
            return;
        }
        rounded_rect(context, 0.0, 0.0, side, side, side * 0.24);
        context.set_source_rgb(color.0, color.1, color.2);
        let _ = context.fill();
    });
    area
}

/// Builds a rounded rectangle path. It starts a new sub-path.
fn rounded_rect(context: &gtk4::cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};

    let radius = radius.min(width / 2.0).min(height / 2.0);
    context.new_sub_path();
    context.arc(x + width - radius, y + radius, radius, -FRAC_PI_2, 0.0);
    context.arc(x + width - radius, y + height - radius, radius, 0.0, FRAC_PI_2);
    context.arc(x + radius, y + height - radius, radius, FRAC_PI_2, PI);
    context.arc(x + radius, y + radius, radius, PI, 1.5 * PI);
    context.close_path();
}
