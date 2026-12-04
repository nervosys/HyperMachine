//! The other processors: woken one at a time, then kept spinning for work.
//!
//! A processor other than the first comes out of reset waiting for a startup
//! IPI, which names a 4 KiB page below 1 MiB and starts the processor there in
//! real mode. So each one has to make the same crossing `boot.rs` makes, from
//! one mode further back: real mode, then protected mode, then long mode on
//! the first processor's page tables. The code for that, the "trampoline", is
//! copied to [`TRAMPOLINE`] and written so that it runs there: every address it
//! uses is the page's address plus an offset within itself.
//!
//! Processors are started one after another, each told its stack before its
//! IPI and waited for before the next. That is slower than broadcasting one
//! IPI to all of them by a few milliseconds and needs no lock, no per-processor
//! table, and no idea in advance of how many there are: the first number that
//! does not answer is the count.
//!
//! # The pool
//!
//! Once started, a processor spins in [`Pool::worker`] until it sees a new
//! job, takes task indices from it until they run out, and goes back to
//! spinning. The first processor takes tasks too, then waits for the stragglers.
//!
//! Spinning while there is work, halting when there is not. A token is about
//! 200 jobs, back to back, and waking a halted processor for each would cost
//! an IPI and a VM entry every time -- so a worker keeps spinning for
//! [`set_spin`]'s window after its last job. Past that the guest is idle (a
//! server between questions), and a spinning idle guest burns a host core per
//! processor for nothing, which is what decides how many can share a host.
//! So it halts, having said so in [`SLEEPING`], and the next job's publisher
//! sends [`WAKE_VECTOR`] to every other processor if any is asleep. Saying so
//! and then looking for work, against publishing work and then looking for
//! sleepers, is the usual pair of sequentially consistent operations: one of
//! the two sides always sees the other.
//!
//! A job is published as a generation number and a next-task index packed in
//! one word. A worker claims a task by compare-and-swap on that exact word, so
//! a claim can only succeed for the generation it read the job's description
//! under: a worker that lags behind a finished job finds the word changed and
//! looks again, rather than running the old job's task number against the new
//! job's closure.

use core::arch::{asm, global_asm};
use core::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Where the trampoline is copied: below the Multiboot information (0x9000),
/// above everything the loader and the BIOS area use.
const TRAMPOLINE: u64 = 0x8000;

/// The local APIC's registers, identity-mapped by `boot.rs`.
const APIC: u64 = 0xFEE0_0000;
const APIC_SPURIOUS: u64 = 0xF0;
const APIC_ICR_LOW: u64 = 0x300;
const APIC_ICR_HIGH: u64 = 0x310;

/// Each worker's stack. The tasks are matrix-row loops; this is generous.
pub const STACK_BYTES: usize = 256 * 1024;

global_asm!(
    r#"
    .section .rodata.trampoline, "a"
    .global hv2_trampoline_start
    .global hv2_trampoline_end
    .global hv2_trampoline_cr3
    .global hv2_trampoline_stack
    .global hv2_trampoline_entry
    // A fixed layout, so every address below is a literal: offset 0x00 the
    // 16-bit code, 0x40 the 32-bit code, 0xA0 the 64-bit code, 0x100 the GDT,
    // 0x120 its pointer, 0x130 the three words the first processor fills in.
    // `.org` refuses to move backwards, so code that outgrows its slot is a
    // build error rather than an overwritten neighbour.
    .code16
hv2_trampoline_start:
    cli
    xor ax, ax
    mov ds, ax
    lgdt [0x8120]
    mov eax, cr0
    or eax, 1
    mov cr0, eax
    ljmp 0x18, 0x8040

    .code32
    .org 0x40
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov eax, [0x8130]
    mov cr3, eax
    mov eax, cr4
    or eax, 1 << 5
    mov cr4, eax
    mov ecx, 0xC0000080
    rdmsr
    or eax, 1 << 8
    wrmsr
    mov eax, cr0
    or eax, 1 << 31
    mov cr0, eax
    ljmp 0x08, 0x80A0

    .code64
    .org 0xA0
    xor eax, eax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov rsp, [0x8138]
    mov rax, [0x8140]
    call rax
1:
    hlt
    jmp 1b

    // The 64-bit code segment is 0x08 because it is in `boot.rs`'s GDT, and
    // every IDT gate names 0x08: a started processor stays on this table, so
    // with any other selector its first interrupt or fault would run 64-bit
    // code as 32-bit code and triple-fault. Nothing showed that until a
    // worker first took an interrupt (the wake IPI).
    .org 0x100
    .quad 0                                 // null
    .quad 0x00AF9A000000FFFF                // 0x08: 64-bit code
    .quad 0x00CF92000000FFFF                // 0x10: 32-bit data
    .quad 0x00CF9A000000FFFF                // 0x18: 32-bit code
    .org 0x120
    .word 4 * 8 - 1
    .long 0x8100
    .org 0x130
hv2_trampoline_cr3:
    .quad 0
hv2_trampoline_stack:
    .quad 0
hv2_trampoline_entry:
    .quad 0
hv2_trampoline_end:
    .code64
"#
);

