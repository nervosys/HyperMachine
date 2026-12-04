//! An inference unikernel: one bootable image that holds a model and runs it.
//!
//! The agent unikernel (`src/main.rs`) carries no model, because its case is
//! its size. This is the other half: a guest whose whole program is the
//! forward pass, with no kernel under it — no scheduler, no syscalls, no
//! filesystem, no network stack. The model arrives as a Multiboot module (or,
//! in a fleet, a region the host shares read-only into every guest), the
//! prompt on the command line, and the answer leaves on the serial port.
//!
//! # The command line
//!
//! `n=<tokens> raw=1 prompt=<the rest of the line>`. Without `raw=1` the
//! prompt is wrapped in the model's chat template. `int8=1` turns on the
//! integer products (activations quantised to eight bits, as llm.asm does).
//! `serve=1` makes it a server: once the model is loaded it prints `ready`,
//! then answers each line it reads from COM1 as a prompt, ending each answer
//! with `done`. If the host attached a vsock device it also answers there:
//! an `hv2_agent_proto` `ToolCall` frame whose payload is a prompt gets a
//! `ToolResult` with the same id whose payload is the answer. Between questions
//! it halts -- every processor, the first until COM1 or vsock interrupts,
//! the others until the first has work for them -- so an idle server costs
//! the host no CPU. That is the point to snapshot it: every VM restored from
//! there starts with the model loaded and its processors up.
//! `cpus=<n>` says how many processors to start (each gets up to a second to
//! answer); without it the guest probes, giving each 20 ms, and uses every
//! one that answers (see `smp.rs`). The matrix products are spread across
//! them. `selftest=<null|text|rodata|model|guard|heap-exec>` tries one access
//! the page tables forbid (see `paging.rs`); passing is a page fault.
//!
//! # What it reports
//!
//! The model's shape, the prompt and its answer, and the time the prompt and
//! the answer took, from the TSC: its rate comes from KVM's clock page, which
//! names it exactly, rather than from a calibration loop that would cost boot
//! time and be wrong by the loop's jitter.

#![no_std]
#![no_main]

extern crate alloc;

// The boot path is the agent guest's: Multiboot entry, 4 GiB identity map,
// long mode. `memcpy` and its relatives come from `compiler_builtins`
// (`-Zbuild-std-features=compiler-builtins-mem`) rather than the agent guest's
// byte-at-a-time `mem.rs`, since this guest moves real amounts of memory.
#[path = "../boot.rs"]
mod boot;
#[path = "../paging.rs"]
mod paging;
#[path = "../smp.rs"]
mod smp;
// The agent guest's driver. This guest uses part of it (no interrupts), so
// the rest would be reported as dead.
#[path = "../vsock.rs"]
#[allow(dead_code)]
mod vsock;

use alloc::vec::Vec;
use core::arch::{asm, global_asm, x86_64};
use core::panic::PanicInfo;

use hv2_agent_proto::{Header as Frame, Kind, HEADER_LEN};
use hv2_infer::{argmax, chat_prompt, Gguf, Model, Runner, Session};
use linked_list_allocator::LockedHeap;

#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

const COM1: u16 = 0x3F8;
/// The longest COM1 line taken as a prompt; a longer one is refused whole.
const MAX_LINE: usize = 16 * 1024;
const MULTIBOOT_BOOTLOADER_MAGIC: u32 = 0x2BAD_B002;

/// Nothing above this is heap: the vsock window is at 3.25 GiB and the boot
/// page tables reach 4 GiB.
const HEAP_CEILING: u64 = 0xC000_0000;

/// The vsock device's register window, where the host's `VM::attach_vsock`
/// puts it (and where `vsock.rs` looks).
const VSOCK_MMIO: u64 = 0xD000_0000;

/// The largest prompt frame taken over vsock. A longer one is refused with
/// an `Error` rather than buffered: the host is trusted, but a stream that
/// grows without bound is a heap that does.
const MAX_FRAME: usize = 64 * 1024;

extern "C" {
    /// The image's layout, from the linker script and `boot.rs`.
    static __load_start: u8;
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __bss_end: u8;
    static stack_guard: u8;
}

/// A constant in `.rodata`, for the self-test that writes to one.
static READ_ONLY: u8 = 0x5A;

/// Replace the boot map with one that says what each page is for (see
/// `paging.rs`), on every processor.
///
/// # Safety
///
/// Once, from the first processor, after every other processor has started
/// and while no job runs.
unsafe fn protect(boot: &Boot, heap: (u64, u64), online: u32) -> u64 {
    use paging::{Access, Span};
    let page_up = |a: u64| a.div_ceil(4096) * 4096;
    let at = |symbol: *const u8| symbol as u64;
    let mut spans = alloc::vec![
        // Low memory (the loader's information, the trampoline), but not
        // page zero: a null pointer faults.
        Span {
            start: 4096,
            end: 0x10_0000,
            access: Access::Read
        },
        // The Multiboot header and the 32-bit boot code, never run again.
        Span {
            start: at(core::ptr::addr_of!(__load_start)),
            end: at(core::ptr::addr_of!(__text_start)),
            access: Access::Read
        },
        Span {
            start: at(core::ptr::addr_of!(__text_start)),
            end: at(core::ptr::addr_of!(__rodata_start)),
            access: Access::ReadExecute
        },
        Span {
            start: at(core::ptr::addr_of!(__rodata_start)),
            end: at(core::ptr::addr_of!(__data_start)),
            access: Access::Read
        },
        Span {
            start: at(core::ptr::addr_of!(__data_start)),
            end: page_up(at(core::ptr::addr_of!(__bss_end))),
            access: Access::ReadWrite
        },
        Span {
            start: at(core::ptr::addr_of!(stack_guard)),
            end: at(core::ptr::addr_of!(stack_guard)) + 4096,
            access: Access::None
        },
        Span {
            start: heap.0,
            end: heap.1,
            access: Access::ReadWrite
        },
        // The local APIC.
        Span {
            start: 0xFEE0_0000,
            end: 0xFEE0_1000,
            access: Access::ReadWrite
        },
        // The vsock device's registers, if the host attached one.
        Span {
            start: VSOCK_MMIO,
            end: VSOCK_MMIO + 0x1000,
            access: Access::ReadWrite
        },
    ];
    if let Some(model) = boot.model {
        spans.push(Span {
            start: model.as_ptr() as u64 & !4095,
            end: page_up(boot.modules_end),
            access: Access::Read,
        });
    }
    for guard in smp::stack_guards() {
        spans.push(Span {
            start: guard,
            end: guard + 4096,
            access: Access::None,
        });
    }
    let cr3 = paging::build(&spans);
    smp::switch_all(cr3, online);
    spans.len() as u64
}

