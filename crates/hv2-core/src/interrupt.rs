//! Interrupt Controller
//!
//! This module implements the Intel 8259 Programmable Interrupt Controller (PIC).
//! The 8259 is used to manage hardware interrupts from devices like timers,
//! keyboards, and serial ports.

use crate::{Device, DeviceType, Error, Result};
use async_trait::async_trait;
use std::sync::Arc;

use parking_lot::Mutex;

/// PIC initialization command word 1 flags
const ICW1_ICW4: u8 = 0x01; // ICW4 needed
const ICW1_SINGLE: u8 = 0x02; // Single (cascade) mode
const ICW1_INTERVAL4: u8 = 0x04; // Call address interval 4 (8)
const ICW1_LEVEL: u8 = 0x08; // Level triggered (edge) mode
const ICW1_INIT: u8 = 0x10; // Initialization

/// PIC initialization command word 4 flags
const ICW4_8086: u8 = 0x01; // 8086/88 (MCS-80/85) mode
const ICW4_AUTO: u8 = 0x02; // Auto (normal) EOI
const ICW4_BUF_SLAVE: u8 = 0x08; // Buffered mode/slave
const ICW4_BUF_MASTER: u8 = 0x0C; // Buffered mode/master
const ICW4_SFNM: u8 = 0x10; // Special fully nested (not)

/// PIC operation command word 2 flags
const OCW2_EOI: u8 = 0x20; // End of interrupt
const OCW2_SPECIFIC: u8 = 0x40; // Specific EOI
const OCW2_ROTATE: u8 = 0x80; // Rotate priority

/// Single PIC chip (master or slave)
#[derive(Debug, Clone)]
struct PicChip {
    /// Interrupt Request Register - pending interrupts
    irr: u8,
    /// In-Service Register - interrupts being serviced
    isr: u8,
    /// Interrupt Mask Register - masked interrupts
    imr: u8,
    /// Base interrupt vector (e.g., 0x20 for master, 0x28 for slave)
    base_vector: u8,
    /// Auto EOI mode enabled
    auto_eoi: bool,
    /// Initialization sequence state
    init_state: InitState,
    /// Read register select (false=IRR, true=ISR)
    read_isr: bool,
    /// Interval-timer ticks that arrived while one was already waiting, and
    /// which a delivery gives back one at a time. Only line 0 of the master
    /// counts them. See [`PicChip::raise_timer_irq`].
    lost_ticks: u8,
}

/// The most coalesced ticks kept: after a long pause the guest catches up on
/// this many, not on every tick it missed.
const MAX_LOST_TICKS: u8 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitState {
    Ready,
    ExpectingIcw2,
    ExpectingIcw3,
    ExpectingIcw4,
}

impl PicChip {
    fn new(base_vector: u8) -> Self {
        Self {
            irr: 0,
            isr: 0,
            imr: 0xFF, // All interrupts masked by default
            base_vector,
            auto_eoi: false,
            init_state: InitState::Ready,
            read_isr: false,
            lost_ticks: 0,
        }
    }

    /// Raise the interval timer's line. A request already waiting absorbs
    /// the edge, as on hardware, but the tick is remembered and handed back
    /// after a delivery: a guest that counts ticks to keep time (jiffies)
    /// otherwise runs slow whenever it is a moment late, and a kernel that
    /// checks its local APIC timer against jiffies refuses the timer. KVM's
    /// in-kernel PIT re-injects missed ticks for the same reason.
    fn raise_timer_irq(&mut self) {
        if self.irr & 1 != 0 {
            if self.imr & 1 != 0 {
                return;
            }
            self.lost_ticks = (self.lost_ticks + 1).min(MAX_LOST_TICKS);
        } else {
            self.irr |= 1;
        }
    }

    /// Raise an interrupt
    fn raise_irq(&mut self, irq: u8) {
        if irq < 8 {
            self.irr |= 1 << irq;
        }
    }

    /// Lower an interrupt
    fn lower_irq(&mut self, irq: u8) {
        if irq < 8 {
            self.irr &= !(1 << irq);
        }
    }

    /// Get the highest priority pending interrupt
    fn get_pending(&self) -> Option<u8> {
        let pending = self.irr & !self.imr & !self.isr;
        if pending == 0 {
            None
        } else {
            Some(pending.trailing_zeros() as u8)
        }
    }

