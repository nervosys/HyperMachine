//! `VM::stop_reason` must say why a guest stopped: that it asked to be
//! restarted, turned itself off, triple faulted, or was stopped by the host.
//! An embedder that restarts guests restarts the first and not the others.
//!
//! Each guest below enters protected mode, writes `R` to COM1, and then:
//! pulses the reset line through the i8042 (`0xFE` to port `0x64`); writes
//! ACPI S5 to the PM1a control register (`0x3400` to port `0x604`); loads an
//! empty IDT and executes `int3`, which faults with nowhere to deliver the
//! fault, and so triple faults; or spins until the host stops it.
//!
//! Backend independent: it skips, rather than fails, when the host has no
//! backend that executes guest code.

use hv2_core::{BootSource, VMConfig, VMState, VmStopReason, VM};
use std::sync::Arc;
use std::time::{Duration, Instant};

const COM1: u32 = 0x3F8;
const MULTIBOOT_MAGIC: u32 = 0x1BAD_B002;
const AOUT_KLUDGE: u32 = 1 << 16;
const BASE: u32 = 0x0030_0000;
const GDTR: u32 = 0x200;
const IDTR: u32 = 0x210;
const GDT: u32 = 0x220;

#[derive(Clone, Copy, Debug)]
enum Ending {
    Reset,
    PowerOff,
    TripleFault,
    Spin,
}

fn le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

/// `mov edx, port ; mov al, value ; out dx, al`
fn out(c: &mut Vec<u8>, port: u32, value: u8) {
    c.push(0xBA);
    c.extend_from_slice(&le(port));
    c.extend_from_slice(&[0xB0, value]);
    c.push(0xEE);
}

/// The 32-bit code, entered right after the Multiboot header.
fn main_code(entry: u32, ending: Ending) -> Vec<u8> {
    let mut c = Vec::new();
    // lgdt [GDTR]
    c.extend_from_slice(&[0x0F, 0x01, 0x15]);
    c.extend_from_slice(&le(BASE + GDTR));
    // jmp far 0x08:next
    let next = entry + c.len() as u32 + 7;
    c.push(0xEA);
    c.extend_from_slice(&le(next));
    c.extend_from_slice(&[0x08, 0x00]);
    // mov ax, 0x10 ; mov ds, ax ; mov es, ax ; mov ss, ax
    c.extend_from_slice(&[0x66, 0xB8, 0x10, 0x00]);
    c.extend_from_slice(&[0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0]);
    // mov esp, 0x001F0000
    c.push(0xBC);
    c.extend_from_slice(&le(0x001F_0000));

    out(&mut c, COM1, b'R'); // running

    match ending {
        Ending::Reset => out(&mut c, 0x64, 0xFE),
        Ending::PowerOff => {
            c.push(0xBA); // mov edx, 0x604
            c.extend_from_slice(&le(0x604));
            c.extend_from_slice(&[0x66, 0xB8, 0x00, 0x34]); // mov ax, 0x3400
            c.extend_from_slice(&[0x66, 0xEF]); // out dx, ax
        }
        Ending::TripleFault => {
            // lidt [IDTR] ; an IDT with no entries
            c.extend_from_slice(&[0x0F, 0x01, 0x1D]);
            c.extend_from_slice(&le(BASE + IDTR));
            c.push(0xCC); // int3
        }
        Ending::Spin => {}
    }
    c.extend_from_slice(&[0xEB, 0xFE]); // jmp $
    c
}

