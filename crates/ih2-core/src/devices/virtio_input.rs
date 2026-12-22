//! A virtio-input keyboard that carries an agent's keys, not a person's.
//!
//! A guest that wants to tell the two apart -- to lock the screen when no
//! person has typed for a while, say -- needs them on different devices. The
//! person's keys stay on the i8042 ([`crate::devices::KeyboardDevice`]); an
//! agent's arrive here, on a PCI device of their own. The device marks the
//! channel, not the human: nothing in it can know who chose a key. What keeps
//! the two apart is the host deciding which path each caller has.
//!
//! # The device (virtio 1.x, device ID 18)
//!
//! Two queues:
//!
//! - **eventq** (0): the driver posts device-writable buffers of 8 bytes, and
//!   the device fills one per event: `type: le16, code: le16, value: le32`,
//!   as Linux's `struct input_event` has them without the time.
//! - **statusq** (1): the driver sends events the other way, such as an LED
//!   to light. This keyboard has no LEDs; each buffer is taken and returned.
//!
//! The configuration space is a window the driver aims with two bytes:
//!
//! ```text
//! 0: select  u8    what to show (one of `cfg::*`)
//! 1: subsel  u8    which part of it (an event type for EV_BITS)
//! 2: size    u8    how many bytes of `u` hold the answer; 0 for none
//! 3: reserved[5]
//! 8: u[128]        the answer
//! ```
//!
//! # What it says it is
//!
//! A keyboard named [`NAME`] with serial [`SERIAL`], that sends `EV_KEY` for
//! the codes [`is_agent_key`] accepts and asks for the guest's own autorepeat
//! (`EV_REP`). It leaves out the `BTN_*` ranges, so a guest that classifies
//! input devices by what they offer sees a keyboard and not a mouse or a
//! joystick.

use super::virtio_mmio::{VirtioMmioDevice, VIRTIO_F_VERSION_1};
use super::virtio_queue::{DescriptorChain, GuestQueue};
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// Virtio device ID for an input device.
pub const VIRTIO_ID_INPUT: u32 = 18;

/// What the device calls itself, in its configuration space.
pub const NAME: &str = "IronHypervisor agent keyboard";

/// The device's serial number: how a guest picks this keyboard out without
/// relying on its name.
pub const SERIAL: &str = "agent";

/// The most keys one [`VirtioInputKeyboard::send`] takes.
///
/// Each key is an event and the call adds a `SYN_REPORT`, each in a buffer of
/// its own. Linux posts at most 64 buffers on the event queue, so 63 keys is
/// the most a guest running it could ever take at once.
pub const MAX_KEYS_PER_SEND: usize = 63;

/// Event types and codes, as Linux's `input-event-codes.h` numbers them.
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REP: u16 = 0x14;
const SYN_REPORT: u16 = 0;

/// `BUS_VIRTUAL`, the bus a device with no physical one reports.
const BUS_VIRTUAL: u16 = 0x06;

/// Size of one event on either queue.
const EVENT_LEN: usize = 8;

const EVENTQ: usize = 0;
const STATUSQ: usize = 1;

/// Queue size the device offers. Linux uses at most 64 event buffers; more
/// slots would only sit empty.
const QUEUE_SIZE: u16 = 64;

/// Offset of the answer in the configuration space, and its largest size.
const CONFIG_DATA: usize = 8;
const CONFIG_DATA_LEN: usize = 128;

/// What the driver can select in the configuration space.
mod cfg {
    pub const ID_NAME: u8 = 0x01;
    pub const ID_SERIAL: u8 = 0x02;
    pub const ID_DEVIDS: u8 = 0x03;
    pub const EV_BITS: u8 = 0x11;
}

/// Whether `code` is a key the agent keyboard sends: `KEY_ESC` (1) to
/// `KEY_MICMUTE`'s block end (0xFF), and `KEY_OK` (0x160) up to the
/// `BTN_TRIGGER_HAPPY` range (0x2C0).
///
/// Not 0, which is `KEY_RESERVED`, and not the buttons in between, which
/// would make a guest take this for a mouse or a joystick.
#[must_use]
pub fn is_agent_key(code: u16) -> bool {
    (0x01..=0xFF).contains(&code) || (0x160..=0x2BF).contains(&code)
}

