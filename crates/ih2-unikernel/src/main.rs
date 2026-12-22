//! A unikernel in Rust: the whole guest, in one binary, with no kernel under it.
//!
//! Every guest that has run in this repository until now was hand-assembled
//! bytes. That proves the hypervisor works and proves nothing about whether
//! anyone can *write* a guest for it, which is the only thing that matters for
//! an agent payload. This is compiled by the ordinary Rust toolchain, linked to
//! a Multiboot entry, and loaded by [`BootSource::Multiboot`].
//!
//! It is not a kernel plus an application. There is no scheduler, no init, no
//! allocator, no syscall boundary, because there is nothing on the other side
//! of one: `kernel_main` *is* the program, and when it halts the machine is
//! done. That is the security argument for an agent sandbox — a guest with no
//! kernel has no kernel attack surface — and it is why there is no second of
//! boot time to make faster.
//!
//! # What it proves
//!
//! Writing a byte to COM1 proves the image was loaded at the right address and
//! entered at the right instruction. Checking `EAX` proves more than that: the
//! Multiboot specification says a bootloader hands the kernel `0x2BADB002` in
//! `EAX` and its info structure in `EBX`, and nothing but the loader can put it
//! there. A guest that reports the magic has been booted *by the protocol*
//! rather than merely jumped to.
//!
//! # Building
//!
//! Not a workspace member: it targets bare metal and cannot be built for the
//! host. `examples/rust_unikernel` in `ih2-core` builds and boots it, or by
//! hand, from this directory so that cargo reads its `.cargo/config.toml`:
//!
//! ```text
//! cd crates/ih2-unikernel && cargo build --release
//! ```
//!
//! The target is `x86_64-unknown-none`, a real freestanding target for which
//! stable Rust ships a prebuilt `core` — so no nightly and no `-Z build-std`.
//! It was `i686-unknown-linux-musl` until this guest was expected to hold a
//! context: a Linux target used for its prebuilt 32-bit `core`, with everything
//! Linux linked away. Thirty-two bits caps an agent's address space at 4 GiB,
//! which is below one small model's weights plus its own working set, so
//! `boot.rs` now crosses to long mode before the first Rust instruction.
//!
//! The target spec disables SSE and builds everything soft-float, and the
//! compiled code here stays that way. The one loop that wants vectors,
//! `mac_sweep`, is SSE2 written by hand in inline assembly. Turning SSE on for
//! the whole crate with `-C target-feature=+sse,+sse2` was 4.18 cycles per byte
//! scalar against 1.38 vectorised over the same 256 MiB sweep. Rust is phasing
//! that out because it changes the target's float ABI (rust-lang/rust#162235):
//! a warning in 1.100, a hard error to come. `#[target_feature]` per function
//! is refused outright. Instructions the assembler emits are not the
//! compiler's ABI, so the loop keeps its vectors and the crate keeps one ABI.

#![no_std]
#![no_main]

// Cargo reads `.cargo/config.toml` from the current directory upward, not from
// the manifest -- so `cargo build --manifest-path crates/ih2-unikernel/...`
// from the workspace root silently ignores this crate's target *and* its linker
// script, and builds a 64-bit host binary whose first error is
// "instruction requires: Not 64-bit mode" pointing at inline assembly. Which is
// true, and says nothing about the cause.
#[cfg(not(target_arch = "x86_64"))]
compile_error!(concat!(
    "ih2-unikernel is a 64-bit bare-metal guest and must be built from its own directory, ",
    "so that cargo reads its .cargo/config.toml:\n",
    "\n    cd crates/ih2-unikernel && cargo build --release\n\n",
    "Building it with --manifest-path from the workspace root ignores both the ",
    "target and the linker script.",
));

extern crate alloc;

mod boot;
mod interrupts;
mod mem;
mod net;
mod vsock;

use alloc::vec::Vec;
use ih2_agent_proto::{Header, Kind, HEADER_LEN};
use linked_list_allocator::LockedHeap;

use core::arch::asm;
use core::panic::PanicInfo;

/// COM1's data port, which `Machine::legacy_pc` maps to an emulated 16550.
const COM1: u16 = 0x3F8;

/// An allocator, so an agent's messages are bounded by memory rather than by
/// what fits in a fixed array on the stack.
#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

