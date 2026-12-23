//! A network interface whose frames go to the host over the connection: see
//! [`ih2_guest_agent::Operation::Network`].
//!
//! It is one end of a virtual pair. Programs use `eth0`; this agent reads and
//! writes the other end, `ih0`, as raw frames, each sent after its length (a
//! 32-bit big-endian number). The host's gateway is all there is beyond it.

use std::io::{BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use ih2_guest_agent::{encode, NetworkConfig, OpResult, Response, PROTOCOL_VERSION};

use super::linux::{dup_cloexec, read_fd, write_all_fd};

/// What programs in the guest use, and the end this agent holds.
const INSIDE: &str = "eth0";
const OUTSIDE: &str = "ih0";

/// The longest frame either way: a 64 KiB IP packet with its Ethernet header
/// and a VLAN tag.
const MAX_FRAME: usize = 65536 + 18;

const VETH_INFO_PEER: u16 = 1;
const PACKET_IGNORE_OUTGOING: libc::c_int = 23;
const SIOCETHTOOL: libc::c_ulong = 0x8946;

fn failed(what: &str) -> std::io::Error {
    let error = std::io::Error::last_os_error();
    std::io::Error::new(error.kind(), format!("{what}: {error}"))
}

/// A netlink attribute: its length, its kind, its data, padded to 4 bytes.
fn attribute(kind: u16, data: &[u8]) -> Vec<u8> {
    let mut wire = ((data.len() + 4) as u16).to_ne_bytes().to_vec();
    wire.extend(kind.to_ne_bytes());
    wire.extend(data);
    wire.resize(wire.len().next_multiple_of(4), 0);
    wire
}

/// `struct ifinfomsg`: an interface, and flags to turn on.
fn interface(index: u32, up: bool) -> Vec<u8> {
    let up = if up { libc::IFF_UP as u32 } else { 0 };
    let mut wire = vec![0; 4];
    wire.extend(index.to_ne_bytes());
    wire.extend(up.to_ne_bytes());
    wire.extend(up.to_ne_bytes());
    wire
}

/// `name` as the kernel takes one: ended with a NUL.
fn name(name: &str) -> Vec<u8> {
    [name.as_bytes(), &[0]].concat()
}

/// A route-netlink socket.
struct Netlink(OwnedFd);

impl Netlink {
    fn open() -> std::io::Result<Self> {
        // SAFETY: no pointers; the result is checked.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(failed("a netlink socket"));
        }
        // SAFETY: a new descriptor nothing else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Send one request and wait for the kernel's verdict on it.
    fn request(&self, what: &str, kind: u16, flags: i32, body: &[u8]) -> std::io::Result<()> {
        let flags = (libc::NLM_F_REQUEST | libc::NLM_F_ACK | flags) as u16;
        let mut wire = ((16 + body.len()) as u32).to_ne_bytes().to_vec();
        wire.extend(kind.to_ne_bytes());
        wire.extend(flags.to_ne_bytes());
        wire.extend([0; 8]);
        wire.extend(body);
        write_all_fd(self.0.as_raw_fd(), &wire)?;
        let mut reply = [0; 8192];
        let got = read_fd(self.0.as_raw_fd(), &mut reply)?;
        // `struct nlmsghdr`, then `struct nlmsgerr`, which starts with 0 or a
        // negated errno.
        let is_verdict = got >= 20 && reply[4..6] == (libc::NLMSG_ERROR as u16).to_ne_bytes();
        let code = i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]);
        match (is_verdict, code) {
            (true, 0) => Ok(()),
            (true, code) => {
                let error = std::io::Error::from_raw_os_error(-code);
                Err(std::io::Error::new(
                    error.kind(),
                    format!("{what}: {error}"),
                ))
            }
            (false, _) => Err(std::io::Error::other(format!("{what}: no answer"))),
        }
    }
}