/// The `EV_KEY` bitmap: bit `n` set for each code [`is_agent_key`] accepts,
/// up to the last byte with a bit in it.
fn key_bitmap() -> Vec<u8> {
    let mut bits = vec![0u8; 0x2BF / 8 + 1];
    for code in 0..=0x2BFu16 {
        if is_agent_key(code) {
            bits[usize::from(code / 8)] |= 1 << (code % 8);
        }
    }
    bits
}

/// The agent keyboard. See the module documentation.
pub struct VirtioInputKeyboard {
    queues: Vec<GuestQueue>,
    acked_features: u64,
    select: u8,
    subsel: u8,
    /// Events written to the event queue since the device was created.
    events_sent: u64,
}

impl Default for VirtioInputKeyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioInputKeyboard {
    /// A keyboard whose driver has not yet set it up.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queues: vec![GuestQueue::new(QUEUE_SIZE), GuestQueue::new(QUEUE_SIZE)],
            acked_features: 0,
            select: 0,
            subsel: 0,
            events_sent: 0,
        }
    }

    /// Events written to the guest so far, `SYN_REPORT`s included.
    #[must_use]
    pub fn events_sent(&self) -> u64 {
        self.events_sent
    }

    /// The answer the configuration window shows for the current selection.
    fn selected(&self) -> Vec<u8> {
        match (self.select, self.subsel) {
            (cfg::ID_NAME, 0) => NAME.as_bytes().to_vec(),
            (cfg::ID_SERIAL, 0) => SERIAL.as_bytes().to_vec(),
            (cfg::ID_DEVIDS, 0) => [BUS_VIRTUAL, 0x1af4, 0x0001, 0x0001]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            (cfg::EV_BITS, s) if u16::from(s) == EV_KEY => key_bitmap(),
            // REP_DELAY and REP_PERIOD: the guest repeats a held key itself.
            (cfg::EV_BITS, s) if u16::from(s) == EV_REP => vec![0x03],
            _ => Vec::new(),
        }
    }

    /// Send `keys` to the guest as `EV_KEY` events -- `(code, down)`, a press
    /// when `down` -- and then one `SYN_REPORT`.
    ///
    /// All or none: either every event is in the guest's buffers, or the call
    /// fails and none is. `Ok(())` means the device owes the driver an
    /// interrupt.
    ///
    /// # Errors
    ///
    /// [`Error::Device`] if `keys` is empty or longer than
    /// [`MAX_KEYS_PER_SEND`], if a code is not one [`is_agent_key`] accepts,
    /// if the driver has not set up its event queue, or if it has posted
    /// fewer buffers than the events need (a guest that has stopped reading
    /// its keyboard).
    pub fn send(&mut self, mem: &GuestMemory, keys: &[(u16, bool)]) -> Result<()> {
        if keys.is_empty() {
            return Err(Error::Device("no keys to send".to_string()));
        }
        if keys.len() > MAX_KEYS_PER_SEND {
            return Err(Error::Device(format!(
                "{} keys in one send; the agent keyboard takes at most {MAX_KEYS_PER_SEND}",
                keys.len()
            )));
        }
        if let Some((code, _)) = keys.iter().find(|(code, _)| !is_agent_key(*code)) {
            return Err(Error::Device(format!(
                "key code {code:#x} is not one the agent keyboard sends"
            )));
        }
        let queue = &mut self.queues[EVENTQ];
        if !queue.is_ready() {
            return Err(Error::Device(
                "the guest has not set up the agent keyboard".to_string(),
            ));
        }

        let events: Vec<[u8; EVENT_LEN]> = keys
            .iter()
            .map(|&(code, down)| event(EV_KEY, code, u32::from(down)))
            .chain(std::iter::once(event(EV_SYN, SYN_REPORT, 0)))
            .collect();

        // Take a buffer for every event before writing any, and put the
        // queue back where it was if there are not enough.
        let start = queue.progress();
        let taken = take_buffers(queue, mem, events.len());
        let chains = match taken {
            Ok(chains) => chains,
            Err(e) => {
                queue.set_progress(start.0, start.1);
                return Err(e);
            }
        };
        for (chain, bytes) in chains.iter().zip(&events) {
            chain.write_all(mem, bytes)?;
            queue.add_used(mem, chain.head, EVENT_LEN as u32)?;
        }
        self.events_sent += events.len() as u64;
        Ok(())
    }

    /// Take and return everything on the status queue. Returns whether there
    /// was anything.
    fn drain_status(&mut self, mem: &GuestMemory) -> Result<bool> {
        let queue = &mut self.queues[STATUSQ];
        let mut consumed = false;
        while let Some(chain) = queue.pop(mem)? {
            queue.add_used(mem, chain.head, 0)?;
            consumed = true;
        }
        Ok(consumed)
    }
}