extern "C" {
    static hv2_trampoline_start: u8;
    static hv2_trampoline_end: u8;
    static hv2_trampoline_cr3: u8;
    static hv2_trampoline_stack: u8;
    static hv2_trampoline_entry: u8;
}

/// Where a symbol of the trampoline lands once the trampoline is copied.
fn relocated(symbol: *const u8) -> *mut u64 {
    let start = core::ptr::addr_of!(hv2_trampoline_start) as u64;
    (TRAMPOLINE + (symbol as u64 - start)) as *mut u64
}

fn apic_write(register: u64, value: u32) {
    // SAFETY: the local APIC's MMIO page, identity-mapped; KVM emulates it.
    unsafe { core::ptr::write_volatile((APIC + register) as *mut u32, value) };
}

fn apic_read(register: u64) -> u32 {
    // SAFETY: as for `apic_write`.
    unsafe { core::ptr::read_volatile((APIC + register) as *const u32) }
}

/// Send an IPI and wait for the APIC to say it went.
fn send_ipi(apic_id: u32, command: u32) {
    apic_write(APIC_ICR_HIGH, apic_id << 24);
    apic_write(APIC_ICR_LOW, command);
    while apic_read(APIC_ICR_LOW) & (1 << 12) != 0 {
        core::hint::spin_loop();
    }
}

