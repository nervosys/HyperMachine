//! A sandbox gateway for one guest on a Unix socket.
//!
//! ```text
//! stream_gateway SOCKET ALLOWED_NAME HTTP_ADDR
//! iu run unkernel.wasm --net SOCKET
//! ```
//!
//! Listens on SOCKET for one guest link in QEMU's stream framing (what
//! IronUnkernel's `iu --net` speaks), and puts a [`Gateway`] at its far end
//! with the policy "ALLOWED_NAME, nothing else". The guest gets its address
//! by DHCP and its resolver from the gateway.
//!
//! ALLOWED_NAME resolves to 93.184.216.34, and a connection to port 80 there
//! is dialled to HTTP_ADDR on this host instead, so a check needs no
//! Internet. `refused.test` resolves to 93.184.216.35, which the policy
//! refuses. Every other name is unknown.
//!
//! Prints `listening` when ready and, when the guest's side closes, what was
//! carried and every decision the gateway made, one per line. This is how
//! `tools/check-wasm-gateway.py` shows a wasm machine's network is decided by
//! the same gateway as a VM's.
//!
//! `STREAM_GATEWAY_TRACE=1` prints every frame crossing, one line each, on
//! standard error.
//!
//! Unix only: it listens on a Unix socket. Elsewhere it says so and exits.

#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use hv2_net::bridge::HostLink;
use hv2_net::gateway::{Dialer, Gateway, Resolver, Upstream};
use hv2_net::network_policy::{NetworkPolicy, Verdict};
use hv2_net::stream_link;

const ALLOWED: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);
const REFUSED: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 35);

struct Names(HashMap<String, IpAddr>);

#[async_trait::async_trait]
impl Resolver for Names {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        self.0
            .get(name)
            .map(|ip| vec![*ip])
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

/// Port 80 at the allowed address is the local HTTP server; nothing else
/// is reachable.
struct Local(SocketAddr);

#[async_trait::async_trait]
impl Dialer for Local {
    async fn dial(&self, destination: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        if destination != SocketAddr::new(IpAddr::V4(ALLOWED), 80) {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        Ok(Box::new(tokio::net::TcpStream::connect(self.0).await?))
    }
}

/// One line about a frame: its type and, for IPv4, protocol and addresses.
fn describe(frame: &[u8]) -> String {
    let kind = u16::from_be_bytes([frame[12], frame[13]]);
    let mut text = format!(
        "{} -> {} type {kind:#06x} len {}",
        hex(&frame[6..12]),
        hex(&frame[..6]),
        frame.len()
    );
    if kind == 0x0800 && frame.len() >= 34 {
        let ip = &frame[14..];
        text += &format!(
            " proto {} {}.{}.{}.{} -> {}.{}.{}.{}",
            ip[9], ip[12], ip[13], ip[14], ip[15], ip[16], ip[17], ip[18], ip[19]
        );
    } else if kind == 0x0806 && frame.len() >= 42 {
        let a = &frame[14..];
        text += &format!(
            " arp op {} {}.{}.{}.{} asks/tells {}.{}.{}.{}",
            a[7], a[14], a[15], a[16], a[17], a[24], a[25], a[26], a[27]
        );
    }
    text
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The gateway, with every frame through it printed (`STREAM_GATEWAY_TRACE`).
struct Traced<'a>(&'a Gateway);

#[async_trait::async_trait]
impl HostLink for Traced<'_> {
    async fn send(&self, frame: &[u8]) -> hv2_net::Result<usize> {
        eprintln!("trace guest> {}", describe(frame));
        self.0.send(frame).await
    }

    async fn recv(&self) -> hv2_net::Result<Vec<u8>> {
        let frame = self.0.recv().await?;
        if !frame.is_empty() {
            eprintln!("trace <guest {}", describe(&frame));
        }
        Ok(frame)
    }

    fn ready(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.0.ready()
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("stream_gateway listens on a Unix socket, so it needs a Unix host");
}

#[cfg(unix)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [socket, allowed, http] = args.as_slice() else {
        eprintln!("usage: stream_gateway SOCKET ALLOWED_NAME HTTP_ADDR");
        std::process::exit(2);
    };
    let http: SocketAddr = http.parse()?;

    let policy =
        NetworkPolicy::from_e2b(None, std::slice::from_ref(allowed), &[], &[], Verdict::Deny)?;
    let names = Names(HashMap::from([
        (allowed.clone(), IpAddr::V4(ALLOWED)),
        ("refused.test".to_string(), IpAddr::V4(REFUSED)),
    ]));
    let gateway = Gateway::builder(policy)
        .resolver(Arc::new(names))
        .dialer(Arc::new(Local(http)))
        .build()?;

    let _ = std::fs::remove_file(socket);
    let listener = tokio::net::UnixListener::bind(socket)?;
    println!("listening");
    let (stream, _) = listener.accept().await?;
    let carried = if std::env::var_os("STREAM_GATEWAY_TRACE").is_some() {
        stream_link::carry(stream, &Traced(&gateway)).await
    } else {
        stream_link::carry(stream, &gateway).await
    };
    println!("carried {carried:?}");
    let stats = gateway.handle().stats();
    println!("stats {stats:?}");
    for d in gateway.handle().decisions() {
        println!(
            "decision {} {} {} {:?} {}",
            d.kind,
            d.destination,
            d.name.as_deref().unwrap_or("-"),
            d.verdict,
            d.reason
        );
    }
    Ok(())
}