/// `selftest=<what>`: try one access the page tables forbid. Passing is a
/// page fault (vector 14) reported by the fault handler; this line printing
/// is the failure.
fn self_test(what: &str, model: Option<&'static [u8]>) {
    // SAFETY: every access below is one the page tables must refuse; a
    // fault never returns here.
    unsafe {
        match what {
            "null" => {
                core::ptr::read_volatile(core::ptr::null::<u8>());
            }
            "text" => core::ptr::write_volatile(kernel_main as *const () as *mut u8, 0xCC),
            "rodata" => core::ptr::write_volatile(core::ptr::addr_of!(READ_ONLY) as *mut u8, 0),
            "model" => {
                if let Some(model) = model {
                    core::ptr::write_volatile(model.as_ptr() as *mut u8, 0);
                }
            }
            "guard" => core::ptr::write_volatile(core::ptr::addr_of!(stack_guard) as *mut u8, 0),
            "heap-exec" => {
                let code = alloc::boxed::Box::leak(alloc::boxed::Box::new([0xC3u8; 16]));
                let run: extern "C" fn() = core::mem::transmute(code.as_ptr());
                run();
            }
            _ => {
                print("selftest : unknown test\n");
                halt();
            }
        }
    }
    print("SELFTEST FAILED: ");
    print(what);
    print(" did not fault\n");
    halt();
}

// ── Serial ─────────────────────────────────────────────────────────────

fn write_bytes(bytes: &[u8]) {
    for &byte in bytes {
        // SAFETY: COM1's data port, an emulated 16550 that records what it
        // is given.
        unsafe {
            asm!("out dx, al", in("dx") COM1, in("al") byte,
                 options(nomem, nostack, preserves_flags));
        }
    }
}

fn print(text: &str) {
    write_bytes(text.as_bytes());
}

fn print_u64(mut value: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write_bytes(&digits[at..]);
}

/// `value` with two decimals, from hundredths.
fn print_centi(hundredths: u64) {
    print_u64(hundredths / 100);
    print(".");
    let frac = hundredths % 100;
    if frac < 10 {
        print("0");
    }
    print_u64(frac);
}

fn print_hex(value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    print("0x");
    for shift in (0..16).rev() {
        write_bytes(&[DIGITS[((value >> (shift * 4)) & 0xF) as usize]]);
    }
}

// ── Faults ─────────────────────────────────────────────────────────────
//
// Every exception vector goes to one report and a halt, so a fault in the
// forward pass is a line on the console rather than a console that stops.
// Vectors that push no error code push a zero, so every frame has one shape.

global_asm!(
    r#"
    .section .text
    .irp n, 0,1,2,3,4,5,6,7,9,15,16,18,19,20,22,23,24,25,26,27,28,31
    infer_fault_\n:
        push 0
        push \n
        jmp infer_fault_common
    .endr
    .irp n, 8,10,11,12,13,14,17,21,29,30
    infer_fault_\n:
        push \n
        jmp infer_fault_common
    .endr
    infer_fault_common:
        mov rdi, [rsp]
        mov rsi, [rsp + 8]
        mov rdx, [rsp + 16]
        and rsp, -16
        call infer_fault_report
    2:
        hlt
        jmp 2b

    .section .rodata
    .align 8
    .global infer_fault_table
    infer_fault_table:
    .irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        .quad infer_fault_\n
    .endr
    "#
);

// The interrupts that return. Each only ends itself: the work they announce
// is found by the loop they woke, so none of them touches anything but the
// device it acknowledges. No vector registers, and no stack beyond the frame
// and what they push (the target has no red zone).
global_asm!(
    r#"
    .section .text
    .global infer_stray
    infer_stray:
        iretq
    .global infer_wake
    infer_wake:
        push rax
        mov rax, 0xFEE000B0
        mov dword ptr [rax], 0
        pop rax
        iretq
    .global infer_com1_irq
    infer_com1_irq:
        push rax
        mov al, 0x20
        out 0x20, al
        pop rax
        iretq
    .global infer_vsock_irq
    infer_vsock_irq:
        push rax
        push rdx
        mov rdx, 0xD0000000
        mov eax, dword ptr [rdx + 0x60]
        mov dword ptr [rdx + 0x64], eax
        mov al, 0x20
        out 0x20, al
        pop rdx
        pop rax
        iretq
    "#
);

