//! Wire protocol — must mirror `web/src/protocol.ts`.
//!
//! Pen frames are binary and travel client → server, over the WebSocket and
//! (when available) over an unreliable WebRTC data channel at the same time.
//! Every sample carries an implicit sequence number, so the server simply
//! takes whichever copy arrives first and drops the rest.
//!
//! Frame layout (little-endian):
//!   [0]      frame type (0x02 = pen frame)
//!   [1]      sample count (1..255)
//!   [2..6]   u32 sequence number of the first sample in this frame
//!   [6..14]  f64 client send time, `performance.now()` in milliseconds
//!   [14..]   count × 12-byte samples
//!
//! Sample layout:
//!   [0]      type      (0=down 1=up 2=move 3=cancel 4=enter 5=leave)
//!   [1]      flags     (bit0=contact bit1=barrel bit2=eraser)
//!   [2..4]   x         u16, 0..65535 across the mapped area
//!   [4..6]   y         u16
//!   [6..8]   pressure  u16, curve already applied on the client
//!   [8]      tiltX     i8, degrees -90..90
//!   [9]      tiltY     i8
//!   [10..12] twist     u16, degrees 0..359
//!
//! u16 coordinates give sub-0.1 px resolution on anything up to 6K wide while
//! a whole sample stays at 12 bytes: a second of 240 Hz pen data is ~3 KB.

use serde::{Deserialize, Serialize};

use crate::monitors::Monitor;

pub const FRAME_PEN: u8 = 0x02;
const HEADER_SIZE: usize = 14;
const SAMPLE_SIZE: usize = 12;

pub const EV_DOWN: u8 = 0;
pub const EV_UP: u8 = 1;
pub const EV_MOVE: u8 = 2;
pub const EV_CANCEL: u8 = 3;
pub const EV_ENTER: u8 = 4;
pub const EV_LEAVE: u8 = 5;

const FLAG_CONTACT: u8 = 1 << 0;
const FLAG_BARREL: u8 = 1 << 1;
const FLAG_ERASER: u8 = 1 << 2;

#[derive(Clone, Copy, Debug)]
pub struct PenEvent {
    pub kind: u8,
    pub flags: u8,
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
    pub tilt_x: i8,
    pub tilt_y: i8,
    pub twist: u16,
}

impl PenEvent {
    pub fn contact(&self) -> bool {
        self.flags & FLAG_CONTACT != 0
    }
    pub fn barrel(&self) -> bool {
        self.flags & FLAG_BARREL != 0
    }
    pub fn eraser(&self) -> bool {
        self.flags & FLAG_ERASER != 0
    }
}

#[derive(Debug)]
pub struct PenFrame {
    /// Sequence number of `events[0]`; the rest follow consecutively.
    pub first_seq: u32,
    /// Client clock at send time, in milliseconds.
    pub sent_ms: f64,
    pub events: Vec<PenEvent>,
}

/// Decodes a pen frame. Returns `None` for anything malformed.
pub fn parse_pen_frame(data: &[u8]) -> Option<PenFrame> {
    if data.len() < HEADER_SIZE || data[0] != FRAME_PEN {
        return None;
    }
    let count = data[1] as usize;
    if count == 0 || data.len() < HEADER_SIZE + count * SAMPLE_SIZE {
        return None;
    }
    let first_seq = u32::from_le_bytes(data[2..6].try_into().ok()?);
    let sent_ms = f64::from_le_bytes(data[6..14].try_into().ok()?);
    if !sent_ms.is_finite() {
        return None;
    }

    let mut events = Vec::with_capacity(count);
    for b in data[HEADER_SIZE..HEADER_SIZE + count * SAMPLE_SIZE].chunks_exact(SAMPLE_SIZE) {
        events.push(PenEvent {
            kind: b[0],
            flags: b[1],
            x: u16::from_le_bytes([b[2], b[3]]),
            y: u16::from_le_bytes([b[4], b[5]]),
            pressure: u16::from_le_bytes([b[6], b[7]]),
            tilt_x: b[8] as i8,
            tilt_y: b[9] as i8,
            twist: u16::from_le_bytes([b[10], b[11]]),
        });
    }
    Some(PenFrame { first_seq, sent_ms, events })
}

// --- Control protocol (JSON over WebSocket text frames) ----------------------

