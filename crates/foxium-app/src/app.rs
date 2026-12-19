//! GTK application lifecycle.
//!
//! One instance runs at a time. A second launch activates the running instance
//! and opens no second set of chrome, so the profile is never shared by two
//! processes. A second window is out of scope for M2 (see `M2_MILESTONES.md`).

use std::path::PathBuf;
use std::rc::Rc;

use anyhow::Context;
use gtk4::prelude::*;

use crate::brand;
use crate::store::Profile;
use crate::window;

/// Runs the GTK application until the last window closes.
pub fn run(profile_root: PathBuf, engine_dir: PathBuf) -> anyhow::Result<()> {
    // One profile, opened once: the stores and the engine both live under it.
    let profile = Rc::new(Profile::open(&profile_root).context("cannot open the browser profile")?);
    let app = gtk4::Application::builder()
        .application_id("org.foxium.Foxium")
        .build();

    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }

        // The window icon and the About dialog read the same embedded icon.
        brand::install_icon_theme();

        let browser = window::build(app, profile.clone(), engine_dir.clone());
        browser.window.present();
        tracing::info!("foxium window shown");
    });

    app.run();
    Ok(())
}