/// How much of one. Deliberately small.
///
/// Every byte of this is in `.bss`, and `.bss` is not free here the way it is
/// on an ordinary kernel: the Multiboot loader writes zeros across it at load
/// time, because guest RAM is only reliably zero for a freshly created VM and a
/// loader cannot assume it is being used that way. So the heap costs its full
/// size in resident memory *per agent*, and a fleet pays for it a thousand
/// times over.
///
/// 256 KiB. It was 64, chosen when a heap cost its full size in resident
/// memory per agent because the loader wrote zeros across `.bss`. It no longer
/// does — `.bss` is a range the loader skips when the guest's memory already
/// reads as zero — so a heap now costs the pages an agent actually touches, and
/// this number bounds what an agent *may* use rather than what it does.
///
/// Measured at a hundred agents: 0.242 MiB each with 64 KiB, and the same with
/// 256. The cost of the ceiling is now nearly nothing, which is the only reason
/// to raise it.
const HEAP_SIZE: usize = 256 * 1024;
static mut HEAP_SPACE: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

/// What a Multiboot-compliant loader leaves in `EAX` before entering a kernel.
const MULTIBOOT_BOOTLOADER_MAGIC: u32 = 0x2BAD_B002;

/// Write one byte to an I/O port.
///
/// # Safety
///
/// Writing to an arbitrary port can do anything the device behind it does.
/// COM1 on this machine is an emulated 16550 whose only effect is to append to
/// the host's console buffer.
unsafe fn outb(port: u16, value: u8) {
    asm!(
        "out dx, al",
        in("dx") port,
        in("al") value,
        options(nomem, nostack, preserves_flags),
    );
}

/// Write a string to COM1, one byte at a time.
pub(crate) fn print(text: &str) {
    for byte in text.as_bytes() {
        // SAFETY: COM1 is a serial data port; the machine model routes it to a
        // device that only records what it is given.
        unsafe { outb(COM1, *byte) };
    }
}

/// Write `value` as eight hex digits.
pub(crate) fn print_hex(value: u32) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    print("0x");
    for shift in (0..8).rev() {
        let nibble = ((value >> (shift * 4)) & 0xF) as usize;
        // SAFETY: as above.
        unsafe { outb(COM1, DIGITS[nibble]) };
    }
}

/// Write one byte as two hex digits, with no `0x`.
///
/// [`print_hex`] would render a MAC address as six eight-digit numbers with a
/// prefix on each, which is the same information and unreadable.
pub(crate) fn print_hex_byte(value: u8) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    // SAFETY: as in `print`.
    unsafe {
        outb(COM1, DIGITS[(value >> 4) as usize]);
        outb(COM1, DIGITS[(value & 0xF) as usize]);
    }
}

/// Write `value` as sixteen hex digits.
///
/// Separate from [`print_hex`] rather than replacing it: most of what this
/// guest prints is a device register, a marker byte or a count, and sixteen
/// digits of leading zeros in front of every one of them is harder to read, not
/// more precise. Addresses are the exception, and a fault frame is all
/// addresses.
pub(crate) fn print_hex64(value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    print("0x");
    for shift in (0..16).rev() {
        let nibble = ((value >> (shift * 4)) & 0xF) as usize;
        // SAFETY: as above.
        unsafe { outb(COM1, DIGITS[nibble]) };
    }
}

