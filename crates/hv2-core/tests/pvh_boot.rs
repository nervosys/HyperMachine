//! A PVH image must run on every backend that executes guest code, and be
//! handed its command line.
//!
//! The unit tests in `boot::pvh` check the bytes of `hvm_start_info`. This
//! checks that a guest entered by PVH finds them: it reads
//! `hvm_start_info.cmdline_paddr` through EBX and writes the command line it
//! finds there to COM1, so the console reads back exactly what the VM was
//! configured with only if the entry, the CPU mode, EBX, the start info and
//! the command line are all right at once.
//!
//! Runs on KVM (Linux) and WHPX (Windows); without a backend that executes
//! guest code it skips rather than fails.

use hv2_core::{BootSource, VMConfig, VM};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Where the image loads and is entered. Above 1 MiB, as PVH requires, and
/// not 1 MiB itself, so that a backend falling back to a fixed address fails.
const LOAD: u32 = 0x0020_0000;
/// What the guest is told, and so what it writes.
const CMDLINE: &str = "hv2.pvh-probe=ok hv2.varstore=0xfe000000,0x400000,0xfe400000";

/// Long enough that a slow host is not a failure.
const BOUND: Duration = Duration::from_secs(10);

/// 32-bit code: write the NUL-terminated string at `[ebx + 24]`
/// (`hvm_start_info.cmdline_paddr`, low half) to COM1, a newline, then halt.
fn code() -> Vec<u8> {
    vec![
        0x8B, 0x73, 0x18, // mov esi, [ebx + 0x18]
        0x66, 0xBA, 0xF8, 0x03, // mov dx, 0x3f8
        0x8A, 0x06, // 7: mov al, [esi]
        0x84, 0xC0, // test al, al
        0x74, 0x04, // jz 17
        0xEE, // out dx, al
        0x46, // inc esi
        0xEB, 0xF6, // jmp 7
        0xB0, 0x0A, // 17: mov al, '\n'
        0xEE, // out dx, al
        0xF4, // 20: hlt
        0xEB, 0xFD, // jmp 20
    ]
}

/// An ELF64 with one `PT_LOAD` segment at `LOAD` holding `code`, and a
/// `PT_NOTE` naming `LOAD` as the PVH entry (owner "Xen", type 18).
fn image() -> Vec<u8> {
    const EHSIZE: u64 = 64;
    const PHENTSIZE: u64 = 56;
    let code = code();
    let mut note = Vec::new();
    note.extend_from_slice(&4u32.to_le_bytes()); // namesz
    note.extend_from_slice(&4u32.to_le_bytes()); // descsz
    note.extend_from_slice(&18u32.to_le_bytes()); // XEN_ELFNOTE_PHYS32_ENTRY
    note.extend_from_slice(b"Xen\0");
    note.extend_from_slice(&LOAD.to_le_bytes());

    let code_offset = EHSIZE + 2 * PHENTSIZE;
    let note_offset = code_offset + code.len() as u64;

    let mut out = Vec::new();
    out.extend_from_slice(b"\x7fELF");
    out.extend_from_slice(&[2, 1, 1]); // 64-bit, little-endian, version 1
    out.extend_from_slice(&[0u8; 9]);
    out.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out.extend_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&u64::from(LOAD).to_le_bytes()); // e_entry
    out.extend_from_slice(&EHSIZE.to_le_bytes()); // e_phoff
    out.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    out.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    out.extend_from_slice(&(EHSIZE as u16).to_le_bytes());
    out.extend_from_slice(&(PHENTSIZE as u16).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // e_phnum
    out.extend_from_slice(&64u16.to_le_bytes()); // e_shentsize
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    assert_eq!(out.len() as u64, EHSIZE);

    let mut header = |kind: u32, flags: u32, offset: u64, addr: u64, size: u64| {
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&addr.to_le_bytes()); // p_vaddr
        out.extend_from_slice(&addr.to_le_bytes()); // p_paddr
        out.extend_from_slice(&size.to_le_bytes()); // p_filesz
        out.extend_from_slice(&size.to_le_bytes()); // p_memsz
        out.extend_from_slice(&4u64.to_le_bytes()); // p_align
    };
    header(1, 5, code_offset, u64::from(LOAD), code.len() as u64); // PT_LOAD, r-x
    header(4, 4, note_offset, 0, note.len() as u64); // PT_NOTE
    out.extend_from_slice(&code);
    out.extend_from_slice(&note);
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pvh_image_reads_its_command_line_through_the_start_info() {
    let dir = std::env::temp_dir().join(format!("hv2-pvh-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("probe.elf");
    std::fs::write(&path, image()).expect("write image");

    let config = VMConfig {
        name: "pvh-cmdline".into(),
        vcpu_count: 1,
        memory_size: 64 * 1024 * 1024,
        boot: Some(BootSource::pvh(&path).with_cmdline(CMDLINE)),
        ..Default::default()
    };
    let vm = VM::new(config).expect("vm");
    if !vm.executes_guest_code() {
        eprintln!("skipping: no backend on this host executes guest code");
        return;
    }
    let vm = Arc::new(vm);
    vm.provision().await.expect("provision");
    vm.launch().await.expect("launch");

    let deadline = Instant::now() + BOUND;
    let mut console = String::new();
    while Instant::now() < deadline {
        console = vm.console_output().await;
        if console.contains('\n') {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    vm.stop().await.expect("stop");
    let _ = std::fs::remove_dir_all(&dir);

    // The VM may append its own arguments after the caller's; the caller's
    // come first, whole.
    let line = console.lines().next().unwrap_or_default();
    assert!(
        line.starts_with(CMDLINE),
        "the guest wrote {console:?}; silence means it was not entered, or found no \
         command line through EBX"
    );
}
