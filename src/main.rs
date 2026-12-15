use anyhow::Result;
use clap::Parser;
use freefall::{
    auth,
    backend::Backend,
    options::{Options, Transport},
    protocol::{self, Trace},
};
use std::process::ExitCode;

async fn run_async(opts: Options) -> Result<()> {
    if opts.login {
        return auth::login().await;
    }
    if opts.install_gnome_extension {
        return freefall::gnome_overlay::install_extension().await;
    }
    if opts.probe {
        return protocol::probe().await;
    }
    if opts.demo {
        return freefall::demo::run(&opts).await;
    }
    if opts.wake_word_enabled() {
        return freefall::wake::run_headless(opts).await;
    }
    let trace = Trace::open(opts.trace.as_deref())?;
    let backend = Backend::open(&opts).await?;
    match opts.transport() {
        Transport::Rust => freefall::native::run(&opts, backend, trace).await,
        Transport::Chrome => freefall::browser::run(opts, backend, trace).await,
    }
}

fn run(mut opts: Options) -> Result<()> {
    opts.load_session_config()?;
    opts.validate()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?;
    if opts.print_context {
        let backend = runtime.block_on(Backend::open(&opts))?;
        let session = runtime.block_on(backend.screen.prepare_session(&opts));
        println!("{}", session["context"].as_str().unwrap_or_default());
        Ok(())
    } else if opts.bar {
        freefall::bar::run(opts, runtime.handle().clone())
    } else {
        runtime.block_on(run_async(opts))
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    enable_windows_dpi_awareness();

    #[cfg(windows)]
    let desktop_launch = windows_desktop_launch();
    #[cfg(not(windows))]
    let desktop_launch = false;

    let opts = if desktop_launch {
        Options::parse_from(["freefall", "--mode", "windows", "--bar"])
    } else {
        Options::parse()
    };
    match run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            #[cfg(windows)]
            if desktop_launch {
                show_windows_startup_error(&e);
            }
            eprintln!("freefall: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn windows_desktop_launch() -> bool {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    if std::env::args_os().len() != 1 {
        return false;
    }

    let mut attached = [0; 2];
    // Explorer starts a console executable with its own console. An existing
    // shell shares its console with the child and keeps the CLI defaults.
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 2) };
    if count > 1 {
        return false;
    }
    if count == 1 {
        unsafe { FreeConsole() };
    }
    true
}

#[cfg(windows)]
fn show_windows_startup_error(error: &anyhow::Error) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};

    let title: Vec<_> = "Freefall".encode_utf16().chain([0]).collect();
    let message: Vec<_> = format!("{error:#}").encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(windows)]
fn enable_windows_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // Ensure xcap, enigo (GetSystemMetrics), and the Win32 layered overlay all
    // share physical pixel coordinates on scaled displays.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