/// One event as the driver reads it.
fn event(kind: u16, code: u16, value: u32) -> [u8; EVENT_LEN] {
    let mut bytes = [0u8; EVENT_LEN];
    bytes[0..2].copy_from_slice(&kind.to_le_bytes());
    bytes[2..4].copy_from_slice(&code.to_le_bytes());
    bytes[4..8].copy_from_slice(&value.to_le_bytes());
    bytes
}

/// `count` buffers from the event queue, each with room for an event.
fn take_buffers(
    queue: &mut GuestQueue,
    mem: &GuestMemory,
    count: usize,
) -> Result<Vec<DescriptorChain>> {
    let mut chains = Vec::with_capacity(count);
    while chains.len() < count {
        let Some(chain) = queue.pop(mem)? else {
            return Err(Error::Device(format!(
                "the guest has {} free agent keyboard buffers and this needs {count}: \
                 it is not reading its keyboard",
                chains.len()
            )));
        };
        if chain.writable_len() < EVENT_LEN {
            return Err(Error::Device(format!(
                "the guest posted a {}-byte agent keyboard buffer; an event takes {EVENT_LEN}",
                chain.writable_len()
            )));
        }
        chains.push(chain);
    }
    Ok(chains)
}

impl VirtioMmioDevice for VirtioInputKeyboard {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn ack_features(&mut self, features: u64) {
        self.acked_features = features;
    }

