// Wire protocol — must mirror src/protocol.rs.
//
// Pen frame (little-endian):
//   [0]      0x02
//   [1]      sample count u8
//   [2..6]   u32 sequence number of the first sample
//   [6..14]  f64 send time, performance.now() in ms
//   [14..]   count × 12-byte samples
// Sample:    type u8 | flags u8 | x u16 | y u16 | pressure u16 |
//            tiltX i8 | tiltY i8 | twist u16
//
// Every sample has a sequence number, so the same samples can travel over
// both transports (and be repeated in later UDP packets) — the server takes
// each one once, from whichever copy arrives first.

export const enum EvType {
    Down = 0,
    Up = 1,
    Move = 2,
    Cancel = 3,
    Enter = 4,
    Leave = 5,
}

export const FLAG_CONTACT = 1 << 0;
export const FLAG_BARREL = 1 << 1;
export const FLAG_ERASER = 1 << 2;

export interface PenSample {
    type: EvType;
    flags: number;
    x: number; // 0..1
    y: number; // 0..1
    pressure: number; // 0..1, curve already applied
    tiltX: number; // -90..90
    tiltY: number; // -90..90
    twist: number; // 0..359
}

const FRAME_PEN = 0x02;
const HEADER_SIZE = 14;
const SAMPLE_SIZE = 12;
export const MAX_BATCH = 255;

// How many already-sent samples each UDP packet repeats. A lost packet is
// then repaired by the next one instead of waiting for the WebSocket copy.
// Wi-Fi loses packets in bursts, and the server cannot go back: once a newer
// sample has been drawn, an older one that arrives later is useless. 32
// samples are ~130 ms of pen data, so a burst that long still leaves no hole
// in the stroke, at ~450 bytes per packet.
const REDUNDANCY = 32;
// Stay inside one Wi-Fi/Ethernet packet: a fragmented datagram is lost whole
// if any fragment is.
const MAX_DATAGRAM = 1100;

export interface EncodedFrame {
    /** The new samples only — for the reliable WebSocket. */
    plain: ArrayBuffer;
    /** New samples preceded by recent ones — for UDP. Null when not wanted or too large. */
    redundant: ArrayBuffer | null;
}

function clamp(v: number, lo: number, hi: number): number {
    return v < lo ? lo : v > hi ? hi : v;
}

function writeHeader(view: DataView, count: number, firstSeq: number, sendTime: number): void {
    view.setUint8(0, FRAME_PEN);
    view.setUint8(1, count);
    view.setUint32(2, firstSeq >>> 0, true);
    view.setFloat64(6, sendTime, true);
}

/** Numbers samples and builds frames; keeps the tail needed for redundancy. */
export class PenEncoder {
    private nextSeq = 0;
    private readonly scratch = new Uint8Array(MAX_BATCH * SAMPLE_SIZE);
    private readonly scratchView = new DataView(this.scratch.buffer);
    private readonly history = new Uint8Array(REDUNDANCY * SAMPLE_SIZE);
    private historyCount = 0;

    encode(samples: PenSample[], wantRedundant: boolean): EncodedFrame {
        const count = Math.min(samples.length, MAX_BATCH);
        const view = this.scratchView;
        for (let i = 0; i < count; i++) {
            const s = samples[i];
            const off = i * SAMPLE_SIZE;
            view.setUint8(off, s.type);
            view.setUint8(off + 1, s.flags);
            view.setUint16(off + 2, Math.round(clamp(s.x, 0, 1) * 65535), true);
            view.setUint16(off + 4, Math.round(clamp(s.y, 0, 1) * 65535), true);
            view.setUint16(off + 6, Math.round(clamp(s.pressure, 0, 1) * 65535), true);
            view.setInt8(off + 8, Math.round(clamp(s.tiltX, -90, 90)));
            view.setInt8(off + 9, Math.round(clamp(s.tiltY, -90, 90)));
            view.setUint16(off + 10, ((Math.round(s.twist) % 360) + 360) % 360, true);
        }
        const fresh = this.scratch.subarray(0, count * SAMPLE_SIZE);
        const firstSeq = this.nextSeq;
        const now = performance.now();

        const plain = new Uint8Array(HEADER_SIZE + fresh.length);
        writeHeader(new DataView(plain.buffer), count, firstSeq, now);
        plain.set(fresh, HEADER_SIZE);

        let redundant: ArrayBuffer | null = null;
        if (wantRedundant && plain.length <= MAX_DATAGRAM) {
            const room = Math.floor((MAX_DATAGRAM - plain.length) / SAMPLE_SIZE);
            const repeat = Math.max(0, Math.min(this.historyCount, MAX_BATCH - count, room));
            const packet = new Uint8Array(HEADER_SIZE + (repeat + count) * SAMPLE_SIZE);
            writeHeader(new DataView(packet.buffer), repeat + count, firstSeq - repeat, now);
            // The newest `repeat` samples sit at the end of the history.
            const histEnd = this.historyCount * SAMPLE_SIZE;
            packet.set(this.history.subarray(histEnd - repeat * SAMPLE_SIZE, histEnd), HEADER_SIZE);
            packet.set(fresh, HEADER_SIZE + repeat * SAMPLE_SIZE);
            redundant = packet.buffer;
        }

        this.remember(fresh, count);
        this.nextSeq = (firstSeq + count) >>> 0;
        return { plain: plain.buffer, redundant };
    }

    /** Keeps the newest REDUNDANCY samples, oldest first. */
    private remember(fresh: Uint8Array, count: number): void {
        if (count >= REDUNDANCY) {
            this.history.set(fresh.subarray((count - REDUNDANCY) * SAMPLE_SIZE));
            this.historyCount = REDUNDANCY;
            return;
        }
        const keep = Math.min(this.historyCount, REDUNDANCY - count);
        const histEnd = this.historyCount * SAMPLE_SIZE;
        this.history.copyWithin(0, histEnd - keep * SAMPLE_SIZE, histEnd);
        this.history.set(fresh, keep * SAMPLE_SIZE);
        this.historyCount = keep + count;
    }
}

// --- Control messages (JSON) ------------------------------------------------

export interface MonitorInfo {
    id: string;
    name: string;
    width: number;
    height: number;
    left: number;
    top: number;
    primary: boolean;
}

/** Network figures for one transport over the last second. */
export interface LinkStats {
    /** Frames the server received on this transport. */
    frames: number;
    /** Frames that were the first copy to arrive. */
    first: number;
    /** Delay above the best case seen recently, ms. */
    avg: number;
    max: number;
}

export interface StageStats {
    /** Samples injected. */
    samples: number;
    /** Samples that arrived on neither transport. */
    lost: number;
    /** Frame arrival → last sample handed to Windows, microseconds. */
    srvAvg: number;
    srvMax: number;
    ws: LinkStats;
    udp: LinkStats;
}

export type ServerMessage =
    | { type: "welcome"; version: string; monitors: MonitorInfo[]; monitorIds: string[]; udp?: boolean }
    | { type: "monitors"; monitors: MonitorInfo[]; monitorIds: string[] }
    | { type: "pong"; t: number }
    | { type: "replaced" }
    | { type: "rtcAnswer"; sdp: string }
    | ({ type: "stats" } & StageStats);