/// The whole program.
///
/// `magic` and `info` are what the bootloader left in `EAX` and `EBX`. Reported
/// rather than assumed: a guest that prints a greeting proves it was entered,
/// and a guest that prints the magic proves it was *booted*.
#[no_mangle]
pub extern "C" fn kernel_main(magic: u64, info: u64) -> ! {
    // Before anything at all. Everything below this line can fault, and a fault
    // with no handler is a console that stops mid-word — which is how the first
    // two attempts at an interrupt handler presented, and how the first attempt
    // at vectorised arithmetic presented after that.
    // SAFETY: called once, first.
    unsafe {
        interrupts::install_fault_handlers();
        interrupts::enable_sse();
        HEAP.lock()
            .init(core::ptr::addr_of_mut!(HEAP_SPACE) as *mut u8, HEAP_SIZE);
    }

    print("IRONHYPERVISOR RUST UNIKERNEL\n");

    print("magic ");
    print_hex(magic as u32);
    if magic as u32 == MULTIBOOT_BOOTLOADER_MAGIC {
        print(" OK\n");
    } else {
        print(" WRONG\n");
    }

    print("info  ");
    print_hex(info as u32);
    print("\n");

    // If a shared read-only region has been mapped, read a byte of it and say
    // so. A region that is mapped and unreadable costs the host exactly the
    // same and is worth nothing, so the host measuring one needs a guest that
    // has actually looked at it.
    //
    // Absent, the address reads as zero — this guest has no page tables of its
    // own and an unmapped guest-physical address is not a fault it can take, so
    // silence and a zero are the same thing and the marker is what tells them
    // apart.
    {
        /// Where the host maps a shared read-only region, if it maps one.
        ///
        /// 3.5 GiB. That is above the 32-bit guest's whole address space had it
        /// not been identity-mapped, and it is why `boot.rs` maps four
        /// gigabytes rather than the one a guest of this size needs: an address
        /// that is not in the page tables is not slow, it is a fault.
        const ROM_BASE: usize = 0xE000_0000;

        // If a shared read-only region has been mapped, read a byte of it and
        // say so. A region that is mapped and unreadable costs the host exactly
        // the same and is worth nothing, so a host measuring one needs a guest
        // that has actually looked at it.
        //
        // Absent, the address reads as all ones — the page tables map it, but
        // nothing is behind it, and an unmapped guest-physical address is not a
        // fault this guest can take. So silence and a marker are the same
        // thing, and the marker is what tells them apart.
        //
        // SAFETY: a single byte read from a guest-physical address the host
        // either mapped read-only or left unmapped; neither faults here.
        let marker = unsafe { core::ptr::read_volatile(ROM_BASE as *const u8) };
        print("rom ");
        print_hex(marker as u32);

        if marker == 0xFF {
            // Nothing mapped, so everything below is skipped and this line
            // needs its own ending.
            print("\n");
        } else {
            // And then try to write it. A shared region is only safe to share
            // if the hardware refuses this: one writable copy read by a
            // thousand agents is a thousand agents able to rewrite each other's
            // model. The write is expected to be dropped and the byte to be
            // unchanged, and reporting the read-back is what turns "should be
            // read-only" into something a host can check.
            // SAFETY: the write is the thing under test; the region is
            // read-only, in which case the hardware refuses it.
            unsafe { core::ptr::write_volatile(ROM_BASE as *mut u8, 0x00) };
            // SAFETY: as for the read above.
            let after = unsafe { core::ptr::read_volatile(ROM_BASE as *const u8) };
            if after == marker {
                print(" write refused\n");
            } else {
                print(" WRITE TOOK EFFECT\n");
            }

            // The host may also have left a working-set size in the region: how
            // many mebibytes of its own memory this agent should touch before
            // it reports for duty. It stands in for a KV cache, which is the
            // one part of an agent that cannot be shared with any other agent
            // and is therefore the thing that decides how many of them fit.
            //
            // One byte per page, not a full write. Residency is per page, so
            // touching a page is what costs it; writing the other 4,095 bytes
            // would measure memory bandwidth instead.
            //
            // Once. This block was written out three times in a row, which
            // touched the same pages three times over — invisible in the number
            // it produces, since residency is idempotent, and three times the
            // boot latency for an agent with a large working set.
            //
            // SAFETY: four bytes from the same read-only region.
            let work_mib = unsafe { core::ptr::read_volatile((ROM_BASE + 4) as *const u32) };
            if work_mib > 0 {
                const WORK_BASE: usize = 16 * 1024 * 1024;
                const PAGE: usize = 4096;
                let pages = work_mib as usize * (1024 * 1024 / PAGE);
                for page in 0..pages {
                    // SAFETY: guest RAM this agent owns, above its own image
                    // and below the memory it was configured with. The host
                    // sizes the VM so that this fits.
                    unsafe {
                        core::ptr::write_volatile((WORK_BASE + page * PAGE) as *mut u8, 0xC5);
                    }
                }
                print("work ");
                print_hex(work_mib);
                print("\n");
            }

            // And how many mebibytes of the shared region to stream through an
            // integer multiply-accumulate, which is the shape of the only loop
            // that matters in a quantised forward pass: read a weight, multiply
            // it by an activation, add it to a running sum. A token costs one
            // pass over every weight, so the rate at which a guest can do this
            // is the ceiling on how fast an agent can think.
            //
            // SAFETY: four more bytes of the same read-only region.
            let sweep_mib = unsafe { core::ptr::read_volatile((ROM_BASE + 8) as *const u32) };
            if sweep_mib > 0 {
                // The hand-written loop must agree with the plain one, or the
                // rate it reports is the rate of a wrong answer. A mebibyte is
                // enough to cross every multiplier phase many times over.
                check_mac_sweep(ROM_BASE);
                // Twice, reported separately. The first pass over a shared
                // region pays a nested-paging fault per page — one VM exit
                // each, 65,536 of them for 256 MiB — and that is paid once for
                // the life of the VM, not once per token. A single-pass number
                // conflates a one-off mapping cost with the steady-state rate,
                // and those answer different questions: how long an agent takes
                // to warm up, and how fast it can then think.
                let first = rdtsc();
                let a = mac_sweep(ROM_BASE, sweep_mib);
                let middle = rdtsc();
                let b = mac_sweep(ROM_BASE, sweep_mib);
                let last = rdtsc();

                print("sweep done ");
                print_hex(a ^ b);
                print(" cold ");
                print_hex((middle - first) as u32);
                print(" warm ");
                print_hex((last - middle) as u32);
                print("\n");
            }
        }
    }

    // Everything above proves the guest was booted. Everything below is the
    // guest being an agent: a swarm message arrives over vsock, and the
    // answer goes back the same way.
    match vsock::Vsock::init() {
        Ok(mut device) => {
            print("vsock cid ");
            print_hex(device.cid() as u32);
            print("\n");

            // An IDT and a programmed PIC, so the loop below can sleep. Without
            // them any interrupt is a triple fault, which is why this driver
            // used to spin.
            // SAFETY: called once, before anything relies on being woken.
            unsafe { interrupts::init() };
            print("idle mode: hlt\n");

            // A network device if there is one. Absent is not an error: a VM
            // with a channel to its host and no link to the world is the
            // ordinary case, and saying which one this is beats a guest that
            // silently has no network.
            let link = match net::Net::init() {
                Ok(link) => {
                    print("net mac ");
                    let mac = link.mac();
                    for byte in mac {
                        print_hex_byte(byte);
                    }
                    print("\n");
                    Some(link)
                }
                Err(e) => {
                    print("net ");
                    print(e.as_str());
                    print("\n");
                    None
                }
            };

            serve(&mut device, link)
        }
        Err(e) => {
            // Not fatal. A VM with no vsock device attached is a perfectly
            // good unikernel, and saying so beats halting silently.
            print("vsock ");
            print(e.as_str());
            print("\n");
            halt()
        }
    }
}

