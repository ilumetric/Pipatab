import { EncodedFrame, MonitorInfo, ServerMessage, StageStats } from "./protocol.js";

// Connection lifecycle: connect → open → (pen traffic) → close → backoff →
// reconnect. A "replaced" message (another device took over) parks the
// transport until the user explicitly resumes.
//
// Pen frames travel over the WebSocket and, when the server offers it, over
// an unreliable WebRTC data channel (UDP) as well. The server uses whichever
// copy of a sample arrives first, so UDP only ever shortens the wait: one
// lost Wi-Fi packet stalls TCP until it is retransmitted, but not UDP. If the
// data channel never opens or dies, the WebSocket copy is all there is —
// exactly the behaviour without UDP — and nothing has to be switched.

export type ConnState = "connecting" | "online" | "offline" | "replaced";

export interface TransportEvents {
    onState(state: ConnState, attempt: number): void;
    onMonitors(monitors: MonitorInfo[], selectedIds: string[], isWelcome: boolean): void;
    onLatency(rttMs: number): void;
    onVersion(version: string): void;
    /** The UDP data channel opened or closed. */
    onUdp(open: boolean): void;
    /** Per-second stage timings measured by the server. */
    onStats(stats: StageStats): void;
}

const PING_INTERVAL_MS = 2000;
// Force a reconnect when nothing (not even a pong) arrived for this long.
const STALE_TIMEOUT_MS = 8000;
// Abort sockets stuck in CONNECTING: an iPad waking before Wi-Fi is back up
// can leave one hanging for tens of seconds, and nudge() can't help until
// the browser gives up on its own.
const CONNECT_TIMEOUT_MS = 5000;
const BACKOFF_BASE_MS = 300;
const BACKOFF_MAX_MS = 4000;
// If this much is stuck in the socket buffer, the link is congested —
// hover packets get dropped first.
export const BACKPRESSURE_LIMIT = 128 * 1024;
// A data channel that cannot drain is not helping; skip it until it does.
const UDP_BACKPRESSURE_LIMIT = 16 * 1024;
// After the data channel fails, wait this long before negotiating a new one.
const UDP_RETRY_MS = 10000;

/** Trickle ICE is not used: the server answers with its one address and learns ours from the first packet. */
function stripCandidates(sdp: string): string {
    return sdp
        .split("\r\n")
        .filter((line) => !line.startsWith("a=candidate:") && line !== "a=end-of-candidates")
        .join("\r\n");
}

export class Transport {
    private ws: WebSocket | null = null;
    private state: ConnState = "offline";
    private attempt = 0;
    private reconnectTimer: number | null = null;
    private pingTimer: number | null = null;
    private lastActivity = 0;
    private parked = false;
    private pc: RTCPeerConnection | null = null;
    private dc: RTCDataChannel | null = null;
    private udpOpen = false;
    private udpRetryTimer: number | null = null;
    private serverVersion: string | null = null;

    constructor(private events: TransportEvents) {}

    connect(): void {
        this.parked = false;
        this.clearReconnect();
        if (this.ws && (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING)) {
            return;
        }
        this.open();
    }

    get isOnline(): boolean {
        return this.state === "online";
    }

    /** True while the UDP data channel can carry pen frames. */
    get udpReady(): boolean {
        return this.udpOpen;
    }

    /**
     * Sends a pen frame on every available transport. `skipWs` drops the
     * WebSocket copy (congestion); the UDP copy still goes out.
     * Returns false when offline.
     */
    sendPen(frame: EncodedFrame, skipWs = false): boolean {
        if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return false;
        const dc = this.dc;
        if (this.udpOpen && dc && frame.redundant && dc.bufferedAmount < UDP_BACKPRESSURE_LIMIT) {
            try {
                dc.send(frame.redundant);
            } catch {
                // The channel is closing; its close handler will clear udpOpen.
            }
        }
        if (!skipWs) this.ws.send(frame.plain);
        return true;
    }

    get bufferedAmount(): number {
        return this.ws?.bufferedAmount ?? 0;
    }