    fn queues(&mut self) -> &mut [GuestQueue] {
        &mut self.queues
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let answer = self.selected();
        let mut config = [0u8; CONFIG_DATA + CONFIG_DATA_LEN];
        let len = answer.len().min(CONFIG_DATA_LEN);
        config[0] = self.select;
        config[1] = self.subsel;
        config[2] = len as u8;
        config[CONFIG_DATA..CONFIG_DATA + len].copy_from_slice(&answer[..len]);
        for (i, byte) in data.iter_mut().enumerate() {
            let at = usize::try_from(offset).ok().and_then(|o| o.checked_add(i));
            *byte = at.and_then(|at| config.get(at)).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        // Only the two selector bytes are the driver's; the rest is the
        // device's answer and does not move.
        for (i, &byte) in data.iter().enumerate() {
            match offset.checked_add(i as u64) {
                Some(0) => self.select = byte,
                Some(1) => self.subsel = byte,
                _ => {}
            }
        }
    }

    fn notify(&mut self, queue: u16, mem: &GuestMemory) -> Result<bool> {
        match usize::from(queue) {
            // New event buffers wait for the next send.
            EVENTQ => Ok(false),
            STATUSQ => self.drain_status(mem),
            _ => Ok(false),
        }
    }

    fn reset(&mut self) {
        for queue in &mut self.queues {
            queue.reset();
        }
        self.acked_features = 0;
        self.select = 0;
        self.subsel = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio_queue::{desc_flags, Descriptor};
    use crate::memory::GuestAddress;

    const EV_DESC: GuestAddress = 0x1000;
    const EV_AVAIL: GuestAddress = 0x1400;
    const EV_USED: GuestAddress = 0x1800;
    const EV_DATA: GuestAddress = 0x2000;
    const ST_DESC: GuestAddress = 0x3000;
    const ST_AVAIL: GuestAddress = 0x3400;
    const ST_USED: GuestAddress = 0x3800;
    const ST_DATA: GuestAddress = 0x4000;
    const RING: u16 = 8;

    fn memory() -> GuestMemory {
        let mem = GuestMemory::new(0x10000).expect("guest memory");
        mem.allocate_region(0x10000, false).expect("region");
        mem
    }

    fn ready() -> VirtioInputKeyboard {
        let mut dev = VirtioInputKeyboard::new();
        for (i, (desc, avail, used)) in [(EV_DESC, EV_AVAIL, EV_USED), (ST_DESC, ST_AVAIL, ST_USED)]
            .into_iter()
            .enumerate()
        {
            let q = &mut dev.queues()[i];
            q.set_size(RING);
            q.set_desc_addr(desc);
            q.set_avail_addr(avail);
            q.set_used_addr(used);
            q.set_ready(true);
        }
        dev
    }

    fn write_desc(mem: &GuestMemory, base: GuestAddress, idx: u16, desc: Descriptor) {
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&desc.addr.to_le_bytes());
        bytes[8..12].copy_from_slice(&desc.len.to_le_bytes());
        bytes[12..14].copy_from_slice(&desc.flags.to_le_bytes());
        bytes[14..16].copy_from_slice(&desc.next.to_le_bytes());
        mem.write_bytes(base + u64::from(idx) * 16, &bytes)
            .expect("descriptor");
    }

    /// Post `count` buffers of `len` bytes on a queue, as a driver would,
    /// starting at ring slot `first`.
    fn post(
        mem: &GuestMemory,
        (desc, avail, data): (GuestAddress, GuestAddress, GuestAddress),
        first: u16,
        count: u16,
        len: u32,
        flags: u16,
    ) {
        for n in first..first + count {
            let slot = n % RING;
            write_desc(
                mem,
                desc,
                slot,
                Descriptor {
                    addr: data + u64::from(slot) * 16,
                    len,
                    flags,
                    next: 0,
                },
            );
            mem.write_bytes(avail + 4 + u64::from(slot) * 2, &slot.to_le_bytes())
                .expect("ring entry");
        }
        mem.write_bytes(avail + 2, &(first + count).to_le_bytes())
            .expect("avail idx");
    }

    fn post_events(mem: &GuestMemory, first: u16, count: u16) {
        post(
            mem,
            (EV_DESC, EV_AVAIL, EV_DATA),
            first,
            count,
            8,
            desc_flags::WRITE,
        );
    }

    fn used_idx(mem: &GuestMemory, used: GuestAddress) -> u16 {
        let b = mem.read_bytes(used + 2, 2).expect("used idx");
        u16::from_le_bytes([b[0], b[1]])
    }

    /// The event written into the buffer of ring slot `slot`.
    fn event_at(mem: &GuestMemory, slot: u16) -> (u16, u16, u32) {
        let b = mem
            .read_bytes(EV_DATA + u64::from(slot) * 16, 8)
            .expect("event");
        (
            u16::from_le_bytes([b[0], b[1]]),
            u16::from_le_bytes([b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        )
    }

    /// Aim the configuration window and read what it shows.
    fn config(dev: &mut VirtioInputKeyboard, select: u8, subsel: u8) -> Vec<u8> {
        dev.write_config(0, &[select, subsel]);
        let mut size = [0u8; 1];
        dev.read_config(2, &mut size);
        let mut data = vec![0u8; usize::from(size[0])];
        dev.read_config(8, &mut data);
        data
    }

    #[test]
    fn it_is_a_virtio_input_device_that_names_itself_a_keyboard() {
        let mut dev = VirtioInputKeyboard::new();
        assert_eq!(dev.device_id(), 18);
        assert_eq!(dev.device_features(), VIRTIO_F_VERSION_1);
        assert_eq!(config(&mut dev, cfg::ID_NAME, 0), NAME.as_bytes());
        assert_eq!(config(&mut dev, cfg::ID_SERIAL, 0), b"agent");
        assert_eq!(
            config(&mut dev, cfg::ID_DEVIDS, 0),
            [0x06, 0, 0xf4, 0x1a, 1, 0, 1, 0]
        );
        // Autorepeat is the guest's, and there is nothing else to report.
        assert_eq!(config(&mut dev, cfg::EV_BITS, 0x14), [0x03]);
        for (select, subsel) in [
            (cfg::EV_BITS, 2),
            (cfg::EV_BITS, 3),
            (0x10, 0),
            (0x12, 0),
            (0, 0),
        ] {
            assert!(
                config(&mut dev, select, subsel).is_empty(),
                "{select:#x}/{subsel}"
            );
        }
    }

    #[test]
    fn its_key_bitmap_has_the_keys_and_none_of_the_buttons() {
        let mut dev = VirtioInputKeyboard::new();
        let bits = config(&mut dev, cfg::EV_BITS, 1);
        assert_eq!(bits.len(), 0x2BF / 8 + 1);
        let has = |code: u16| bits[usize::from(code / 8)] & (1 << (code % 8)) != 0;
        for code in [1, 0x1e, 0x2a, 0x7d, 0xff, 0x160, 0x1d0, 0x2bf] {
            assert!(has(code), "{code:#x}");
        }
        // KEY_RESERVED, BTN_MISC..BTN_GEAR_UP and BTN_TRIGGER_HAPPY.
        for code in [0, 0x100, 0x110, 0x130, 0x14a, 0x15f] {
            assert!(!has(code), "{code:#x}");
        }
    }

    #[test]
    fn a_send_is_its_keys_then_one_syn_report() {
        let mem = memory();
        let mut dev = ready();
        post_events(&mem, 0, 4);
        // Shift down, A down, A up.
        dev.send(&mem, &[(0x2a, true), (0x1e, true), (0x1e, false)])
            .expect("send");
        assert_eq!(used_idx(&mem, EV_USED), 4);
        assert_eq!(event_at(&mem, 0), (1, 0x2a, 1));
        assert_eq!(event_at(&mem, 1), (1, 0x1e, 1));
        assert_eq!(event_at(&mem, 2), (1, 0x1e, 0));
        assert_eq!(event_at(&mem, 3), (0, 0, 0));
        assert_eq!(dev.events_sent(), 4);
    }

    #[test]
    fn too_few_buffers_is_an_error_and_takes_none_of_them() {
        let mem = memory();
        let mut dev = ready();
        post_events(&mem, 0, 2);
        let err = dev
            .send(&mem, &[(0x1e, true), (0x1e, false)])
            .expect_err("three events, two buffers");
        assert!(err.to_string().contains("2 free"), "{err}");
        assert_eq!(used_idx(&mem, EV_USED), 0);
        assert_eq!(dev.events_sent(), 0);

        // The two buffers are still there for a send that fits.
        dev.send(&mem, &[(0x1e, true)]).expect("two events");
        assert_eq!(used_idx(&mem, EV_USED), 2);
        assert_eq!(event_at(&mem, 0), (1, 0x1e, 1));
        assert_eq!(event_at(&mem, 1), (0, 0, 0));
    }

    #[test]
    fn a_buffer_too_small_for_an_event_is_refused_and_nothing_is_written() {
        let mem = memory();
        let mut dev = ready();
        post(
            &mem,
            (EV_DESC, EV_AVAIL, EV_DATA),
            0,
            2,
            4,
            desc_flags::WRITE,
        );
        assert!(dev.send(&mem, &[(0x1e, true)]).is_err());
        assert_eq!(used_idx(&mem, EV_USED), 0);
    }

    #[test]
    fn it_refuses_buttons_reserved_codes_and_oversized_sends() {
        let mem = memory();
        let mut dev = ready();
        post_events(&mem, 0, 8);
        for bad in [0u16, 0x110, 0x2c0, 0x300] {
            assert!(dev.send(&mem, &[(bad, true)]).is_err(), "{bad:#x}");
        }
        assert!(dev.send(&mem, &[]).is_err());
        let many = vec![(0x1e, true); MAX_KEYS_PER_SEND + 1];
        assert!(dev.send(&mem, &many).is_err());
        assert_eq!(used_idx(&mem, EV_USED), 0);
    }

    #[test]
    fn nothing_is_sent_before_the_driver_sets_the_queue_up() {
        let mem = memory();
        let mut dev = VirtioInputKeyboard::new();
        let err = dev.send(&mem, &[(0x1e, true)]).expect_err("no driver");
        assert!(err.to_string().contains("not set up"), "{err}");
    }

    #[test]
    fn status_buffers_are_taken_and_returned() {
        let mem = memory();
        let mut dev = ready();
        // An LED event, which this keyboard has no LED for.
        mem.write_bytes(ST_DATA, &event(0x11, 0, 1)).expect("led");
        post(&mem, (ST_DESC, ST_AVAIL, ST_DATA), 0, 2, 8, 0);
        assert!(dev.notify(1, &mem).expect("notify"));
        assert_eq!(used_idx(&mem, ST_USED), 2);
        assert!(!dev.notify(1, &mem).expect("nothing more"));
        // Event buffers are kept for the next send, so no interrupt is owed.
        post_events(&mem, 0, 2);
        assert!(!dev.notify(0, &mem).expect("eventq kick"));
        assert_eq!(used_idx(&mem, EV_USED), 0);
    }

    #[test]
    fn reset_forgets_the_queues_and_the_selection() {
        let mut dev = ready();
        dev.write_config(0, &[cfg::ID_NAME, 0]);
        dev.reset();
        assert!(!dev.queues()[0].is_ready());
        let mut sel = [0xffu8; 3];
        dev.read_config(0, &mut sel);
        assert_eq!(sel, [0, 0, 0]);
    }
}