/// One request this agent has issued and has not been answered.
struct Pending {
    /// The id this guest put on the request.
    id: u32,
    /// What the request was for.
    ///
    /// Kept so that an answer can be reported as an answer to *this* request
    /// rather than merely as an answer. Without it, a guest pairing replies by
    /// arrival order would be indistinguishable from one reading the ids — up
    /// until the host answered out of order, which is exactly when it matters.
    what: Vec<u8>,
}

/// What the agent holds between packets.
struct Agent {
    /// The connection, remembered from the last packet that arrived on it.
    ///
    /// A frame is not a packet. Bytes left over from one packet are read as a
    /// frame while a later packet is in hand, so the header a reply takes its
    /// ports from cannot be the packet currently being processed.
    link: vsock::Header,
    /// Received bytes that are not yet a whole frame.
    inbox: Vec<u8>,
    /// Requests outstanding, in the order they were issued.
    pending: Vec<Pending>,
    /// The next id to put on a request this guest originates.
    ///
    /// This is the guest's own id space, and it is not the host's. A `Task`
    /// carries an id the host chose; a `ToolCall` carries one this counter
    /// chose. The two may collide and it is harmless, because a frame's kind
    /// says which direction it is answering — an `Error` arriving here answers
    /// something this guest asked for, and an `Error` leaving here refuses
    /// something the host sent.
    ///
    /// The guest used to answer a `Task` under the task's own id, which reads
    /// as tidy and cannot survive a task that produces two requests: they would
    /// share an id, and the first answer would settle whichever the guest
    /// happened to find first.
    next_id: u32,
}

impl Agent {
    fn new() -> Self {
        Self {
            link: vsock::Header::default(),
            inbox: Vec::new(),
            pending: Vec::new(),
            next_id: 1,
        }
    }

