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
use std::path::{Path, PathBuf};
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
use windows_sys::Win32::Storage::Vhd::{
    CreateVirtualDisk, GetVirtualDiskInformation, OpenVirtualDisk, ResizeVirtualDisk,
    CREATE_VIRTUAL_DISK_FLAG_NONE, CREATE_VIRTUAL_DISK_PARAMETERS,
    CREATE_VIRTUAL_DISK_PARAMETERS_0, CREATE_VIRTUAL_DISK_PARAMETERS_0_1,
    CREATE_VIRTUAL_DISK_VERSION_2, GET_VIRTUAL_DISK_INFO, GET_VIRTUAL_DISK_INFO_SIZE,
    OPEN_VIRTUAL_DISK_FLAG_NONE, OPEN_VIRTUAL_DISK_PARAMETERS, OPEN_VIRTUAL_DISK_VERSION_2,
    RESIZE_VIRTUAL_DISK_FLAG_NONE, RESIZE_VIRTUAL_DISK_PARAMETERS,
    RESIZE_VIRTUAL_DISK_PARAMETERS_0, RESIZE_VIRTUAL_DISK_PARAMETERS_0_0,
    RESIZE_VIRTUAL_DISK_VERSION_1, VIRTUAL_DISK_ACCESS_NONE, VIRTUAL_STORAGE_TYPE,
    VIRTUAL_STORAGE_TYPE_DEVICE_VHDX, VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
};
use windows_sys::Win32::System::HostComputeSystem::{
    HcsCloseComputeSystem, HcsCloseOperation, HcsCreateComputeSystem, HcsCreateOperation,
    HcsGrantVmAccess, HcsModifyComputeSystem, HcsRevokeVmAccess, HcsStartComputeSystem,
    HcsTerminateComputeSystem, HcsWaitForOperationResult, HCS_OPERATION, HCS_SYSTEM,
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

/// A folder of the host's, for the guest to mount by name.
#[derive(Debug, Clone)]
pub struct HcsShare {
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
}

/// How to start an [`HcsGuest`].
#[derive(Debug, Clone)]
pub struct HcsGuestConfig {
    /// An uncompressed Linux kernel with the Hyper-V drivers built in. WSL
    /// installs one: see [`wsl_kernel`].
    pub kernel: PathBuf,
    /// `None` boots from a disk: `cmdline` says which (`root=/dev/sda ...`).
    pub initrd: Option<PathBuf>,
    /// Added to the kernel's command line.
    pub cmdline: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disks: Vec<HcsDisk>,
    /// Folders the guest may mount. Windows serves them over a Hyper-V socket.
    pub shares: Vec<HcsShare>,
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

/// The disk image of the small Linux system WSL installs, if it is here. It is
/// one ext4 filesystem, and holds the `mkfs.ext4` Windows has none of.
#[must_use]
pub fn wsl_system_disk() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("ProgramFiles")?).join(r"WSL\system.vhd");
    path.is_file().then_some(path)
}

/// Make a new, empty `.vhdx` that reads as `bytes` long and takes up only
/// what is written to it.
///
/// # Errors
///
/// `path` exists already, or could not be made.
pub fn create_vhdx(path: &Path, bytes: u64) -> Result<()> {
    let kind = VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let parameters = CREATE_VIRTUAL_DISK_PARAMETERS {
        Version: CREATE_VIRTUAL_DISK_VERSION_2,
        Anonymous: CREATE_VIRTUAL_DISK_PARAMETERS_0 {
            Version2: CREATE_VIRTUAL_DISK_PARAMETERS_0_1 {
                MaximumSize: bytes,
                // ext4 scatters small writes: large blocks would allocate far
                // more than is stored.
                BlockSizeInBytes: 1 << 20,
                SectorSizeInBytes: 512,
                PhysicalSectorSizeInBytes: 4096,
                ..Default::default()
            },
        },
    };
    let mut handle = std::ptr::null_mut();
    // SAFETY: NUL-terminated path, parameters of the version they say, default
    // security, no OVERLAPPED, and a place for the handle.
    let code = unsafe {
        CreateVirtualDisk(
            &kind,
            wide(path).as_ptr(),
            VIRTUAL_DISK_ACCESS_NONE,
            std::ptr::null_mut(),
            CREATE_VIRTUAL_DISK_FLAG_NONE,
            0,
            &parameters,
            std::ptr::null(),
            &mut handle,
        )
    };
    if code != 0 {
        return Err(AgentError::Script(format!(
            "making the disk {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(code as i32)
        )));
    }
    // SAFETY: a new handle nothing else owns; closing it lets the VM open the
    // file.
    drop(unsafe { OwnedHandle::from_raw_handle(handle) });
    Ok(())
}