extern "C" {
    static infer_fault_table: [u64; 32];
    /// Any vector nothing else claims (the APIC's spurious 0xFF among
    /// them): returns, and ends nothing.
    fn infer_stray();
    /// [`smp::WAKE_VECTOR`]: ends itself at the local APIC.
    fn infer_wake();
    /// COM1's receive interrupt: a pulse, so ending it at the PIC is all.
    fn infer_com1_irq();
    /// The vsock device's: a level, so the device is acknowledged first
    /// (`InterruptStatus` read, written to `InterruptACK`), then the PIC.
    fn infer_vsock_irq();
}

/// Where the master PIC's lines are moved to, out of the exception vectors.
const PIC_VECTOR_BASE: u8 = 0x20;
/// COM1's line, and the line `VM::attach_vsock` gives the vsock device.
const COM1_IRQ: u8 = 4;
const VSOCK_IRQ: u8 = 5;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Gate {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

static mut IDT: [Gate; 256] = [Gate {
    offset_low: 0,
    selector: 0,
    ist: 0,
    attributes: 0,
    offset_mid: 0,
    offset_high: 0,
    reserved: 0,
}; 256];

/// An interrupt gate to `handler`.
fn gate(handler: u64) -> Gate {
    Gate {
        offset_low: handler as u16,
        selector: 0x08,
        ist: 0,
        attributes: 0x8E, // present, ring 0, interrupt gate
        offset_mid: (handler >> 16) as u16,
        offset_high: (handler >> 32) as u32,
        reserved: 0,
    }
}

#[no_mangle]
extern "C" fn infer_fault_report(vector: u64, error: u64, rip: u64) -> ! {
    let cr2: u64;
    // SAFETY: reading CR2 has no effect.
    unsafe { asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags)) };
    print("\nFAULT vector ");
    print_u64(vector);
    print(" error ");
    print_hex(error);
    print(" rip ");
    print_hex(rip);
    print(" cr2 ");
    print_hex(cr2);
    print("\n");
    halt()
}

/// # Safety
///
/// Once, first, before anything can fault.
unsafe fn install_fault_handlers() {
    let idt = core::ptr::addr_of_mut!(IDT);
    let table = core::ptr::addr_of!(infer_fault_table);
    for vector in 0..32 {
        (*idt)[vector] = gate((*table)[vector]);
    }
    // Every other vector returns, so an interrupt nothing expected is not a
    // fault. Interrupts are taken only at the idle loops' `hlt`.
    for vector in 32..256 {
        (*idt)[vector] = gate(infer_stray as *const () as u64);
    }
    (*idt)[usize::from(PIC_VECTOR_BASE + COM1_IRQ)] = gate(infer_com1_irq as *const () as u64);
    (*idt)[usize::from(PIC_VECTOR_BASE + VSOCK_IRQ)] = gate(infer_vsock_irq as *const () as u64);
    (*idt)[usize::from(smp::WAKE_VECTOR)] = gate(infer_wake as *const () as u64);
    load_idt();
}

/// Point this processor at the fault table.
///
/// # Safety
///
/// After [`install_fault_handlers`] has filled the table.
unsafe fn load_idt() {
    #[repr(C, packed)]
    struct Pointer {
        limit: u16,
        base: u64,
    }
    let pointer = Pointer {
        limit: (core::mem::size_of::<[Gate; 256]>() - 1) as u16,
        base: core::ptr::addr_of!(IDT) as u64,
    };
    asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));
}

// ── The wide registers ─────────────────────────────────────────────────

/// Turn on SSE, then the AVX and AVX-512 register state the processor
/// offers, so the engine's widest kernels may run.
///
/// Nothing is on out of reset. Without `CR4.OSXSAVE` and `XCR0` the engine's
/// own check (`xgetbv`) says no and it falls back to narrower kernels, which
/// is safe and slow; with them, AVX-512 is one instruction away.
///
/// # Safety
///
/// Once, before any vector instruction.
unsafe fn enable_wide_registers() {
    const CR0_MP: u64 = 1 << 1;
    const CR0_EM: u64 = 1 << 2;
    const CR4_OSFXSR: u64 = 1 << 9;
    const CR4_OSXMMEXCPT: u64 = 1 << 10;
    const CR4_OSXSAVE: u64 = 1 << 18;

    let mut cr0: u64;
    asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
    cr0 = (cr0 & !CR0_EM) | CR0_MP;
    asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack, preserves_flags));

    let mut cr4: u64;
    asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;

    let xsave = x86_64::__cpuid(1).ecx & (1 << 26) != 0;
    if xsave {
        cr4 |= CR4_OSXSAVE;
    }
    asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack, preserves_flags));
    if !xsave {
        return;
    }

    // x87 and SSE (required), AVX, then the AVX-512 mask and both halves of
    // the upper registers — whichever of those the processor can save.
    let leaf = x86_64::__cpuid_count(0xD, 0);
    let supported = (u64::from(leaf.edx) << 32) | u64::from(leaf.eax);
    let mut xcr0 = 0b11 | (supported & 0b100);
    if xcr0 & 0b100 != 0 && supported & 0b1110_0000 == 0b1110_0000 {
        xcr0 |= 0b1110_0000;
    }
    asm!("xsetbv", in("ecx") 0u32, in("eax") xcr0 as u32, in("edx") (xcr0 >> 32) as u32,
         options(nomem, nostack, preserves_flags));
}

// ── Time ───────────────────────────────────────────────────────────────

fn rdtsc() -> u64 {
    // SAFETY: `rdtsc` only reads the counter.
    unsafe { x86_64::_rdtsc() }
}

/// KVM's clock page, which says exactly how fast the TSC runs.
#[repr(C, align(64))]
struct ClockPage([u32; 16]);
static mut CLOCK: ClockPage = ClockPage([0; 16]);

