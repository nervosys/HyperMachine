//! The protocol between the host and an agent running inside a guest.
//!
//! # Why this crate exists separately
//!
//! Both ends of this conversation have to agree on the bytes, and the two ends
//! are built for different machines: the host half is linked into
//! [`ih2-agent`](../ih2_agent/index.html) on whatever the host is, and the
//! guest half is a Linux binary that ships inside the VM image. Defining the
//! frames in one crate that both depend on is what keeps a change to the
//! request type from silently meaning two different things.
//!
//! The library half builds anywhere. Only the binary needs `AF_VSOCK`, and it
//! is Linux-only.
//!
//! # Framing
//!
//! A four-byte little-endian length followed by that many bytes of JSON. A
//! stream socket gives no message boundaries, so the length has to be on the
//! wire; JSON because a request is small, rare, and worth being able to read
//! in a packet dump.
//!
//! ```text
//! len u32 | { "id": 1, "op": {...} }
//! ```
//!
//! # What this protocol deliberately does not do
//!
//! There is no streaming: a command runs to completion and its output comes
//! back in one response. That is the right shape for "run this and tell me
//! what happened" and the wrong one for an interactive shell, and pretending
//! otherwise is how `execute_script` came to be described as something it was
//! not. A follow-on protocol version can add streaming; this one says plainly
//! that it has none.

pub mod datagram;
pub mod exec_stream;
pub mod hook_shield;
pub mod syscall_shield;

pub use hook_shield::{GuestHookHit, GuestHookRule, HOOK_HIT_LIMIT, MAX_HOOK_RULES};
pub use syscall_shield::{
    GuestArgMatch, GuestArgOp, GuestHit, GuestSyscallAction, GuestSyscallRule, HIT_RING,
    MAX_SYSCALL_RULES,
};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Port the guest agent listens on.
///
/// Above 1023, so the agent does not need to be root to bind it.
pub const GUEST_AGENT_PORT: u32 = 1024;

/// The variable that makes the agent listen on a Unix socket, at the path
/// it holds, rather than on vsock: a sandbox of namespaces, with no VM.
/// There, as PID 1, the agent forks: PID 1 only reaps orphans and passes
/// stop signals on, and its child is the agent.
pub const AGENT_UNIX_ENV: &str = "IH2_AGENT_UNIX";

/// The variable that caps, in bytes, how large a file the agent and every
/// program it starts may write (`RLIMIT_FSIZE`, soft and hard). A write past
/// it fails with `EFBIG`: the agent ignores `SIGXFSZ`, and what it starts
/// inherits that, so the write fails rather than killing the writer. Read
/// once at startup, before anything runs, and taken out of the environment.
/// A value that is not a positive number stops the agent.
pub const AGENT_MAX_FILE_BYTES_ENV: &str = "IH2_AGENT_MAX_FILE_BYTES";

/// Largest frame either side will send or accept, in bytes.
///
/// Output from a command is guest-controlled, so the ceiling exists on both
/// ends: the agent truncates what it sends, and the host refuses what it did
/// not expect. A guest that says "my reply is 4 GiB long" must not be able to
/// make the host allocate it.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// What the agent writes on a [`Operation::Listen`] connection when a guest
/// program has connected, before the program's bytes.
pub const REVERSE_ACCEPTED: u8 = b'+';

/// Bytes of captured output the agent returns per stream before truncating.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Protocol version, sent in every request and checked by the agent.
///
/// A guest image outlives the host that built it. Without this, an old agent
/// meeting a new host fails by misreading a field rather than by saying so.
pub const PROTOCOL_VERSION: u32 = 3;

/// A request from the host to the guest agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    /// Correlates a response with its request.
    pub id: u64,
    /// Protocol version the host is speaking.
    pub version: u32,
    /// What to do.
    pub op: Operation,
}