/// Make the disk at `path` at least `bytes` long, and say how long it is. It
/// is never made shorter, and what is on it stays; the new end reads as zeros
/// and takes no room until it is written.
///
/// # Errors
///
/// The disk is not one, is in use, or could not be made longer.
pub fn grow_vhdx(path: &Path, bytes: u64) -> Result<u64> {
    let said = |doing: &str, code: u32| {
        AgentError::Script(format!(
            "{doing} the disk {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(code as i32)
        ))
    };
    let kind = VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let parameters = OPEN_VIRTUAL_DISK_PARAMETERS {
        Version: OPEN_VIRTUAL_DISK_VERSION_2,
        ..Default::default()
    };
    let mut handle = std::ptr::null_mut();
    // SAFETY: NUL-terminated path, parameters of the version they say (all
    // zero: read and write), and a place for the handle.
    let code = unsafe {
        OpenVirtualDisk(
            &kind,
            wide(path).as_ptr(),
            VIRTUAL_DISK_ACCESS_NONE,
            OPEN_VIRTUAL_DISK_FLAG_NONE,
            &parameters,
            &mut handle,
        )
    };
    if code != 0 {
        return Err(said("opening", code));
    }
    // SAFETY: a new handle nothing else owns.
    let disk = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut info = GET_VIRTUAL_DISK_INFO {
        Version: GET_VIRTUAL_DISK_INFO_SIZE,
        ..Default::default()
    };
    let mut length = std::mem::size_of::<GET_VIRTUAL_DISK_INFO>() as u32;
    // SAFETY: an open disk, and a buffer of the length said.
    let code = unsafe {
        GetVirtualDiskInformation(
            disk.as_raw_handle(),
            &mut length,
            &mut info,
            std::ptr::null_mut(),
        )
    };
    if code != 0 {
        return Err(said("measuring", code));
    }
    // SAFETY: the size is what was asked for, so it is what was written.
    let now = unsafe { info.Anonymous.Size.VirtualSize };
    if now >= bytes {
        return Ok(now);
    }
    let parameters = RESIZE_VIRTUAL_DISK_PARAMETERS {
        Version: RESIZE_VIRTUAL_DISK_VERSION_1,
        Anonymous: RESIZE_VIRTUAL_DISK_PARAMETERS_0 {
            Version1: RESIZE_VIRTUAL_DISK_PARAMETERS_0_0 { NewSize: bytes },
        },
    };
    // SAFETY: an open disk, parameters of the version they say, and no
    // OVERLAPPED, so it is done when this returns.
    let code = unsafe {
        ResizeVirtualDisk(
            disk.as_raw_handle(),
            RESIZE_VIRTUAL_DISK_FLAG_NONE,
            &parameters,
            std::ptr::null(),
        )
    };
    if code != 0 {
        return Err(said("growing", code));
    }
    Ok(bytes)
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
    let mut boot = json!({ "KernelFilePath": config.kernel, "KernelCmdLine": cmdline });
    if let Some(initrd) = &config.initrd {
        boot["InitRdPath"] = json!(initrd);
    }
    json!({
        "Owner": "IronHypervisor",
        "SchemaVersion": { "Major": 2, "Minor": 1 },
        "ShouldTerminateOnLastHandleClosed": true,
        "VirtualMachine": {
            "StopOnReset": true,
            "Chipset": { "LinuxKernelDirect": boot },
            "ComputeTopology": {
                "Memory": { "SizeInMB": config.memory_mb, "AllowOvercommit": true },
                "Processor": { "Count": config.cpus },
            },
            "Devices": devices,
        },
    })
}

