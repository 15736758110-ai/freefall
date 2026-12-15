use anyhow::Result;
use clap::Parser;
use freefall::{
    auth,
    backend::Backend,
    options::{Options, Transport},
    protocol::{self, Trace},
};
use std::process::ExitCode;

async fn run(opts: Options) -> Result<()> {
    opts.validate()?;
    if opts.login {
        return auth::login().await;
    }
    if opts.probe {
        return protocol::probe().await;
    }
    let trace = Trace::open(opts.trace.as_deref())?;
    let backend = Backend::open(&opts).await?;
    match opts.transport() {
        Transport::Rust => freefall::native::run(&opts, backend, trace).await,
        Transport::Chrome => freefall::browser::run(opts, backend, trace).await,
    }
}

#[tokio::main(worker_threads = 3)]
async fn main() -> ExitCode {
    match run(Options::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("freefall: {e:#}");
            ExitCode::FAILURE
        }
    }
}
