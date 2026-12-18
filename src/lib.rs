//! Shared session and desktop support for freefall.
// A Windows bar can outlive the launcher reading its pipes. Rust's standard
// print macros panic on a broken pipe (including ERROR_NO_DATA, 232). Keep
// diagnostics best-effort for this GUI only; preserve CLI and test behavior.
#[cfg(all(windows, not(test)))]
static BAR_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(windows, not(test)))]
macro_rules! println {
    ($($arg:tt)*) => {{
        if $crate::BAR_OUTPUT.load(std::sync::atomic::Ordering::Relaxed) {
            use std::io::Write as _;
            let _ = writeln!(std::io::stdout(), $($arg)*);
        } else {
            std::println!($($arg)*);
        }
    }};
}

#[cfg(all(windows, not(test)))]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        if $crate::BAR_OUTPUT.load(std::sync::atomic::Ordering::Relaxed) {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), $($arg)*);
        } else {
            std::eprintln!($($arg)*);
        }
    }};
}

mod actions;
pub mod audio_devices;
pub mod audio_recovery;
pub mod auth;
pub mod backend;
pub mod bar;
mod brand;
pub mod browser;
pub mod config;
mod cursor;
pub mod demo;
mod fonts;
pub mod frame;
pub mod gnome_overlay;
mod ink;
#[cfg(all(test, target_os = "linux"))]
#[path = "backend/input_fixture.rs"]
mod input_fixture;
pub mod native;
pub mod options;
mod overlay;
#[cfg(target_os = "linux")]
pub use overlay::WaylandOutputs;
mod process;
pub mod protocol;
mod readback;
mod renderer;
mod sandbox;
pub mod session;
pub mod single_instance;
pub mod tray;
pub mod wake;
#[cfg(target_os = "linux")]
mod x11_overlay;

#[cfg(unix)]
async fn interrupt() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn interrupt() -> anyhow::Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}