/// What the host is asking for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    /// Confirm the agent is alive and report what it is.
    Ping,
    /// Run a program and return what it printed.
    ///
    /// `program` is executed directly, not through a shell: there is no shell
    /// parsing here, so `ls > out` redirects nothing. A caller that wants a
    /// shell asks for one by name, and does so knowingly.
    Exec {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        /// Working directory, or the agent's own if absent.
        #[serde(default)]
        cwd: Option<String>,
        /// Bytes to write to the program's standard input.
        #[serde(default)]
        stdin: Option<String>,
        /// How long the agent will wait before killing the program.
        timeout_ms: u64,
        /// Run it as this user, by name or number. Root if absent: a plain
        /// exec does not take the template's user, as the host's own
        /// commands need to be root's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },

    /// Start a program and leave it running.
    ///
    /// The difference from [`Operation::Exec`] is the whole reason this exists:
    /// `Exec` runs a program to completion and answers with everything it
    /// printed, so there is no moment at which the host holds a *running*
    /// process. Anything that needs one -- sending it input, signalling it,
    /// watching its output arrive -- cannot be built on that shape.
    ///
    /// Answers [`OpResult::Started`] with the guest pid, which every operation
    /// below takes.
    Start {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        /// Added to the environment the agent itself has, not replacing it.
        ///
        /// A program inherits `PATH` and the rest either way, because a
        /// program started with an empty environment cannot find `sh`; these
        /// are the variables the caller wants on top. Sorted, so two identical
        /// requests encode identically.
        #[serde(default)]
        envs: BTreeMap<String, String>,
        /// Give the program a pseudo-terminal of this size instead of pipes.
        ///
        /// Which changes what the program *is*, not just how it is watched: it
        /// gets a controlling terminal, so it line-buffers rather than
        /// block-buffers, draws prompts, honours Ctrl-C as a signal, and
        /// answers `isatty`. A shell handed pipes behaves like a script
        /// interpreter; handed a pty it behaves like a shell.
        ///
        /// Its stdout and stderr are the same stream afterwards, because a
        /// terminal has one. [`OpResult::Output`] says `pty` so a caller knows
        /// that empty `stderr` means merged, not silent.
        #[serde(default)]
        pty: Option<PtySize>,
        /// Who runs it: a user in the guest's `/etc/passwd`, by name or
        /// number. `None` is the template's user ([`TemplateDefaults::user`]),
        /// or root for a template that names none -- as envd runs a command
        /// that names no user as the template's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },

    /// Collect whatever a started program has printed since the last poll, and
    /// say whether it is still running.
    ///
    /// Draining rather than accumulating: each poll returns only what is new,
    /// so a caller streaming output does not re-send what it already has, and
    /// the agent's buffer does not grow without bound for a chatty process.
    Poll { pid: u32 },

    /// Write to a started program's standard input.
    ///
    /// `close` sends EOF afterwards, which is the only way a program waiting on
    /// end-of-input ever finishes.
    WriteStdin {
        pid: u32,
        data: String,
        #[serde(default)]
        close: bool,
    },

    /// Send a signal to a started program.
    Signal { pid: u32, signal: i32 },

    /// Tell a program's terminal it is a different size.
    ///
    /// Only meaningful for one started with a `pty`. A full-screen program
    /// redraws when it hears this, and never learns otherwise -- there is
    /// nothing else in the protocol that would tell it.
    ResizePty { pid: u32, size: PtySize },

    /// Bring a guest restored from a snapshot back in step with the world:
    /// set its wall clock, and reseed its random number generator.
    ///
    /// The reseed is the one that matters. Every guest restored from one
    /// snapshot resumes with the same kernel RNG state, and Linux only
    /// reseeds on its own every minute or so -- until then, two sandboxes
    /// from one template draw the same "random" TLS keys, UUIDs and ASLR
    /// offsets. Writing to `/dev/urandom` mixes bytes in without forcing a
    /// reseed; this credits them (`RNDADDENTROPY`) and forces one
    /// (`RNDRESEEDCRNG`), so the next read is already distinct.
    ///
    /// Answered with [`OpResult::Acknowledged`].
    Restored {
        /// The host's time, in nanoseconds since the Unix epoch.
        unix_time_ns: u64,
        /// Fresh randomness from the host, unique to this guest.
        entropy: Vec<u8>,
    },

    /// Write bytes to a file, creating it and its parent directories.
    ///
    /// A large file goes as several of these, the first truncating and the
    /// rest appending: one frame holds [`FILE_CHUNK`] bytes of it.
    ///
    /// Answered with [`OpResult::Acknowledged`].
    WriteFile {
        path: String,
        /// The bytes, base64 (standard alphabet, padded).
        data: String,
        /// Append rather than replace.
        #[serde(default)]
        append: bool,
        /// Who owns the file, and the directories made for it: a user by
        /// name or number, or [`TEMPLATE_USER`] for the template's user. `None`
        /// leaves them root's, as the host's own writes are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
    },

    /// Read up to `length` bytes of a file from `offset`.
    ///
    /// Answered with [`OpResult::FileData`].
    ReadFile {
        path: String,
        offset: u64,
        length: u64,
    },

    /// Mount a volume at `path`, served by the host over *this connection*.
    ///
    /// Answered with [`OpResult::Acknowledged`] once `path` is ready -- a
    /// directory, anything mounted there before detached -- and then the
    /// connection stops being this protocol's: the agent hands its socket
    /// to the kernel as a 9P2000.L mount (`trans=fd`), and every byte after
    /// the answer is 9P, served by the host. The host learns whether the
    /// mount took from that: a mount that failed closes the connection
    /// without a `Tattach`.
    MountVolume { path: String },

    /// Carry *this connection* to a TCP port inside the guest: the agent
    /// connects to `127.0.0.1:port` (or `[::1]:port`), answers
    /// [`OpResult::Acknowledged`], and from then on copies bytes both ways
    /// between the two until either closes -- a sandbox's web server,
    /// reached from the host with no network interface involved. Answered
    /// with [`OpResult::Failed`] if nothing listens there.
    Forward { port: u16 },

    /// Listen on the guest's TCP `127.0.0.1:port` for one connection, and
    /// carry it over *this connection*: a port of the host's caller, reached
    /// from inside the guest. Answered with [`OpResult::Acknowledged`] once
    /// listening; then, when a guest program connects, the agent writes the
    /// one byte [`REVERSE_ACCEPTED`] and from then on copies bytes both ways.
    /// Every such connection for a port shares one listener, which stays open
    /// while any waits and a few seconds after. The host hanging up first
    /// ends the wait. [`OpResult::Failed`] if the port cannot be listened on.
    Listen { port: u16 },

    /// Give the guest a network interface, `eth0`, and carry its Ethernet
    /// frames over this connection both ways, each after its length (32-bit,
    /// big-endian). For a guest with no network device of its own; the host
    /// decides what the frames reach. The interface lasts as long as the
    /// connection, and a new one replaces it.
    Network(NetworkConfig),

    /// Mount a folder the host shares, by the name it shares it under, at
    /// `path`. The guest connects to the host's 9P server itself, over a
    /// Hyper-V socket, so this works only where Windows runs the VM.
    MountShare {
        name: String,
        path: String,
        read_only: bool,
    },

    /// Carry length-prefixed datagrams to IPv4 loopback UDP `port`.
    /// Acknowledgement confirms socket setup, not a listening peer.
    /// Framing is defined by [`datagram`]; host inactivity ends the session.
    ForwardUdp { port: u16 },

    /// Carry the same bounded datagrams to IPv6 loopback UDP `port`.
    /// Requires IPv6 support in the guest; never falls back to IPv4.
    ForwardUdp6 { port: u16 },

    /// Run a program with its standard streams carried over *this
    /// connection* as raw bytes: answered with [`OpResult::Acknowledged`]
    /// once it runs, or [`OpResult::Failed`] if it could not be started, and
    /// from then on the connection carries [`exec_stream`] frames.
    ///
    /// `program` is executed directly, as for [`Operation::Exec`]; the
    /// environment, directory and user are as for [`Operation::Start`]. The
    /// host hanging up before the program ends kills it and its process
    /// group, and everything it started where the guest has cgroups (v2)
    /// mounted at `/sys/fs/cgroup`. What it left running when it ended by
    /// itself is left alone.
    ///
    /// An agent from before this operation existed drops the connection
    /// instead of answering.
    ExecStream {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        envs: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },

    /// What the guest is using, as it sees it: CPU time, memory, and its
    /// root filesystem. Answered with [`OpResult::Stats`] -- one round trip,
    /// for a host sampling every sandbox every few seconds.
    Stats,

    /// List a directory without a shell: one [`DirEntry`] per name in it,
    /// each as `lstat` sees it (a symlink is reported as a symlink, never
    /// followed). Not recursive; `.` and `..` are omitted.
    ///
    /// `limit` caps the entries returned (`0` means [`MAX_DIR_ENTRIES`], and
    /// nothing above that is honoured); the answer is also bounded by
    /// [`MAX_DIR_REPLY_BYTES`], and says `truncated` when either cut it short.
    /// The entries returned are sorted by name.
    ///
    /// Answered with [`OpResult::DirEntries`]. An agent from before this
    /// operation existed drops the connection instead of answering.
    ListDir {
        path: String,
        #[serde(default)]
        limit: u32,
    },

    /// `stat` one path (`lstat` unless `follow`).
    ///
    /// Answered with [`OpResult::FileStat`], whose `name` is `path` as given;
    /// a missing path is [`OpResult::Failed`] with the OS's reason.
    Stat {
        path: String,
        #[serde(default)]
        follow: bool,
    },

    /// Make a directory (`mkdir`, or `mkdir -p` with `parents`).
    ///
    /// Without `parents`, an existing path is an error and a missing parent
    /// is too. With it, an existing directory is success and untouched.
    /// `owner` (as for [`Operation::WriteFile`]: a user by name or number, or
    /// [`TEMPLATE_USER`]) and `mode` (permission bits, `0o7777` at most, applied
    /// exactly, not through the umask) are given to every directory this call
    /// created, and only those.
    ///
    /// Answered with [`OpResult::Acknowledged`].
    MakeDir {
        path: String,
        #[serde(default)]
        parents: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },

    /// Delete a file, symlink or directory (`rm`, or `rm -r` with
    /// `recursive`). A symlink is removed itself and never followed, at the
    /// top or inside a tree. An empty path and `/` (however spelled, and any
    /// path ending in `.` or `..`) are refused. A missing path is an error
    /// unless `missing_ok`. A directory needs `recursive` unless empty.
    ///
    /// Answered with [`OpResult::Acknowledged`].
    Remove {
        path: String,
        #[serde(default)]
        recursive: bool,
        #[serde(default)]
        missing_ok: bool,
    },

    /// `chown` and `chmod`: `owner` as for [`Operation::MakeDir`] (an
    /// explicit root is applied), `mode` permission bits (`0o7777` at most).
    /// A symlink has its own owner changed (`lchown`) and its mode left
    /// alone, since a link has none. `recursive` walks a directory's tree
    /// without following any symlink. At least one of the two is required.
    ///
    /// Answered with [`OpResult::Acknowledged`].
    SetAttr {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default)]
        recursive: bool,
    },

    /// Read a symlink's target without following it (`readlink`).
    ///
    /// Answered with [`OpResult::LinkTarget`]. A path that is not a symlink,
    /// or whose target is not valid UTF-8 (refused rather than converted
    /// lossily, which would hand back a different path), is
    /// [`OpResult::Failed`]. An agent from before this operation existed
    /// drops the connection instead of answering.
    ReadLink { path: String },

    /// Create a symlink at `path` pointing at `target`, verbatim (`ln -s`).
    ///
    /// Never follows: if anything exists at `path`, even a dangling symlink,
    /// it fails. The parent directory must already exist. `owner` (as for
    /// [`Operation::MakeDir`]) owns the link itself (`lchown`).
    ///
    /// Answered with [`OpResult::Acknowledged`].
    MakeSymlink {
        target: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
    },

    /// Send a named signal to any process in the guest by pid.
    ///
    /// Unlike [`Operation::Signal`], which reaches only a program this agent
    /// started and takes a raw number, this reaches any pid -- so it takes
    /// only the names in [`SignalName`], and refuses pid 1, pid 0 and below
    /// and the agent's own pid. The freeze of a checkpoint is the use: stop
    /// every process, whoever started it.
    ///
    /// Answered with [`OpResult::Acknowledged`], or [`OpResult::NoSuchProcess`]
    /// when the pid is gone (it exited between listing `/proc` and here, which
    /// a caller sweeping `/proc` should expect and ignore).
    SignalProcess { pid: u32, signal: SignalName },

    /// Mount a block device at `target` (`mount(2)`), with no shell.
    ///
    /// Hard-restricted: `device` must be `/dev/vd` (virtio) or `/dev/wd`
    /// (IronUnkernel's disks) plus letters and optional trailing digits (see
    /// [`validate_mount_block`]), `fstype` is one of
    /// [`MountFsType`], `target` is absolute with no `..`, not `/`, no NUL. The
    /// target is created (with parents) first.
    ///
    /// With `expect_sectors`, the agent first waits (10 ms steps, about 2 s)
    /// for the device's size in `/sys/class/block/<dev>/size` to equal it --
    /// a disk swapped in behind the device is learnt by the guest from an
    /// interrupt -- and answers [`OpResult::DeviceSizeNotSeen`] if it never
    /// does. With `drop_caches`, it then `sync`s and writes `1` to
    /// `/proc/sys/vm/drop_caches`, so blocks read from the previous contents
    /// are not served for the new ones.
    ///
    /// Answered with [`OpResult::Acknowledged`]. An agent from before this
    /// operation existed drops the connection instead of answering.
    MountBlock {
        device: String,
        target: String,
        fstype: MountFsType,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_sectors: Option<u64>,
        #[serde(default)]
        drop_caches: bool,
    },

    /// Run several filesystem operations in order, on this one connection,
    /// and answer once: a tree of thousands of files costs a handful of
    /// round trips rather than several per file.
    ///
    /// Only the operations [`batchable`] names are allowed, and at most
    /// [`MAX_BATCH_OPS`]; otherwise the whole batch is refused with
    /// [`OpResult::Failed`] and nothing runs. The operations run in order
    /// and a failing one does *not* stop the rest: its [`OpResult::Failed`]
    /// is its own entry in the answer, and the caller reads the entries in
    /// order (a directory made before the files in it, so a failed `make_dir`
    /// shows up as its own failure and the files' own). The agent stops
    /// early only when the results so far reach [`MAX_BATCH_REPLY_BYTES`]:
    /// the answer then has fewer results than there were operations, and
    /// the ones not run are the caller's to send again.
    ///
    /// A `write_file` in a batch is whole-file as always: the caller keeps
    /// the request under [`MAX_FRAME_BYTES`] by sending a file larger than
    /// a few hundred KiB as its own chunked writes instead.
    ///
    /// Answered with [`OpResult::Batch`]. An agent from before this
    /// operation existed drops the connection instead of answering.
    Batch { ops: Vec<Operation> },

    /// Replace the syscall shields the agent applies to the programs it
    /// starts from now on (and, for calls already trapped, to the ones
    /// running): see [`syscall_shield`]. The list is a state: the previous
    /// one is dropped. An empty list lifts every rule.
    ///
    /// Answered with [`OpResult::Acknowledged`], or [`OpResult::Failed`]
    /// whose message begins `syscall shields unavailable:` when this guest
    /// cannot trap calls (the agent is not root, the kernel is older than
    /// 5.5, seccomp user-notify is refused): nothing is applied then, and
    /// the host should say the sandbox is not syscall-shielded. A list that
    /// does not validate is refused whole with [`OpResult::Failed`] and the
    /// previous list stays. An agent from before this operation existed
    /// drops the connection instead of answering.
    SetSyscallShields { rules: Vec<GuestSyscallRule> },

    /// Take the matches the agent has recorded since the last read.
    ///
    /// Answered with [`OpResult::SyscallShieldHits`]. Draining: a hit is
    /// returned once. An agent from before this operation existed drops the
    /// connection instead of answering.
    SyscallShieldHits,

    /// Replace the hook shields the agent applies: kernel operations refused
    /// at a Linux BPF-LSM hook, in every process in the guest except the agent
    /// itself, including ones the agent did not start; see [`hook_shield`].
    /// The list is a state: the previous one is dropped. An empty list lifts
    /// every rule (sent to an agent that has none, it does nothing).
    ///
    /// Answered with [`OpResult::Acknowledged`], or [`OpResult::Failed`]
    /// whose message begins `hook shields unavailable:` when this guest
    /// cannot load the programs (no `bpf` in the kernel's active LSMs, no
    /// BTF, the agent is not root): nothing is applied then, and the host
    /// should say the sandbox is not hook-shielded. A list that does not
    /// validate, or names a hook the agent does not offer, is refused whole
    /// with [`OpResult::Failed`] and the previous list stays. An agent from
    /// before this operation existed drops the connection instead of
    /// answering.
    ///
    /// A new operation rather than a field of [`Operation::SetSyscallShields`]:
    /// `Operation` does not deny unknown fields, so an older agent would
    /// ignore the field and acknowledge a list it never applied.
    SetHookShields { rules: Vec<GuestHookRule> },

    /// Take the hook matches the agent has counted since the last read.
    ///
    /// Answered with [`OpResult::HookShieldHits`]. Draining: a hit is
    /// returned once. An agent from before this operation existed drops the
    /// connection instead of answering.
    HookShieldHits,
}

