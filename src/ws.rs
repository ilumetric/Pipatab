//! Minimal server-side WebSocket framing (RFC 6455).
//!
//! Hand-rolled on purpose: reads block with no timeout (a receive timeout on
//! a Windows TCP socket leaves it in an undefined state), and writes are
//! whole frames issued from one writer thread, so nothing here needs a
//! shared lock or can interleave.

use std::io::{self, Read, Write};

use base64::Engine;
use sha1::{Digest, Sha1};

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// `Sec-WebSocket-Accept` value for a client's `Sec-WebSocket-Key`.
pub fn accept_key(client_key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(client_key.trim().as_bytes());
    sha.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(sha.finalize())
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reassembles messages from client frames. The partial message is kept
/// across calls, because a control frame may arrive between two fragments.
#[derive(Default)]
pub struct Reader {
    assembled: Vec<u8>,
    assembled_op: Option<u8>,
}

impl Reader {
    /// Reads one complete message. `max_size` bounds the total payload;
    /// anything larger is a broken or hostile client.
    pub fn read(&mut self, r: &mut impl Read, max_size: usize) -> io::Result<Message> {
        loop {
            let mut head = [0u8; 2];
            r.read_exact(&mut head)?;
            let fin = head[0] & 0x80 != 0;
            if head[0] & 0x70 != 0 {
                return Err(invalid("reserved bits set (no extension was negotiated)"));
            }
            let opcode = head[0] & 0x0F;
            if head[1] & 0x80 == 0 {
                return Err(invalid("client frame is not masked"));
            }

            let mut len = (head[1] & 0x7F) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                r.read_exact(&mut b)?;
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                len = u64::from_be_bytes(b);
            }
            if len > max_size as u64 || self.assembled.len() as u64 + len > max_size as u64 {
                return Err(invalid("message too large"));
            }

            let mut mask = [0u8; 4];
            r.read_exact(&mut mask)?;
            let mut payload = vec![0u8; len as usize];
            r.read_exact(&mut payload)?;
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }

            match opcode {
                OP_CLOSE => return Ok(Message::Close),
                OP_PING => return Ok(Message::Ping(payload)),
                OP_PONG => return Ok(Message::Pong),
                OP_TEXT | OP_BINARY => {
                    if self.assembled_op.is_some() {
                        return Err(invalid("new message started inside a fragmented one"));
                    }
                    if fin {
                        return finish(opcode, payload);
                    }
                    self.assembled_op = Some(opcode);
                    self.assembled = payload;
                }
                OP_CONTINUATION => {
                    let Some(op) = self.assembled_op else {
                        return Err(invalid("continuation without a first fragment"));
                    };
                    self.assembled.extend_from_slice(&payload);
                    if fin {
                        self.assembled_op = None;
                        return finish(op, std::mem::take(&mut self.assembled));
                    }
                }
                _ => return Err(invalid("unknown opcode")),
            }
        }
    }
}

fn finish(opcode: u8, payload: Vec<u8>) -> io::Result<Message> {
    if opcode == OP_TEXT {
        String::from_utf8(payload).map(Message::Text).map_err(|_| invalid("text frame is not UTF-8"))
    } else {
        Ok(Message::Binary(payload))
    }
}

/// Writes one unmasked server frame in a single `write_all`.
fn write_frame(w: &mut impl Write, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => frame.push(n as u8),
        n if n <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

pub fn write_text(w: &mut impl Write, text: &str) -> io::Result<()> {
    write_frame(w, OP_TEXT, text.as_bytes())
}

pub fn write_ping(w: &mut impl Write) -> io::Result<()> {
    write_frame(w, OP_PING, &[])
}

pub fn write_pong(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    // Control frame payloads are capped at 125 bytes.
    write_frame(w, OP_PONG, &payload[..payload.len().min(125)])
}

pub fn write_close(w: &mut impl Write) -> io::Result<()> {
    write_frame(w, OP_CLOSE, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a masked client frame.
    fn client_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x12, 0x34, 0x56, 0x78];
        let mut f = vec![(if fin { 0x80 } else { 0 }) | opcode];
        if payload.len() < 126 {
            f.push(0x80 | payload.len() as u8);
        } else {
            f.push(0x80 | 126);
            f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        f
    }

    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn reads_binary_text_and_extended_length() {
        let big = vec![7u8; 300];
        let mut stream = client_frame(true, OP_BINARY, &[1, 2, 3]);
        stream.extend(client_frame(true, OP_TEXT, "привет".as_bytes()));
        stream.extend(client_frame(true, OP_BINARY, &big));
        let mut r = &stream[..];
        let mut reader = Reader::default();
        assert_eq!(reader.read(&mut r, 1024).unwrap(), Message::Binary(vec![1, 2, 3]));
        assert_eq!(reader.read(&mut r, 1024).unwrap(), Message::Text("привет".into()));
        assert_eq!(reader.read(&mut r, 1024).unwrap(), Message::Binary(big));
    }

    #[test]
    fn reassembles_fragments_around_a_ping() {
        let mut stream = client_frame(false, OP_TEXT, b"hel");
        stream.extend(client_frame(true, OP_PING, b"p"));
        stream.extend(client_frame(true, OP_CONTINUATION, b"lo"));
        let mut r = &stream[..];
        let mut reader = Reader::default();
        assert_eq!(reader.read(&mut r, 1024).unwrap(), Message::Ping(b"p".to_vec()));
        assert_eq!(reader.read(&mut r, 1024).unwrap(), Message::Text("hello".into()));
    }

    #[test]
    fn rejects_unmasked_oversized_and_reserved() {
        let read = |bytes: &[u8], max| Reader::default().read(&mut &bytes[..], max);
        assert!(read(&[0x82u8, 0x01, 0xff], 1024).is_err(), "unmasked");
        assert!(read(&client_frame(true, OP_BINARY, &[0; 64]), 16).is_err(), "too large");
        let mut rsv = client_frame(true, OP_BINARY, &[1]);
        rsv[0] |= 0x40;
        assert!(read(&rsv, 1024).is_err(), "reserved bit");
    }

    #[test]
    fn writes_server_frames() {
        let mut out = Vec::new();
        write_text(&mut out, "hi").unwrap();
        assert_eq!(out, [0x81, 2, b'h', b'i']);
        let mut out = Vec::new();
        write_text(&mut out, &"x".repeat(200)).unwrap();
        assert_eq!(&out[..4], &[0x81, 126, 0, 200]);
        assert_eq!(out.len(), 204);
    }
}
