//! A guest's network link as a byte stream.
//!
//! Some guests do not have a virtio-net device for a [`Bridge`](crate::bridge::Bridge)
//! to drain: a wasm machine run by IronUnkernel's `iu --net PATH` hands its
//! guest's Ethernet frames to a Unix socket instead. The framing is QEMU's
//! `-netdev stream`: each frame after its length, a 32-bit big-endian number.
//! passt speaks it too.
//!
//! [`carry`] joins such a stream to a [`HostLink`], which is ordinarily the
//! [`Gateway`](crate::gateway::Gateway). The gateway is then the guest's
//! router, DHCP server and resolver, and decides every connection by the
//! sandbox's policy exactly as it does behind a virtio-net device. Nothing
//! here filters: like the bridge in front of a gateway, it carries frames.
//!
//! ```text
//!   guest eth0 ── iu ── Unix socket ── carry ── Gateway (10.0.2.2) ── policy ── host sockets
//! ```
//!
//! # How it waits
//!
//! Frames from the guest are read as they arrive. Frames for the guest are
//! written when the link signals through [`HostLink::ready`]; a link that
//! cannot signal is polled every [`IDLE`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};

use crate::bridge::HostLink;
use crate::{NetError, Result};

/// The longest frame either way: a 64 KiB IP packet in an Ethernet frame
/// with a VLAN tag.
pub const MAX_FRAME: usize = 65536 + 18;

/// The shortest frame carried: an Ethernet header.
const MIN_FRAME: usize = 14;

/// How often a link that cannot signal is asked for frames.
pub const IDLE: Duration = Duration::from_millis(1);

/// Frames written to the guest before the writer is flushed, so one busy
/// link cannot hold back the frames it already wrote.
const MAX_BURST: usize = 64;

/// What [`carry`] moved.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StreamStats {
    /// Frames from the guest, given to the link.
    pub out_frames: u64,
    /// Frames from the link, written to the guest.
    pub in_frames: u64,
    /// Frames from the guest too short to be Ethernet, dropped.
    pub runts: u64,
}

#[derive(Default)]
struct Counters {
    out_frames: AtomicU64,
    in_frames: AtomicU64,
    runts: AtomicU64,
}

impl Counters {
    fn stats(&self) -> StreamStats {
        StreamStats {
            out_frames: self.out_frames.load(Ordering::Relaxed),
            in_frames: self.in_frames.load(Ordering::Relaxed),
            runts: self.runts.load(Ordering::Relaxed),
        }
    }
}

/// Carry frames between `stream` and `link` until the guest's side closes.
///
/// Returns what was carried when the stream ends cleanly (the machine
/// stopped).
///
/// # Errors
///
/// A frame longer than [`MAX_FRAME`] from the guest: the stream has lost its
/// framing, and nothing after it can be trusted to start on a frame. Also a
/// stream that fails mid-frame, and a link that fails.
pub async fn carry<S, L>(stream: S, link: &L) -> Result<StreamStats>
where
    S: AsyncRead + AsyncWrite + Unpin,
    L: HostLink + ?Sized,
{
    carry_with_wake(stream, link, || {}).await
}

/// Like [`carry`], calling `on_to_guest` right before writing each inbound
/// frame to the guest's stream (for example, to wake a `SIGSTOP`ped wasm
/// machine from standby when peer network traffic arrives).
///
/// # Errors
///
/// Same as [`carry`].
pub async fn carry_with_wake<S, L, F>(stream: S, link: &L, on_to_guest: F) -> Result<StreamStats>
where
    S: AsyncRead + AsyncWrite + Unpin,
    L: HostLink + ?Sized,
    F: Fn() + Send + Sync,
{
    let (reader, writer) = tokio::io::split(stream);
    let counters = Counters::default();
    tokio::select! {
        ended = guest_to_link(reader, link, &counters) => ended.map(|()| counters.stats()),
        failed = link_to_guest(writer, link, &counters, &on_to_guest) => Err(failed),
    }
}