/// The filesystems [`Operation::MountBlock`] may mount, on the wire as
/// lowercase names.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MountFsType {
    Ext4,
}

impl MountFsType {
    /// The name `mount(2)` takes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
        }
    }
}

/// Check the device and target of an [`Operation::MountBlock`], returning the
/// device's name under `/dev` (for `/sys/class/block/<name>`).
///
/// # Errors
///
/// Says why the device or the target is refused.
pub fn validate_mount_block<'a>(device: &'a str, target: &str) -> Result<&'a str, String> {
    // A virtio disk in a microVM; a disk of IronUnkernel's in a wasm machine.
    let name = device
        .strip_prefix("/dev/vd")
        .or_else(|| device.strip_prefix("/dev/wd"))
        .ok_or_else(|| {
            format!("refusing to mount {device:?}: not a /dev/vd* or /dev/wd* device")
        })?;
    let letters = name.chars().take_while(char::is_ascii_lowercase).count();
    let digits = &name[letters..];
    if letters == 0 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "refusing to mount {device:?}: not /dev/vd<letters>[<digits>] or /dev/wd<letters>[<digits>]"
        ));
    }
    if !target.starts_with('/')
        || target == "/"
        || target.contains(' ')
        || target.split('/').any(|part| part == "..")
    {
        return Err(format!(
            "refusing to mount at {target:?}: need an absolute path, not /, with no .. or NUL"
        ));
    }
    Ok(&device["/dev/".len()..])
}

