//! `ih exec MACHINE -- PROGRAM ARGS...`: a program in a machine, as if it ran
//! here.
//!
//! Its input, output and errors are this process's own, byte for byte, and
//! its exit code becomes this one's: 128 + N when signal N ended it. A
//! program that could not be started, or a machine that went away, is exit
//! 125 and a line on standard error that begins `ih: exec failed:`. Ending
//! this process ends the program and everything it started.

use std::io::{IsTerminal, Read, Write};

use anyhow::{bail, Context, Result};
use clap::Args;
use ih2_guest_agent::exec_stream::{Decoder, Frame, MAX_PAYLOAD};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The exit code that says the program's own is not known.
const NOT_RUN: i32 = 125;

#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Sandbox API URL; defaults to IH2_SANDBOX_URL or http://127.0.0.1:3980
    #[arg(long)]
    pub endpoint: Option<String>,
    /// Additional PEM root certificate for the sandbox API
    #[arg(long)]
    pub api_ca_cert: Option<std::path::PathBuf>,
    /// The directory it starts in
    #[arg(long)]
    pub cwd: Option<String>,
    /// The guest user it runs as; root unless given
    #[arg(long)]
    pub user: Option<String>,
    /// Set a variable in its environment; repeatable
    #[arg(long = "env", value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// The machine, which must be running
    pub machine: String,
    /// The program and its arguments, after `--`. No shell is involved
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

/// Run it; what this process should exit with.
pub async fn run(args: ExecArgs) -> i32 {
    match exec(args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ih: exec failed: {e:#}");
            NOT_RUN
        }
    }
}

async fn exec(args: ExecArgs) -> Result<i32> {
    let mut command = args.command.into_iter();
    let program = command.next().context("no program given")?;
    let mut env = serde_json::Map::new();
    for entry in &args.env {
        let (name, value) = entry
            .split_once('=')
            .with_context(|| format!("--env {entry:?} is not NAME=VALUE"))?;
        env.insert(name.to_string(), json!(value));
    }
    let endpoint = args
        .endpoint
        .or_else(|| std::env::var("IH2_SANDBOX_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:3980".into());
    // Bounds starting the program, not how long it runs.
    let api = crate::sandbox_vm::api_for(&endpoint, 60, args.api_ca_cert.as_deref())?;
    let stream = api
        .exec_stream(
            &args.machine,
            &json!({
                "program": program,
                "args": command.collect::<Vec<_>>(),
                "cwd": args.cwd,
                "user": args.user,
                "env": env,
            }),
        )
        .await?;
    carry(stream).await
}

/// Carry this process's streams to the program's until it ends.
async fn carry<S>(stream: S) -> Result<i32>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (mut from_guest, mut to_guest) = tokio::io::split(stream);
    // A thread of its own: a read of standard input cannot be cancelled, and
    // must not keep this process from exiting once the program has.
    let (sender, mut typed) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    std::thread::Builder::new()
        .name("exec-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut chunk = vec![0; MAX_PAYLOAD];
            loop {
                let read = match stdin.read(&mut chunk) {
                    Ok(read) => read,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    // No input to read is an end of it.
                    Err(_) => 0,
                };
                if sender.blocking_send(chunk[..read].to_vec()).is_err() || read == 0 {
                    return;
                }
            }
        })
        .context("could not start the stdin reader")?;
    // On another worker, so that a reader who is slow to take the output does
    // not hold up the input. The write half stays open after the last of the
    // input: closing it is hanging up.
    tokio::spawn(async move {
        while let Some(bytes) = typed.recv().await {
            let Ok(wire) = Frame::Stdin(bytes).encode() else {
                return;
            };
            if to_guest.write_all(&wire).await.is_err() {
                return;
            }
        }
        std::future::pending::<()>().await;
    });

    let mut decoder = Decoder::default();
    let mut chunk = vec![0; MAX_PAYLOAD];
    loop {
        while let Some(frame) = decoder.next_frame().context("the machine's reply")? {
            match frame {
                Frame::Stdout(bytes) => {
                    let stdout = std::io::stdout();
                    let terminal = stdout.is_terminal();
                    show(stdout.lock(), terminal, &bytes).context("writing standard output")?;
                }
                Frame::Stderr(bytes) => {
                    let stderr = std::io::stderr();
                    let terminal = stderr.is_terminal();
                    show(stderr.lock(), terminal, &bytes).context("writing standard error")?;
                }
                Frame::Exit(code) => return Ok(code),
                Frame::Killed(signal) => return Ok(128 + signal),
                Frame::Stdin(_) | Frame::Signal(_) => bail!("the machine sent a frame only we do"),
            }
        }
        match from_guest.read(&mut chunk).await {
            Ok(0) => bail!("the machine went away before the program ended"),
            Ok(read) => decoder.push(&chunk[..read]),
            Err(e) => return Err(e).context("the machine went away before the program ended"),
        }
    }
}

/// Write `bytes` as they are. A Windows console takes only text, so what is
/// not is shown there as best it can be; a pipe or a file gets the bytes.
fn show(mut out: impl Write, terminal: bool, bytes: &[u8]) -> std::io::Result<()> {
    if cfg!(windows) && terminal {
        out.write_all(String::from_utf8_lossy(bytes).as_bytes())?;
    } else {
        out.write_all(bytes)?;
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ends_with(frames: &[Frame], then_close: bool) -> Result<i32> {
        let (ours, mut guest) = tokio::io::duplex(1 << 20);
        for frame in frames {
            guest.write_all(&frame.encode().unwrap()).await.unwrap();
        }
        if then_close {
            drop(guest);
            return carry(ours).await;
        }
        let ended = carry(ours).await;
        drop(guest);
        ended
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_programs_end_is_the_exit_code() {
        for (frame, code) in [
            (Frame::Exit(0), 0),
            (Frame::Exit(42), 42),
            (Frame::Killed(9), 137),
        ] {
            let frames = [Frame::Stdout(b"x\n".to_vec()), frame];
            assert_eq!(ends_with(&frames, false).await.unwrap(), code);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_that_just_ends_is_not_success() {
        let error = ends_with(&[Frame::Stdout(b"half\n".to_vec())], true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("went away"), "{error}");
        assert!(ends_with(&[Frame::Stdin(Vec::new())], false).await.is_err());
    }
}