/// The TSC's rate in hertz, if the hypervisor is KVM and says it.
fn tsc_hz() -> Option<u64> {
    const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
    let signature = x86_64::__cpuid(0x4000_0000);
    if (signature.ebx, signature.ecx, signature.edx) != (0x4b4d_564b, 0x564b_4d56, 0x0000_004d) {
        return None;
    }
    if x86_64::__cpuid(0x4000_0001).eax & (1 << 3) == 0 {
        return None;
    }
    let page = core::ptr::addr_of_mut!(CLOCK) as u64;
    // SAFETY: the page is ours, identity-mapped and aligned; KVM writes the
    // clock parameters into it and nothing else reads or writes it.
    let (mul, shift) = unsafe {
        asm!("wrmsr", in("ecx") MSR_KVM_SYSTEM_TIME_NEW, in("eax") (page | 1) as u32,
             in("edx") (page >> 32) as u32, options(nostack, preserves_flags));
        let words = core::ptr::read_volatile(core::ptr::addr_of!(CLOCK.0));
        asm!("wrmsr", in("ecx") MSR_KVM_SYSTEM_TIME_NEW, in("eax") 0u32, in("edx") 0u32,
             options(nostack, preserves_flags));
        (words[6], words[7] as u8 as i8)
    };
    if mul == 0 {
        return None;
    }
    // Nanoseconds are `(tsc scaled by 2^shift) * mul >> 32`.
    let hz = (1_000_000_000u64 << 32) / u64::from(mul);
    Some(if shift >= 0 {
        hz >> shift
    } else {
        hz << -shift
    })
}

// ── Multiboot ──────────────────────────────────────────────────────────

/// What the loader handed over, read out of its info structure.
struct Boot {
    cmdline: &'static str,
    /// The first module: the model.
    model: Option<&'static [u8]>,
    /// The highest address any module reaches.
    modules_end: u64,
    /// The largest usable RAM range above the image and the modules, below
    /// [`HEAP_CEILING`].
    heap: Option<(u64, u64)>,
}

/// # Safety
///
/// `info` must be the Multiboot info address the loader left in `EBX`.
unsafe fn read_boot(info: u64) -> Boot {
    let word = |offset: u64| core::ptr::read_unaligned((info + offset) as *const u32);
    let flags = word(0);

    let mut cmdline = "";
    if flags & (1 << 2) != 0 {
        let start = word(16) as usize as *const u8;
        let mut len = 0;
        while *start.add(len) != 0 && len < 4096 {
            len += 1;
        }
        cmdline = core::str::from_utf8(core::slice::from_raw_parts(start, len)).unwrap_or("");
    }

    let mut model = None;
    let mut modules_end = 0u64;
    if flags & (1 << 3) != 0 {
        let count = word(20) as u64;
        let list = word(24) as u64;
        for i in 0..count {
            let entry = list + i * 16;
            let start = core::ptr::read_unaligned(entry as *const u32) as u64;
            let end = core::ptr::read_unaligned((entry + 4) as *const u32) as u64;
            modules_end = modules_end.max(end);
            if i == 0 && end > start {
                model = Some(core::slice::from_raw_parts(
                    start as *const u8,
                    (end - start) as usize,
                ));
            }
        }
    }

    let image_end = core::ptr::addr_of!(__bss_end) as u64;
    let floor = image_end.max(modules_end).div_ceil(1 << 21) << 21;
    let mut heap = None;
    if flags & (1 << 6) != 0 {
        let length = word(44) as u64;
        let mut entry = word(48) as u64;
        let end = entry + length;
        while entry < end {
            let size = core::ptr::read_unaligned(entry as *const u32) as u64;
            let base = core::ptr::read_unaligned((entry + 4) as *const u64);
            let len = core::ptr::read_unaligned((entry + 12) as *const u64);
            let kind = core::ptr::read_unaligned((entry + 20) as *const u32);
            if kind == 1 {
                let lo = base.max(floor);
                let hi = (base + len).min(HEAP_CEILING);
                if hi > lo && heap.is_none_or(|(a, b): (u64, u64)| hi - lo > b - a) {
                    heap = Some((lo, hi));
                }
            }
            entry += size + 4;
        }
    }
    Boot {
        cmdline,
        model,
        modules_end,
        heap,
    }
}

/// The value of `key=` on the command line: to the next space, or for
/// `prompt` to the end of the line.
fn arg<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = cmdline;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if let Some(value) = rest.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            return Some(if key == "prompt" {
                value
            } else {
                value.split(' ').next().unwrap_or("")
            });
        }
        rest = rest.split_once(' ').map_or("", |(_, r)| r);
    }
    None
}

// ── The program ────────────────────────────────────────────────────────

/// The matrix products' threads: every processor, the first included.
static POOL: smp::Pool = smp::Pool::new();

/// Where every processor but the first arrives from the trampoline.
extern "C" fn other_processor() -> ! {
    // SAFETY: the first processor filled the table before starting this one;
    // the register state is this processor's own.
    unsafe {
        load_idt();
        enable_wide_registers();
    }
    smp::arrived();
    POOL.worker()
}

