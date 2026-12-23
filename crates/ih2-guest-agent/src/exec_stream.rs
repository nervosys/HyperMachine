//! What a connection carries once [`crate::Operation::ExecStream`] has been
//! acknowledged: one program's standard streams, as raw bytes, and how it
//! ended.
//!
//! ```text
//! kind u8 | len u32 (big-endian) | len bytes
//! ```
//!
//! Output is never decoded, buffered beyond one read, or dropped: a program
//! that prints faster than the host reads is held up by its own pipe, as it
//! would be locally. The guest ends the exchange with [`Frame::Exit`], so a
//! connection that ends without one says the guest went away, not that the
//! program finished.

use std::io;

/// The most one frame carries.
pub const MAX_PAYLOAD: usize = 64 * 1024;

const HEADER: usize = 5;

/// One message. The host sends [`Frame::Stdin`] and [`Frame::Signal`]; the
/// guest sends the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Bytes for the program's standard input; none at all is end-of-file.
    Stdin(Vec<u8>),
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// The program exited with this code. The last frame.
    Exit(i32),
    /// The program was ended by this signal. The last frame.
    Killed(i32),
    /// Send this signal to the program and its process group. It waits its
    /// turn behind input the program has not read yet; hanging up does not.
    Signal(i32),
}

impl Frame {
    fn kind(&self) -> u8 {
        match self {
            Self::Stdin(_) => 0,
            Self::Stdout(_) => 1,
            Self::Stderr(_) => 2,
            Self::Exit(_) => 3,
            Self::Killed(_) => 4,
            Self::Signal(_) => 5,
        }
    }

    /// The frame's bytes.
    ///
    /// # Errors
    ///
    /// More than [`MAX_PAYLOAD`] bytes: the caller sends several frames.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let number;
        let payload: &[u8] = match self {
            Self::Stdin(data) | Self::Stdout(data) | Self::Stderr(data) => data,
            Self::Exit(n) | Self::Killed(n) | Self::Signal(n) => {
                number = n.to_be_bytes();
                &number
            }
        };
        if payload.len() > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too much for one frame",
            ));
        }
        let mut wire = Vec::with_capacity(HEADER + payload.len());
        wire.push(self.kind());
        wire.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        wire.extend_from_slice(payload);
        Ok(wire)
    }
}

/// Frames out of bytes that arrive in any pieces.
#[derive(Debug, Default)]
pub struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    /// Take what arrived.
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// The next whole frame, or `None` until more arrives.
    ///
    /// # Errors
    ///
    /// The bytes are not this protocol's. Nothing after them can be trusted.
    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        let bad = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidData, why.to_string()));
        let Some((header, rest)) = self.pending.split_first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let [kind, a, b, c, d] = *header;
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        if length > MAX_PAYLOAD {
            return bad("an oversized frame");
        }
        let Some(payload) = rest.get(..length) else {
            return Ok(None);
        };
        let number = || <[u8; 4]>::try_from(payload).map(i32::from_be_bytes);
        let frame = match kind {
            0 => Frame::Stdin(payload.to_vec()),
            1 => Frame::Stdout(payload.to_vec()),
            2 => Frame::Stderr(payload.to_vec()),
            3..=5 => {
                let Ok(n) = number() else {
                    return bad("a number that is not four bytes");
                };
                match kind {
                    3 => Frame::Exit(n),
                    4 => Frame::Killed(n),
                    _ => Frame::Signal(n),
                }
            }
            _ => return bad("an unknown kind of frame"),
        };
        self.pending.drain(..HEADER + length);
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_arriving_a_byte_at_a_time() {
        let frames = [
            Frame::Stdin(Vec::new()),
            Frame::Stdout(vec![0, 255, 13, 10, 0xc3]),
            Frame::Stderr(vec![7; MAX_PAYLOAD]),
            Frame::Signal(15),
            Frame::Killed(9),
            Frame::Exit(-1),
        ];
        let mut decoder = Decoder::default();
        let mut got = Vec::new();
        for byte in frames.iter().flat_map(|f| f.encode().unwrap()) {
            decoder.push(&[byte]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                got.push(frame);
            }
        }
        assert_eq!(got, frames);
    }

    #[test]
    fn what_is_not_a_frame_is_an_error() {
        for wire in [
            vec![9, 0, 0, 0, 0],
            vec![1, 0xff, 0, 0, 0],
            vec![3, 0, 0, 0, 1, 0],
        ] {
            let mut decoder = Decoder::default();
            decoder.push(&wire);
            assert!(decoder.next_frame().is_err(), "{wire:?}");
        }
        assert!(Frame::Stdout(vec![0; MAX_PAYLOAD + 1]).encode().is_err());
    }
}