fn index_of(interface: &str) -> std::io::Result<u32> {
    let wanted = std::ffi::CString::new(interface).map_err(std::io::Error::other)?;
    // SAFETY: a NUL-terminated string.
    match unsafe { libc::if_nametoindex(wanted.as_ptr()) } {
        0 => Err(failed(interface)),
        index => Ok(index),
    }
}

/// Have the kernel finish every packet itself. On a virtual pair it otherwise
/// leaves checksums out and packets joined, for hardware that is not there,
/// and the host would get them so.
fn no_offloads(interface: &str) -> std::io::Result<()> {
    #[repr(C)]
    struct Request {
        name: [u8; 16],
        data: *mut [u32; 2],
        rest: [u8; 16],
    }
    // SAFETY: no pointers; the result is checked.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(failed("a socket"));
    }
    // SAFETY: a new descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // Transmit checksums, scatter-gather, TCP and generic segmentation.
    for command in [0x17, 0x19, 0x1f, 0x24] {
        let mut value = [command, 0];
        let mut request = Request {
            name: [0; 16],
            data: &mut value,
            rest: [0; 16],
        };
        request.name[..interface.len()].copy_from_slice(interface.as_bytes());
        // SAFETY: a `struct ifreq` (never larger than this one) whose data is
        // a `struct ethtool_value` that outlives the call.
        if unsafe { libc::ioctl(socket.as_raw_fd(), SIOCETHTOOL as _, &mut request) } < 0 {
            return Err(failed("turning offloads off"));
        }
    }
    Ok(())
}

/// Every frame that arrives at `interface`, and a way to send some.
fn raw(interface: &str) -> std::io::Result<OwnedFd> {
    let every = (libc::ETH_P_ALL as u16).to_be();
    // SAFETY: no pointers; the result is checked.
    let fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            0, // nothing until it is bound, or it would hear every interface
        )
    };
    if fd < 0 {
        return Err(failed("a packet socket"));
    }
    // SAFETY: a new descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let on: libc::c_int = 1;
    // SAFETY: all zeroes is a valid `sockaddr_ll`.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = every;
    address.sll_ifindex = index_of(interface)? as i32;
    // SAFETY: both calls are given a value that outlives them, and its size.
    let ready = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_PACKET,
            PACKET_IGNORE_OUTGOING,
            (&raw const on).cast(),
            std::mem::size_of_val(&on) as u32,
        ) == 0
            && libc::bind(
                fd,
                (&raw const address).cast(),
                std::mem::size_of_val(&address) as u32,
            ) == 0
    };
    if !ready {
        return Err(failed("listening to the interface"));
    }
    Ok(socket)
}