#[no_mangle]
pub extern "C" fn kernel_main(magic: u64, info: u64) -> ! {
    let started = rdtsc();
    // SAFETY: once, first.
    unsafe {
        install_fault_handlers();
        enable_wide_registers();
    }
    print("hv2-infer-unikernel\n");
    if magic as u32 != MULTIBOOT_BOOTLOADER_MAGIC {
        print("not booted by Multiboot\n");
        halt();
    }
    // SAFETY: `info` is what the loader left in EBX, checked by the magic.
    let boot = unsafe { read_boot(info) };
    let Some((heap_lo, heap_hi)) = boot.heap else {
        print("no RAM for a heap\n");
        halt();
    };
    // SAFETY: the range is usable RAM above the image and every module, and
    // nothing else uses it.
    unsafe {
        HEAP.lock()
            .init(heap_lo as *mut u8, (heap_hi - heap_lo) as usize)
    };

    let features = hv2_infer::cpu::features();
    print("cpu      : ");
    print(if features.vnni {
        "avx-512 vnni"
    } else if features.avx512 {
        "avx-512"
    } else if features.avx2 {
        "avx2"
    } else {
        "scalar"
    });
    print("\nheap     : ");
    print_u64((heap_hi - heap_lo) >> 20);
    print(" MiB at ");
    print_hex(heap_lo);
    print("\n");

    let hz = tsc_hz();
    let told = arg(boot.cmdline, "cpus").and_then(|n| n.parse::<u32>().ok());
    let limit = told.unwrap_or(64).max(1);
    // How long a processor has to answer, from the TSC's real rate if KVM
    // says it, otherwise from a rate no current processor is far above. Told
    // how many there are, a second each: a vCPU on a busy host can take tens
    // of milliseconds to be scheduled, and the wait ends when it answers.
    // Probing, 20 ms, because the first number that does not answer is paid
    // in full on every boot.
    let rate = hz.unwrap_or(5_000_000_000);
    let patience = if told.is_some() { rate } else { rate / 50 };
    smp::set_spin(rate / 1000);
    // SAFETY: once, from the first processor, interrupts off, heap up.
    let online = unsafe { smp::start_others(limit, patience, other_processor) };
    if online > 1 {
        hv2_infer::set_workers(&POOL);
    }
    print("cpus     : ");
    print_u64(u64::from(online));
    print("\n");

    // SAFETY: every processor has started and no job runs yet.
    let spans = unsafe { protect(&boot, (heap_lo, heap_hi), online) };
    print("paging   : ");
    print(if paging::has_nx() {
        "W^X with no-execute"
    } else {
        "W^X without no-execute (no NX)"
    });
    print(", null and stack guards unmapped, ");
    print_u64(spans);
    print(" spans\n");
    if let Some(what) = arg(boot.cmdline, "selftest") {
        self_test(what, boot.model);
    }

    let Some(bytes) = boot.model else {
        print("no model: pass the GGUF as the first Multiboot module\n");
        halt();
    };
    print("model    : ");
    print_u64(bytes.len() as u64 >> 20);
    print(" MiB module, ending at ");
    print_hex(boot.modules_end);
    print("\n");

    if arg(boot.cmdline, "int8") == Some("1") {
        hv2_infer::tensor::set_quantised_activations(true);
    }
    let model = match Gguf::from_static(bytes).and_then(Model::from_gguf) {
        Ok(model) => model,
        Err(e) => {
            print("model refused: ");
            let mut text = alloc::string::String::new();
            let _ = core::fmt::write(&mut text, format_args!("{e}"));
            print(&text);
            print("\n");
            halt();
        }
    };
    let loaded = rdtsc();

    let s = &model.shape;
    print("shape    : ");
    print(&model.architecture);
    print(", ");
    print_u64(s.layers as u64);
    print(" layers, width ");
    print_u64(s.width as u64);
    print(", vocab ");
    print_u64(s.vocab as u64);
    print("\n");

    let limit = arg(boot.cmdline, "n")
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(64);
    let raw = arg(boot.cmdline, "raw") == Some("1");
    let mut runner = Runner::new(&model, 1);
    let context = context_budget(&model, arg(boot.cmdline, "ctx"));
    print("context  : ");
    print_u64(context as u64);
    print(" tokens, prompt and answer together\n");
    if let Some(hz) = hz {
        print("boot→ready: ");
        let micros = (loaded - started) as u128 * 1_000_000 / hz as u128;
        print_centi((micros / 10) as u64);
        print(" ms (entry to model loaded, guest clock)\n");
    }

    if arg(boot.cmdline, "serve") == Some("1") {
        // A server: this is the point to snapshot. Every VM restored from
        // here starts with the model loaded and the processors up, and is
        // asked its own questions.
        // The vsock device comes up before `ready`, so a snapshot taken
        // there holds a driver whose rings the host already knows.
        let mut device = start_vsock();
        // SAFETY: once, with interrupts off; the gates for both lines are
        // in the table.
        unsafe { listen(device.is_some()) };
        print("ready\n");
        let mut line = Vec::new();
        let mut links: Vec<Link> = Vec::new();
        loop {
            // Nothing to do: halt until a device says otherwise. Interrupts
            // are off across the look, so one raised after it is held until
            // the `sti` and wakes the `hlt` it immediately precedes.
            //
            // COM1's interrupt enable is written again first, every time. It
            // lives in the host's model of the UART, not in guest memory, so
            // a VM restored from a snapshot has it off whatever this guest
            // wrote before the snapshot -- and a byte that arrives with it
            // off raises nothing. Written before the look, so a byte arriving
            // after the write interrupts and one arriving before it is seen.
            // SAFETY: COM1's Interrupt Enable Register: received data.
            unsafe { outb(COM1 + 1, 0x01) };
            if !serial_has_data() && !device.as_ref().is_some_and(|d| d.pending()) {
                // SAFETY: `listen` installed and unmasked the two lines'
                // handlers. Not `nostack`: the frame goes below the stack
                // pointer.
                unsafe { asm!("sti", "hlt", "cli", options(nomem)) };
                continue;
            }
            if poll_line(&mut line) {
                match core::str::from_utf8(&line) {
                    _ if line.len() > MAX_LINE => {
                        print("refused  : a prompt over 16 KiB\n");
                    }
                    Ok(question) if !question.trim().is_empty() => {
                        let _ = answer(
                            &model,
                            &mut runner,
                            question.trim(),
                            limit,
                            context,
                            raw,
                            hz,
                        );
                    }
                    Ok(_) => {}
                    Err(_) => print("prompt is not UTF-8\n"),
                }
                print("done\n");
                line.clear();
            }
            if let Some(device) = device.as_mut() {
                serve_vsock(device, &mut links, &mut |question| {
                    answer(&model, &mut runner, question, limit, context, raw, hz)
                });
            }
        }
    }

    let question = arg(boot.cmdline, "prompt").unwrap_or("What is the capital of France?");
    let _ = answer(&model, &mut runner, question, limit, context, raw, hz);
    print("done\n");
    halt()
}

