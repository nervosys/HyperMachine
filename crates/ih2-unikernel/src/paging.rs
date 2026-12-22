//! Page tables that say what each page is for.
//!
//! `boot.rs` identity-maps 4 GiB as one writable, executable range, because
//! that is the least it takes to reach long mode. Kept, it means a stray
//! write can rewrite code or the model, a jump into the heap runs data, a
//! null pointer reads the bottom of RAM, and the page under the boot stack
//! "guards" nothing. This builds the map the guest actually wants and
//! switches every processor to it:
//!
//! | What | Access |
//! |---|---|
//! | Code (`.text`) | read, execute |
//! | Constants (`.rodata`), the boot code, the model, low memory | read |
//! | Data, `.bss`, the heap | read, write |
//! | The local APIC | read, write |
//! | Page zero, each stack's guard page, everything else | none |
//!
//! Nothing writable is executable and nothing executable is writable.
//! `CR0.WP` makes read-only hold in ring 0, where the whole guest runs, and
//! `EFER.NXE` makes "not executable" a bit the processor honours rather than a
//! reserved one it faults on.
//!
//! Regions whose pages are all alike take one 2 MiB entry; a region with a
//! boundary inside it is split into 4 KiB pages. The tables come from the
//! heap and are never freed.

use alloc::alloc::{alloc_zeroed, Layout};
use core::arch::asm;
use core::arch::x86_64::__cpuid;

/// What a page may be used for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    None,
    ReadExecute,
    Read,
    ReadWrite,
}

/// A range of physical (and, identity-mapped, virtual) addresses.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub start: u64,
    pub end: u64,
    pub access: Access,
}

const PAGE: u64 = 4096;
const LARGE: u64 = 2 * 1024 * 1024;
/// Everything this guest maps: the boot map's 4 GiB.
const TOP: u64 = 4 * 1024 * 1024 * 1024;

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const HUGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;

/// Whether this processor has the no-execute bit.
pub fn has_nx() -> bool {
    __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & (1 << 20) != 0
}

/// The access at `address`: the last span that contains it, or none.
fn access_at(spans: &[Span], address: u64) -> Access {
    spans
        .iter()
        .rev()
        .find(|s| s.start <= address && address < s.end)
        .map_or(Access::None, |s| s.access)
}

fn entry(address: u64, access: Access, nx: bool) -> u64 {
    let no_execute = if nx { NO_EXECUTE } else { 0 };
    match access {
        Access::None => 0,
        Access::ReadExecute => address | PRESENT,
        Access::Read => address | PRESENT | no_execute,
        Access::ReadWrite => address | PRESENT | WRITABLE | no_execute,
    }
}

/// One zeroed, page-aligned page from the heap, for a table.
fn table() -> *mut u64 {
    let layout = Layout::from_size_align(PAGE as usize, PAGE as usize).expect("a page");
    // SAFETY: a non-zero size; the allocation is kept for good.
    let page = unsafe { alloc_zeroed(layout) } as *mut u64;
    assert!(!page.is_null(), "no memory for a page table");
    page
}

/// Build tables for `spans` (later spans override earlier ones; addresses
/// in none are unmapped) and return the address for `CR3`.
///
/// Span edges should be page-aligned; an unaligned edge takes the access of
/// the page it falls in, as decided by that page's first byte.
pub fn build(spans: &[Span]) -> u64 {
    let nx = has_nx();
    let pml4 = table();
    let pdpt = table();
    // SAFETY: fresh, page-sized, page-aligned tables nothing else holds.
    unsafe {
        *pml4 = pdpt as u64 | PRESENT | WRITABLE;
        for gib in 0..(TOP / (512 * LARGE)) {
            let pd = table();
            *pdpt.add(gib as usize) = pd as u64 | PRESENT | WRITABLE;
            for slot in 0..512u64 {
                let base = (gib * 512 + slot) * LARGE;
                let split = spans.iter().any(|s| {
                    (s.start > base && s.start < base + LARGE)
                        || (s.end > base && s.end < base + LARGE)
                });
                *pd.add(slot as usize) = if split {
                    let pt = table();
                    for page in 0..512u64 {
                        let address = base + page * PAGE;
                        *pt.add(page as usize) = entry(address, access_at(spans, address), nx);
                    }
                    pt as u64 | PRESENT | WRITABLE
                } else {
                    match access_at(spans, base) {
                        Access::None => 0,
                        access => entry(base, access, nx) | HUGE,
                    }
                };
            }
        }
    }
    pml4 as u64
}

/// Switch this processor to `cr3`: turn on no-execute (if it has it) and
/// ring-0 write protection first, then load the tables.
///
/// # Safety
///
/// `cr3` must come from [`build`] with spans that keep everything this
/// processor is about to touch mapped: its code, its stack, and the data it
/// reads and writes.
pub unsafe fn load(cr3: u64) {
    const EFER: u32 = 0xC000_0080;
    const EFER_NXE: u32 = 1 << 11;
    const CR0_WP: u64 = 1 << 16;
    if has_nx() {
        let (low, high): (u32, u32);
        asm!("rdmsr", in("ecx") EFER, out("eax") low, out("edx") high,
             options(nomem, nostack, preserves_flags));
        asm!("wrmsr", in("ecx") EFER, in("eax") low | EFER_NXE, in("edx") high,
             options(nomem, nostack, preserves_flags));
    }
    let mut cr0: u64;
    asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
    cr0 |= CR0_WP;
    asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack, preserves_flags));
    asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags));
}