    /// Acknowledge an interrupt
    fn acknowledge(&mut self, irq: u8) {
        if irq < 8 {
            self.irr &= !(1 << irq);
            if !self.auto_eoi {
                self.isr |= 1 << irq;
            }
            if irq == 0 && self.lost_ticks > 0 {
                self.lost_ticks -= 1;
                self.irr |= 1;
            }
        }
    }

    /// End of interrupt
    fn eoi(&mut self, irq: Option<u8>) {
        if let Some(irq) = irq {
            // Specific EOI
            if irq < 8 {
                self.isr &= !(1 << irq);
            }
        } else {
            // Non-specific EOI - clear highest priority ISR bit
            if self.isr != 0 {
                let highest = self.isr.trailing_zeros();
                self.isr &= !(1 << highest);
            }
        }
    }

    /// Read status (IRR or ISR depending on read_isr flag)
    fn read_status(&self) -> u8 {
        if self.read_isr {
            self.isr
        } else {
            self.irr
        }
    }
}

/// Intel 8259 Programmable Interrupt Controller
///
/// This implements a cascaded master-slave PIC configuration,
/// which is the standard PC/AT configuration.
///
/// IRQ mapping:
/// - Master: IRQ 0-7 (vectors 0x20-0x27)
/// - Slave: IRQ 8-15 (vectors 0x28-0x2F)
/// - Cascade: Slave connected to master IRQ 2
#[derive(Debug, Clone)]
pub struct Pic8259 {
    master: Arc<Mutex<PicChip>>,
    slave: Arc<Mutex<PicChip>>,
    /// Signalled on every raised request. A vCPU running guest code does not
    /// look at the PIC until it exits, and a guest that waits for a tick by
    /// spinning never exits; whoever owns the vCPU waits on this to cancel
    /// the run and look.
    raised: Arc<tokio::sync::Notify>,
    /// Told of every line a device raises, before the PIC's own masking. A VM
    /// with an I/O APIC forwards the line there.
    observer: Arc<LineObserver>,
}

/// A callback for raised lines, which has no `Debug` of its own.
#[derive(Default)]
struct LineObserver(Mutex<Option<Arc<dyn Fn(u8) + Send + Sync>>>);

impl std::fmt::Debug for LineObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LineObserver")
    }
}

impl Pic8259 {
    /// Create a new PIC with standard base vectors
    pub fn new() -> Self {
        Self {
            master: Arc::new(Mutex::new(PicChip::new(0x20))),
            slave: Arc::new(Mutex::new(PicChip::new(0x28))),
            raised: Arc::new(tokio::sync::Notify::new()),
            observer: Arc::new(LineObserver::default()),
        }
    }

    /// Call `observer` with the number of every line raised from now on.
    pub fn set_line_observer(&self, observer: impl Fn(u8) + Send + Sync + 'static) {
        *self.observer.0.lock() = Some(Arc::new(observer));
    }

    /// Both chips' registers and initialisation state as bytes, for a
    /// snapshot: a version byte, then per chip (master, slave) IRR, ISR, IMR,
    /// base vector, auto-EOI, init state and read-ISR select.
    ///
    /// Only the registers are saved. Whether a vCPU has been told of a
    /// pending line is the run loop's, and is looked up again from these on
    /// the first entry after a restore.
    #[must_use]
    pub fn export_state(&self) -> Vec<u8> {
        let mut out = vec![Self::STATE_VERSION];
        for chip in [&self.master, &self.slave] {
            let c = chip.lock();
            out.extend_from_slice(&[
                c.irr,
                c.isr,
                c.imr,
                c.base_vector,
                u8::from(c.auto_eoi),
                match c.init_state {
                    InitState::Ready => 0,
                    InitState::ExpectingIcw2 => 1,
                    InitState::ExpectingIcw3 => 2,
                    InitState::ExpectingIcw4 => 3,
                },
                u8::from(c.read_isr),
            ]);
        }
        out
    }