/// The request that shares a folder with a running VM.
fn share_request(share: &HcsShare) -> Value {
    const READ_ONLY: u32 = 1;
    // Linux modes, owners and links are kept beside each file, as WSL does.
    const LINUX_METADATA: u32 = 4;
    let flags = LINUX_METADATA | if share.read_only { READ_ONLY } else { 0 };
    json!({
        "ResourcePath": "VirtualMachine/Devices/Plan9/Shares",
        "RequestType": "Add",
        "Settings": {
            "Name": share.name,
            "AccessName": share.name,
            "Port": 564,
            "Flags": flags,
            "Path": share.path,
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
    /// The VM let go of its end: it is over.
    ended: AtomicBool,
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
            ended: AtomicBool::new(false),
        });
        let reader = Arc::clone(&console);
        std::thread::Builder::new()
            .name("hcs-console".into())
            .spawn(move || {
                if let Err(e) = reader.read_all() {
                    tracing::debug!("guest console ended: {e}");
                }
                reader.ended.store(true, Ordering::Release);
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
    /// What the VM's own account was let open, to be taken back.
    granted: Vec<PathBuf>,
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
            granted: Vec::new(),
        };
        guest.create(config, &pipe)?;
        Ok(guest)
    }

    fn create(&mut self, config: &HcsGuestConfig, pipe: &str) -> Result<()> {
        let id = wide(&self.name);
        let disks = config.disks.iter().map(|d| (&d.path, d.read_only));
        for (file, read_only) in config.initrd.iter().map(|i| (i, true)).chain(disks) {
            // SAFETY: two NUL-terminated strings.
            let code = unsafe { HcsGrantVmAccess(id.as_ptr(), wide(file).as_ptr()) };
            if code >= 0 {
                self.granted.push(file.clone());
            } else if !read_only {
                check(&format!("letting the VM open {}", file.display()), code, "")?;
            } else {
                // A file of Windows' own, whose permissions are not ours to
                // change, may be readable to every account already. If not,
                // the VM does not start, and that says so.
                tracing::debug!("not granting {}: 0x{code:08X}", file.display());
            }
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
        for share in &config.shares {
            self.modify(
                &format!("sharing {}", share.path.display()),
                &share_request(share),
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

    /// Whether the VM is still running. It stops by itself when its guest
    /// turns itself off, restarts, or panics.
    #[must_use]
    pub fn running(&self) -> bool {
        self.system.is_some() && !self.console.ended.load(Ordering::Acquire)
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
        let id = wide(&self.name);
        for file in &self.granted {
            // SAFETY: two NUL-terminated strings.
            let code = unsafe { HcsRevokeVmAccess(id.as_ptr(), wide(file).as_ptr()) };
            if code < 0 {
                tracing::debug!("revoking {}: 0x{code:08X}", file.display());
            }
        }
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
            initrd: Some(r"C:\i".into()),
            cmdline: "quiet".into(),
            cpus: 2,
            memory_mb: 1024,
            disks: Vec::new(),
            shares: Vec::new(),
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
    fn a_folder_is_shared_read_only_unless_it_may_be_written() {
        let mut share = HcsShare {
            name: "build".into(),
            path: r"E:\build".into(),
            read_only: true,
        };
        assert_eq!(share_request(&share)["Settings"]["Flags"], 5);
        share.read_only = false;
        let request = share_request(&share);
        assert_eq!(request["Settings"]["Flags"], 4);
        assert_eq!(request["Settings"]["Path"], r"E:\build");
    }

    #[test]
    fn a_vm_without_an_initrd_names_none() {
        let mut config = config();
        config.initrd = None;
        let vm = &document(&config, "p")["VirtualMachine"];
        assert!(vm["Chipset"]["LinuxKernelDirect"]
            .get("InitRdPath")
            .is_none());
    }

    #[test]
    fn a_new_disk_is_small_and_never_written_over() {
        let dir = std::env::temp_dir().join(format!("ih2-vhdx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("root.vhdx");
        create_vhdx(&path, 40 << 30).unwrap();
        let head = std::fs::read(&path).unwrap();
        assert!(head.starts_with(b"vhdxfile"));
        assert!(head.len() < 64 << 20, "{} bytes", head.len());
        assert!(create_vhdx(&path, 1 << 30).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), head);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_disk_grows_and_never_shrinks() {
        let dir = std::env::temp_dir().join(format!("ih2-vhdx-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("root.vhdx");
        create_vhdx(&path, 1 << 30).unwrap();
        assert_eq!(grow_vhdx(&path, 0).unwrap(), 1 << 30);
        assert_eq!(grow_vhdx(&path, 40 << 30).unwrap(), 40 << 30);
        // Asked again, and asked for less: it stays as long as it is.
        assert_eq!(grow_vhdx(&path, 40 << 30).unwrap(), 40 << 30);
        assert_eq!(grow_vhdx(&path, 2 << 30).unwrap(), 40 << 30);
        assert!(std::fs::metadata(&path).unwrap().len() < 64 << 20);
        let other = dir.join("not-a-disk.vhdx");
        std::fs::write(&other, b"text").unwrap();
        assert!(grow_vhdx(&other, 1 << 30).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"text");
        assert!(grow_vhdx(&dir.join("absent.vhdx"), 1 << 30).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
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