/// Read what COM1 holds into `line`, without waiting: true once `line` is a
/// whole line (its end not included), which the caller then clears. Polled,
/// since nothing here takes interrupts. A line longer than 16 KiB is cut
/// there.
fn poll_line(line: &mut Vec<u8>) -> bool {
    const LINE_STATUS: u16 = COM1 + 5;
    loop {
        let status: u8;
        // SAFETY: COM1's line status register; reading it has no effect.
        unsafe {
            asm!("in al, dx", in("dx") LINE_STATUS, out("al") status,
                 options(nomem, nostack, preserves_flags));
        }
        if status & 1 == 0 {
            return false;
        }
        let byte: u8;
        // SAFETY: COM1's receive buffer, which has a byte (data ready).
        unsafe {
            asm!("in al, dx", in("dx") COM1, out("al") byte,
                 options(nomem, nostack, preserves_flags));
        }
        match byte {
            b'\n' => return true,
            b'\r' => {}
            // One byte past the cap is kept, so the caller can tell a line
            // that fit from one that did not and refuse it whole, rather
            // than answer the first 16 KiB of a question as if it were all.
            _ if line.len() <= MAX_LINE => line.push(byte),
            _ => {}
        }
    }
}

/// Whether COM1 holds a byte (line status, data ready).
fn serial_has_data() -> bool {
    let status: u8;
    // SAFETY: COM1's line status register; reading it has no effect.
    unsafe {
        asm!("in al, dx", in("dx") COM1 + 5, out("al") status,
             options(nomem, nostack, preserves_flags));
    }
    status & 1 != 0
}

/// Write one byte to an I/O port.
///
/// # Safety
///
/// The port's device must tolerate the write.
unsafe fn outb(port: u16, value: u8) {
    asm!("out dx, al", in("dx") port, in("al") value,
         options(nomem, nostack, preserves_flags));
}

/// Let COM1, and the vsock device if there is one, wake the first processor
/// from `hlt`: the PIC moved off the exception vectors with only those lines
/// open (COM1's own interrupt enable is the idle loop's to set). Everything else
/// stays masked -- the timer above all, whose ticks would wake an idle guest
/// for nothing.
///
/// # Safety
///
/// Once, with interrupts off, after the gates are installed.
unsafe fn listen(vsock: bool) {
    const PIC1_COMMAND: u16 = 0x20;
    const PIC1_DATA: u16 = 0x21;
    const PIC2_COMMAND: u16 = 0xA0;
    const PIC2_DATA: u16 = 0xA1;
    outb(PIC1_COMMAND, 0x11); // ICW1: initialise, ICW4 follows
    outb(PIC2_COMMAND, 0x11);
    outb(PIC1_DATA, PIC_VECTOR_BASE); // ICW2: vectors
    outb(PIC2_DATA, PIC_VECTOR_BASE + 8);
    outb(PIC1_DATA, 1 << 2); // ICW3: the slave on line 2
    outb(PIC2_DATA, 2);
    outb(PIC1_DATA, 0x01); // ICW4: 8086 mode
    outb(PIC2_DATA, 0x01);
    let open = (1u8 << COM1_IRQ) | if vsock { 1 << VSOCK_IRQ } else { 0 };
    outb(PIC1_DATA, !open);
    outb(PIC2_DATA, 0xFF);
}

/// Bring up the vsock device, if the host attached one, with its rings in a
/// page-aligned piece of the heap (the agent guest's fixed map is where this
/// guest's model is).
fn start_vsock() -> Option<vsock::Vsock> {
    let layout = alloc::alloc::Layout::from_size_align(vsock::mem::SPAN, 4096).ok()?;
    // SAFETY: a non-zero size; the memory is never freed, because the device
    // owns it for as long as the guest runs.
    let base = unsafe { alloc::alloc::alloc_zeroed(layout) } as usize;
    if base == 0 {
        print("vsock    : no memory for its rings\n");
        return None;
    }
    match vsock::Vsock::init_at(base) {
        Ok(device) => {
            print("vsock    : cid ");
            print_u64(device.cid());
            print(", answering ToolCall frames\n");
            Some(device)
        }
        Err(vsock::InitError::NoDevice) => None,
        Err(e) => {
            print("vsock    : ");
            print(e.as_str());
            print("\n");
            None
        }
    }
}

