//! The agent on a Unix socket: a sandbox of namespaces, with no VM.
//!
//! Runs the real `hv2-guest-agentd` with [`AGENT_UNIX_ENV`] set and speaks
//! the protocol to it. The second test makes it PID 1 of a new user and PID
//! namespace (`unshare`), where it must reap what the sandbox orphans and
//! pass a stop signal on; CI's sandbox-containment job grants the user
//! namespace and fails on a `skipping:` line.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hv2_guest_agent::{
    decode, encode, OpResult, Operation, Request, Response, AGENT_UNIX_ENV, PROTOCOL_VERSION,
};

const AGENT: &str = env!("CARGO_BIN_EXE_hv2-guest-agentd");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hv2-agent-unix-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Connect once the agent has bound its socket.
fn connect(socket: &Path, agent: &mut Child) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(stream) = UnixStream::connect(socket) {
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            return stream;
        }
        assert!(
            agent.try_wait().unwrap().is_none(),
            "the agent exited before it listened"
        );
        assert!(Instant::now() < deadline, "the agent never listened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// One request, and its answer; `None` if the agent closed the connection.
fn ask(stream: &mut UnixStream, id: u64, op: Operation) -> Option<OpResult> {
    let frame = encode(&Request {
        id,
        version: PROTOCOL_VERSION,
        op,
    })
    .unwrap();
    stream.write_all(&frame).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some((response, _)) = decode::<Response>(&buf).unwrap() {
            assert_eq!(response.id, id);
            return Some(response.result);
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn shell(command: &str) -> Operation {
    Operation::Exec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), command.into()],
        cwd: None,
        stdin: None,
        timeout_ms: 20_000,
        user: None,
    }
}

fn stdout_of(result: Option<OpResult>) -> String {
    match result {
        Some(OpResult::Exited {
            exit_code: Some(0),
            stdout,
            ..
        }) => stdout,
        other => panic!("the command did not succeed: {other:?}"),
    }
}

#[test]
fn the_agent_answers_on_an_owner_only_unix_socket() {
    let dir = scratch("plain");
    let socket = dir.join("agent.sock");
    let mut agent = Command::new(AGENT)
        .env(AGENT_UNIX_ENV, &socket)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut stream = connect(&socket, &mut agent);
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "socket mode {mode:o}");
    assert!(matches!(
        ask(&mut stream, 1, Operation::Ping),
        Some(OpResult::Pong { .. })
    ));
    assert_eq!(stdout_of(ask(&mut stream, 2, shell("echo hi"))), "hi\n");
    agent.kill().unwrap();
    agent.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn as_pid1_it_reaps_orphans_and_passes_a_stop_signal_on() {
    // A user and PID namespace with its own /proc, as a sandbox has.
    let namespace = [
        "--user",
        "--map-root-user",
        "--pid",
        "--fork",
        "--mount-proc",
    ];
    let usable = Command::new("unshare")
        .args(namespace)
        .arg("true")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !usable {
        eprintln!("skipping: this host gives no unprivileged user and PID namespace (unshare)");
        return;
    }
    let dir = scratch("pid1");
    let socket = dir.join("agent.sock");
    let mut agent = Command::new("unshare")
        .args(namespace)
        .arg(AGENT)
        .env(AGENT_UNIX_ENV, &socket)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut stream = connect(&socket, &mut agent);

    // PID 1 is the reaper; the agent is its child.
    let parent = stdout_of(ask(&mut stream, 1, shell("cut -d' ' -f4 /proc/$PPID/stat")));
    assert_eq!(parent.trim(), "1", "the agent's parent is not PID 1");

    // An orphan: the subshell exits at once, and its sleep is reparented to
    // PID 1. Once it ends, nothing in the namespace may be a zombie.
    let zombies = stdout_of(ask(
        &mut stream,
        2,
        shell(
            "(sleep 0.3 &); sleep 1.5; \
             for s in /proc/[0-9]*/stat; do cut -d' ' -f1,3 \"$s\"; done | grep ' Z$' || true",
        ),
    ));
    assert_eq!(zombies, "", "zombies left: {zombies}");

    // A stop signal to PID 1 reaches the agent, and the namespace ends with
    // its status: 128 + SIGTERM.
    let _ = ask(&mut stream, 3, shell("kill -TERM 1; sleep 30"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = agent.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "SIGTERM to PID 1 did not end the agent"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(143), "{status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