    sendControl(msg: object): void {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
            this.ws.send(JSON.stringify(msg));
        }
    }

    selectMonitors(ids: string[]): void {
        this.sendControl({ type: "selectMonitors", monitorIds: ids });
    }

    /** Called on visibilitychange → visible: reconnect immediately if needed. */
    nudge(): void {
        if (this.parked) return;
        if (!this.ws || this.ws.readyState === WebSocket.CLOSED) {
            this.attempt = 0;
            this.connect();
        }
    }

    private open(): void {
        this.attempt++;
        this.setState("connecting");

        const proto = window.location.protocol === "https:" ? "wss" : "ws";
        const code = new URLSearchParams(window.location.search).get("code");
        const url = `${proto}://${window.location.host}/ws${code ? `?code=${encodeURIComponent(code)}` : ""}`;

        const ws = new WebSocket(url);
        ws.binaryType = "arraybuffer";
        this.ws = ws;

        // close() on a CONNECTING socket aborts the attempt and fires
        // onclose, so the normal backoff path takes over.
        const connectTimer = window.setTimeout(() => {
            if (ws.readyState === WebSocket.CONNECTING) ws.close();
        }, CONNECT_TIMEOUT_MS);

        ws.onopen = () => {
            window.clearTimeout(connectTimer);
            this.attempt = 0;
            this.lastActivity = performance.now();
            this.setState("online");
            this.startPing();
        };

        ws.onmessage = (e: MessageEvent) => {
            this.lastActivity = performance.now();
            if (typeof e.data !== "string") return;
            let msg: ServerMessage;
            try {
                msg = JSON.parse(e.data) as ServerMessage;
            } catch {
                return;
            }
            switch (msg.type) {
                case "welcome":
                case "monitors":
                    if (msg.type === "welcome") {
                        if (msg.version) {
                            // The server was replaced by another build while
                            // this page stayed open. Page and server speak a
                            // matched protocol, so fetch the page that
                            // belongs to the new one.
                            if (this.serverVersion !== null && this.serverVersion !== msg.version) {
                                window.location.reload();
                                return;
                            }
                            this.serverVersion = msg.version;
                            this.events.onVersion(msg.version);
                        }
                        if (msg.udp) this.startUdp();
                    }
                    this.events.onMonitors(msg.monitors ?? [], msg.monitorIds ?? [], msg.type === "welcome");
                    break;
                case "rtcAnswer":
                    this.pc?.setRemoteDescription({ type: "answer", sdp: msg.sdp }).catch(() => this.stopUdp());
                    break;
                case "stats":
                    this.events.onStats(msg);
                    break;
                case "pong":
                    this.events.onLatency(performance.now() - msg.t);
                    break;
                case "replaced":
                    this.parked = true;
                    break;
            }
        };

        ws.onclose = () => {
            window.clearTimeout(connectTimer);
            if (this.ws !== ws) return;
            this.ws = null;
            this.stopPing();
            this.stopUdp();
            if (this.parked) {
                this.setState("replaced");
            } else {
                this.setState("offline");
                this.scheduleReconnect();
            }
        };

        ws.onerror = () => ws.close();
    }

    /** Negotiates the UDP data channel over the open WebSocket. */
    private startUdp(): void {
        this.stopUdp();
        if (typeof RTCPeerConnection === "undefined") return;

        let pc: RTCPeerConnection;
        let dc: RTCDataChannel;
        try {
            pc = new RTCPeerConnection({ iceServers: [] });
            // Unordered, no retransmits: a late pen sample is worthless, and
            // the WebSocket copy already guarantees delivery.
            dc = pc.createDataChannel("pen", { ordered: false, maxRetransmits: 0 });
        } catch {
            return;
        }
        dc.binaryType = "arraybuffer";
        this.pc = pc;
        this.dc = dc;

        dc.onopen = () => {
            if (this.dc !== dc) return;
            this.udpOpen = true;
            this.events.onUdp(true);
        };
        const lost = () => {
            if (this.pc !== pc) return;
            this.stopUdp();
            // The WebSocket is still up: try for UDP again later.
            this.udpRetryTimer = window.setTimeout(() => {
                this.udpRetryTimer = null;
                if (this.ws?.readyState === WebSocket.OPEN) this.startUdp();
            }, UDP_RETRY_MS);
        };
        dc.onclose = lost;
        pc.onconnectionstatechange = () => {
            if (pc.connectionState === "failed" || pc.connectionState === "closed") lost();
        };

        pc.createOffer()
            .then((offer) => pc.setLocalDescription(offer))
            .then(() => {
                const sdp = pc.localDescription?.sdp;
                if (this.pc !== pc || !sdp) return;
                this.sendControl({ type: "rtcOffer", sdp: stripCandidates(sdp) });
            })
            .catch(() => {
                if (this.pc === pc) this.stopUdp();
            });
    }

    private stopUdp(): void {
        if (this.udpRetryTimer !== null) {
            window.clearTimeout(this.udpRetryTimer);
            this.udpRetryTimer = null;
        }
        const pc = this.pc;
        this.pc = null;
        this.dc = null;
        if (pc) {
            try {
                pc.close();
            } catch {
                // Already closed.
            }
        }
        if (this.udpOpen) {
            this.udpOpen = false;
            this.events.onUdp(false);
        }
    }

    private startPing(): void {
        this.stopPing();
        this.pingTimer = window.setInterval(() => {
            if (performance.now() - this.lastActivity > STALE_TIMEOUT_MS) {
                // Dead link that TCP hasn't noticed yet (iPad slept, AP roamed).
                this.ws?.close();
                return;
            }
            this.sendControl({ type: "ping", t: performance.now() });
        }, PING_INTERVAL_MS);
    }

    private stopPing(): void {
        if (this.pingTimer !== null) {
            window.clearInterval(this.pingTimer);
            this.pingTimer = null;
        }
    }

    private scheduleReconnect(): void {
        this.clearReconnect();
        const delay = Math.min(BACKOFF_BASE_MS * 2 ** Math.min(this.attempt, 5), BACKOFF_MAX_MS);
        this.reconnectTimer = window.setTimeout(() => this.open(), delay);
    }

    private clearReconnect(): void {
        if (this.reconnectTimer !== null) {
            window.clearTimeout(this.reconnectTimer);
            this.reconnectTimer = null;
        }
    }

    private setState(state: ConnState): void {
        this.state = state;
        this.events.onState(state, this.attempt);
    }
}