    /// Put state from [`Self::export_state`] back.
    ///
    /// # Errors
    ///
    /// [`Error::Device`] for the wrong length, a version this does not know,
    /// or an init state it does not recognise. Nothing is changed then.
    pub fn import_state(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() != 1 + 2 * Self::CHIP_STATE_LEN || bytes[0] != Self::STATE_VERSION {
            return Err(Error::Device(format!(
                "PIC state is {} bytes, version {:?}; this reads {} bytes, version {}",
                bytes.len(),
                bytes.first(),
                1 + 2 * Self::CHIP_STATE_LEN,
                Self::STATE_VERSION
            )));
        }
        let mut chips = Vec::with_capacity(2);
        for raw in bytes[1..].chunks(Self::CHIP_STATE_LEN) {
            let init_state = match raw[5] {
                0 => InitState::Ready,
                1 => InitState::ExpectingIcw2,
                2 => InitState::ExpectingIcw3,
                3 => InitState::ExpectingIcw4,
                other => {
                    return Err(Error::Device(format!("PIC init state {other} is unknown")));
                }
            };
            chips.push(PicChip {
                irr: raw[0],
                isr: raw[1],
                imr: raw[2],
                base_vector: raw[3],
                auto_eoi: raw[4] != 0,
                init_state,
                read_isr: raw[6] != 0,
                lost_ticks: 0,
            });
        }
        let slave = chips.pop().expect("two chips were read");
        let master = chips.pop().expect("two chips were read");
        *self.master.lock() = master;
        *self.slave.lock() = slave;
        self.raised.notify_one();
        Ok(())
    }

    const STATE_VERSION: u8 = 1;
    const CHIP_STATE_LEN: usize = 7;