    /// Read every whole frame the stream now holds.
    ///
    /// A loop and not a single parse. Two frames written back to back arrive as
    /// one run of bytes — that is what a stream is — and the previous version
    /// read the first and discarded the rest along with the packet buffer. It
    /// never showed, because nothing had ever sent two.
    fn drain(&mut self, device: &mut vsock::Vsock) {
        while self.inbox.len() >= HEADER_LEN {
            let Some(header) = Header::decode(&self.inbox) else {
                // Twelve bytes are present and they do not decode, so this is a
                // kind this build does not know rather than a frame still
                // arriving. There is no resynchronising from that: the length
                // that would say where the next frame starts is part of what
                // could not be read.
                self.say(Header::new(0, Kind::Error, 0), b"unreadable frame", device);
                self.inbox.clear();
                return;
            };
            let end = HEADER_LEN + header.len as usize;
            if self.inbox.len() < end {
                // The ordinary case on a stream, and not an error.
                return;
            }
            let body: Vec<u8> = self.inbox[HEADER_LEN..end].to_vec();
            self.inbox.drain(..end);
            self.act(header, &body, device);
        }
    }

    /// Act on one frame.
    fn act(&mut self, header: Header, body: &[u8], device: &mut vsock::Vsock) {
        match header.kind {
            Kind::Task => {
                print("agent task ");
                print_id(header.id);
                print(" \"");
                print_slice(body);
                print("\"\n");
                self.take_on(body, device);
            }
            Kind::ToolResult => match self.settle(header.id) {
                Some(what) => {
                    print("agent done ");
                    print_id(header.id);
                    print(" \"");
                    print_slice(&what);
                    print("\" = \"");
                    print_slice(body);
                    print("\"\n");
                }
                None => self.stray(header.id),
            },
            Kind::Error => match self.settle(header.id) {
                Some(what) => {
                    // The first half of this line is what it always was, so a
                    // reader looking for a refusal still finds one. The tail is
                    // the new half: which of several outstanding requests was
                    // refused.
                    print("agent denied ");
                    print_id(header.id);
                    print(" \"");
                    print_slice(body);
                    print("\" was \"");
                    print_slice(&what);
                    print("\"\n");
                }
                None => self.stray(header.id),
            },
            Kind::Deliver => {
                // Received and not answered. The guest used to reply to
                // everything, which is a convenient property for a test and a
                // strange one for an agent: being reached by a peer is not a
                // question.
                print("agent recv ");
                print_id(header.id);
                print(" \"");
                print_slice(body);
                print("\"\n");
            }
            // A guest never receives these; it sends them.
            Kind::ToolCall | Kind::Send => {
                self.say(
                    Header::new(header.id, Kind::Error, 0),
                    b"not for a guest",
                    device,
                );
            }
        }
    }

    /// Turn a task into requests.
    ///
    /// Three rules, each one line, standing in for a model deciding what to do.
    /// What is under test is the frame, the id and the permission around them,
    /// none of which care how the decision was reached.
    ///
    /// ```text
    ///   send <to>:<text>     reach another agent
    ///   tools <a> <b> ...    call several tools, all at once
    ///   anything else        call one tool, named by the whole task
    /// ```
    fn take_on(&mut self, body: &[u8], device: &mut vsock::Vsock) {
        if let Some(rest) = strip(body, b"send ") {
            let id = self.issue(rest);
            self.say(Header::new(id, Kind::Send, 0), rest, device);
            print("agent send ");
            print_id(id);
            print("\n");
        } else if let Some(rest) = strip(body, b"tools ") {
            for name in rest.split(|byte| *byte == b' ').filter(|n| !n.is_empty()) {
                let id = self.issue(name);
                self.say(Header::new(id, Kind::ToolCall, 0), name, device);
                print("agent call ");
                print_id(id);
                print(" \"");
                print_slice(name);
                print("\"\n");
            }
        } else {
            let id = self.issue(body);
            self.say(Header::new(id, Kind::ToolCall, 0), body, device);
            print("agent call ");
            print_id(id);
            print(" \"");
            print_slice(body);
            print("\"\n");
        }

        // How many things this agent is holding at once. Printed because it is
        // the whole claim: a guest that reports two outstanding requests and
        // goes back to reading is not waiting for either of them.
        print("agent holds ");
        print_hex(self.pending.len() as u32);
        print("\n");
    }

