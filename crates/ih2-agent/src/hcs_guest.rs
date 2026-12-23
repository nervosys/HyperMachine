//! A Linux VM run by Windows itself, through the Host Compute Service (HCS).
//!
//! The virtual machine monitor here is Windows' (`vmwp.exe`), not this
//! project's: what this module does is describe a VM, start it, and reach
//! `ih2-guest-agentd` in it over a Hyper-V socket, which is `AF_VSOCK` to the
//! guest. It is there for what the WHPX backend cannot do, a guest with a
//! GPU above all.
//!
//! # Permission
//!
//! HCS answers only administrators and members of the *Hyper-V
//! Administrators* group. Anyone else is refused with
//! [`ACCESS_DENIED`], which [`HcsGuest::start`] explains.
//!
//! # A GPU
//!
//! [`HcsGuestConfig::gpu`] shares **every** GPU of the host with the guest
//! (GPU paravirtualisation, as WSL does), which then talks to the host's
//! graphics kernel. That is a much larger surface than a VM otherwise has, so
//! it is off unless asked for, and is not for code that is not trusted.
//!
//! # Lifetime
//!
//! The VM ends with its [`HcsGuest`], or with this process: Windows is told
//! to terminate it when its last handle closes.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Value};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::HostComputeSystem::{
    HcsCloseComputeSystem, HcsCloseOperation, HcsCreateComputeSystem, HcsCreateOperation,
    HcsGrantVmAccess, HcsModifyComputeSystem, HcsStartComputeSystem, HcsTerminateComputeSystem,
    HcsWaitForOperationResult, HCS_OPERATION, HCS_SYSTEM,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::{AgentError, Result};

/// What HCS answers a caller that is neither an administrator nor in the
/// Hyper-V Administrators group.
pub const ACCESS_DENIED: i32 = 0x8037_011B_u32 as i32;

/// The most of the guest's console kept.
const CONSOLE_BYTES: usize = 1 << 20;

/// How long one HCS operation may take.
const OPERATION_MS: u32 = 60_000;

/// Who may use the VM's console pipe and sockets: the system, administrators,
/// Hyper-V administrators, and (for the pipe) the VM's own worker process.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;S-1-5-32-578)(A;;GA;;;S-1-5-83-0)";
const SOCKET_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;S-1-5-32-578)";

/// A disk image attached to the guest.
#[derive(Debug, Clone)]
pub struct HcsDisk {
    /// A `.vhd` or `.vhdx`. It becomes `/dev/sda`, `/dev/sdb`, ... in order.
    pub path: PathBuf,
    pub read_only: bool,
}

/// How to start an [`HcsGuest`].
#[derive(Debug, Clone)]
pub struct HcsGuestConfig {
    /// An uncompressed Linux kernel with the Hyper-V drivers built in. WSL
    /// installs one: see [`wsl_kernel`].
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    /// Added to the kernel's command line.
    pub cmdline: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disks: Vec<HcsDisk>,
    /// Share the host's GPUs with the guest. See the module's documentation.
    pub gpu: bool,
}

/// The kernel WSL installs, if it is here. It has the Hyper-V socket, disk
/// and GPU (`dxgkrnl`) drivers built in.
#[must_use]
pub fn wsl_kernel() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("ProgramFiles")?).join(r"WSL\tools\kernel");
    path.is_file().then_some(path)
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn last_error(what: &str) -> AgentError {
    AgentError::Script(format!("{what}: {}", std::io::Error::last_os_error()))
}

/// Whether HCS accepted `code`, or why not.
fn check(what: &str, code: i32, detail: &str) -> Result<()> {
    if code >= 0 {
        return Ok(());
    }
    if code == ACCESS_DENIED {
        return Err(AgentError::Script(format!(
            "{what}: Windows refused access to its virtual machine service (0x{code:08X}). Run \
             as an administrator, or add this account to the \"Hyper-V Administrators\" group \
             and sign in to Windows again"
        )));
    }
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Err(AgentError::Script(format!(
        "{what} failed with 0x{code:08X}{detail}"
    )))
}

