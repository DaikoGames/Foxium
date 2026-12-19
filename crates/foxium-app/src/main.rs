//! Foxium application entry point.
//!
//! Milestone M2, stages G1 and G2: the GTK4 browser shell and the engine host
//! lifecycle. The page area is attached to a separate `foxium-host` process;
//! stage G3 puts the real Servo view into it.

mod app;
mod download;
mod brand;
mod chrome;
mod devtools;
mod engine;
mod engine_client;
mod extension_host;
mod extensions;
mod geolocation;
mod input;
mod model;
mod navigation;
mod page_layout;
mod permissions;
mod store;
mod theme;
mod views;
mod window;

use anyhow::{Context, Result};

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let config = foxium_engine::EngineConfig::open().context("cannot open the profile")?;
    tracing::info!(
        data_dir = %config.data_dir.display(),
        cache_dir = %config.cache_dir.display(),
        "foxium starting"
    );

    app::run(
        config.data_dir.clone(),
        config.servo_config_dir().to_path_buf(),
    )
}