    /// Record a request this guest is about to send, and give it an id.
    fn issue(&mut self, what: &[u8]) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.pending.push(Pending {
            id,
            what: what.to_vec(),
        });
        id
    }

    /// Take the outstanding request that `id` answers, if there is one.
    fn settle(&mut self, id: u32) -> Option<Vec<u8>> {
        let at = self.pending.iter().position(|p| p.id == id)?;
        Some(self.pending.remove(at).what)
    }

    /// An answer to nothing this guest asked for.
    ///
    /// Reported rather than ignored. Under the old scheme, where a reply was
    /// matched by being the only one outstanding, this could not be detected at
    /// all: whatever arrived was the answer.
    fn stray(&self, id: u32) {
        print("agent stray ");
        print_id(id);
        print("\n");
    }

    /// Write one frame to the host, filling in the length from the payload.
    fn say(&self, header: Header, payload: &[u8], device: &mut vsock::Vsock) {
        let header = Header::new(header.id, header.kind, payload.len() as u32);
        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        let mut bytes = [0u8; HEADER_LEN];
        header.encode(&mut bytes);
        out.extend_from_slice(&bytes);
        out.extend_from_slice(payload);
        device.reply(&self.link, vsock::op::RW, &out);
    }
}

/// Answer the host until the VM is stopped.
///
/// The packet-level conversation:
///
/// ```text
///   REQUEST  -> RESPONSE      the host opened a connection
///   RW       -> RW            frames, in both directions
///   SHUTDOWN -> RST           the host is done
/// ```
///
/// Nothing here waits for an answer. A request is issued, recorded, and the
/// loop goes back to reading — which is why a tool call and a peer's message
/// can be outstanding at the same time, and why the host may answer them in
/// whichever order it likes.
fn serve(device: &mut vsock::Vsock, mut link: Option<net::Net>) -> ! {
    let mut agent = Agent::new();

    loop {
        device.ack_interrupt();

        // Interrupts off across the check. A device that raises its line
        // between the ring being found empty and the CPU halting would
        // otherwise be missed, and the guest would sleep until something else
        // happened to wake it — the kind of bug that presents as occasional
        // seconds of latency and nothing else.
        // SAFETY: re-enabled below, on both paths.
        unsafe { interrupts::disable() };

        // Frames first, and before the halt below, because a frame that
        // arrived while the vsock ring was empty would otherwise wait for the
        // next vsock packet to wake the loop.
        if let Some(link) = link.as_mut() {
            link.ack_interrupt();
            echo_frames(link);
        }

        let Some(packet) = device.recv() else {
            // Nothing waiting, so stop asking. A halted vCPU is a thread
            // blocked in `KVM_RUN`, which is a thread the host never schedules:
            // an idle agent costs a parked thread and no CPU at all.
            //
            // `sti; hlt` as one pair, never separated — `sti` does not take
            // effect until after the instruction following it, so an interrupt
            // cannot arrive between enabling them and halting.
            // SAFETY: `interrupts::init` ran before this loop, so something can
            // wake this CPU again.
            unsafe { interrupts::wait_for_interrupt() };
            continue;
        };

        // SAFETY: there is work in hand and the handler is not needed to find
        // it; interrupts stay on while it is processed.
        unsafe { interrupts::enable() };

        match packet.header.op {
            vsock::op::REQUEST => {
                print("vsock connect\n");
                device.reply(&packet.header, vsock::op::RESPONSE, &[]);
            }
            vsock::op::RW => {
                agent.link = packet.header;
                agent.inbox.extend_from_slice(&payload_bytes(&packet));
                agent.drain(device);
            }
            vsock::op::SHUTDOWN => {
                device.reply(&packet.header, vsock::op::RST, &[]);
            }
            // A credit request wants a report, and every packet this driver
            // sends carries one.
            vsock::op::CREDIT_REQUEST => {
                device.reply(&packet.header, vsock::op::CREDIT_UPDATE, &[]);
            }
            _ => {}
        }

        device.release(&packet);
    }
}

/// Send every received frame back with its two addresses swapped.
///
/// A link-layer echo and nothing more: no ARP, no IP, no checksums. It exists
/// because a driver that only receives proves half of itself, and the shortest
/// thing that drives both halves is to bounce what arrives. Anything that
/// looks at the payload belongs in a stack, and there is no stack here.
///
/// A frame under fourteen bytes has no addresses to swap, so it is dropped —
/// the buffer still goes back, because a buffer the driver keeps is one the
/// device never sees again.
fn echo_frames(link: &mut net::Net) {
    while let Some(frame) = link.recv() {
        if frame.len >= 14 {
            let mut out = [0u8; net::MAX_FRAME_LEN];
            let len = (frame.len as usize).min(out.len());
            for (i, byte) in out[..len].iter_mut().enumerate() {
                *byte = frame.byte(i);
            }
            // Destination and source, the first twelve bytes, exchanged.
            for i in 0..6 {
                out.swap(i, i + 6);
            }
            link.send(&out[..len]);
        }
        link.release(&frame);
    }
}

