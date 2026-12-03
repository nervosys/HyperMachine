//! Boot the inference unikernel with a model, and time it from the outside.
//!
//! The guest (`hv2-unikernel`'s `hv2-infer-unikernel` binary) is one image
//! that holds a model and runs it with no kernel under it. This boots it on
//! this repository's own hypervisor with the model as a Multiboot module and
//! the prompt on the command line, waits for its answer on the serial port,
//! and reports what the guest measured with its own clock beside what the
//! host saw: from `VM::new` to the guest's first byte, to the model loaded, to
//! the last token.
//!
//! The guest is built separately, because it needs `-Z build-std` for its own
//! target (see `crates/hv2-unikernel/.cargo/config.toml`):
//!
//! ```text
//! cargo run --release -p hv2-core --example infer_unikernel -- \
//!     <guest.elf> <model.gguf> [--vcpus N] [--mib N] [--timeout S] [cmdline...]
//! ```
//!
//! Everything after the options is the guest's command line, for example
//! `n=64 prompt=What is the capital of France?`.

use hv2_core::{BootSource, VMConfig, VM};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!(
            "usage: infer_unikernel <guest.elf> <model.gguf> [--vcpus N] [--mib N] \
             [--timeout S] [guest cmdline...]"
        );
        return std::process::ExitCode::from(2);
    }
    let guest = PathBuf::from(&args[0]);
    let model = PathBuf::from(&args[1]);
    let mut vcpus = 1u32;
    let mut mib = 2048u64;
    let mut timeout = 300u64;
    let mut rest = &args[2..];
    loop {
        match rest {
            [flag, value, tail @ ..] if flag == "--vcpus" => {
                vcpus = value.parse().unwrap_or(vcpus);
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--mib" => {
                mib = value.parse().unwrap_or(mib);
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--timeout" => {
                timeout = value.parse().unwrap_or(timeout);
                rest = tail;
            }
            _ => break,
        }
    }
    // The guest is told how many processors it has, so it can wait for a
    // slow one rather than probe and give up after 20 ms.
    let mut cmdline = rest.join(" ");
    if !rest.iter().any(|a| a.starts_with("cpus=")) {
        cmdline = format!("cpus={vcpus} {cmdline}");
    }

    let started = Instant::now();
    let config = VMConfig {
        name: "infer-unikernel".to_string(),
        vcpu_count: vcpus,
        memory_size: mib * 1024 * 1024,
        boot: Some(BootSource::Multiboot {
            kernel: guest,
            modules: vec![model],
            cmdline,
        }),
        ..Default::default()
    };
    let vm = match VM::new(config) {
        Ok(vm) => Arc::new(vm),
        Err(e) => {
            eprintln!("VM::new failed — {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Err(e) = vm.provision().await {
        eprintln!("provision failed — {e}");
        return std::process::ExitCode::FAILURE;
    }
    let provisioned = started.elapsed();
    if let Err(e) = vm.launch().await {
        eprintln!("launch failed — {e}");
        return std::process::ExitCode::FAILURE;
    }
    let launched = started.elapsed();

    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut first_byte = None;
    let mut model_seen = None;
    let mut printed = 0;
    let mut finished = false;
    while Instant::now() < deadline {
        let console = vm.console_output().await;
        if !console.is_empty() && first_byte.is_none() {
            first_byte = Some(started.elapsed());
        }
        if model_seen.is_none() && console.contains("shape    :") {
            model_seen = Some(started.elapsed());
        }
        if console.len() > printed {
            print!("{}", &console[printed..]);
            printed = console.len();
        }
        // A fault or panic report is a line; wait for its end so the
        // address it gives is whole.
        let reported = ["FAULT", "PANIC"].iter().any(|word| {
            console
                .find(word)
                .is_some_and(|at| console[at..].contains('\n'))
        });
        if console.contains("\ndone\n") || reported {
            finished = console.contains("\ndone\n");
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let ended = started.elapsed();
    let _ = vm.stop().await;

    let ms = |d: Option<Duration>| {
        d.map_or("—".to_string(), |d| {
            format!("{:.1} ms", d.as_secs_f64() * 1e3)
        })
    };
    println!("\n--- host view ---");
    println!("provision     : {}", ms(Some(provisioned)));
    println!("launch        : {}", ms(Some(launched)));
    println!("first byte    : {}", ms(first_byte));
    println!("model loaded  : {}", ms(model_seen));
    println!("finished      : {}", ms(Some(ended)));
    if finished {
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!("the guest did not finish (timeout {timeout} s, or a fault above)");
        std::process::ExitCode::FAILURE
    }
}