    /// The signal that fires whenever an interrupt request is raised.
    pub fn raised(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.raised)
    }

    /// Raise an interrupt request
    pub fn raise_irq(&self, irq: u8) -> Result<()> {
        self.raise_irq_line(irq)?;
        self.raised.notify_one();
        let observer = self.observer.0.lock().clone();
        if let Some(observer) = observer {
            observer(irq);
        }
        Ok(())
    }

    fn raise_irq_line(&self, irq: u8) -> Result<()> {
        if irq < 8 {
            // Master PIC
            if irq == 0 {
                self.master.lock().raise_timer_irq();
            } else {
                self.master.lock().raise_irq(irq);
            }
        } else if irq < 16 {
            // Slave PIC
            self.slave.lock().raise_irq(irq - 8);
            self.sync_cascade();
        } else {
            return Err(Error::Device(format!("Invalid IRQ number: {}", irq)));
        }
        Ok(())
    }

    /// Lower an interrupt request
    pub fn lower_irq(&self, irq: u8) -> Result<()> {
        if irq < 8 {
            self.master.lock().lower_irq(irq);
        } else if irq < 16 {
            self.slave.lock().lower_irq(irq - 8);
            self.sync_cascade();
        } else {
            return Err(Error::Device(format!("Invalid IRQ number: {}", irq)));
        }
        Ok(())
    }

    /// Set interrupt mask for the master PIC (0x00 = all unmasked, 0xFF = all masked)
    pub fn set_master_mask(&self, mask: u8) {
        let mut master = self.master.lock();
        master.imr = mask;
    }

    /// Set interrupt mask for the slave PIC (0x00 = all unmasked, 0xFF = all masked)
    pub fn set_slave_mask(&self, mask: u8) {
        let mut slave = self.slave.lock();
        slave.imr = mask;
    }

    /// Send End of Interrupt (EOI) for a given vector
    ///
    /// This clears the ISR bit so the same IRQ can fire again.
    /// Should be called after handling an interrupt.
    pub fn send_eoi(&self, vector: u8) -> Result<()> {
        let master = self.master.lock();

        if vector >= master.base_vector && vector < master.base_vector + 8 {
            // Master interrupt
            let irq = vector - master.base_vector;
            drop(master);
            self.master.lock().eoi(Some(irq));
        } else {
            // Slave interrupt — drop master before re-acquiring locks
            drop(master);
            let slave = self.slave.lock();
            if vector >= slave.base_vector && vector < slave.base_vector + 8 {
                let irq = vector - slave.base_vector;
                drop(slave);
                self.slave.lock().eoi(Some(irq));
                // Also send EOI to master for cascade
                self.master.lock().eoi(Some(2));
                self.sync_cascade();
            } else {
                return Err(Error::Device(format!(
                    "Invalid interrupt vector for EOI: {:#x}",
                    vector
                )));
            }
        }

        Ok(())
    }

    /// Get the highest priority pending interrupt and its vector
    ///
    /// The cascade can be up while the slave has nothing it may deliver yet
    /// (its request waits behind a line in service), so it only counts when
    /// the slave has something; otherwise it would stand in front of master
    /// lines 3 to 7, the serial ports among them, and deliver nothing.
    pub fn get_pending_interrupt(&self) -> Option<u8> {
        let slave_vector = {
            let slave = self.slave.lock();
            slave.get_pending().map(|irq| slave.base_vector + irq)
        };
        let master = self.master.lock();
        let mut pending = master.irr & !master.imr & !master.isr;
        if slave_vector.is_none() {
            pending &= !(1 << 2);
        }
        if pending == 0 {
            return None;
        }
        match pending.trailing_zeros() as u8 {
            2 => slave_vector,
            irq => Some(master.base_vector + irq),
        }
    }

    /// Acknowledge an interrupt
    pub fn acknowledge_interrupt(&self, vector: u8) -> Result<()> {
        let master = self.master.lock();

        if vector >= master.base_vector && vector < master.base_vector + 8 {
            // Master interrupt
            let irq = vector - master.base_vector;
            drop(master);
            self.master.lock().acknowledge(irq);
        } else {
            // Slave interrupt — drop master before re-acquiring locks
            drop(master);
            let slave = self.slave.lock();
            if vector >= slave.base_vector && vector < slave.base_vector + 8 {
                let irq = vector - slave.base_vector;
                drop(slave);
                self.slave.lock().acknowledge(irq);
                // Also acknowledge cascade on master, which clears its
                // request; put it back if the slave holds another.
                self.master.lock().acknowledge(2);
                self.sync_cascade();
            } else {
                return Err(Error::Device(format!(
                    "Invalid interrupt vector: {:#x}",
                    vector
                )));
            }
        }

        Ok(())
    }

    /// Write to master command port (0x20)
    fn write_master_command(&self, value: u8) {
        let mut master = self.master.lock();

        if value & ICW1_INIT != 0 {
            // ICW1 - Initialization
            master.init_state = InitState::ExpectingIcw2;
            master.imr = 0xFF;
            master.irr = 0;
            master.isr = 0;
            master.auto_eoi = false;
        } else if value & OCW2_EOI != 0 {
            // OCW2 - End of Interrupt
            if value & OCW2_SPECIFIC != 0 {
                // Specific EOI
                let irq = value & 0x07;
                master.eoi(Some(irq));
            } else {
                // Non-specific EOI
                master.eoi(None);
            }
        } else if value & 0x08 != 0 {
            // OCW3 - Read register command
            if value & 0x02 != 0 {
                master.read_isr = (value & 0x01) != 0;
            }
        }
    }

    /// Write to master data port (0x21)
    fn write_master_data(&self, value: u8) {
        let mut master = self.master.lock();

        match master.init_state {
            InitState::ExpectingIcw2 => {
                // ICW2 - Base interrupt vector
                master.base_vector = value & 0xF8;
                master.init_state = InitState::ExpectingIcw3;
            }
            InitState::ExpectingIcw3 => {
                // ICW3 - Cascade configuration (master: bitmask of slave IRQs)
                master.init_state = InitState::ExpectingIcw4;
            }
            InitState::ExpectingIcw4 => {
                // ICW4 - Mode configuration
                master.auto_eoi = (value & ICW4_AUTO) != 0;
                master.init_state = InitState::Ready;
            }
            InitState::Ready => {
                // OCW1 - Interrupt Mask Register
                master.imr = value;
            }
        }
    }

    /// Write to slave command port (0xA0)
    fn write_slave_command(&self, value: u8) {
        let mut slave = self.slave.lock();

        if value & ICW1_INIT != 0 {
            // ICW1 - Initialization
            slave.init_state = InitState::ExpectingIcw2;
            slave.imr = 0xFF;
            slave.irr = 0;
            slave.isr = 0;
            slave.auto_eoi = false;
            // Released before `sync_cascade`, which takes this lock itself:
            // parking_lot's mutex is not reentrant, and holding it here
            // deadlocked every guest that initialised the slave.
            drop(slave);
        } else if value & OCW2_EOI != 0 {
            // OCW2 - End of Interrupt
            if value & OCW2_SPECIFIC != 0 {
                let irq = value & 0x07;
                slave.eoi(Some(irq));
            } else {
                slave.eoi(None);
            }
            // Also send EOI to master for cascade
            drop(slave);
            self.master.lock().eoi(Some(2));
        } else if value & 0x08 != 0 {
            // OCW3
            if value & 0x02 != 0 {
                slave.read_isr = (value & 0x01) != 0;
            }
            return;
        } else {
            return;
        }
        self.sync_cascade();
    }

    /// Write to slave data port (0xA1)
    fn write_slave_data(&self, value: u8) {
        let mut slave = self.slave.lock();

        match slave.init_state {
            InitState::ExpectingIcw2 => {
                slave.base_vector = value & 0xF8;
                slave.init_state = InitState::ExpectingIcw3;
            }
            InitState::ExpectingIcw3 => {
                // ICW3 - Cascade configuration (slave: cascade identity)
                slave.init_state = InitState::ExpectingIcw4;
            }
            InitState::ExpectingIcw4 => {
                slave.auto_eoi = (value & ICW4_AUTO) != 0;
                slave.init_state = InitState::Ready;
            }
            InitState::Ready => {
                // OCW1 - Interrupt Mask Register
                slave.imr = value;
                drop(slave);
                self.sync_cascade();
            }
        }
    }

    /// Drive the master's cascade line (IRQ 2) from the slave's state: up
    /// while the slave holds an unmasked request, including one waiting
    /// behind a line in service.
    ///
    /// Each path used to adjust it on its own, and two got it wrong. Lowering
    /// a slave line dropped the cascade when the slave had nothing
    /// *deliverable*, which ignores a request waiting behind one in service:
    /// an IRQ 12 raised again during its own handler was lost once the
    /// handler's EOI made it deliverable. And acknowledging a slave
    /// interrupt cleared the cascade outright, losing any second slave
    /// request already waiting, such as IRQ 14 behind IRQ 12.
    fn sync_cascade(&self) {
        let requested = {
            let slave = self.slave.lock();
            slave.irr & !slave.imr != 0
        };
        let mut master = self.master.lock();
        if requested {
            master.irr |= 1 << 2;
        } else {
            master.irr &= !(1 << 2);
        }
    }

    /// Read from master command port (0x20)
    fn read_master_command(&self) -> u8 {
        self.master.lock().read_status()
    }

    /// Read from master data port (0x21)
    fn read_master_data(&self) -> u8 {
        self.master.lock().imr
    }

    /// Read from slave command port (0xA0)
    fn read_slave_command(&self) -> u8 {
        self.slave.lock().read_status()
    }

    /// Read from slave data port (0xA1)
    fn read_slave_data(&self) -> u8 {
        self.slave.lock().imr
    }

    /// Check if the PIC handles the given I/O port
    pub fn handles_port(&self, port: u16) -> bool {
        matches!(port, 0x20 | 0x21 | 0xA0 | 0xA1)
    }

    /// Read from a PIC I/O port (synchronous version)
    pub fn read_port_sync(&self, port: u16) -> u8 {
        match port {
            0x20 => self.read_master_command(),
            0x21 => self.read_master_data(),
            0xA0 => self.read_slave_command(),
            0xA1 => self.read_slave_data(),
            _ => 0xFF, // Invalid port returns 0xFF
        }
    }

    /// Write to a PIC I/O port (synchronous version)
    pub fn write_port_sync(&self, port: u16, value: u8) {
        match port {
            0x20 => self.write_master_command(value),
            0x21 => self.write_master_data(value),
            0xA0 => self.write_slave_command(value),
            0xA1 => self.write_slave_data(value),
            _ => {} // Invalid port is ignored
        }
    }

    /// Read from a PIC I/O port
    pub async fn read_port(&self, port: u16) -> Result<u8> {
        match port {
            0x20 => Ok(self.read_master_command()),
            0x21 => Ok(self.read_master_data()),
            0xA0 => Ok(self.read_slave_command()),
            0xA1 => Ok(self.read_slave_data()),
            _ => Err(Error::Device(format!("Invalid PIC port: {:#x}", port))),
        }
    }

    /// Write to a PIC I/O port
    pub async fn write_port(&self, port: u16, value: u8) -> Result<()> {
        match port {
            0x20 => {
                self.write_master_command(value);
                Ok(())
            }
            0x21 => {
                self.write_master_data(value);
                Ok(())
            }
            0xA0 => {
                self.write_slave_command(value);
                Ok(())
            }
            0xA1 => {
                self.write_slave_data(value);
                Ok(())
            }
            _ => Err(Error::Device(format!("Invalid PIC port: {:#x}", port))),
        }
    }

    /// Create an I/O handler for this PIC
    ///
    /// Returns a closure that can be registered with `WhpxVm::register_io_handler()`.
    /// The handler will route I/O port accesses (0x20-0x21, 0xA0-0xA1) to the PIC.
    ///
    /// # Examples
    ///
    /// ```
    /// use hv2_core::interrupt::Pic8259;
    /// # fn example() -> hv2_core::Result<()> {
    /// let pic = Pic8259::new();
    ///
    /// // One handler per PIC port, to be registered with whichever backend
    /// // this is running on -- the handler does not know or care which.
    /// let handler = pic.create_io_handler();
    ///
    /// // What the backend does with it on an `out 0x21, al`: the port, that
    /// // it is a write, one byte wide, and the value.
    /// let mut value = 0xFF_u32;
    /// handler(0x21, true, 1, &mut value)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn create_io_handler(
        &self,
    ) -> Box<dyn Fn(u16, bool, u8, &mut u32) -> Result<()> + Send + Sync> {
        let pic = Arc::new(self.clone());

        Box::new(move |port, is_write, _size, data| {
            let pic = pic.clone();

            if is_write {
                // Write to PIC port
                let value = (*data & 0xFF) as u8;
                match port {
                    0x20 => pic.write_master_command(value),
                    0x21 => pic.write_master_data(value),
                    0xA0 => pic.write_slave_command(value),
                    0xA1 => pic.write_slave_data(value),
                    _ => return Err(Error::Device(format!("Invalid PIC port: {:#x}", port))),
                }
                Ok(())
            } else {
                // Read from PIC port
                let value = match port {
                    0x20 => pic.read_master_command(),
                    0x21 => pic.read_master_data(),
                    0xA0 => pic.read_slave_command(),
                    0xA1 => pic.read_slave_data(),
                    _ => return Err(Error::Device(format!("Invalid PIC port: {:#x}", port))),
                };
                *data = value as u32;
                Ok(())
            }
        })
    }
}