/// `body` with `prefix` removed, if it starts with it.
fn strip<'a>(body: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if body.len() >= prefix.len() && &body[..prefix.len()] == prefix {
        Some(&body[prefix.len()..])
    } else {
        None
    }
}

/// Write a request id, so a console line can be matched to a frame.
fn print_id(id: u32) {
    print("#");
    print_hex(id);
}

/// Write bytes to the console.
fn print_slice(bytes: &[u8]) {
    for byte in bytes {
        // SAFETY: COM1, as in `print`.
        unsafe { outb(COM1, *byte) };
    }
}

/// Copy a packet's payload out of the receive buffer.
///
/// The buffer belongs to the device and is handed back to it as soon as the
/// packet is released, so anything that outlives the handler has to be copied.
/// With a heap that is a `Vec`; without one it was whatever fitted on the
/// stack.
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

/// The time-stamp counter, for splitting one measurement into two.
///
/// Only ever used as a ratio. Turning cycles into seconds needs the TSC
/// frequency, which this guest has no way to learn and does not need: the host
/// knows how long both passes took together, and the ratio says how to divide
/// it between them.
fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: `rdtsc` has no operands and no side effects.
    unsafe {
        asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// Multiply-accumulate over `mib` mebibytes starting at `base`.
///
/// The inner loop of a quantised forward pass, with the parts that do not
/// affect its cost left out: each byte is a weight, it is multiplied by a
/// varying activation, and the products are summed. Nothing here is a real
/// model — there is no matrix shape, no attention and no softmax — but the
/// memory traffic and the arithmetic per byte are the same, and those are what
/// decide how long a token takes.
///
/// The sum is `weight[i] * (i & 0xFF)` over every byte, wrapping, so the
/// accumulator is printed and the multiplier changes with every byte: the
/// compiler cannot drop the loop or fold it into a shift.
///
/// Sixteen bytes at a time in SSE2 (see [`mac_sse2`]), and any tail in Rust.
fn mac_sweep(base: usize, mib: u32) -> u32 {
    let bytes = mib as usize * (1024 * 1024);

    // A slice and an ordinary read, not `read_volatile` per byte. The volatile
    // version measured 155 MiB/s, which is a number about load-store
    // serialisation rather than about inference. The region does not change
    // under us, so an ordinary read is also the correct one.
    // SAFETY: inside the shared read-only region, whose length the host chose
    // to cover this sweep. It is mapped for the life of the VM and no guest can
    // write it.
    let weights = unsafe { core::slice::from_raw_parts(base as *const u8, bytes) };

    let whole = bytes & !15;
    // SAFETY: `whole` bytes from the start of `weights` are readable, and
    // `enable_sse` ran first thing in `kernel_main`.
    let sum = unsafe { mac_sse2(weights.as_ptr(), whole) };
    mac_scalar(&weights[whole..], whole, sum)
}

/// The plain loop: `sum + weight[i] * ((first + i) & 0xFF)` over `weights`.
fn mac_scalar(weights: &[u8], first: usize, mut sum: u32) -> u32 {
    for (i, &w) in weights.iter().enumerate() {
        sum = sum.wrapping_add(u32::from(w).wrapping_mul((first + i) as u32 & 0xFF));
    }
    sum
}

/// Panic unless [`mac_sse2`] and [`mac_scalar`] agree.
///
/// Over the first MiB at `base`, which is what the sweep reads, and over
/// bytes this makes up: the host fills its region with one value, and uniform
/// weights cannot tell a byte that met the wrong multiplier from one that met
/// the right one. The lengths leave tails of 0, 8, 3 and 15 bytes.
fn check_mac_sweep(base: usize) {
    // SAFETY: the host maps at least the swept mebibytes, and asks for one or
    // more before this is called.
    let region = unsafe { core::slice::from_raw_parts(base as *const u8, 1024 * 1024) };
    // xorshift32: varied bytes, no table, the same every boot.
    let mut state = 0x9E37_79B9u32;
    let varied: Vec<u8> = (0..4111)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect();
    for (weights, len) in [
        (region, region.len()),
        (region, 1000),
        (&varied[..], 4099),
        (&varied[..], 4111),
    ] {
        let whole = len & !15;
        // SAFETY: inside `weights`; SSE is enabled.
        let vector = unsafe { mac_sse2(weights.as_ptr(), whole) };
        let vector = mac_scalar(&weights[whole..len], whole, vector);
        assert_eq!(
            vector,
            mac_scalar(&weights[..len], 0, 0),
            "mac_sse2 disagrees"
        );
    }
}

/// `sum(weight[i] * (i & 0xFF))`, wrapping, over `len` bytes at `weights`,
/// sixteen at a time.
///
/// Each chunk's bytes are widened to sixteen-bit words (`punpck*bw` against
/// zero) and `pmaddwd` multiplies them by their multipliers and adds adjacent
/// pairs into four 32-bit lanes. A weight and a multiplier are both at most
/// 255, so a pair sums to at most 130,050 and the signed multiply is exact. The
/// lanes add with wrapping, as the scalar sum does, and addition modulo 2^32
/// does not care about order. The sixteen multipliers start at 0..15, gain 16
/// per chunk, and are masked back below 256, so byte `i` meets `i & 0xFF`.
///
/// The compiler never uses an XMM register on this target, but an `asm!` block
/// must leave every register it does not declare as it found it, so the eight
/// it uses are saved first and restored last. Nothing else can be clobbered
/// mid-loop either: interrupt handlers are compiled soft-float too.
///
/// # Safety
///
/// `len` is a multiple of 16 and `len` bytes from `weights` are readable, and
/// SSE is enabled (`interrupts::enable_sse`).
#[inline(never)]
unsafe fn mac_sse2(weights: *const u8, len: usize) -> u32 {
    if len == 0 {
        return 0;
    }
    // The first chunk's multipliers (low and high eight), the per-chunk step,
    // and the mask that keeps each below 256.
    let constants: [u16; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, //
        8, 9, 10, 11, 12, 13, 14, 15, //
        16, 16, 16, 16, 16, 16, 16, 16, //
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    let mut saved = [0u8; 128];
    let mut lanes = [0u32; 4];
    asm!(
        "movdqu [{saved}], xmm0",
        "movdqu [{saved} + 16], xmm1",
        "movdqu [{saved} + 32], xmm2",
        "movdqu [{saved} + 48], xmm3",
        "movdqu [{saved} + 64], xmm4",
        "movdqu [{saved} + 80], xmm5",
        "movdqu [{saved} + 96], xmm6",
        "movdqu [{saved} + 112], xmm7",
        "pxor xmm0, xmm0",              // the four sums
        "movdqu xmm1, [{constants}]",      // multipliers, bytes 0..7
        "movdqu xmm2, [{constants} + 16]", // multipliers, bytes 8..15
        "pxor xmm3, xmm3",              // zero, to widen against
        "movdqu xmm4, [{constants} + 32]", // +16 per chunk
        "movdqu xmm7, [{constants} + 48]", // below 256
        "2:",
        "movdqu xmm5, [{weights}]",
        "movdqa xmm6, xmm5",
        "punpcklbw xmm5, xmm3",
        "punpckhbw xmm6, xmm3",
        "pmaddwd xmm5, xmm1",
        "pmaddwd xmm6, xmm2",
        "paddd xmm0, xmm5",
        "paddd xmm0, xmm6",
        "paddw xmm1, xmm4",
        "paddw xmm2, xmm4",
        "pand xmm1, xmm7",
        "pand xmm2, xmm7",
        "add {weights}, 16",
        "sub {len}, 16",
        "jnz 2b",
        "movdqu [{lanes}], xmm0",
        "movdqu xmm0, [{saved}]",
        "movdqu xmm1, [{saved} + 16]",
        "movdqu xmm2, [{saved} + 32]",
        "movdqu xmm3, [{saved} + 48]",
        "movdqu xmm4, [{saved} + 64]",
        "movdqu xmm5, [{saved} + 80]",
        "movdqu xmm6, [{saved} + 96]",
        "movdqu xmm7, [{saved} + 112]",
        weights = inout(reg) weights => _,
        len = inout(reg) len => _,
        constants = in(reg) constants.as_ptr(),
        saved = in(reg) saved.as_mut_ptr(),
        lanes = in(reg) lanes.as_mut_ptr(),
        options(nostack),
    );
    lanes.iter().fold(0, |sum, &lane| sum.wrapping_add(lane))
}

/// Stop, for good.
fn halt() -> ! {
    loop {
        // SAFETY: `hlt` with interrupts disabled parks this vCPU, which is the
        // intended end of the program.
        unsafe { asm!("hlt", options(nomem, nostack, preserves_flags)) };
    }
}

/// There is no unwinder and nowhere to report to but the console.
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    print("PANIC\n");
    halt()
}
