//! Bounded subprocesses. Dropping an in-flight action terminates its helper.
use std::{env, ffi::OsStr, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::options::executable;

pub fn sibling(name: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let path = exe.with_file_name(name);
    if path.is_file() {
        return Ok(path);
    }
    executable(name)
        .with_context(|| format!("Missing {name}. Use the Nix package or run just build-native"))
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

pub async fn output(cmd: &mut Command, limit: Duration) -> Result<Vec<u8>> {
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    let result = timeout(limit, cmd.output())
        .await
        .with_context(|| format!("{name} timed out"))?
        .with_context(|| format!("Starting {name}"))?;
    ensure!(
        result.status.success(),
        "{name} exited with {}",
        result.status
    );
    Ok(result.stdout)
}

pub async fn run(program: &str, args: &[&str]) -> Result<String> {
    let bytes = output(command(program).args(args), Duration::from_secs(3)).await?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

pub struct Worker {
    pub child: Child,
    pub writer: Option<ChildStdin>,
    pub reader: Lines<BufReader<ChildStdout>>,
}

impl Worker {
    pub fn start(name: &str) -> Result<Self> {
        let mut child = command(sibling(name)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .with_context(|| format!("Starting {name}"))?;
        let writer = child.stdin.take();
        let reader = BufReader::new(child.stdout.take().context("Missing worker output")?).lines();
        Ok(Self {
            child,
            writer,
            reader,
        })
    }

    pub fn stdin(&mut self) -> Result<&mut ChildStdin> {
        self.writer.as_mut().context("Worker stdin closed")
    }

    pub async fn expect(&mut self, expected: &str) -> Result<()> {
        let line = timeout(Duration::from_secs(2), self.reader.next_line())
            .await
            .context("Wayland input timed out")??;
        ensure!(
            line.as_deref() == Some(expected),
            "Wayland input worker closed"
        );
        Ok(())
    }

    pub async fn input(&mut self, event: serde_json::Value) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            self.stdin()?.write_all(format!("{event}\n").as_bytes()),
        )
        .await??;
        self.expect("ok").await
    }
}