/// One host connection: the packet header its replies take their ports
/// from, the bytes received on it that are not yet a whole frame, and its
/// credit.
///
/// Credit is per connection, as the specification has it: `received` is
/// every payload byte this connection has delivered, reported to the host
/// as `fwd_cnt` on each packet sent on it, and `reported` is the last value
/// so reported. The host sends at most `buf_alloc - (sent - fwd_cnt)` bytes
/// ahead, so a connection that receives without sending must say what it has
/// consumed, or the host stops a window short of a frame larger than the
/// window and both ends wait for ever: every prompt over 4 KiB did.
struct Link {
    header: vsock::Header,
    inbox: Vec<u8>,
    received: u32,
    reported: u32,
}

impl Link {
    fn new(header: vsock::Header) -> Self {
        Self {
            header,
            inbox: Vec::new(),
            received: 0,
            reported: 0,
        }
    }
}

/// Handle one packet from the host, if one has arrived.
///
/// The packet conversation is the agent guest's (`REQUEST` → `RESPONSE`,
/// `RW` both ways, `SHUTDOWN` → `RST`); the frames on it are
/// `hv2_agent_proto`'s. This guest plays the tool's side: a `ToolCall` whose
/// payload is a prompt is answered by a `ToolResult` with the same id, whose
/// payload is the answer; anything else is refused with an `Error`. So an
/// agent's call to an `infer` tool can be routed here as it stands.
fn serve_vsock(
    device: &mut vsock::Vsock,
    links: &mut Vec<Link>,
    ask: &mut dyn FnMut(&str) -> Result<Vec<u8>, Vec<u8>>,
) {
    let Some(packet) = device.recv() else {
        return;
    };
    let header = packet.header;
    let body = payload_bytes(&packet);
    device.release(&packet);
    let at = links
        .iter()
        .position(|l| l.header.src_cid == header.src_cid && l.header.src_port == header.src_port);
    match header.op {
        vsock::op::REQUEST => {
            // A new connection, so nothing received on it yet: a credit report
            // carrying another connection's count would read, to the host, as
            // a peer that has consumed bytes it was never sent -- and a host
            // that computes its window as `buf_alloc - (sent - fwd_cnt)` in
            // unsigned arithmetic gets a window of zero, and never sends.
            device.reply_credited(&header, vsock::op::RESPONSE, &[], 0);
            match at {
                Some(i) => links[i] = Link::new(header),
                None => links.push(Link::new(header)),
            }
        }
        vsock::op::RW => {
            let i = at.unwrap_or_else(|| {
                links.push(Link::new(header));
                links.len() - 1
            });
            let link = &mut links[i];
            link.header = header;
            link.received = link.received.wrapping_add(body.len() as u32);
            link.inbox.extend_from_slice(&body);
            drain(device, link, ask);
            // Half the window consumed and not yet reported: report it, so a
            // frame larger than the window keeps arriving.
            if link.received.wrapping_sub(link.reported) >= vsock::CREDIT / 2 {
                device.reply_credited(&link.header, vsock::op::CREDIT_UPDATE, &[], link.received);
                link.reported = link.received;
            }
        }
        vsock::op::SHUTDOWN => {
            let received = at.map_or(0, |i| links[i].received);
            device.reply_credited(&header, vsock::op::RST, &[], received);
            if let Some(i) = at {
                links.remove(i);
            }
        }
        vsock::op::RST => {
            if let Some(i) = at {
                links.remove(i);
            }
        }
        vsock::op::CREDIT_REQUEST => {
            let received = at.map_or(0, |i| links[i].received);
            device.reply_credited(&header, vsock::op::CREDIT_UPDATE, &[], received);
            if let Some(i) = at {
                links[i].reported = received;
            }
        }
        _ => {}
    }
}

/// Act on every whole frame `link` holds.
fn drain(
    device: &mut vsock::Vsock,
    link: &mut Link,
    ask: &mut dyn FnMut(&str) -> Result<Vec<u8>, Vec<u8>>,
) {
    while link.inbox.len() >= HEADER_LEN {
        let Some(frame) = Frame::decode(&link.inbox) else {
            // A kind this build does not know: there is no resynchronising,
            // since the length that says where the next frame starts is part
            // of what could not be read.
            send(device, link, 0, Kind::Error, b"unreadable frame");
            link.inbox.clear();
            return;
        };
        if frame.len as usize > MAX_FRAME {
            send(device, link, frame.id, Kind::Error, b"frame too long");
            link.inbox.clear();
            return;
        }
        let end = HEADER_LEN + frame.len as usize;
        if link.inbox.len() < end {
            return;
        }
        let body: Vec<u8> = link.inbox[HEADER_LEN..end].to_vec();
        link.inbox.drain(..end);
        match (frame.kind, core::str::from_utf8(&body).map(str::trim)) {
            (Kind::ToolCall, Ok(question)) if !question.is_empty() => {
                let answered = ask(question);
                print("done\n");
                match answered {
                    Ok(text) => send(device, link, frame.id, Kind::ToolResult, &text),
                    Err(why) => send(device, link, frame.id, Kind::Error, &why),
                }
            }
            (Kind::ToolCall, _) => send(
                device,
                link,
                frame.id,
                Kind::Error,
                b"a prompt is non-empty UTF-8",
            ),
            _ => send(
                device,
                link,
                frame.id,
                Kind::Error,
                b"an inference guest answers ToolCall frames only",
            ),
        }
    }
}

/// Write one frame on `link`, in as many packets as it takes.
fn send(device: &mut vsock::Vsock, link: &mut Link, id: u32, kind: Kind, payload: &[u8]) {
    let mut head = [0u8; HEADER_LEN];
    Frame::new(id, kind, payload.len() as u32).encode(&mut head);
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&head);
    out.extend_from_slice(payload);
    for chunk in out.chunks(vsock::MAX_PAYLOAD) {
        device.reply_credited(&link.header, vsock::op::RW, chunk, link.received);
    }
    link.reported = link.received;
}

