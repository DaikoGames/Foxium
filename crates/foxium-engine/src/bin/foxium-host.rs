//! `foxium-host`: the engine host process.
//!
//! The application starts this binary and never runs the engine in its own
//! process. See `docs/M2_INPUT_AND_HOST.md` for the lifecycle and the protocol.

use std::io;

fn main() -> std::process::ExitCode {
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("FOXIUM_HOST_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let code = foxium_engine::host::run();
    std::process::ExitCode::from(code.clamp(0, 255) as u8)
}