/// The most operations one [`Operation::Batch`] may carry. A longer batch is
/// refused whole, before anything runs.
pub const MAX_BATCH_OPS: usize = 512;

/// How much of an [`OpResult::Batch`] the agent lets pile up before it stops
/// running the batch's remaining operations, in bytes of the results' JSON.
///
/// The check is made after each operation and its result is always kept, so
/// a reply is at most this plus one result -- and one result is bounded by
/// [`FILE_CHUNK`] of base64 or [`MAX_DIR_REPLY_BYTES`], which keeps the
/// frame under [`MAX_FRAME_BYTES`]. Nothing is run and then thrown away, so
/// the host can send the operations that were not run in a new batch with no
/// risk of doing one twice.
pub const MAX_BATCH_REPLY_BYTES: usize = 2 * 1024 * 1024;

/// The largest file a caller should put in a batch as one `write_file`, in
/// bytes of its data. A file above this is written as its own chunked
/// writes instead (`GuestAgent::write_file_as`), so one huge file cannot
/// crowd a batch's request past [`MAX_FRAME_BYTES`]. A hint to callers, not
/// something the agent enforces: the frame limit is what it enforces.
pub const MAX_BATCHED_WRITE: usize = 256 * 1024;

/// Whether `op` may be carried in an [`Operation::Batch`]: only the
/// filesystem operations -- `stat`, `list_dir`, `read_file`, `read_link`,
/// `make_dir`, `write_file`, `make_symlink`, `set_attr` and `remove`.
/// Anything that runs a program, signals, mounts, or takes the connection
/// (and a nested batch) is not.
#[must_use]
pub fn batchable(op: &Operation) -> bool {
    matches!(
        op,
        Operation::Stat { .. }
            | Operation::ListDir { .. }
            | Operation::ReadFile { .. }
            | Operation::ReadLink { .. }
            | Operation::MakeDir { .. }
            | Operation::WriteFile { .. }
            | Operation::MakeSymlink { .. }
            | Operation::SetAttr { .. }
            | Operation::Remove { .. }
    )
}

/// The operation's wire name, for messages.
#[must_use]
pub fn op_name(op: &Operation) -> String {
    serde_json::to_value(op)
        .ok()
        .and_then(|v| v.get("kind").and_then(|k| k.as_str().map(str::to_string)))
        .unwrap_or_else(|| "unknown".into())
}

/// Check a batch before any of it runs.
///
/// # Errors
///
/// Says why the whole batch is refused: too many operations, or one that is
/// not [`batchable`].
pub fn validate_batch(ops: &[Operation]) -> Result<(), String> {
    if ops.len() > MAX_BATCH_OPS {
        return Err(format!(
            "refusing a batch of {} operations: at most {MAX_BATCH_OPS}",
            ops.len()
        ));
    }
    if let Some((i, op)) = ops.iter().enumerate().find(|(_, op)| !batchable(op)) {
        return Err(format!(
            "refusing a batch: operation {i} ({}) is not a filesystem operation",
            op_name(op)
        ));
    }
    Ok(())
}

/// The signals [`Operation::SignalProcess`] may send, on the wire as
/// lowercase names rather than numbers (which differ by architecture).
/// Deliberately no `kill`: nothing here needs to be unstoppable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignalName {
    Stop,
    Cont,
    Term,
    Hup,
    Int,
}

/// The most entries one [`OpResult::DirEntries`] carries.
pub const MAX_DIR_ENTRIES: usize = 10_000;

/// The most an [`OpResult::DirEntries`] may weigh, estimated at its entries'
/// JSON size with worst-case escaping, so the frame stays well under
/// [`MAX_FRAME_BYTES`].
pub const MAX_DIR_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// What a [`DirEntry`] is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirEntryKind {
    File,
    Dir,
    Symlink,
    /// A device, socket, FIFO...
    Other,
}

/// The interface [`Operation::Network`] makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub address: std::net::Ipv4Addr,
    pub prefix: u8,
    /// The default route.
    pub gateway: std::net::Ipv4Addr,
    /// The resolver, unless the guest's own files name another.
    pub dns: std::net::Ipv4Addr,
    pub mtu: u16,
}

/// One filesystem entry, from `lstat` or `stat`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's name in a listing; the requested path in a [`OpResult::FileStat`].
    /// A name that is not UTF-8 is converted lossily.
    pub name: String,
    /// Named `type` on the wire: `kind` is the tag of [`OpResult::FileStat`],
    /// which carries this struct flattened into it.
    #[serde(rename = "type")]
    pub kind: DirEntryKind,
    /// Size in bytes (a symlink's is its target's length).
    pub size: u64,
    /// Permission bits including setuid/setgid/sticky (`0o7777`), not the type.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Last modification, seconds since the Unix epoch (negative before it).
    pub mtime_secs: i64,
}

/// The most file data one [`Operation::WriteFile`] or
/// [`OpResult::FileData`] carries: base64 makes it a third larger, and the
/// frame must stay under [`MAX_FRAME_BYTES`].
pub const FILE_CHUNK: usize = 4 * 1024 * 1024;

/// Where a template built by steps keeps [`TemplateDefaults`], in the guest.
pub const TEMPLATE_DEFAULTS_PATH: &str = "/etc/ih2/defaults.json";

/// What a template built by steps -- a Dockerfile's `ENV` and `WORKDIR` --
/// gives every program started in its sandboxes. Read by the agent at each
/// start, so it holds in every sandbox restored from the template's
/// snapshot, whose agent was running long before the file was written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateDefaults {
    /// Under what a request sets: a request's own variable wins.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The working directory, when a request names none.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Who runs a program started without a user, and owns what is written
    /// for [`TEMPLATE_USER`]: a Dockerfile's last `USER`. Root if `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// A guest's use of its resources, from `/proc/stat`, `/proc/meminfo` and