impl Default for Pic8259 {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Device for Pic8259 {
    fn name(&self) -> &str {
        "Intel 8259 PIC"
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::InterruptController
    }

    async fn init(&mut self) -> Result<()> {
        // PIC is initialized via I/O port writes, nothing to do here
        Ok(())
    }

    async fn read(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        let value = match offset {
            0x20 => self.read_master_command(),
            0x21 => self.read_master_data(),
            0xA0 => self.read_slave_command(),
            0xA1 => self.read_slave_data(),
            _ => {
                return Err(Error::Device(format!(
                    "Invalid PIC register offset: {:#x}",
                    offset
                )))
            }
        };
        data[0] = value;
        Ok(())
    }

    async fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let value = data[0];
        match offset {
            0x20 => self.write_master_command(value),
            0x21 => self.write_master_data(value),
            0xA0 => self.write_slave_command(value),
            0xA1 => self.write_slave_data(value),
            _ => {
                return Err(Error::Device(format!(
                    "Invalid PIC register offset: {:#x}",
                    offset
                )))
            }
        }
        Ok(())
    }

    async fn reset(&mut self) -> Result<()> {
        let mut master = self.master.lock();
        let mut slave = self.slave.lock();

        *master = PicChip::new(0x20);
        *slave = PicChip::new(0x28);

        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Linux-style initialisation: vectors 0x20 and 0x28, with IRQ 0, 1, 2
    /// and 4 open on the master and 10, 12 and 14 on the slave.
    fn initialised() -> Pic8259 {
        let pic = Pic8259::new();
        for (port, v) in [
            (0x20, 0x11),
            (0x21, 0x20),
            (0x21, 0x04),
            (0x21, 0x01),
            (0xA0, 0x11),
            (0xA1, 0x28),
            (0xA1, 0x02),
            (0xA1, 0x01),
            (0x21, 0xE8),
            (0xA1, 0xAB),
        ] {
            pic.write_port_sync(port, v);
        }
        pic
    }

    /// Take the pending interrupt as a vCPU would, and say which it was.
    fn take(pic: &Pic8259) -> Option<u8> {
        let vector = pic.get_pending_interrupt()?;
        pic.acknowledge_interrupt(vector).unwrap();
        Some(vector)
    }

    #[test]
    fn a_slave_irq_raised_during_its_own_handler_survives_another_line_lowering() {
        let pic = initialised();
        pic.raise_irq(12).unwrap();
        assert_eq!(take(&pic), Some(0x2C));
        // In the handler: the mouse raises again, and an unrelated level
        // line on the slave goes high and low.
        pic.raise_irq(12).unwrap();
        pic.raise_irq(10).unwrap();
        assert_eq!(take(&pic), None, "IRQ 12 in service blocks the slave");
        pic.lower_irq(10).unwrap();
        pic.send_eoi(0x2C).unwrap();
        assert_eq!(take(&pic), Some(0x2C), "the second IRQ 12 was lost");
    }

    #[test]
    fn acknowledging_one_slave_irq_keeps_the_next_one() {
        let pic = initialised();
        pic.raise_irq(12).unwrap();
        pic.raise_irq(14).unwrap();
        assert_eq!(take(&pic), Some(0x2C));
        pic.send_eoi(0x2C).unwrap();
        assert_eq!(take(&pic), Some(0x2E), "IRQ 14 was lost behind IRQ 12");
    }

    #[test]
    fn a_blocked_slave_request_does_not_starve_the_serial_port() {
        let pic = initialised();
        pic.raise_irq(12).unwrap();
        assert_eq!(take(&pic), Some(0x2C));
        pic.raise_irq(12).unwrap();
        // The master's cascade is ended but the slave's IRQ 12 is not, so the
        // slave's second request has to wait; COM1 does not.
        pic.write_port_sync(0x20, 0x62);
        pic.raise_irq(4).unwrap();
        assert_eq!(take(&pic), Some(0x24));
        pic.send_eoi(0x24).unwrap();
        pic.write_port_sync(0xA0, 0x64);
        assert_eq!(take(&pic), Some(0x2C));
    }

    #[tokio::test]
    async fn a_pic_with_requests_in_flight_exports_and_imports_unchanged() {
        let src = Pic8259::new();
        // the standard init sequence a Linux guest sends, then unmask IRQ 0, 4 and 12
        for (port, v) in [
            (0x20, 0x11),
            (0x21, 0x20),
            (0x21, 0x04),
            (0x21, 0x01),
            (0xA0, 0x11),
            (0xA1, 0x28),
            (0xA1, 0x02),
            (0xA1, 0x01),
            (0x21, 0xEC),
            (0xA1, 0xEF),
        ] {
            src.write_port_sync(port, v);
        }
        src.raise_irq(4).unwrap();
        src.raise_irq(12).unwrap();
        let bytes = src.export_state();
        assert_eq!(bytes.len(), 15);

        let dst = Pic8259::new();
        dst.import_state(&bytes).unwrap();
        assert_eq!(dst.export_state(), bytes);
        assert_eq!(dst.get_pending_interrupt(), src.get_pending_interrupt());
        assert!(
            dst.import_state(&bytes[..14]).is_err(),
            "a short blob is refused"
        );
        let mut bad = bytes.clone();
        bad[0] = 9;
        assert!(
            dst.import_state(&bad).is_err(),
            "an unknown version is refused"
        );
        assert_eq!(
            dst.export_state(),
            bytes,
            "a refused import changes nothing"
        );
    }

    #[tokio::test]
    async fn test_pic_creation() {
        let pic = Pic8259::new();
        assert_eq!(pic.name(), "Intel 8259 PIC");
    }

    #[tokio::test]
    async fn test_raise_and_get_pending() {
        let pic = Pic8259::new();

        // Initially no pending interrupts (all masked)
        assert_eq!(pic.get_pending_interrupt(), None);

        // Initialize PIC
        pic.write_master_command(ICW1_INIT | ICW1_ICW4);
        pic.write_master_data(0x20); // ICW2: base vector
        pic.write_master_data(0x04); // ICW3: slave on IRQ2
        pic.write_master_data(ICW4_8086); // ICW4
        pic.write_master_data(0x00); // Unmask all interrupts

        // Raise IRQ 0 (timer)
        pic.raise_irq(0).unwrap();
        assert_eq!(pic.get_pending_interrupt(), Some(0x20));
    }

    #[tokio::test]
    async fn test_interrupt_masking() {
        let pic = Pic8259::new();

        // Initialize PIC
        pic.write_master_command(ICW1_INIT | ICW1_ICW4);
        pic.write_master_data(0x20);
        pic.write_master_data(0x04);
        pic.write_master_data(ICW4_8086);
        pic.write_master_data(0xFE); // Mask all except IRQ 0

        // Raise IRQ 0 and IRQ 1
        pic.raise_irq(0).unwrap();
        pic.raise_irq(1).unwrap();

        // Only IRQ 0 should be pending (IRQ 1 is masked)
        assert_eq!(pic.get_pending_interrupt(), Some(0x20));
    }

    #[tokio::test]
    async fn test_acknowledge_and_eoi() {
        let pic = Pic8259::new();

        // Initialize
        pic.write_master_command(ICW1_INIT | ICW1_ICW4);
        pic.write_master_data(0x20);
        pic.write_master_data(0x04);
        pic.write_master_data(ICW4_8086);
        pic.write_master_data(0x00);

        // Raise and acknowledge IRQ 0
        pic.raise_irq(0).unwrap();
        pic.acknowledge_interrupt(0x20).unwrap();

        // Should not be pending anymore
        assert_eq!(pic.get_pending_interrupt(), None);

        // Send EOI
        pic.write_master_command(OCW2_EOI);
    }

    #[tokio::test]
    async fn test_slave_cascade() {
        let pic = Pic8259::new();

        // Initialize master
        pic.write_master_command(ICW1_INIT | ICW1_ICW4);
        pic.write_master_data(0x20);
        pic.write_master_data(0x04);
        pic.write_master_data(ICW4_8086);
        pic.write_master_data(0x00);

        // Initialize slave
        pic.write_slave_command(ICW1_INIT | ICW1_ICW4);
        pic.write_slave_data(0x28);
        pic.write_slave_data(0x02); // Slave ID
        pic.write_slave_data(ICW4_8086);
        pic.write_slave_data(0x00);

        // Raise IRQ 8 (first slave interrupt)
        pic.raise_irq(8).unwrap();
        assert_eq!(pic.get_pending_interrupt(), Some(0x28));
    }

    #[tokio::test]
    async fn test_device_trait_implementation() {
        let mut pic = Pic8259::new();

        // Test Device trait methods
        assert_eq!(pic.name(), "Intel 8259 PIC");
        assert_eq!(pic.device_type(), DeviceType::InterruptController);

        // Test init
        pic.init().await.unwrap();

        // Test reset
        pic.reset().await.unwrap();

        // Test shutdown
        pic.shutdown().await.unwrap();
    }

    #[test]
    fn timer_ticks_that_arrive_while_one_waits_are_handed_back() {
        let pic = Pic8259::new();
        pic.set_master_mask(0);
        // Three ticks before the guest takes the first.
        for _ in 0..3 {
            pic.raise_irq(0).unwrap();
        }
        let mut delivered = 0;
        while let Some(vector) = pic.get_pending_interrupt() {
            pic.acknowledge_interrupt(vector).unwrap();
            delivered += 1;
            // While it is in service nothing more is pending.
            assert_eq!(pic.get_pending_interrupt(), None);
            pic.write_master_command(0x20);
            assert!(delivered <= 3, "more ticks came back than were lost");
        }
        assert_eq!(delivered, 3, "each of the three ticks is delivered");
    }

    #[test]
    fn timer_ticks_are_not_banked_while_irq0_is_masked() {
        let pic = Pic8259::new();
        // Masked (the reset state): ticks come and go.
        for _ in 0..10 {
            pic.raise_irq(0).unwrap();
        }
        pic.set_master_mask(0);
        let vector = pic.get_pending_interrupt().expect("one request waits");
        pic.acknowledge_interrupt(vector).unwrap();
        pic.write_master_command(0x20);
        assert_eq!(pic.get_pending_interrupt(), None, "no burst on unmask");
    }

    #[test]
    fn other_lines_are_still_edge_triggered_and_coalesce() {
        let pic = Pic8259::new();
        pic.set_master_mask(0);
        pic.raise_irq(4).unwrap();
        pic.raise_irq(4).unwrap();
        let vector = pic.get_pending_interrupt().expect("pending");
        pic.acknowledge_interrupt(vector).unwrap();
        pic.write_master_command(0x20);
        assert_eq!(pic.get_pending_interrupt(), None, "only IRQ 0 is replayed");
    }
}