fn image(ending: Ending) -> Vec<u8> {
    let flags = AOUT_KLUDGE;
    let checksum = 0u32.wrapping_sub(MULTIBOOT_MAGIC).wrapping_sub(flags);
    let entry = BASE + 32;
    let mut img = Vec::new();
    for v in [MULTIBOOT_MAGIC, flags, checksum, BASE, BASE, 0, 0, entry] {
        img.extend_from_slice(&le(v));
    }
    assert_eq!(img.len(), 32);

    img.extend_from_slice(&main_code(entry, ending));
    assert!(img.len() < GDTR as usize, "code overruns the data tables");

    let put = |img: &mut Vec<u8>, at: u32, bytes: &[u8]| {
        let at = at as usize;
        if img.len() < at + bytes.len() {
            img.resize(at + bytes.len(), 0);
        }
        img[at..at + bytes.len()].copy_from_slice(bytes);
    };
    let mut gdtr = 23u16.to_le_bytes().to_vec();
    gdtr.extend_from_slice(&le(BASE + GDT));
    put(&mut img, GDTR, &gdtr);
    // Limit 0, base 0: no vector is inside it.
    put(&mut img, IDTR, &[0; 6]);
    let mut gdt = vec![0u8; 8];
    gdt.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x9A, 0xCF, 0]);
    gdt.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x92, 0xCF, 0]);
    put(&mut img, GDT, &gdt);
    img
}

async fn com1(vm: &VM) -> Vec<u8> {
    vm.console_output_by_device()
        .await
        .into_iter()
        .find(|(name, _)| name == "COM1")
        .map(|(_, bytes)| bytes)
        .unwrap_or_default()
}

/// Wait up to five seconds for `done`.
async fn wait_until(mut done: impl AsyncFnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if done().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Run a guest to its ending and give the VM's reason, or `None` when this
/// host cannot run a guest.
async fn stop_reason_of(ending: Ending) -> Option<(Option<VmStopReason>, bool)> {
    let dir = std::env::temp_dir().join("hv2-stop-reason-test");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{ending:?}.mb"));
    std::fs::write(&path, image(ending)).expect("write image");

    let config = VMConfig {
        name: format!("stop-reason-{ending:?}"),
        vcpu_count: 1,
        memory_size: 64 * 1024 * 1024,
        boot: Some(BootSource::multiboot(&path)),
        ..Default::default()
    };
    let Ok(vm) = VM::new(config) else {
        eprintln!("stop reason: VM could not be created here; skipped");
        return None;
    };
    if !vm.executes_guest_code() {
        eprintln!("stop reason: no hardware backend on this host; skipped");
        return None;
    }
    let vm = Arc::new(vm);
    if let Err(e) = vm.provision().await {
        eprintln!("stop reason: provision failed ({e}); skipped");
        return None;
    }
    if let Err(e) = vm.launch().await {
        eprintln!("stop reason: launch failed ({e}); skipped");
        return None;
    }
    assert_eq!(
        vm.stop_reason(),
        None,
        "{ending:?}: a running guest has none"
    );

    if !wait_until(async || com1(&vm).await.contains(&b'R')).await {
        let _ = vm.stop().await;
        panic!(
            "{ending:?}: the guest never ran; COM1: {:?}",
            com1(&vm).await
        );
    }
    match ending {
        Ending::Spin => vm.stop().await.expect("stop"),
        _ => {
            let stopped = wait_until(async || vm.state() == VMState::Stopped).await;
            let reason = vm.stop_reason();
            let _ = vm.stop().await;
            assert!(
                stopped,
                "{ending:?}: the guest never stopped; state {:?}, reason {reason:?}",
                vm.state()
            );
        }
    }
    Some((vm.stop_reason(), vm.powered_off()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_guest_says_why() {
    for (ending, expected, off) in [
        (Ending::Reset, VmStopReason::Reset, false),
        (Ending::PowerOff, VmStopReason::PoweredOff, true),
        (Ending::TripleFault, VmStopReason::TripleFault, false),
        (Ending::Spin, VmStopReason::Host, false),
    ] {
        let Some((reason, powered_off)) = stop_reason_of(ending).await else {
            return;
        };
        assert_eq!(reason, Some(expected), "{ending:?}");
        assert_eq!(powered_off, off, "{ending:?}: powered_off");
    }
}