/// `statvfs("/")`. CPU time is cumulative, in clock ticks: a rate needs two.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestStats {
    pub cpus: u32,
    pub cpu_busy_ticks: u64,
    pub cpu_total_ticks: u64,
    pub mem_total: u64,
    pub mem_available: u64,
    pub mem_cached: u64,
    pub disk_total: u64,
    pub disk_used: u64,
}

/// An [`Operation::WriteFile`] owner meaning the template's user, whoever
/// that is: the host does not know, and envd writes a file for a caller
/// who names no user as that user's.
pub const TEMPLATE_USER: &str = "@template";

/// A terminal's size, in character cells.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for PtySize {
    /// 80x24, the size a terminal is assumed to be when nobody says.
    ///
    /// Not 0x0, which is what zeroed memory would give and what a program
    /// reads as "no terminal size known" -- some then refuse to draw at all.
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

/// The guest agent's answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Response {
    /// The `id` of the request this answers.
    pub id: u64,
    /// Protocol version the agent is speaking.
    pub version: u32,
    /// The outcome.
    pub result: OpResult,
}

/// What happened.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpResult {
    /// Answer to [`Operation::Ping`].
    Pong {
        /// Agent build identifier, for telling one guest image from another.
        agent_version: String,
    },
    /// A program ran. Note that this is success at the protocol level: the
    /// program itself may have failed, which `exit_code` reports.
    Exited {
        /// Exit status, or `None` when a signal ended the program — which is
        /// distinct from exiting 0 and must not be flattened into one.
        exit_code: Option<i32>,
        /// Signal that killed the program, if one did.
        signal: Option<i32>,
        stdout: String,
        stderr: String,
        /// Whether either stream hit [`MAX_OUTPUT_BYTES`] and was cut short.
        truncated: bool,
        /// Whether the agent killed the program for exceeding its timeout.
        timed_out: bool,
    },
    /// Answer to [`Operation::Start`]: the program is running.
    Started {
        /// The guest's own pid, which [`Operation::Signal`] and the rest take.
        pid: u32,
    },
    /// Answer to [`Operation::Poll`].
    Output {
        /// Printed since the previous poll, not since the program began.
        ///
        /// For a program with a pty this is everything it wrote, stderr
        /// included, because a terminal has one stream.
        stdout: String,
        stderr: String,
        /// Whether this program has a pty, so a caller can tell an empty
        /// `stderr` that means "merged into stdout" from one that means
        /// "wrote nothing".
        #[serde(default)]
        pty: bool,
        /// Set once the program has finished. `exit_code` and `signal` are
        /// meaningless while it is `true`.
        running: bool,
        /// As [`OpResult::Exited`]: `None` when a signal ended the program,
        /// which is not the same as exiting 0.
        exit_code: Option<i32>,
        signal: Option<i32>,
        /// Bytes the program wrote on each stream since the previous poll
        /// that are not in this one: the agent holds at most
        /// [`MAX_OUTPUT_BYTES`] of a stream between polls and drops the
        /// oldest beyond that. They came before this poll's text. Zero from
        /// an agent too old to say.
        #[serde(default)]
        stdout_dropped: u64,
        #[serde(default)]
        stderr_dropped: u64,
    },
    /// Answer to [`Operation::WriteStdin`] and [`Operation::Signal`]: the agent
    /// did it. Nothing is reported back because neither produces anything.
    Acknowledged,
    /// Answer to [`Operation::ReadFile`].
    FileData {
        /// The bytes read, base64 (standard alphabet, padded).
        data: String,
        /// The file's size, so a reader knows when it has everything.
        size: u64,
    },
    /// Answer to [`Operation::Stats`].
    Stats(GuestStats),
    /// Answer to [`Operation::ListDir`].
    DirEntries {
        entries: Vec<DirEntry>,
        /// More entries exist than were returned (the entry or byte cap).
        #[serde(default)]
        truncated: bool,
    },
    /// Answer to [`Operation::Stat`].
    FileStat(DirEntry),
    /// Answer to [`Operation::ReadLink`].
    LinkTarget { target: String },
    /// Answer to [`Operation::SignalProcess`] when no such process exists
    /// (`ESRCH`): distinct from [`OpResult::Failed`] because it is routine.
    NoSuchProcess,
    /// Answer to [`Operation::MountBlock`] when `expect_sectors` was set and
    /// the device never reported that size.
    DeviceSizeNotSeen,
    /// Answer to [`Operation::Batch`]: one result per operation run, in
    /// order; shorter than the batch when the agent stopped at
    /// [`MAX_BATCH_REPLY_BYTES`].
    Batch { results: Vec<OpResult> },
    /// Answer to [`Operation::SyscallShieldHits`].
    SyscallShieldHits {
        /// Oldest first, at most [`HIT_RING`].
        hits: Vec<GuestHit>,
        /// Matches lost because the agent's ring was full since the last
        /// read. They are not in `hits`.
        dropped: u64,
    },
    /// Answer to [`Operation::HookShieldHits`].
    HookShieldHits {
        /// Oldest first, at most [`HOOK_HIT_LIMIT`]. Each stands for `count`
        /// matches.
        hits: Vec<GuestHookHit>,
        /// Hits lost because the agent's list was full since the last read.
        /// They are not in `hits`.
        dropped: u64,
    },
    /// The request could not be carried out at all.
    Failed { message: String },
}

