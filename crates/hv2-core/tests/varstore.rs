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

/// Where the guest restored from a snapshot waits for the host's go-ahead:
/// guest RAM, zero until the host writes it.
const FLAG: u64 = 0x50_0000;

/// Firmware that writes a variable, flushes and locks, says `L`, then waits
/// for [`FLAG`]: the point at which it is snapshotted. Restored, it tries to
/// overwrite the variable and reports `D` if the read-back saw the original,
/// `X` if the overwrite got through.
fn locking_then_waiting() -> Vec<u8> {
    let base = varstore::DEFAULT_BASE;
    let control = varstore::DEFAULT_CONTROL;
    let mut out = Vec::new();
    store(&mut out, base, VARIABLE);
    store(&mut out, control + varstore::reg::FLUSH, 1);
    store(&mut out, control + varstore::reg::LOCK, LOCK_KEY);
    out.push(0xBA); // mov edx, COM1
    out.extend_from_slice(&0x3F8u32.to_le_bytes());
    out.extend_from_slice(&[0xB0, b'L', 0xEE]); // mov al, 'L'; out dx, al
    out.extend_from_slice(&[0x83, 0x3D]); // wait: cmp dword [FLAG], 0
    out.extend_from_slice(&(FLAG as u32).to_le_bytes());
    out.push(0);
    out.extend_from_slice(&[0x74, 0xF7]); // je wait
    store(&mut out, base, OVERWRITE);
    out.push(0xA1); // mov eax, [base]
    out.extend_from_slice(&(base as u32).to_le_bytes());
    out.push(0x3D); // cmp eax, VARIABLE
    out.extend_from_slice(&VARIABLE.to_le_bytes());
    out.extend_from_slice(&[0xB0, b'D']); // mov al, 'D'
    out.extend_from_slice(&[0x74, 0x02]); // je over the next
    out.extend_from_slice(&[0xB0, b'X']); // mov al, 'X'
    out.push(0xEE); // out dx, al (edx is still COM1)
    out.push(0xF4); // hlt
    out
}

/// A flat Multiboot image: a jump over the header, the header, the code.
fn image(code: &[u8]) -> Vec<u8> {
    let mut image = vec![0xEB, 0x0E, 0x90, 0x90];
    image.extend_from_slice(&MULTIBOOT_MAGIC.to_le_bytes());
    image.extend_from_slice(&0u32.to_le_bytes());
    image.extend_from_slice(&0u32.wrapping_sub(MULTIBOOT_MAGIC).to_le_bytes());
    image.extend_from_slice(code);
    image
}

