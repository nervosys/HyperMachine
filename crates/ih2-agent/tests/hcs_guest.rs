//! A real Linux VM through Windows' Host Compute Service, and programs run
//! in it over a Hyper-V socket.
//!
//! Ignored unless asked for: it needs administrator rights or the Hyper-V
//! Administrators group, WSL's kernel, and an initrd whose `/init` ends as
//! `ih2-guest-agentd`, named by `IH2_HCS_INITRD`:
//!
//! ```text
//! cargo test -p ih2-agent --test hcs_guest -- --ignored --nocapture
//! ```
#![cfg(windows)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ih2_agent::hcs_guest::{wsl_kernel, HcsGuest, HcsGuestConfig};
use ih2_agent::{AgentVM, CapabilitySet};
use ih2_guest_agent::exec_stream::{Decoder, Frame, MAX_PAYLOAD};

struct Ended {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    last: Option<Frame>,
}

async fn run(vm: &AgentVM, program: &str, args: &[&str], stdin: Vec<u8>) -> Ended {
    let args = args.iter().map(ToString::to_string).collect();
    let (stream, early) = vm
        .exec_stream(
            program.to_string(),
            args,
            None,
            BTreeMap::new(),
            None,
            Duration::from_secs(30),
        )
        .await
        .expect("starting a program");
    tokio::task::spawn_blocking(move || {
        let writer = stream.clone();
        let input = std::thread::spawn(move || {
            for part in stdin.chunks(MAX_PAYLOAD) {
                let frame = Frame::Stdin(part.to_vec()).encode().unwrap();
                if writer.write_all(&frame).is_err() {
                    return;
                }
            }
            let _ = writer.write_all(&Frame::Stdin(Vec::new()).encode().unwrap());
        });
        let mut ended = Ended {
            stdout: Vec::new(),
            stderr: Vec::new(),
            last: None,
        };
        let mut decoder = Decoder::default();
        decoder.push(&early);
        loop {
            match decoder.next_frame().unwrap() {
                Some(Frame::Stdout(data)) => ended.stdout.extend(data),
                Some(Frame::Stderr(data)) => ended.stderr.extend(data),
                Some(last) => {
                    ended.last = Some(last);
                    break;
                }
                None => {
                    let data = stream.read().expect("reading the stream");
                    if data.is_empty() {
                        break;
                    }
                    decoder.push(&data);
                }
            }
        }
        input.join().unwrap();
        ended
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts a VM: needs Hyper-V rights, WSL's kernel and IH2_HCS_INITRD"]
async fn a_windows_run_vm_carries_programs_streams_byte_for_byte() {
    let initrd = std::env::var_os("IH2_HCS_INITRD").expect("IH2_HCS_INITRD names an initrd");
    let config = HcsGuestConfig {
        kernel: wsl_kernel().expect("WSL's kernel is installed"),
        initrd: Some(initrd.into()),
        cmdline: "loglevel=4 rdinit=/init".into(),
        cpus: 2,
        memory_mb: 2048,
        disks: Vec::new(),
        shares: Vec::new(),
        gpu: false,
    };
    let begun = Instant::now();
    let guest = HcsGuest::start(&config).expect("starting the VM");
    println!("started in {:?}", begun.elapsed());
    let capabilities = CapabilitySet::all();
    let vm = AgentVM::from_hcs(guest, capabilities, 2, 2048 << 20);
    let answered = vm.ping_guest(Duration::from_secs(60)).await;
    println!("--- console\n{}\n---", vm.console_output().await.unwrap());
    println!("agent {answered:?} after {:?}", begun.elapsed());
    answered.expect("the agent answers");

    let data: Vec<u8> = (0..10 << 20).map(|_| rand::random::<u8>()).collect();
    let at = Instant::now();
    let echoed = run(&vm, "cat", &[], data.clone()).await;
    println!("10 MiB each way in {:?}", at.elapsed());
    assert!(echoed.stdout == data, "{} bytes", echoed.stdout.len());
    assert_eq!(echoed.last, Some(Frame::Exit(0)));

    // Straight to the program: nothing here is a shell's to interpret.
    let odd = ["a b", "", "$HOME", "*", "'\"\\", "é"];
    let said = run(&vm, "printf", &[&["%s|"], &odd[..]].concat(), Vec::new()).await;
    assert_eq!(String::from_utf8(said.stdout).unwrap(), odd.join("|") + "|");

    for code in [0, 1, 42, 137] {
        let script = format!("echo o; echo e >&2; exit {code}");
        let ended = run(&vm, "sh", &["-c", &script], Vec::new()).await;
        assert_eq!(ended.last, Some(Frame::Exit(code)));
        assert_eq!(
            (&ended.stdout[..], &ended.stderr[..]),
            (&b"o\n"[..], &b"e\n"[..])
        );
    }

    // Hanging up ends the program and a child that left its process group.
    let script = "setsid sleep 4242 & sleep 4242";
    let (stream, _) = vm
        .exec_stream(
            "sh".into(),
            vec!["-c".into(), script.into()],
            None,
            BTreeMap::new(),
            None,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let count = "n=0; for p in /proc/[0-9]*; do \
         if tr '\\0' ' ' < $p/cmdline 2>/dev/null | grep -q '^sleep 4242'; then n=$((n+1)); fi; \
         done; echo $n";
    let mut before = Vec::new();
    for _ in 0..50 {
        before = run(&vm, "sh", &["-c", count], Vec::new()).await.stdout;
        if before == b"2\n" {
            break;
        }
    }
    assert_eq!(before, b"2\n");
    drop(stream);
    let mut after = Vec::new();
    for _ in 0..50 {
        after = run(&vm, "sh", &["-c", count], Vec::new()).await.stdout;
        if after == b"0\n" {
            break;
        }
    }
    assert_eq!(after, b"0\n", "programs outlived their host");

    let mut times = Vec::new();
    for _ in 0..200 {
        let at = Instant::now();
        assert_eq!(
            run(&vm, "true", &[], Vec::new()).await.last,
            Some(Frame::Exit(0))
        );
        times.push(at.elapsed());
    }
    times.sort();
    println!(
        "200 short programs: median {:?}, worst {:?}",
        times[100], times[199]
    );
    vm.stop().await.expect("stopping the VM");
}