/// Make the pair, configure `eth0`, and return the agent's end.
fn set_up(config: &NetworkConfig) -> std::io::Result<OwnedFd> {
    if !(1..=30).contains(&config.prefix) || !(576..=65535).contains(&config.mtu) {
        return Err(std::io::Error::other("not a usable prefix or MTU"));
    }
    let netlink = Netlink::open()?;
    // One left from a connection that ended: only ever this agent's.
    if let Ok(index) = index_of(OUTSIDE) {
        netlink.request(
            "removing the old interface",
            libc::RTM_DELLINK,
            0,
            &interface(index, false),
        )?;
    }
    let peer = [
        interface(0, false),
        attribute(libc::IFLA_IFNAME, &name(OUTSIDE)),
    ]
    .concat();
    let pair = [
        attribute(libc::IFLA_INFO_KIND, b"veth"),
        attribute(libc::IFLA_INFO_DATA, &attribute(VETH_INFO_PEER, &peer)),
    ]
    .concat();
    netlink.request(
        "making the interface",
        libc::RTM_NEWLINK,
        libc::NLM_F_CREATE | libc::NLM_F_EXCL,
        &[
            interface(0, false),
            attribute(libc::IFLA_IFNAME, &name(INSIDE)),
            attribute(libc::IFLA_LINKINFO, &pair),
        ]
        .concat(),
    )?;
    no_offloads(INSIDE)?;
    let inside = index_of(INSIDE)?;
    for index in [index_of(OUTSIDE)?, inside] {
        let mtu = attribute(libc::IFLA_MTU, &u32::from(config.mtu).to_ne_bytes());
        netlink.request(
            "turning the interface on",
            libc::RTM_NEWLINK,
            0,
            &[interface(index, true), mtu].concat(),
        )?;
    }
    let packets = raw(OUTSIDE)?;

    // `struct ifaddrmsg`.
    let mut address = vec![libc::AF_INET as u8, config.prefix, 0, 0];
    address.extend(inside.to_ne_bytes());
    address.extend(attribute(libc::IFA_LOCAL, &config.address.octets()));
    address.extend(attribute(libc::IFA_ADDRESS, &config.address.octets()));
    netlink.request(
        "setting the address",
        libc::RTM_NEWADDR,
        libc::NLM_F_CREATE | libc::NLM_F_REPLACE,
        &address,
    )?;
    // `struct rtmsg`: the default route, by way of the gateway.
    let mut route = vec![
        libc::AF_INET as u8,
        0,
        0,
        0,
        libc::RT_TABLE_MAIN,
        libc::RTPROT_STATIC,
        libc::RT_SCOPE_UNIVERSE,
        libc::RTN_UNICAST,
    ];
    route.extend([0; 4]);
    route.extend(attribute(libc::RTA_GATEWAY, &config.gateway.octets()));
    route.extend(attribute(libc::RTA_OIF, &inside.to_ne_bytes()));
    netlink.request(
        "setting the route",
        libc::RTM_NEWROUTE,
        libc::NLM_F_CREATE | libc::NLM_F_REPLACE,
        &route,
    )?;
    Ok(packets)
}

/// Name `dns` as the resolver, unless the guest has settled that itself. The
/// link to `/proc/net/pnp` is this project's own, for a guest whose kernel
/// was given its network; here it leads nowhere.
fn set_resolver(root: &std::path::Path, dns: Ipv4Addr) -> std::io::Result<()> {
    let path = root.join("etc/resolv.conf");
    match std::fs::read_link(&path) {
        Ok(target) if target == std::path::Path::new("/proc/net/pnp") => {
            std::fs::remove_file(&path)?;
        }
        Ok(_) => return Ok(()),
        Err(_) if path.exists() => return Ok(()),
        Err(_) => {}
    }
    std::fs::write(&path, format!("nameserver {dns}\n"))
}

/// Give the guest its interface and carry its frames until the host hangs up.
///
/// # Errors
///
/// The connection failed. An interface that could not be made is an answer to
/// the host, not an error here.
pub fn serve(fd: RawFd, id: u64, config: &NetworkConfig, early: &[u8]) -> std::io::Result<()> {
    let made = set_up(config).and_then(|packets| {
        set_resolver(std::path::Path::new("/"), config.dns)?;
        Ok(packets)
    });
    let response = Response {
        id,
        version: PROTOCOL_VERSION,
        result: match &made {
            Ok(_) => OpResult::Acknowledged,
            Err(e) => OpResult::Failed {
                message: format!("the guest's network: {e}"),
            },
        },
    };
    write_all_fd(fd, &encode(&response).map_err(std::io::Error::other)?)?;
    let Ok(packets) = made else { return Ok(()) };

    let copy = dup_cloexec(fd);
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor nothing else owns.
    let to_host = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(copy) });
    let sender = packets.try_clone()?;
    std::thread::Builder::new()
        .name("network-out".into())
        .spawn(move || frames_out(&sender, to_host))?;
    let copy = dup_cloexec(fd);
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor nothing else owns.
    let from_host = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(copy) });
    let ended = frames_in(
        early.chain(BufReader::with_capacity(1 << 17, from_host)),
        &packets,
    );
    // The interface goes with its connection. The other thread's read then
    // fails, which ends it.
    if let (Ok(netlink), Ok(index)) = (Netlink::open(), index_of(OUTSIDE)) {
        let _ = netlink.request("removing", libc::RTM_DELLINK, 0, &interface(index, false));
    }
    ended
}