/// The VM's description, in HCS's schema 2.
fn document(config: &HcsGuestConfig, pipe: &str) -> Value {
    let mut cmdline = "console=ttyS0,115200 panic=-1".to_string();
    if !config.cmdline.is_empty() {
        cmdline.push(' ');
        cmdline.push_str(&config.cmdline);
    }
    let mut devices = json!({
        "ComPorts": { "0": { "NamedPipe": pipe } },
        "HvSocket": { "HvSocketConfig": {
            "DefaultBindSecurityDescriptor": SOCKET_SDDL,
            "DefaultConnectSecurityDescriptor": SOCKET_SDDL,
        } },
        "Plan9": {},
    });
    if !config.disks.is_empty() {
        let attachments: serde_json::Map<String, Value> = config
            .disks
            .iter()
            .enumerate()
            .map(|(lun, disk)| {
                (
                    lun.to_string(),
                    json!({
                        "Type": "VirtualDisk",
                        "Path": disk.path,
                        "ReadOnly": disk.read_only,
                    }),
                )
            })
            .collect();
        devices["Scsi"] = json!({ "disks": { "Attachments": attachments } });
    }
    json!({
        "Owner": "IronHypervisor",
        "SchemaVersion": { "Major": 2, "Minor": 1 },
        "ShouldTerminateOnLastHandleClosed": true,
        "VirtualMachine": {
            "StopOnReset": true,
            "Chipset": { "LinuxKernelDirect": {
                "KernelFilePath": config.kernel,
                "InitRdPath": config.initrd,
                "KernelCmdLine": cmdline,
            } },
            "ComputeTopology": {
                "Memory": { "SizeInMB": config.memory_mb, "AllowOvercommit": true },
                "Processor": { "Count": config.cpus },
            },
            "Devices": devices,
        },
    })
}

/// An HCS operation, closed when done with.
struct Operation(HCS_OPERATION);

impl Operation {
    fn new() -> Result<Self> {
        // SAFETY: no context and no callback; the result is polled for.
        let operation = unsafe { HcsCreateOperation(std::ptr::null(), None) };
        if operation.is_null() {
            return Err(last_error("creating an HCS operation"));
        }
        Ok(Self(operation))
    }