/// Client → server.
#[derive(Deserialize)]
pub struct ControlMessage {
    #[serde(rename = "type")]
    pub kind: String,
    /// For "selectMonitors".
    #[serde(rename = "monitorIds", default)]
    pub monitor_ids: Vec<String>,
    /// Client timestamp echoed back by "ping".
    #[serde(default)]
    pub t: f64,
    /// For "rtcOffer".
    #[serde(default)]
    pub sdp: String,
}

/// Per-transport network figures for one reporting interval.
#[derive(Serialize, Default, Clone, Copy)]
pub struct LinkStats {
    /// Frames received on this transport.
    pub frames: u32,
    /// Frames that were the first copy to arrive (carried new samples).
    pub first: u32,
    /// Delay above the best case seen recently, in milliseconds.
    pub avg: f64,
    pub max: f64,
}

/// Server → client.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerMessage<'a> {
    Welcome {
        version: &'a str,
        monitors: &'a [Monitor],
        #[serde(rename = "monitorIds")]
        monitor_ids: &'a [String],
        /// Whether the UDP (WebRTC data channel) transport is available.
        udp: bool,
    },
    Monitors {
        monitors: &'a [Monitor],
        #[serde(rename = "monitorIds")]
        monitor_ids: &'a [String],
    },
    Pong {
        t: f64,
    },
    Replaced,
    RtcAnswer {
        sdp: &'a str,
    },
    /// Stage timings for the last second of pen traffic.
    Stats {
        /// Samples injected.
        samples: u32,
        /// Samples that never arrived on either transport.
        lost: u32,
        /// Frame arrival → last sample injected, microseconds.
        #[serde(rename = "srvAvg")]
        srv_avg: f64,
        #[serde(rename = "srvMax")]
        srv_max: f64,
        ws: LinkStats,
        udp: LinkStats,
    },
}

impl ServerMessage<'_> {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u32, sent: f64, samples: &[[u8; 12]]) -> Vec<u8> {
        let mut v = vec![FRAME_PEN, samples.len() as u8];
        v.extend_from_slice(&seq.to_le_bytes());
        v.extend_from_slice(&sent.to_le_bytes());
        for s in samples {
            v.extend_from_slice(s);
        }
        v
    }

    #[test]
    fn parses_a_frame() {
        let s = [EV_MOVE, 0b101, 0x34, 0x12, 0xff, 0xff, 0x00, 0x80, 0xf6, 45, 0x67, 0x01];
        let f = parse_pen_frame(&frame(7, 1234.5, &[s, s])).unwrap();
        assert_eq!(f.first_seq, 7);
        assert_eq!(f.sent_ms, 1234.5);
        assert_eq!(f.events.len(), 2);
        let e = f.events[1];
        assert_eq!((e.kind, e.x, e.y, e.pressure), (EV_MOVE, 0x1234, 0xffff, 0x8000));
        assert_eq!((e.tilt_x, e.tilt_y, e.twist), (-10, 45, 0x0167));
        assert!(e.contact() && !e.barrel() && e.eraser());
    }

    #[test]
    fn rejects_malformed_frames() {
        let s = [0u8; 12];
        let good = frame(0, 0.0, &[s]);
        assert!(parse_pen_frame(&good[..good.len() - 1]).is_none(), "truncated");
        assert!(parse_pen_frame(&[]).is_none(), "empty");
        let mut wrong_type = good.clone();
        wrong_type[0] = 0x01;
        assert!(parse_pen_frame(&wrong_type).is_none(), "old frame type");
        let mut zero = good.clone();
        zero[1] = 0;
        assert!(parse_pen_frame(&zero).is_none(), "zero count");
        assert!(parse_pen_frame(&frame(0, f64::NAN, &[s])).is_none(), "NaN time");
    }

    #[test]
    fn server_messages_use_the_client_field_names() {
        let json = ServerMessage::Welcome { version: "v1", monitors: &[], monitor_ids: &[], udp: true }.to_json();
        assert_eq!(json, r#"{"type":"welcome","version":"v1","monitors":[],"monitorIds":[],"udp":true}"#);
        assert_eq!(ServerMessage::Replaced.to_json(), r#"{"type":"replaced"}"#);
        assert_eq!(ServerMessage::RtcAnswer { sdp: "x" }.to_json(), r#"{"type":"rtcAnswer","sdp":"x"}"#);
    }
}