/// The guest's frames, to the host.
fn frames_out(packets: &OwnedFd, mut host: impl Write) {
    let mut wire = vec![0; 4 + MAX_FRAME];
    loop {
        let length = match read_fd(packets.as_raw_fd(), &mut wire[4..]) {
            Ok(length) => length,
            // Said once each time the interface is turned off, which root in
            // the guest may do; it can be turned on again.
            Err(e) if e.raw_os_error() == Some(libc::ENETDOWN) && index_of(OUTSIDE).is_ok() => {
                continue;
            }
            Err(_) => return,
        };
        wire[..4].copy_from_slice(&(length as u32).to_be_bytes());
        if host.write_all(&wire[..4 + length]).is_err() {
            return;
        }
    }
}

/// The host's frames, to the guest, until the host hangs up.
fn frames_in(mut host: impl Read, packets: &OwnedFd) -> std::io::Result<()> {
    let mut frame = vec![0; MAX_FRAME];
    loop {
        let mut length = [0; 4];
        match host.read_exact(&mut length) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let length = u32::from_be_bytes(length) as usize;
        let Some(frame) = frame.get_mut(..length) else {
            return Err(std::io::Error::other("the host sent an oversized frame"));
        };
        host.read_exact(frame)?;
        // A network drops what cannot be sent now: a full queue, a frame over
        // the MTU, an interface that is down.
        // SAFETY: the buffer outlives the call.
        unsafe { libc::write(packets.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attribute_is_padded_but_says_its_own_length() {
        let wire = attribute(3, b"eth0\0");
        assert_eq!(wire.len(), 12);
        assert_eq!(wire[..4], [9u16.to_ne_bytes(), 3u16.to_ne_bytes()].concat());
        assert_eq!(&wire[4..], b"eth0\0\0\0\0");
    }

    #[test]
    fn a_resolver_the_guest_chose_is_kept() {
        let root = std::env::temp_dir().join(format!("ih2-agentd-dns-{}", std::process::id()));
        let etc = root.join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let path = etc.join("resolv.conf");
        let dns = Ipv4Addr::new(10, 0, 2, 3);
        std::os::unix::fs::symlink("/proc/net/pnp", &path).unwrap();
        set_resolver(&root, dns).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "nameserver 10.0.2.3\n"
        );
        std::fs::write(&path, "nameserver 192.0.2.1\n").unwrap();
        set_resolver(&root, dns).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "nameserver 192.0.2.1\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A real interface, in a network of this test's own: needs root.
    #[test]
    fn a_guest_gets_an_interface_whose_frames_reach_the_host() {
        std::thread::spawn(|| {
            // SAFETY: only this thread moves to the new network.
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                eprintln!("skipped: {}", failed("a network of its own"));
                return;
            }
            let config = NetworkConfig {
                address: Ipv4Addr::new(10, 0, 2, 15),
                prefix: 24,
                gateway: Ipv4Addr::new(10, 0, 2, 2),
                dns: Ipv4Addr::new(10, 0, 2, 3),
                mtu: 1500,
            };
            // Twice: the second replaces the first.
            drop(set_up(&config).unwrap());
            let packets = set_up(&config).unwrap();
            // Anything sent beyond the gateway first asks who the gateway is.
            let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
            socket.send_to(b"hello", "192.0.2.1:9").unwrap();
            let mut frame = [0; 2048];
            let arp = (0..50).any(|_| {
                let length = read_fd(packets.as_raw_fd(), &mut frame).unwrap();
                length >= 42 && frame[12..14] == [8, 6] && frame[38..42] == [10, 0, 2, 2]
            });
            assert!(arp, "no question about the gateway was seen");
        })
        .join()
        .unwrap();
    }
}