    /// Wait for what was started with this operation, `started` being what
    /// starting it returned.
    fn finish(&self, what: &str, started: i32) -> Result<()> {
        if started < 0 {
            return check(what, started, "");
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: the operation is open, and `text` takes one string.
        let code = unsafe { HcsWaitForOperationResult(self.0, OPERATION_MS, &mut text) };
        let mut detail = String::new();
        if !text.is_null() {
            // SAFETY: HCS wrote a NUL-terminated string that LocalFree frees.
            unsafe {
                let length = (0..).take_while(|&i| *text.add(i) != 0).count();
                detail = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
                LocalFree(text.cast());
            }
        }
        check(what, code, &detail)
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        // SAFETY: created in `new`, closed once.
        unsafe { HcsCloseOperation(self.0) };
    }
}

/// The handle to a VM. Closing it ends the VM.
struct System(HCS_SYSTEM);

// SAFETY: HCS's functions may be called from any thread.
unsafe impl Send for System {}
// SAFETY: as above; HCS serialises operations on one system.
unsafe impl Sync for System {}

impl Drop for System {
    fn drop(&mut self) {
        // SAFETY: a handle HCS returned, closed once.
        unsafe { HcsCloseComputeSystem(self.0) };
    }
}

/// What the guest printed, and the pipe it is typed at through.
struct Console {
    pipe: OwnedHandle,
    stop: OwnedHandle,
    text: Mutex<VecDeque<u8>>,
    connected: AtomicBool,
}

fn event() -> Result<OwnedHandle> {
    // SAFETY: an unnamed manual-reset event with default security.
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if handle.is_null() {
        return Err(last_error("creating an event"));
    }
    // SAFETY: a new handle nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

impl Console {
    /// Make the pipe the VM connects its serial port to.
    fn listen(name: &str) -> Result<Arc<Self>> {
        let sddl = wide(PIPE_SDDL);
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string, and a place for the descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_error("the console pipe's permissions"));
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: a NUL-terminated name and attributes that outlive the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                wide(name).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                &attributes,
            )
        };
        let failed = (pipe == INVALID_HANDLE_VALUE).then(|| last_error("the console pipe"));
        // SAFETY: allocated by the conversion above, freed once.
        unsafe { LocalFree(descriptor) };
        if let Some(error) = failed {
            return Err(error);
        }
        let console = Arc::new(Self {
            // SAFETY: a new handle nothing else owns.
            pipe: unsafe { OwnedHandle::from_raw_handle(pipe) },
            stop: event()?,
            text: Mutex::new(VecDeque::new()),
            connected: AtomicBool::new(false),
        });
        let reader = Arc::clone(&console);
        std::thread::Builder::new()
            .name("hcs-console".into())
            .spawn(move || {
                if let Err(e) = reader.read_all() {
                    tracing::debug!("guest console ended: {e}");
                }
            })
            .map_err(|e| AgentError::Script(format!("the console reader: {e}")))?;
        Ok(console)
    }

    /// Run one overlapped call to its end. `None`: told to stop instead.
    fn wait(
        &self,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
    ) -> std::result::Result<Option<u32>, std::io::Error> {
        let done = event().map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut overlapped = OVERLAPPED {
            hEvent: done.as_raw_handle(),
            ..OVERLAPPED::default()
        };
        let pipe = self.pipe.as_raw_handle();
        if start(&mut overlapped) == 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_PIPE_CONNECTED) => return Ok(Some(0)),
                Some(ERROR_IO_PENDING) => {}
                _ => return Err(error),
            }
        }
        let handles = [done.as_raw_handle(), self.stop.as_raw_handle()];
        // SAFETY: two open handles.
        let which = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        let mut moved = 0;
        if which != WAIT_OBJECT_0 {
            // The call still owns `overlapped` and its buffer: cancel it and
            // wait for that before either goes.
            // SAFETY: the pending call on this pipe with this OVERLAPPED.
            unsafe {
                CancelIoEx(pipe, &overlapped);
                GetOverlappedResult(pipe, &overlapped, &mut moved, 1);
            }
            return Ok(None);
        }
        // SAFETY: the finished call on this pipe with this OVERLAPPED.
        if unsafe { GetOverlappedResult(pipe, &overlapped, &mut moved, 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some(moved))
    }

    fn read_all(&self) -> std::io::Result<()> {
        let pipe = self.pipe.as_raw_handle();
        // SAFETY: `wait` keeps the OVERLAPPED until the call is over.
        if self
            .wait(|o| unsafe { ConnectNamedPipe(pipe, o) })?
            .is_none()
        {
            return Ok(());
        }
        self.connected.store(true, Ordering::Release);
        let mut chunk = [0u8; 4096];
        loop {
            let (at, room) = (chunk.as_mut_ptr(), chunk.len() as u32);
            // SAFETY: as above, and for the buffer too.
            let read =
                self.wait(|o| unsafe { ReadFile(pipe, at, room, std::ptr::null_mut(), o) })?;
            let Some(read) = read else { return Ok(()) };
            // A read of nothing is a write of nothing, not the end.
            let mut text = self.text.lock();
            text.extend(&chunk[..read as usize]);
            let over = text.len().saturating_sub(CONSOLE_BYTES);
            text.drain(..over);
        }
    }

    fn write(&self, mut bytes: &[u8]) -> Result<()> {
        if !self.connected.load(Ordering::Acquire) {
            return Err(AgentError::Script(
                "the guest's console is not connected yet".into(),
            ));
        }
        let pipe = self.pipe.as_raw_handle();
        while !bytes.is_empty() {
            let (at, length) = (bytes.as_ptr(), bytes.len().min(4096) as u32);
            // SAFETY: `wait` keeps the OVERLAPPED until the call is over, and
            // `bytes` outlives it.
            let wrote = self
                .wait(|o| unsafe { WriteFile(pipe, at, length, std::ptr::null_mut(), o) })
                .map_err(|e| AgentError::Script(format!("the guest's console: {e}")))?;
            let Some(wrote) = wrote else {
                return Err(AgentError::Script("the guest has stopped".into()));
            };
            bytes = &bytes[wrote as usize..];
        }
        Ok(())
    }

    fn close(&self) {
        // SAFETY: an open event handle.
        unsafe { SetEvent(self.stop.as_raw_handle()) };
    }
}

