//! A guest's variable store keeps what it was given, and the locked half
//! keeps what it had.
//!
//! The guest is a flat Multiboot image that does what firmware does with the
//! store: writes a variable in the first half and an entry in the second,
//! flushes, locks, tries to overwrite the variable as a kernel might, writes
//! the second half again, flushes, and reads the variable back. It reports
//! `D` on COM1 if the read saw the original, `X` if the overwrite got
//! through. The host then checks the registers and the file itself, and
//! opens the file again once the VM is gone.
//!
//! Runs on KVM (Linux) and WHPX (Windows); without a backend that executes
//! guest code it skips rather than fails.

use hv2_core::devices::varstore::{self, VarStore, LOCKED_SIZE, LOCK_KEY};
use hv2_core::{BootSource, VMConfig, VM};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MULTIBOOT_MAGIC: u32 = 0x1BAD_B002;
const BOUND: Duration = Duration::from_secs(10);

const VARIABLE: u32 = 0x1111_1111;
const OVERWRITE: u32 = 0x3333_3333;
const QUEUE_FIRST: u32 = 0x2222_2222;
const QUEUE_SECOND: u32 = 0x4444_4444;

/// `mov dword [addr], value`
fn store(out: &mut Vec<u8>, addr: u64, value: u32) {
    out.extend_from_slice(&[0xC7, 0x05]);
    out.extend_from_slice(&(addr as u32).to_le_bytes());
    out.extend_from_slice(&value.to_le_bytes());
}

fn code() -> Vec<u8> {
    let base = varstore::DEFAULT_BASE;
    let control = varstore::DEFAULT_CONTROL;
    let queue = base + LOCKED_SIZE;
    let mut out = Vec::new();
    store(&mut out, base, VARIABLE);
    store(&mut out, queue, QUEUE_FIRST);
    store(&mut out, control + varstore::reg::FLUSH, 1);
    store(&mut out, control + varstore::reg::LOCK, LOCK_KEY);
    store(&mut out, base, OVERWRITE);
    store(&mut out, queue, QUEUE_SECOND);
    store(&mut out, control + varstore::reg::FLUSH, 1);
    out.push(0xA1); // mov eax, [base]
    out.extend_from_slice(&(base as u32).to_le_bytes());
    out.push(0x3D); // cmp eax, VARIABLE
    out.extend_from_slice(&VARIABLE.to_le_bytes());
    out.extend_from_slice(&[0xB0, b'D']); // mov al, 'D'
    out.extend_from_slice(&[0x74, 0x02]); // je over the next
    out.extend_from_slice(&[0xB0, b'X']); // mov al, 'X'
    out.push(0xBA); // mov edx, COM1
    out.extend_from_slice(&0x3F8u32.to_le_bytes());
    out.push(0xEE); // out dx, al
    out.push(0xF4); // hlt
    out
}

/// A flat Multiboot image: a jump over the header, the header, the code.
fn image() -> Vec<u8> {
    let mut image = vec![0xEB, 0x0E, 0x90, 0x90];
    image.extend_from_slice(&MULTIBOOT_MAGIC.to_le_bytes());
    image.extend_from_slice(&0u32.to_le_bytes());
    image.extend_from_slice(&0u32.wrapping_sub(MULTIBOOT_MAGIC).to_le_bytes());
    image.extend_from_slice(&code());
    image
}

fn word(bytes: &[u8], at: u64) -> u32 {
    let at = at as usize;
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_locked_variable_survives_the_guest_and_the_queue_stays_writable() {
    let dir = std::env::temp_dir().join(format!("hv2-varstore-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let kernel = dir.join("guest.mb");
    let file = dir.join("varstore.img");
    std::fs::write(&kernel, image()).expect("write image");

    let config = VMConfig {
        name: "varstore".into(),
        vcpu_count: 1,
        memory_size: 64 * 1024 * 1024,
        boot: Some(BootSource::multiboot(&kernel)),
        ..Default::default()
    };
    let vm = VM::new(config).expect("vm");
    if !vm.executes_guest_code() {
        eprintln!("skipping: no backend on this host executes guest code");
        return;
    }
    vm.attach_varstore(&file).expect("attach");
    assert!(
        vm.extra_kernel_args()
            .contains(&"hv2.varstore=0xfe000000,0x400000,0xfe400000".to_string()),
        "the guest is told where the store is"
    );
    let vm = Arc::new(vm);
    vm.provision().await.expect("provision");
    vm.launch().await.expect("launch");

    let deadline = Instant::now() + BOUND;
    let mut console = String::new();
    while Instant::now() < deadline {
        console = vm.console_output().await;
        if !console.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let store = vm.varstore().expect("the store");
    vm.stop().await.expect("stop");

    assert_eq!(console, "D", "the overwrite of the locked half got through");
    assert!(store.locked());
    assert_eq!(store.status(), varstore::status::OK);
    assert_eq!(store.flushes(), 2);
    assert_eq!(store.dropped(), 1, "the one store to the locked half");

    // The file is the VM's alone while it runs (on Windows nothing else can
    // even open it). Gone with the VM, it holds what the guest flushed,
    // and opens again, unlocked, as the next VM would map it.
    drop(store);
    drop(vm);
    let on_disk = std::fs::read(&file).expect("the VM let go of the file");
    assert_eq!(word(&on_disk, 0), VARIABLE);
    assert_eq!(word(&on_disk, LOCKED_SIZE), QUEUE_SECOND);
    assert!(on_disk[4..LOCKED_SIZE as usize]
        .iter()
        .all(|b| *b == varstore::ERASED));
    let again = VarStore::open(&file).expect("reopened");
    assert_eq!(word(&again.contents(), 0), VARIABLE);
    assert!(!again.locked());
    drop(again);
    let _ = std::fs::remove_dir_all(&dir);
}