async fn guest_to_link<R, L>(mut reader: R, link: &L, counters: &Counters) -> Result<()>
where
    R: AsyncRead + Unpin,
    L: HostLink + ?Sized,
{
    let mut frame = Vec::with_capacity(2048);
    loop {
        let len = match reader.read_u32().await {
            Ok(len) => len as usize,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if len > MAX_FRAME {
            return Err(NetError::Network(format!(
                "the guest's stream sent a {len}-byte frame; the longest is {MAX_FRAME}"
            )));
        }
        frame.resize(len, 0);
        reader.read_exact(&mut frame).await?;
        if len < MIN_FRAME {
            counters.runts.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        link.send(&frame).await?;
        counters.out_frames.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runs until the link or the stream fails; returns why.
async fn link_to_guest<W, L, F>(
    writer: W,
    link: &L,
    counters: &Counters,
    on_to_guest: &F,
) -> NetError
where
    W: AsyncWrite + Unpin,
    L: HostLink + ?Sized,
    F: Fn() + Send + Sync,
{
    let mut writer = BufWriter::new(writer);
    let ready = link.ready();
    loop {
        // Armed before the link is drained, so a frame that arrives between
        // the drain and the wait still ends the wait.
        let notified = ready.as_ref().map(|r| r.notified());
        tokio::pin!(notified);
        if let Some(n) = notified.as_mut().as_pin_mut() {
            n.enable();
        }

        let mut wrote = 0;
        loop {
            let frame = match link.recv().await {
                Ok(frame) => frame,
                Err(e) => return e,
            };
            if frame.is_empty() {
                break;
            }
            if frame.len() > MAX_FRAME {
                continue;
            }
            on_to_guest();
            let written = async {
                writer.write_u32(frame.len() as u32).await?;
                writer.write_all(&frame).await
            };
            if let Err(e) = written.await {
                return e.into();
            }
            counters.in_frames.fetch_add(1, Ordering::Relaxed);
            wrote += 1;
            if wrote % MAX_BURST == 0 {
                if let Err(e) = writer.flush().await {
                    return e.into();
                }
            }
        }
        if wrote > 0 {
            if let Err(e) = writer.flush().await {
                return e.into();
            }
        }

        match notified.as_pin_mut() {
            Some(n) => {
                // The backstop, in case a link signals less often than it has
                // frames.
                let _ = tokio::time::timeout(Duration::from_millis(100), n).await;
            }
            None => tokio::time::sleep(IDLE).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    use parking_lot::Mutex;
    use tokio::io::DuplexStream;

    /// A link that keeps frames in queues and signals like the gateway.
    #[derive(Default)]
    struct QueueLink {
        sent: Mutex<Vec<Vec<u8>>>,
        waiting: Mutex<VecDeque<Vec<u8>>>,
        ready: Arc<tokio::sync::Notify>,
    }

    impl QueueLink {
        fn offer(&self, frame: Vec<u8>) {
            self.waiting.lock().push_back(frame);
            self.ready.notify_one();
        }
    }

    #[async_trait::async_trait]
    impl HostLink for QueueLink {
        async fn send(&self, frame: &[u8]) -> Result<usize> {
            self.sent.lock().push(frame.to_vec());
            Ok(frame.len())
        }

        async fn recv(&self) -> Result<Vec<u8>> {
            Ok(self.waiting.lock().pop_front().unwrap_or_default())
        }

        fn ready(&self) -> Option<Arc<tokio::sync::Notify>> {
            Some(Arc::clone(&self.ready))
        }
    }

    fn framed(frame: &[u8]) -> Vec<u8> {
        [&(frame.len() as u32).to_be_bytes()[..], frame].concat()
    }

    async fn read_frame(guest: &mut DuplexStream) -> Vec<u8> {
        let len = guest.read_u32().await.unwrap() as usize;
        let mut frame = vec![0; len];
        guest.read_exact(&mut frame).await.unwrap();
        frame
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what} did not happen");
    }

    #[tokio::test]
    async fn frames_cross_both_ways_and_a_closed_stream_ends_it() {
        let link = Arc::new(QueueLink::default());
        let (mut guest, ours) = tokio::io::duplex(1 << 20);
        let carried = {
            let link = Arc::clone(&link);
            tokio::spawn(async move { carry(ours, link.as_ref()).await })
        };

        guest.write_all(&framed(&[0xab; 60])).await.unwrap();
        guest.write_all(&framed(&[0xcd; 1514])).await.unwrap();
        eventually("two frames reaching the link", || {
            link.sent.lock().len() == 2
        })
        .await;
        assert_eq!(link.sent.lock()[1], vec![0xcd; 1514]);

        // Offered while the carrier waits: the link's signal must wake it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        link.offer(vec![0x11; 42]);
        assert_eq!(read_frame(&mut guest).await, vec![0x11; 42]);

        drop(guest);
        let stats = carried.await.unwrap().unwrap();
        assert_eq!(
            stats,
            StreamStats {
                out_frames: 2,
                in_frames: 1,
                runts: 0
            }
        );
    }

    #[tokio::test]
    async fn a_burst_for_the_guest_arrives_whole_and_in_order() {
        let link = Arc::new(QueueLink::default());
        let (mut guest, ours) = tokio::io::duplex(1 << 16);
        let carrier = {
            let link = Arc::clone(&link);
            tokio::spawn(async move { carry(ours, link.as_ref()).await })
        };
        for i in 0..300u32 {
            let mut frame = vec![0u8; 1000];
            frame[..4].copy_from_slice(&i.to_be_bytes());
            link.offer(frame);
        }
        for i in 0..300u32 {
            let frame = read_frame(&mut guest).await;
            assert_eq!(frame[..4], i.to_be_bytes(), "frame {i} in order");
        }
        carrier.abort();
    }

    #[tokio::test]
    async fn a_runt_is_counted_and_dropped() {
        let link = Arc::new(QueueLink::default());
        let (mut guest, ours) = tokio::io::duplex(1 << 16);
        let carried = {
            let link = Arc::clone(&link);
            tokio::spawn(async move { carry(ours, link.as_ref()).await })
        };
        guest.write_all(&framed(&[1; 13])).await.unwrap();
        guest.write_all(&framed(&[2; 14])).await.unwrap();
        drop(guest);
        let stats = carried.await.unwrap().unwrap();
        assert_eq!((stats.runts, stats.out_frames), (1, 1));
        assert_eq!(*link.sent.lock(), vec![vec![2; 14]]);
    }

    #[tokio::test]
    async fn a_frame_too_long_ends_it_with_an_error() {
        let link = QueueLink::default();
        let (mut guest, ours) = tokio::io::duplex(1 << 16);
        guest
            .write_all(&(MAX_FRAME as u32 + 1).to_be_bytes())
            .await
            .unwrap();
        let ended = carry(ours, &link).await;
        assert!(ended.is_err(), "{ended:?}");
        assert!(link.sent.lock().is_empty());
    }

    #[tokio::test]
    async fn the_gateway_answers_a_guest_on_a_stream() {
        use crate::gateway::Gateway;
        use crate::network_policy::{NetworkPolicy, Verdict};

        let gateway = Arc::new(
            Gateway::builder(NetworkPolicy::new(Verdict::Deny))
                .build()
                .unwrap(),
        );
        let (mut guest, ours) = tokio::io::duplex(1 << 16);
        let carrier = {
            let gateway = Arc::clone(&gateway);
            tokio::spawn(async move { carry(ours, gateway.as_ref()).await })
        };

        // ARP: who has 10.0.2.2? Tell 10.0.2.15.
        let mac = [0x02, 0, 0, 0xa1, 0xb2, 0xc3];
        let mut arp = vec![0xff; 6];
        arp.extend_from_slice(&mac);
        arp.extend_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0x00, 6, 4, 0, 1]);
        arp.extend_from_slice(&mac);
        arp.extend_from_slice(&[10, 0, 2, 15]);
        arp.extend_from_slice(&[0; 6]);
        arp.extend_from_slice(&[10, 0, 2, 2]);
        guest.write_all(&framed(&arp)).await.unwrap();

        let reply = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut guest))
            .await
            .expect("the gateway answers within 10 s");
        assert_eq!(reply[..6], mac, "addressed to the guest");
        assert_eq!(reply[12..14], [0x08, 0x06], "an ARP frame");
        assert_eq!(reply[20..22], [0, 2], "a reply");
        assert_eq!(reply[28..32], [10, 0, 2, 2], "for the gateway's address");
        carrier.abort();
    }

    #[tokio::test]
    async fn carry_with_wake_invokes_callback_before_delivering_inbound_frames() {
        let link = Arc::new(QueueLink::default());
        let wakes = Arc::new(AtomicU64::new(0));
        let (mut guest, ours) = tokio::io::duplex(1 << 16);
        let carried = {
            let link = Arc::clone(&link);
            let wakes = Arc::clone(&wakes);
            tokio::spawn(async move {
                carry_with_wake(ours, link.as_ref(), move || {
                    wakes.fetch_add(1, Ordering::Relaxed);
                })
                .await
            })
        };
        link.offer(vec![0xaa; 20]);
        let got = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut guest))
            .await
            .expect("frame arrives");
        assert_eq!(got, vec![0xaa; 20]);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        drop(guest);
        let stats = carried.await.unwrap().unwrap();
        assert_eq!(stats.in_frames, 1);
    }
}