/// A running Linux VM in Windows' own hypervisor stack.
pub struct HcsGuest {
    // Ended before the console it writes to.
    system: Option<System>,
    console: Arc<Console>,
    id: GUID,
    name: String,
}

impl HcsGuest {
    /// Start a VM. It is running when this returns; its agent may not be
    /// answering yet.
    ///
    /// Every disk, and the initrd, is made readable (and a writable disk
    /// writable) to this VM's own account.
    ///
    /// # Errors
    ///
    /// The VM was not created or started: above all, that this process may
    /// not use HCS (see the module's documentation).
    pub fn start(config: &HcsGuestConfig) -> Result<Self> {
        let raw: [u8; 16] = rand::random();
        let id = GUID {
            data1: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            data2: u16::from_le_bytes([raw[4], raw[5]]),
            data3: (u16::from_le_bytes([raw[6], raw[7]]) & 0x0fff) | 0x4000,
            data4: [
                (raw[8] & 0x3f) | 0x80,
                raw[9],
                raw[10],
                raw[11],
                raw[12],
                raw[13],
                raw[14],
                raw[15],
            ],
        };
        let name = guid_text(&id);
        let pipe = format!(r"\\.\pipe\ih2-console-{name}");
        let console = Console::listen(&pipe)?;
        // From here on, dropping the guest undoes whatever was done.
        let mut guest = Self {
            system: None,
            console,
            id,
            name,
        };
        guest.create(config, &pipe)?;
        Ok(guest)
    }

    fn create(&mut self, config: &HcsGuestConfig, pipe: &str) -> Result<()> {
        let id = wide(&self.name);
        let files = config.disks.iter().map(|disk| &disk.path);
        for file in std::iter::once(&config.initrd).chain(files) {
            // SAFETY: two NUL-terminated strings.
            let code = unsafe { HcsGrantVmAccess(id.as_ptr(), wide(file).as_ptr()) };
            check(&format!("letting the VM open {}", file.display()), code, "")?;
        }

        let text = wide(document(config, pipe).to_string());
        let operation = Operation::new()?;
        let mut system: HCS_SYSTEM = std::ptr::null_mut();
        // SAFETY: NUL-terminated strings, an open operation, default
        // security, and a place for the handle.
        let started = unsafe {
            HcsCreateComputeSystem(
                id.as_ptr(),
                text.as_ptr(),
                operation.0,
                std::ptr::null(),
                &mut system,
            )
        };
        if !system.is_null() {
            self.system = Some(System(system));
        }
        operation.finish("creating the VM", started)?;

        let operation = Operation::new()?;
        // SAFETY: an open system and operation, and no options.
        let started = unsafe { HcsStartComputeSystem(system, operation.0, std::ptr::null()) };
        operation.finish("starting the VM", started)?;

        if config.gpu {
            self.modify(
                "sharing the GPUs",
                &json!({
                    "ResourcePath": "VirtualMachine/ComputeTopology/Gpu",
                    "RequestType": "Update",
                    "Settings": { "AssignmentMode": "Mirror", "AllowVendorExtension": true },
                }),
            )?;
        }
        Ok(())
    }

    fn modify(&self, what: &str, request: &Value) -> Result<()> {
        let Some(system) = &self.system else {
            return Err(AgentError::Script(format!("{what}: the VM has stopped")));
        };
        let request = wide(request.to_string());
        let operation = Operation::new()?;
        // SAFETY: an open system and operation, a NUL-terminated string, and
        // no identity.
        let started = unsafe {
            HcsModifyComputeSystem(
                system.0,
                operation.0,
                request.as_ptr(),
                std::ptr::null_mut(),
            )
        };
        operation.finish(what, started)
    }

    /// The VM's id: its address for Hyper-V sockets.
    #[must_use]
    pub fn id(&self) -> GUID {
        self.id
    }