/// A received packet's payload, copied out of the receive buffer.
fn payload_bytes(packet: &vsock::Packet) -> Vec<u8> {
    let mut out = Vec::with_capacity(packet.payload_len as usize);
    for i in 0..packet.payload_len {
        // SAFETY: inside the receive buffer the device wrote, bounded by the
        // length it reported.
        out.push(unsafe {
            core::ptr::read_volatile((packet.payload_at + i as usize) as *const u8)
        });
    }
    out
}

/// Answer `question` with up to `limit` tokens, streaming them to COM1, and
/// report the time the prompt and the answer took; the answer is also
/// returned. A fresh conversation each time: the runner's buffers are reused,
/// the key/value cache is not.
///
/// Refused, before any forward pass, when the prompt and `limit` together are
/// more than `context` tokens; the error is the reason, for the asker. See
/// [`context_budget`].
fn answer(
    model: &Model,
    runner: &mut Runner,
    question: &str,
    limit: usize,
    context: usize,
    raw: bool,
    hz: Option<u64>,
) -> Result<Vec<u8>, Vec<u8>> {
    let prompt: Vec<u32> = if raw {
        model.tokenizer.encode(question)
    } else {
        chat_prompt(model, question)
    };
    if prompt.len() + limit > context {
        print("refused  : a prompt of ");
        print_u64(prompt.len() as u64);
        print(" tokens, plus ");
        print_u64(limit as u64);
        print(" to answer, is over the ");
        print_u64(context as u64);
        print("-token context\n");
        return Err(alloc::format!(
            "refused: a prompt of {} tokens, plus up to {limit} to answer it, is over this \
             server's {context}-token context",
            prompt.len()
        )
        .into_bytes());
    }
    print("prompt   : ");
    print(question);
    print("\nanswer   : ");

    let mut session = Session::new(model);
    let tasks_before = smp::task_counts();
    let prefill_started = rdtsc();
    let mut next = 0;
    for (position, token) in prompt.iter().enumerate() {
        match runner.forward(&mut session, *token, position) {
            Ok(logits) => next = argmax(logits),
            Err(_) => {
                print("forward pass failed\n");
                return Err(b"the forward pass failed".to_vec());
            }
        }
    }
    let decode_started = rdtsc();
    let mut produced = 0u64;
    let mut position = prompt.len();
    let mut text = Vec::new();
    while (produced as usize) < limit && !model.stops.contains(&next) {
        let piece = model.tokenizer.decode_bytes(&[next]);
        write_bytes(&piece);
        text.extend_from_slice(&piece);
        produced += 1;
        match runner.forward(&mut session, next, position) {
            Ok(logits) => next = argmax(logits),
            Err(_) => break,
        }
        position += 1;
    }
    let finished = rdtsc();
    print("\n");

    let report = |what: &str, cycles: u64, tokens: u64| {
        print(what);
        print_u64(tokens);
        print(" tokens");
        if let Some(hz) = hz {
            let micros = cycles as u128 * 1_000_000 / hz as u128;
            print(" in ");
            print_centi((micros / 10) as u64);
            print(" ms");
            if let Some(rate) = (tokens as u128 * 100_000_000).checked_div(micros) {
                print(" (");
                print_centi(rate as u64);
                print(" tok/s)");
            }
        } else {
            print(" in ");
            print_u64(cycles);
            print(" cycles");
        }
        print("\n");
    };
    report(
        "prefill  : ",
        decode_started - prefill_started,
        prompt.len() as u64,
    );
    report("decode   : ", finished - decode_started, produced);
    let (all, by_workers) = smp::task_counts();
    let (all, by_workers) = (all - tasks_before.0, by_workers - tasks_before.1);
    print("parallel : ");
    print_u64(by_workers);
    print(" of ");
    print_u64(all);
    print(" tasks ran on the other processors\n");
    Ok(text)
}

/// The longest conversation, prompt and answer together, this server takes.
///
/// Each token of context holds a key and a value for every layer
/// (`Model::cache_bytes_per_token`; 112 KiB for Qwen3-0.6B, in half floats),
/// and nothing else bounds how many a prompt brings: without this, one prompt
/// of a 64 KiB vsock frame -- some 16,000 tokens -- asks for 1.75 GiB of cache
/// in a guest of 2, and an allocation that fails panics and halts the server for
/// every agent it serves. Long before that it holds the server's processor
/// for the half hour attention over that many positions takes.
///
/// `ctx=N` on the command line asks for N (2,048 if not given). The answer
/// is the smallest of that, the context the model was trained for, and what
/// fits in half of three quarters of the heap free now: the cache grows by
/// doubling, so it can briefly hold twice what it uses, and the other
/// quarter is for everything else a request allocates.
fn context_budget(model: &Model, asked: Option<&str>) -> usize {
    let asked = asked.and_then(|n| n.parse::<usize>().ok()).unwrap_or(2048);
    let free = HEAP.lock().free();
    let fits = (free / 4 * 3) / 2 / model.cache_bytes_per_token().max(1);
    asked.min(model.shape.context).min(fits).max(1)
}

fn halt() -> ! {
    loop {
        // SAFETY: halting with interrupts off parks this CPU.
        unsafe { asm!("cli; hlt", options(nomem, nostack)) };
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    print("\nPANIC");
    if let Some(location) = info.location() {
        print(" at ");
        print(location.file());
        print(":");
        print_u64(u64::from(location.line()));
    }
    print("\n");
    halt()
}