fn rdtsc() -> u64 {
    // SAFETY: only reads the counter.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Processors that have reached Rust, the first included.
static ONLINE: AtomicU32 = AtomicU32::new(1);

/// The vector that wakes a halted worker. Its gate must be in the IDT before
/// any processor is started; all it does is end the interrupt.
pub const WAKE_VECTOR: u8 = 0x30;

/// Workers halted, or about to halt, for want of work.
static SLEEPING: AtomicU32 = AtomicU32::new(0);

/// TSC cycles a worker spins after its last job before it halts.
static SPIN_CYCLES: AtomicU64 = AtomicU64::new(5_000_000);

/// How long a worker spins for work before halting, in TSC cycles. About a
/// millisecond is far longer than any gap between one token's jobs and far
/// shorter than any wait for a question.
pub fn set_spin(cycles: u64) {
    SPIN_CYCLES.store(cycles.max(1), Ordering::Relaxed);
}

/// Wake every halted worker, if there are any. Called after publishing
/// whatever they should wake up to find.
fn wake_sleepers() {
    fence(Ordering::SeqCst);
    if SLEEPING.load(Ordering::SeqCst) != 0 {
        // All but this processor, fixed delivery, level assert (which the
        // SDM requires of every mode but INIT de-assert).
        send_ipi(0, 0x000C_4000 | u32::from(WAKE_VECTOR));
    }
}

/// The most processors this starts, the first included.
pub const MAX_CPUS: usize = 64;

/// The page under each started processor's stack, by APIC ID (0: none). An
/// overflow runs into it, and once [`switch_all`] has unmapped it that is a
/// page fault with its address rather than a write into the next allocation.
static GUARDS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Page tables every processor should be on (0: the boot map), and how many
/// started processors have moved to them.
static TABLES: AtomicU64 = AtomicU64::new(0);
static ADOPTED: AtomicU32 = AtomicU32::new(0);

/// The guard pages of the processors started so far.
pub fn stack_guards() -> impl Iterator<Item = u64> {
    GUARDS
        .iter()
        .map(|guard| guard.load(Ordering::Acquire))
        .filter(|&guard| guard != 0)
}

/// Move this processor, then every started one, to the tables at `cr3`, and
/// return once all `online` are on them.
///
/// Started processors move from their idle loop, between jobs, so this must
/// not be called while a job runs.
///
/// # Safety
///
/// As for [`crate::paging::load`], for every processor.
pub unsafe fn switch_all(cr3: u64, online: u32) {
    crate::paging::load(cr3);
    TABLES.store(cr3, Ordering::Release);
    // A worker started early may have been idle long enough to halt.
    wake_sleepers();
    while ADOPTED.load(Ordering::Acquire) + 1 < online {
        core::hint::spin_loop();
    }
}

/// Start the other processors, one at a time, until one does not answer
/// within `patience` TSC cycles or `limit` are online. Each runs `entry`,
/// which must not return, on its own stack of [`STACK_BYTES`]. Returns how
/// many are online, this one included.
///
/// # Safety
///
/// Once, from the first processor, with interrupts off, after the heap is up
/// and before anything uses [`TRAMPOLINE`]'s page.
pub unsafe fn start_others(limit: u32, patience: u64, entry: extern "C" fn() -> !) -> u32 {
    let start = core::ptr::addr_of!(hv2_trampoline_start);
    let len = core::ptr::addr_of!(hv2_trampoline_end) as usize - start as usize;
    core::ptr::copy_nonoverlapping(start, TRAMPOLINE as *mut u8, len);
    let cr3: u64;
    asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    relocated(core::ptr::addr_of!(hv2_trampoline_cr3)).write_volatile(cr3);
    relocated(core::ptr::addr_of!(hv2_trampoline_entry)).write_volatile(entry as usize as u64);

    // Software-enable this APIC (spurious vector 0xFF), so it may send.
    apic_write(APIC_SPURIOUS, 0x1FF);

    let mut online = 1;
    for apic_id in 1..limit.min(MAX_CPUS as u32) {
        // A page more than the stack, page-aligned: the lowest is its guard.
        let layout = alloc::alloc::Layout::from_size_align(STACK_BYTES + 4096, 4096)
            .expect("a stack layout");
        let base = alloc::alloc::alloc_zeroed(layout) as u64;
        assert!(base != 0, "no memory for a stack");
        GUARDS[apic_id as usize].store(base, Ordering::Release);
        let top = base + 4096 + STACK_BYTES as u64;
        relocated(core::ptr::addr_of!(hv2_trampoline_stack)).write_volatile(top);
        let before = ONLINE.load(Ordering::Acquire);

        send_ipi(apic_id, 0x0000_4500); // INIT, assert
        let vector = (TRAMPOLINE >> 12) as u32;
        send_ipi(apic_id, 0x0000_4600 | vector); // STARTUP
        let sent = rdtsc();
        let mut second = false;
        while ONLINE.load(Ordering::Acquire) == before {
            let waited = rdtsc() - sent;
            if !second && waited > patience / 8 {
                // The specification's second STARTUP, for a processor that
                // missed the first; a running one ignores it.
                send_ipi(apic_id, 0x0000_4600 | vector);
                second = true;
            }
            if waited > patience {
                return online;
            }
            core::hint::spin_loop();
        }
        online += 1;
    }
    online
}

/// Called first thing by each started processor: it is online.
///
/// Its local APIC is software-enabled here. A processor comes out of
/// INIT/SIPI with it disabled, and a disabled APIC discards fixed interrupts
/// -- so a worker that halted could never be woken, and the first processor
/// would quietly run every task itself.
pub fn arrived() -> u32 {
    apic_write(APIC_SPURIOUS, 0x1FF);
    ONLINE.fetch_add(1, Ordering::AcqRel)
}

/// Tasks run so far: by any processor, and by the started ones alone. The
/// share is the evidence that a job was spread rather than run by one.
static TASKS_RUN: AtomicU64 = AtomicU64::new(0);
static TASKS_BY_WORKERS: AtomicU64 = AtomicU64::new(0);

/// (all tasks run, tasks run by started processors), since boot.
pub fn task_counts() -> (u64, u64) {
    (
        TASKS_RUN.load(Ordering::Relaxed),
        TASKS_BY_WORKERS.load(Ordering::Relaxed),
    )
}

/// A spinning pool over every started processor.
pub struct Pool {
    /// High 32 bits: the job's generation. Low 32: the next task to claim.
    claim: AtomicU64,
    /// The current job's task count and closure (a `dyn` reference's two
    /// words), valid for the generation in `claim`.
    count: AtomicUsize,
    task: [AtomicUsize; 2],
    /// Tasks of the current job that have finished.
    done: AtomicUsize,
}

impl Pool {
    pub const fn new() -> Self {
        Self {
            claim: AtomicU64::new(0),
            count: AtomicUsize::new(0),
            task: [AtomicUsize::new(0), AtomicUsize::new(0)],
            done: AtomicUsize::new(0),
        }
    }

    /// Claim and run tasks of the job published as `generation` until there
    /// are none left; `worker` says which kind of processor is asking.
    /// Returns whether any were run.
    fn help(&self, generation: u32, worker: bool) -> bool {
        let mut ran = false;
        loop {
            let word = self.claim.load(Ordering::Acquire);
            if (word >> 32) as u32 != generation {
                return ran;
            }
            let index = word as u32 as usize;
            let count = self.count.load(Ordering::Acquire);
            if index >= count {
                return ran;
            }
            let words = [
                self.task[0].load(Ordering::Acquire),
                self.task[1].load(Ordering::Acquire),
            ];
            if self
                .claim
                .compare_exchange_weak(word, word + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            // SAFETY: the claim succeeded under `generation`, so the words were
            // published for it, and its publisher is waiting in `run` for this
            // task to finish before the closure they point at can go away.
            let task: &(dyn Fn(usize) + Sync) = unsafe { core::mem::transmute(words) };
            task(index);
            TASKS_RUN.fetch_add(1, Ordering::Relaxed);
            if worker {
                TASKS_BY_WORKERS.fetch_add(1, Ordering::Relaxed);
            }
            self.done.fetch_add(1, Ordering::AcqRel);
            ran = true;
        }
    }

    /// What every started processor runs, forever: work while there is
    /// work, then spin for [`set_spin`]'s window, then halt until woken.
    pub fn worker(&self) -> ! {
        let mut seen = 0u32;
        let mut tables = 0u64;
        let mut idle_since = rdtsc();
        loop {
            let generation = (self.claim.load(Ordering::Acquire) >> 32) as u32;
            if generation != seen {
                self.help(generation, true);
                seen = generation;
                idle_since = rdtsc();
            }
            let wanted = TABLES.load(Ordering::Acquire);
            if wanted != tables {
                // SAFETY: `switch_all`'s caller vouched for these tables.
                unsafe { crate::paging::load(wanted) };
                tables = wanted;
                ADOPTED.fetch_add(1, Ordering::AcqRel);
                idle_since = rdtsc();
            }
            if rdtsc().wrapping_sub(idle_since) > SPIN_CYCLES.load(Ordering::Relaxed) {
                // Say so, then look: a job published before this is seen
                // below, and one published after it sees a sleeper and sends
                // the wake IPI.
                SLEEPING.fetch_add(1, Ordering::SeqCst);
                let unchanged = (self.claim.load(Ordering::SeqCst) >> 32) as u32 == seen
                    && TABLES.load(Ordering::SeqCst) == tables;
                if unchanged {
                    // SAFETY: interrupts are off everywhere else on this
                    // processor; they are taken only at this `hlt`, and the
                    // only one sent here is the wake vector, whose gate was
                    // installed before this processor was started. Not
                    // `nostack`: the interrupt frame goes below the stack
                    // pointer.
                    unsafe { asm!("sti", "hlt", "cli", options(nomem)) };
                }
                SLEEPING.fetch_sub(1, Ordering::SeqCst);
                idle_since = rdtsc();
            }
            core::hint::spin_loop();
        }
    }
}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl hv2_infer::Workers for Pool {
    fn run(&self, count: usize, task: &(dyn Fn(usize) + Sync)) {
        if count == 0 {
            return;
        }
        // SAFETY: a `dyn` reference is two words; it is turned back into one
        // only by `help`, while this call waits.
        let words: [usize; 2] = unsafe { core::mem::transmute(task) };
        let generation = ((self.claim.load(Ordering::Relaxed) >> 32) as u32).wrapping_add(1);
        self.done.store(0, Ordering::Relaxed);
        self.count.store(count, Ordering::Relaxed);
        self.task[0].store(words[0], Ordering::Relaxed);
        self.task[1].store(words[1], Ordering::Relaxed);
        self.claim
            .store(u64::from(generation) << 32, Ordering::Release);
        wake_sleepers();
        self.help(generation, false);
        while self.done.load(Ordering::Acquire) < count {
            core::hint::spin_loop();
        }
    }
}