/// The console once it satisfies `done`, or as it is at the deadline.
async fn console_when(vm: &VM, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + BOUND;
    let mut console = String::new();
    while Instant::now() < deadline {
        console = vm.console_output().await;
        if done(&console) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    console
}

fn word(bytes: &[u8], at: u64) -> u32 {
    let at = at as usize;
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// One VM at a time: WHP on a GitHub runner cannot map two guests' memory
/// at once (HRESULT 0xC0370008), and the tests here run in parallel.
static ONE_VM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Provision `vm`, trying again while the previous VM's partition is let
/// go (it is, a moment after that VM's `stop` returns, and until then this
/// one cannot map its memory: 0xC0370008). False if it never could: the
/// host has no partition to give, and the test skips.
async fn provisioned(vm: &VM) -> bool {
    let mut attempt = 0;
    loop {
        match vm.provision().await {
            Ok(()) => return true,
            Err(e) if e.to_string().contains("0xC0370008") && attempt < 40 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) if e.to_string().contains("0xC0370008") => {
                eprintln!("skipping: this host would not map a guest's memory: {e}");
                return false;
            }
            Err(e) => panic!("provision: {e}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_locked_variable_survives_the_guest_and_the_queue_stays_writable() {
    let _only = ONE_VM.lock().await;
    let dir = std::env::temp_dir().join(format!("hv2-varstore-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let kernel = dir.join("guest.mb");
    let file = dir.join("varstore.img");
    std::fs::write(&kernel, image(&code())).expect("write image");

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
    if !provisioned(&vm).await {
        return;
    }
    vm.launch().await.expect("launch");

    let console = console_when(&vm, |c| !c.is_empty()).await;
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

/// A snapshot never holds the store, so restoring one rolls nothing back;
/// it records enough to say whether the store has changed since and to put
/// the guest's lock back.
///
/// The guest locks its store and is snapshotted waiting. The store is then
/// written, as a later boot would write it. A VM with no store refuses the
/// snapshot; one with the store restores it, says the store differs, and
/// has it locked again before the guest runs, so the guest's next write to
/// the locked half is dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_guest_finds_its_store_locked_and_not_rolled_back() {
    use hv2_core::devices::varstore::RestoreReport;
    use hv2_core::snapshot::machine::ClockOnRestore;

    let _only = ONE_VM.lock().await;
    let dir = std::env::temp_dir().join(format!("hv2-varstore-snap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let kernel = dir.join("guest.mb");
    let file = dir.join("varstore.img");
    let snapshot = dir.join("guest.snap");
    std::fs::write(&kernel, image(&locking_then_waiting())).expect("write image");
    let config = |name: &str| VMConfig {
        name: name.into(),
        vcpu_count: 1,
        memory_size: 64 * 1024 * 1024,
        boot: Some(BootSource::multiboot(&kernel)),
        ..Default::default()
    };

    let first = VM::new(config("varstore-before")).expect("vm");
    if !first.executes_guest_code() {
        eprintln!("skipping: no backend on this host executes guest code");
        return;
    }
    first.attach_varstore(&file).expect("attach");
    let first = Arc::new(first);
    if !provisioned(&first).await {
        return;
    }
    first.launch().await.expect("launch");
    let console = console_when(&first, |c| c.contains('L')).await;
    assert_eq!(console, "L", "the guest locked its store and is waiting");
    first.pause().await.expect("pause");
    match first.snapshot(&snapshot).await {
        Ok(_) => {}
        // Some GitHub Windows runners refuse a vCPU register read that a
        // snapshot needs (whpx_state's `round_trip` skips on it too); the
        // error names the register.
        Err(e) if e.to_string().contains("0xC0350005") => {
            eprintln!("skipping: this host cannot snapshot a vCPU: {e}");
            let _ = first.stop().await;
            return;
        }
        Err(e) => panic!("snapshot: {e}"),
    }
    first.stop().await.expect("stop");
    drop(first);

    // Written since the snapshot, in the half that stays writable.
    let mut bytes = std::fs::read(&file).expect("the store");
    assert_eq!(word(&bytes, 0), VARIABLE);
    bytes[LOCKED_SIZE as usize..][..4].copy_from_slice(&QUEUE_FIRST.to_le_bytes());
    std::fs::write(&file, &bytes).expect("written since");

    let bare = Arc::new(VM::new(config("varstore-none")).expect("vm"));
    let refused = bare
        .launch_from_snapshot(&snapshot, ClockOnRestore::Fresh)
        .await
        .expect_err("a guest that had a store, restored without one");
    assert!(refused.to_string().contains("variable store"), "{refused}");
    let _ = bare.stop().await;
    drop(bare);

    let second = VM::new(config("varstore-after")).expect("vm");
    second.attach_varstore(&file).expect("attach");
    let second = Arc::new(second);
    second
        .launch_from_snapshot(&snapshot, ClockOnRestore::Fresh)
        .await
        .expect("restore");
    assert_eq!(
        second.varstore_restore_report(),
        Some(RestoreReport {
            differs: true,
            relocked: true
        })
    );
    let store = second.varstore().expect("the store");
    assert!(store.locked(), "locked before the guest ran again");
    second
        .memory()
        .write_bytes(FLAG, &1u32.to_le_bytes())
        .expect("the go-ahead");
    let console = console_when(&second, |c| c.contains('D') || c.contains('X')).await;
    let dropped = store.dropped();
    second.stop().await.expect("stop");
    assert!(
        console.ends_with('D'),
        "the overwrite got through: {console:?}"
    );
    assert_eq!(dropped, 1);

    drop(store);
    drop(second);
    let on_disk = std::fs::read(&file).expect("the VM let go of the file");
    assert_eq!(word(&on_disk, 0), VARIABLE);
    assert_eq!(
        word(&on_disk, LOCKED_SIZE),
        QUEUE_FIRST,
        "what was written since the snapshot is still there"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