/// Errors from encoding or decoding a frame.
#[derive(Debug)]
pub enum FrameError {
    /// The frame is longer than [`MAX_FRAME_BYTES`].
    TooLarge(usize),
    /// Fewer bytes are present than the length prefix promises.
    Incomplete,
    /// The body is not the JSON this protocol expects.
    Malformed(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(len) => {
                write!(
                    f,
                    "frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"
                )
            }
            Self::Incomplete => write!(f, "frame is incomplete"),
            Self::Malformed(e) => write!(f, "frame is not valid protocol JSON: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Encode a value as a length-prefixed frame.
/// Base64, standard alphabet with padding, for file data in a JSON frame --
/// a third larger than the bytes, where a JSON array of numbers is three
/// to four times larger.
pub mod b64 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// Encode `bytes`.
    #[must_use]
    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize]));
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// Decode `text`, or `None` if it is not base64.
    #[must_use]
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let text = text.as_bytes();
        if !text.len().is_multiple_of(4) {
            return None;
        }
        let value = |c: u8| -> Option<u32> {
            Some(match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            } as u32)
        };
        let mut out = Vec::with_capacity(text.len() / 4 * 3);
        for (index, quad) in text.chunks(4).enumerate() {
            let last = index == text.len() / 4 - 1;
            let pad = quad.iter().rev().take_while(|c| **c == b'=').count();
            if pad > 2 || (pad > 0 && !last) {
                return None;
            }
            let mut n = 0u32;
            for (i, c) in quad[..4 - pad].iter().enumerate() {
                n |= value(*c)? << (18 - 6 * i);
            }
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..3 - pad]);
        }
        Some(out)
    }
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(value).map_err(|e| FrameError::Malformed(e.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Try to decode one frame from the front of `buf`.
///
/// Returns the value and how many bytes it consumed, or `Ok(None)` when the
/// frame has not fully arrived — the normal case on a stream socket, and the
/// reason this takes a buffer rather than a reader.
pub fn decode<T: for<'de> Deserialize<'de>>(buf: &[u8]) -> Result<Option<(T, usize)>, FrameError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().expect("4 bytes")) as usize;
    if len > MAX_FRAME_BYTES {
        // Refuse before allocating: the length is written by the other end.
        return Err(FrameError::TooLarge(len));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let value = serde_json::from_slice(&buf[4..4 + len])
        .map_err(|e| FrameError::Malformed(e.to_string()))?;
    Ok(Some((value, 4 + len)))
}

/// Cut `s` to at most `limit` bytes, on a character boundary.
///
/// Returns the text and whether anything was removed. Truncating a `String` by
/// byte index panics mid-character, and command output is arbitrary bytes.
pub fn truncate_utf8(s: &str, limit: usize) -> (String, bool) {
    if s.len() <= limit {
        return (s.to_string(), false);
    }
    let mut end = limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_request() -> Request {
        Request {
            id: 7,
            version: PROTOCOL_VERSION,
            op: Operation::Exec {
                program: "uname".to_string(),
                args: vec!["-r".to_string()],
                cwd: None,
                stdin: None,
                timeout_ms: 5_000,
                user: None,
            },
        }
    }

    #[test]
    fn a_frame_survives_a_round_trip() {
        let request = exec_request();
        let bytes = encode(&request).expect("encode");
        let (decoded, used) = decode::<Request>(&bytes).expect("decode").expect("a frame");
        assert_eq!(decoded, request);
        assert_eq!(used, bytes.len());
    }

    #[test]
    fn a_partial_frame_is_not_an_error() {
        let bytes = encode(&exec_request()).expect("encode");

        // A stream socket hands over whatever has arrived. Treating a short
        // read as a failure would drop every request split across two packets.
        for cut in [0, 1, 3, 4, bytes.len() - 1] {
            assert!(
                decode::<Request>(&bytes[..cut]).expect("decode").is_none(),
                "{cut} bytes should read as incomplete, not as an error"
            );
        }
    }

    #[test]
    fn two_frames_in_one_buffer_are_read_one_at_a_time() {
        let mut buf = encode(&exec_request()).expect("encode");
        let first_len = buf.len();
        buf.extend_from_slice(&encode(&exec_request()).expect("encode"));

        let (_, used) = decode::<Request>(&buf).expect("decode").expect("a frame");
        assert_eq!(used, first_len);
        assert!(decode::<Request>(&buf[used..]).expect("decode").is_some());
    }

    #[test]
    fn a_length_beyond_the_limit_is_refused_before_anything_is_allocated() {
        // The length prefix is written by the other end. Believing it is how a
        // peer gets to choose how much memory this process uses.
        let mut buf = (u32::MAX).to_le_bytes().to_vec();
        buf.extend_from_slice(b"{}");
        assert!(matches!(
            decode::<Request>(&buf),
            Err(FrameError::TooLarge(_))
        ));
    }

    #[test]
    fn a_body_that_is_not_this_protocol_is_reported_as_such() {
        let body = b"{\"nope\":true}";
        let mut buf = (body.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(body);
        assert!(matches!(
            decode::<Request>(&buf),
            Err(FrameError::Malformed(_))
        ));
    }

    #[test]
    fn an_exit_code_and_a_signal_stay_distinguishable() {
        // A program killed by SIGKILL did not exit 0, and a response that
        // flattened the two would report a crash as a success.
        let killed = OpResult::Exited {
            exit_code: None,
            signal: Some(9),
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            timed_out: true,
        };
        let json = serde_json::to_string(&killed).expect("encode");
        let back: OpResult = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, killed);
    }

    #[test]
    fn every_live_process_operation_survives_a_round_trip() {
        // The host encodes these and the guest decodes them across a vsock,
        // so a field either side spells differently is a runtime failure with
        // no compiler to catch it.
        let ops = [
            Operation::Start {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "read x".to_string()],
                cwd: Some("/tmp".to_string()),
                envs: BTreeMap::new(),
                pty: None,
                user: None,
            },
            Operation::Poll { pid: 42 },
            Operation::WriteStdin {
                pid: 42,
                data: "hello
"
                .to_string(),
                close: true,
            },
            Operation::Signal { pid: 42, signal: 9 },
        ];
        for op in ops {
            let request = Request {
                id: 1,
                version: PROTOCOL_VERSION,
                op: op.clone(),
            };
            let bytes = encode(&request).expect("encode");
            let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
            assert_eq!(back.op, op);
        }
    }

    #[test]
    fn the_optional_start_fields_may_simply_be_absent() {
        // `args` and `cwd` are `#[serde(default)]`, which is only worth having
        // if a sender that omits them actually decodes.
        let body = br#"{"id":1,"version":2,"op":{"kind":"start","program":"/bin/true"}}"#;
        let mut buf = (body.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(body);
        let (request, _) = decode::<Request>(&buf).expect("decode").expect("a frame");
        assert_eq!(
            request.op,
            Operation::Start {
                program: "/bin/true".to_string(),
                args: Vec::new(),
                cwd: None,
                envs: BTreeMap::new(),
                pty: None,
                user: None,
            }
        );
    }

    #[test]
    fn a_poll_says_running_and_finished_apart() {
        // `running` is what tells a caller whether `exit_code` means anything.
        // If it round-tripped wrong, a still-running process would report as
        // having exited with whatever zero value came out of the decode.
        let running = OpResult::Output {
            stdout: "partial".to_string(),
            stderr: String::new(),
            pty: false,
            running: true,
            exit_code: None,
            signal: None,
            stdout_dropped: 4096,
            stderr_dropped: 0,
        };
        let killed = OpResult::Output {
            stdout: String::new(),
            stderr: String::new(),
            // A terminal merges the two streams, so this is also the case
            // where an empty stderr means "merged" rather than "silent".
            pty: true,
            running: false,
            exit_code: None,
            signal: Some(9),
            stdout_dropped: 0,
            stderr_dropped: 0,
        };
        for result in [running, killed] {
            let json = serde_json::to_string(&result).expect("encode");
            assert_eq!(
                serde_json::from_str::<OpResult>(&json).expect("decode"),
                result
            );
        }
    }

    #[test]
    fn a_terminal_is_asked_for_and_resized_across_the_wire() {
        for op in [
            Operation::Start {
                program: "/bin/sh".to_string(),
                args: Vec::new(),
                cwd: None,
                envs: BTreeMap::new(),
                pty: Some(PtySize {
                    cols: 120,
                    rows: 40,
                }),
                user: None,
            },
            Operation::ResizePty {
                pid: 7,
                size: PtySize {
                    cols: 200,
                    rows: 50,
                },
            },
        ] {
            let request = Request {
                id: 1,
                version: PROTOCOL_VERSION,
                op: op.clone(),
            };
            let bytes = encode(&request).expect("encode");
            let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
            assert_eq!(back.op, op);
        }
    }

    #[test]
    fn a_start_without_a_terminal_still_decodes() {
        // `pty` is `#[serde(default)]`, so a caller that predates terminals --
        // or simply does not want one -- keeps working.
        let body = br#"{"id":1,"version":3,"op":{"kind":"start","program":"/bin/true"}}"#;
        let mut buf = (body.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(body);
        let (request, _) = decode::<Request>(&buf).expect("decode").expect("a frame");
        let Operation::Start { pty, .. } = request.op else {
            panic!("expected a start");
        };
        assert_eq!(pty, None, "no terminal unless one is asked for");
    }

    #[test]
    fn an_unspecified_terminal_is_80x24_not_nothing() {
        // 0x0 is what zeroed memory gives, and some full-screen programs
        // refuse to draw at that size. The conventional default is a size a
        // program can actually work with.
        assert_eq!(PtySize::default(), PtySize { cols: 80, rows: 24 });
    }

    #[test]
    fn the_protocol_version_moved_with_the_new_operations() {
        // A v1 agent cannot serve Start or Poll, and a host that spoke v1 at
        // it would get a confusing decode failure rather than a version
        // refusal. Bumping this is what makes the mismatch legible.
        assert_eq!(PROTOCOL_VERSION, 3);
    }

    #[test]
    fn truncation_cuts_on_a_character_boundary() {
        // Command output is arbitrary bytes; slicing a String by byte index
        // panics in the middle of a multi-byte character.
        let s = "aé😀";
        for limit in 0..s.len() + 2 {
            let (cut, truncated) = truncate_utf8(s, limit);
            assert!(cut.len() <= limit.min(s.len()));
            assert_eq!(truncated, limit < s.len());
            assert!(s.starts_with(&cut));
        }
    }
}

#[cfg(test)]
mod b64_tests {
    use super::b64;

    #[test]
    fn base64_round_trips_and_matches_the_rfc() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64::encode(plain.as_bytes()), encoded);
            assert_eq!(b64::decode(encoded).as_deref(), Some(plain.as_bytes()));
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(b64::decode(&b64::encode(&all)), Some(all));
        for bad in ["Zg=", "Z===", "Zg==Zg==", "Zm9v!", "Zg=a"] {
            assert_eq!(b64::decode(bad), None, "{bad}");
        }
    }
}