    /// The VM's id as text, as `hcsdiag list` shows it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The end of what the guest printed on its serial console.
    #[must_use]
    pub fn console_text(&self) -> String {
        let bytes: Vec<u8> = self.console.text.lock().iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Type at the guest's serial console.
    ///
    /// # Errors
    ///
    /// The console is not connected, or the guest stopped.
    pub fn write_console(&self, bytes: &[u8]) -> Result<()> {
        self.console.write(bytes)
    }

    /// End the VM now, as pulling its plug would.
    ///
    /// # Errors
    ///
    /// HCS refused. The VM still ends when this is dropped.
    pub fn stop(mut self) -> Result<()> {
        let Some(system) = self.system.take() else {
            return Ok(());
        };
        let operation = Operation::new()?;
        // SAFETY: an open system and operation, and no options.
        let started = unsafe { HcsTerminateComputeSystem(system.0, operation.0, std::ptr::null()) };
        operation.finish("stopping the VM", started)
    }
}

impl Drop for HcsGuest {
    fn drop(&mut self) {
        drop(self.system.take());
        self.console.close();
    }
}

fn guid_text(id: &GUID) -> String {
    let d = id.data4;
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        id.data1, id.data2, id.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HcsGuestConfig {
        HcsGuestConfig {
            kernel: r"C:\k".into(),
            initrd: r"C:\i".into(),
            cmdline: "quiet".into(),
            cpus: 2,
            memory_mb: 1024,
            disks: Vec::new(),
            gpu: false,
        }
    }

    #[test]
    fn the_description_carries_what_was_asked_for() {
        let mut config = config();
        config.disks = vec![
            HcsDisk {
                path: r"E:\root.vhdx".into(),
                read_only: false,
            },
            HcsDisk {
                path: r"E:\tools.vhd".into(),
                read_only: true,
            },
        ];
        let vm = &document(&config, r"\\.\pipe\p")["VirtualMachine"];
        assert_eq!(vm["ComputeTopology"]["Processor"]["Count"], 2);
        assert_eq!(vm["ComputeTopology"]["Memory"]["SizeInMB"], 1024);
        assert_eq!(
            vm["Chipset"]["LinuxKernelDirect"]["KernelCmdLine"],
            "console=ttyS0,115200 panic=-1 quiet"
        );
        let disks = &vm["Devices"]["Scsi"]["disks"]["Attachments"];
        assert_eq!(disks["0"]["Path"], r"E:\root.vhdx");
        assert_eq!(disks["0"]["ReadOnly"], false);
        assert_eq!(disks["1"]["ReadOnly"], true);
    }

    #[test]
    fn a_vm_ends_with_its_owner_and_has_no_gpu_in_its_description() {
        let document = document(&config(), "p");
        assert_eq!(document["ShouldTerminateOnLastHandleClosed"], true);
        assert!(!document.to_string().contains("Gpu"));
        assert!(document["VirtualMachine"]["Devices"].get("Scsi").is_none());
    }

    #[test]
    fn a_refusal_says_what_to_do_about_it() {
        let refused = check("creating the VM", ACCESS_DENIED, "")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("Hyper-V Administrators"), "{refused}");
        let other = check("creating the VM", -1, "why").unwrap_err().to_string();
        assert!(other.contains("0xFFFFFFFF: why"), "{other}");
        assert!(check("x", 0, "").is_ok());
    }

    #[test]
    fn a_console_reads_past_an_empty_write_and_closes() {
        use std::io::Write;
        let name = format!(r"\\.\pipe\ih2-console-test-{}", std::process::id());
        // The pipe's permissions leave out an ordinary account, which then
        // cannot open the client end.
        let console = Console::listen(&name).unwrap();
        assert!(console.write(b"x").is_err());
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
        {
            Ok(mut guest) => {
                guest.write_all(b"one ").unwrap();
                let _ = guest.write(b"");
                guest.write_all(b"two").unwrap();
                let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while console.text.lock().len() < 7 && std::time::Instant::now() < until {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                let text: Vec<u8> = console.text.lock().iter().copied().collect();
                assert_eq!(text, b"one two");
            }
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied),
        }
        console.close();
    }
}