#[cfg(test)]
mod filesystem_op_tests {
    use super::*;

    fn entry(name: &str, kind: DirEntryKind) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            kind,
            size: 12,
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            mtime_secs: -5,
        }
    }

    #[test]
    fn every_filesystem_operation_and_answer_survives_a_round_trip() {
        let ops = [
            Operation::ListDir {
                path: "/etc".into(),
                limit: 50,
            },
            Operation::Stat {
                path: "/etc/passwd".into(),
                follow: true,
            },
            Operation::MakeDir {
                path: "/a/b".into(),
                parents: true,
                owner: Some(TEMPLATE_USER.into()),
                mode: Some(0o750),
            },
            Operation::Remove {
                path: "/tmp/x".into(),
                recursive: true,
                missing_ok: true,
            },
            Operation::SetAttr {
                path: "/srv".into(),
                owner: Some("1000".into()),
                mode: Some(0o755),
                recursive: true,
            },
        ];
        for op in ops {
            let request = Request {
                id: 9,
                version: PROTOCOL_VERSION,
                op: op.clone(),
            };
            let bytes = encode(&request).expect("encode");
            let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
            assert_eq!(back.op, op);
        }
        let results = [
            OpResult::DirEntries {
                entries: vec![
                    entry("f", DirEntryKind::File),
                    entry("d", DirEntryKind::Dir),
                    entry("l", DirEntryKind::Symlink),
                    entry("p", DirEntryKind::Other),
                ],
                truncated: true,
            },
            OpResult::FileStat(entry("/etc/passwd", DirEntryKind::File)),
        ];
        for result in results {
            let response = Response {
                id: 9,
                version: PROTOCOL_VERSION,
                result: result.clone(),
            };
            let bytes = encode(&response).expect("encode");
            let (back, _) = decode::<Response>(&bytes)
                .expect("decode")
                .expect("a frame");
            assert_eq!(back.result, result);
        }
    }

    #[test]
    fn link_and_signal_operations_survive_a_round_trip() {
        let ops = [
            Operation::ReadLink {
                path: "/etc/mtab".into(),
            },
            Operation::MakeSymlink {
                target: "../proc/self/mounts".into(),
                path: "/etc/mtab".into(),
                owner: Some(TEMPLATE_USER.into()),
            },
            Operation::SignalProcess {
                pid: 42,
                signal: SignalName::Stop,
            },
        ];
        for op in ops {
            let request = Request {
                id: 3,
                version: PROTOCOL_VERSION,
                op: op.clone(),
            };
            let bytes = encode(&request).expect("encode");
            let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
            assert_eq!(back.op, op);
        }
        for result in [
            OpResult::LinkTarget {
                target: "a/b".into(),
            },
            OpResult::NoSuchProcess,
        ] {
            let response = Response {
                id: 3,
                version: PROTOCOL_VERSION,
                result: result.clone(),
            };
            let bytes = encode(&response).expect("encode");
            let (back, _) = decode::<Response>(&bytes)
                .expect("decode")
                .expect("a frame");
            assert_eq!(back.result, result);
        }
    }

    #[test]
    fn the_new_operations_have_a_stable_wire_shape() {
        // `signal` is the older raw-number operation; this one must not collide.
        let json = serde_json::to_string(&Operation::SignalProcess {
            pid: 7,
            signal: SignalName::Cont,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"signal_process","pid":7,"signal":"cont"}"#);
        let json = serde_json::to_string(&Operation::MakeSymlink {
            target: "t".into(),
            path: "/p".into(),
            owner: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"make_symlink","target":"t","path":"/p"}"#);
        // A raw number is not a signal name.
        assert!(serde_json::from_str::<Operation>(
            r#"{"kind":"signal_process","pid":7,"signal":9}"#
        )
        .is_err());
        assert!(serde_json::from_str::<Operation>(
            r#"{"kind":"signal_process","pid":7,"signal":"kill"}"#
        )
        .is_err());
    }

    #[test]
    fn mount_block_survives_a_round_trip_and_has_a_stable_shape() {
        let op = Operation::MountBlock {
            device: "/dev/vda".into(),
            target: "/data".into(),
            fstype: MountFsType::Ext4,
            expect_sectors: Some(32768),
            drop_caches: true,
        };
        let request = Request {
            id: 4,
            version: PROTOCOL_VERSION,
            op: op.clone(),
        };
        let bytes = encode(&request).expect("encode");
        let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
        assert_eq!(back.op, op);
        assert_eq!(
            serde_json::to_string(&op).unwrap(),
            r#"{"kind":"mount_block","device":"/dev/vda","target":"/data","fstype":"ext4","expect_sectors":32768,"drop_caches":true}"#
        );
        // Optional fields may be left off the wire.
        let op: Operation = serde_json::from_str(
            r#"{"kind":"mount_block","device":"/dev/vdb","target":"/m","fstype":"ext4"}"#,
        )
        .unwrap();
        assert_eq!(
            op,
            Operation::MountBlock {
                device: "/dev/vdb".into(),
                target: "/m".into(),
                fstype: MountFsType::Ext4,
                expect_sectors: None,
                drop_caches: false,
            }
        );
        // Not an allowlisted filesystem.
        assert!(serde_json::from_str::<Operation>(
            r#"{"kind":"mount_block","device":"/dev/vda","target":"/m","fstype":"vfat"}"#
        )
        .is_err());
        let response = Response {
            id: 4,
            version: PROTOCOL_VERSION,
            result: OpResult::DeviceSizeNotSeen,
        };
        let bytes = encode(&response).expect("encode");
        let (back, _) = decode::<Response>(&bytes)
            .expect("decode")
            .expect("a frame");
        assert_eq!(back.result, OpResult::DeviceSizeNotSeen);
    }

    #[test]
    fn mount_block_refuses_other_devices_and_unsafe_targets() {
        assert_eq!(validate_mount_block("/dev/vda", "/data"), Ok("vda"));
        assert_eq!(validate_mount_block("/dev/vdb1", "/mnt/x"), Ok("vdb1"));
        assert_eq!(validate_mount_block("/dev/vdaa", "/a"), Ok("vdaa"));
        assert_eq!(validate_mount_block("/dev/wda", "/work"), Ok("wda"));
        assert_eq!(validate_mount_block("/dev/wdb2", "/w"), Ok("wdb2"));
        for device in [
            "/dev/sda",
            "/dev/vd",
            "/dev/vd1",
            "/dev/wd",
            "/dev/wd1",
            "/dev/wdA",
            "/dev/wda/../sda",
            "/dev/xda",
            "/dev/vda/../sda",
            "/dev/vda1a",
            "/dev/vdA",
            "vda",
            "/dev/loop0",
            "/dev/vda ",
            "/dev/vda ",
            "",
        ] {
            assert!(validate_mount_block(device, "/data").is_err(), "{device:?}");
        }
        for target in ["data", "", "/", "/a/../b", "/..", "/a b"] {
            assert!(
                validate_mount_block("/dev/vda", target).is_err(),
                "{target:?}"
            );
        }
    }

    #[test]
    fn batch_survives_a_round_trip_and_has_a_stable_shape() {
        let op = Operation::Batch {
            ops: vec![
                Operation::Stat {
                    path: "/a".into(),
                    follow: false,
                },
                Operation::MakeDir {
                    path: "/d".into(),
                    parents: true,
                    owner: None,
                    mode: None,
                },
            ],
        };
        let request = Request {
            id: 9,
            version: PROTOCOL_VERSION,
            op: op.clone(),
        };
        let bytes = encode(&request).expect("encode");
        let (back, _) = decode::<Request>(&bytes).expect("decode").expect("a frame");
        assert_eq!(back.op, op);
        assert_eq!(
            serde_json::to_string(&op).unwrap(),
            r#"{"kind":"batch","ops":[{"kind":"stat","path":"/a","follow":false},{"kind":"make_dir","path":"/d","parents":true}]}"#
        );
        let result = OpResult::Batch {
            results: vec![
                OpResult::Acknowledged,
                OpResult::Failed {
                    message: "no".into(),
                },
            ],
        };
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"kind":"batch","results":[{"kind":"acknowledged"},{"kind":"failed","message":"no"}]}"#
        );
        let back: OpResult =
            serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(back, result);
    }

    #[test]
    fn only_filesystem_operations_may_be_batched() {
        let fs = [
            r#"{"kind":"stat","path":"/"}"#,
            r#"{"kind":"list_dir","path":"/"}"#,
            r#"{"kind":"read_file","path":"/x","offset":0,"length":1}"#,
            r#"{"kind":"read_link","path":"/x"}"#,
            r#"{"kind":"make_dir","path":"/x"}"#,
            r#"{"kind":"write_file","path":"/x","data":""}"#,
            r#"{"kind":"make_symlink","target":"a","path":"/x"}"#,
            r#"{"kind":"set_attr","path":"/x","mode":420}"#,
            r#"{"kind":"remove","path":"/x"}"#,
        ];
        for json in fs {
            let op: Operation = serde_json::from_str(json).unwrap();
            assert!(batchable(&op), "{json}");
        }
        let other = [
            r#"{"kind":"ping"}"#,
            r#"{"kind":"exec","program":"/bin/true","timeout_ms":1}"#,
            r#"{"kind":"start","program":"/bin/true"}"#,
            r#"{"kind":"poll","pid":1}"#,
            r#"{"kind":"signal_process","pid":5,"signal":"stop"}"#,
            r#"{"kind":"mount_block","device":"/dev/vda","target":"/m","fstype":"ext4"}"#,
            r#"{"kind":"mount_volume","path":"/m"}"#,
            r#"{"kind":"forward","port":1}"#,
            r#"{"kind":"batch","ops":[]}"#,
        ];
        for json in other {
            let op: Operation = serde_json::from_str(json).unwrap();
            assert!(!batchable(&op), "{json}");
        }
        let stat = Operation::Stat {
            path: "/".into(),
            follow: false,
        };
        assert!(validate_batch(&[]).is_ok());
        assert!(validate_batch(&vec![stat.clone(); MAX_BATCH_OPS]).is_ok());
        let too_many = validate_batch(&vec![stat.clone(); MAX_BATCH_OPS + 1]).unwrap_err();
        assert!(too_many.contains("at most"), "{too_many}");
        let nested = validate_batch(&[stat, Operation::Ping]).unwrap_err();
        assert!(nested.contains("operation 1 (ping)"), "{nested}");
    }

    #[test]
    fn a_frame_without_the_optional_fields_still_decodes() {
        let op: Operation = serde_json::from_str(r#"{"kind":"list_dir","path":"/"}"#).unwrap();
        assert_eq!(
            op,
            Operation::ListDir {
                path: "/".into(),
                limit: 0
            }
        );
        let op: Operation = serde_json::from_str(r#"{"kind":"stat","path":"/x"}"#).unwrap();
        assert_eq!(
            op,
            Operation::Stat {
                path: "/x".into(),
                follow: false
            }
        );
        let op: Operation = serde_json::from_str(r#"{"kind":"make_dir","path":"/x"}"#).unwrap();
        assert_eq!(
            op,
            Operation::MakeDir {
                path: "/x".into(),
                parents: false,
                owner: None,
                mode: None
            }
        );
        let op: Operation = serde_json::from_str(r#"{"kind":"remove","path":"/x"}"#).unwrap();
        assert_eq!(
            op,
            Operation::Remove {
                path: "/x".into(),
                recursive: false,
                missing_ok: false
            }
        );
        let op: Operation = serde_json::from_str(r#"{"kind":"set_attr","path":"/x"}"#).unwrap();
        assert_eq!(
            op,
            Operation::SetAttr {
                path: "/x".into(),
                owner: None,
                mode: None,
                recursive: false
            }
        );
        // And the compact side: unset options are not sent at all.
        let json = serde_json::to_string(&Operation::MakeDir {
            path: "/x".into(),
            parents: false,
            owner: None,
            mode: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"make_dir","path":"/x","parents":false}"#);
    }

    #[test]
    fn the_answers_have_a_stable_shape() {
        let json =
            serde_json::to_string(&OpResult::FileStat(entry("/a", DirEntryKind::Symlink))).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"file_stat","name":"/a","type":"symlink","size":12,"mode":420,"uid":1000,"gid":1000,"mtime_secs":-5}"#
        );
    }
}
