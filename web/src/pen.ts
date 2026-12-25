import { EvType, FLAG_BARREL, FLAG_CONTACT, FLAG_ERASER, MAX_BATCH, PenEncoder, PenSample } from "./protocol.js";
import { applyLut } from "./curve.js";
import { Transport, BACKPRESSURE_LIMIT } from "./net.js";

// Pen capture: Apple Pencil only (pointerType === "pen"). Touch is ignored on
// the pad so a resting palm never draws. Every DOM event is flushed to the
// server immediately — no frame batching, latency beats bandwidth on a LAN.

export interface ActiveArea {
    x: number;
    y: number;
    w: number;
    h: number;
}

/** One measurement window of the capture stage (see PenCapture.takeStats). */
export interface CaptureStats {
    /** Move events the browser dispatched per second while the pen was moving. */
    eventRate: number;
    /** Pen samples per second carried by those events (coalesced included). */
    sampleRate: number;
    /** Mean / worst age of a sample when its event reached JS, in ms. */
    ageAvg: number;
    ageMax: number;
    /** Samples measured — the figures mean little below a few dozen. */
    samples: number;
}

// Gaps longer than this are the pen resting, not the browser's dispatch
// cadence, so they are excluded from the rate figures.
const STATS_MAX_GAP_MS = 50;
// A sample "older" than this is a timestamp from a different clock, not a
// real measurement.
const STATS_MAX_AGE_MS = 500;

const BUTTON_BARREL = 2; // PointerEvent.buttons bit for the barrel switch
const BUTTON_ERASER = 32;
const CONTACT_MASK = 1 | BUTTON_ERASER;

export class PenCapture {
    /** Live pressure feed for the settings UI (raw, mapped). */
    onPressure: ((raw: number, mapped: number) => void) | null = null;
    /** Fires on any pen activity — used to auto-dim the HUD. */
    onActivity: (() => void) | null = null;

    private lut: Float32Array;
    private area: ActiveArea = { x: 0, y: 0, w: 1, h: 1 };
    private hoverEnabled = true;
    private enabled = true;
    private wasInContact = false;
    private batch: PenSample[] = [];
    private encoder = new PenEncoder();
    private lastRawUpdateAt = -Infinity;

    // Capture-stage measurement, accumulated between takeStats() calls.
    private stLastMoveAt = -Infinity;
    private stActiveMs = 0;
    private stEvents = 0;
    private stSamples = 0;
    private stAgeSum = 0;
    private stAgeCount = 0;
    private stAgeMax = 0;

    constructor(
        private surface: HTMLElement,
        private transport: Transport,
        lut: Float32Array
    ) {
        this.lut = lut;
        this.bind();
    }

    setLut(lut: Float32Array): void {
        this.lut = lut;
    }

    setActiveArea(area: ActiveArea): void {
        this.area = area;
    }

    setHoverEnabled(enabled: boolean): void {
        this.hoverEnabled = enabled;
    }

    /** Suspends forwarding entirely (area-edit mode drives the pen locally). */
    setEnabled(enabled: boolean): void {
        if (!enabled) this.releaseContact();
        this.enabled = enabled;
    }

    /** Releases any held contact — call before the page hides or disconnects. */
    releaseContact(): void {
        if (!this.wasInContact) return;
        this.wasInContact = false;
        this.send([{ type: EvType.Cancel, flags: 0, x: 0.5, y: 0.5, pressure: 0, tiltX: 0, tiltY: 0, twist: 0 }]);
    }

    /**
     * Returns the capture measurements gathered since the previous call and
     * starts a new window. Rates cover only the time the pen was moving.
     */
    takeStats(): CaptureStats {
        const perSec = this.stActiveMs > 0 ? 1000 / this.stActiveMs : 0;
        const stats: CaptureStats = {
            eventRate: this.stEvents * perSec,
            sampleRate: this.stSamples * perSec,
            ageAvg: this.stAgeCount > 0 ? this.stAgeSum / this.stAgeCount : 0,
            ageMax: this.stAgeMax,
            samples: this.stAgeCount,
        };
        this.stActiveMs = 0;
        this.stEvents = 0;
        this.stSamples = 0;
        this.stAgeSum = 0;
        this.stAgeCount = 0;
        this.stAgeMax = 0;
        return stats;
    }

    /**
     * Records one dispatched Move event: its cadence, and how old each of its
     * samples already was when JS got to see it. PointerEvent.timeStamp and
     * performance.now() share a time origin, so the difference is the delay
     * the browser added between the digitizer sample and this handler.
     */
    private measure(e: PointerEvent, coalesced: PointerEvent[] | null): void {
        const now = performance.now();
        const count = coalesced && coalesced.length > 0 ? coalesced.length : 1;

        const gap = now - this.stLastMoveAt;
        this.stLastMoveAt = now;
        if (gap > 0 && gap < STATS_MAX_GAP_MS) {
            this.stActiveMs += gap;
            this.stEvents++;
            this.stSamples += count;
        }

        for (let i = 0; i < count; i++) {
            const age = now - (coalesced && coalesced.length > 0 ? coalesced[i] : e).timeStamp;
            if (age < 0 || age > STATS_MAX_AGE_MS) continue;
            this.stAgeSum += age;
            this.stAgeCount++;
            if (age > this.stAgeMax) this.stAgeMax = age;
        }
    }

    private bind(): void {
        const el = this.surface;
        const opts: AddEventListenerOptions = { passive: false };

        // Block Safari's scroll/zoom/system gestures on the drawing surface.
        for (const type of ["touchstart", "touchmove", "touchend", "gesturestart", "gesturechange"]) {
            el.addEventListener(type, (e) => e.preventDefault(), opts);
        }

        el.addEventListener("pointerdown", (e) => this.onPointer(e, EvType.Down), opts);
        el.addEventListener("pointerup", (e) => this.onPointer(e, EvType.Up), opts);
        el.addEventListener("pointercancel", (e) => this.onPointer(e, EvType.Cancel), opts);
        el.addEventListener("pointerenter", (e) => this.onPointer(e, EvType.Enter), opts);
        el.addEventListener("pointerleave", (e) => this.onPointer(e, EvType.Leave), opts);

        // pointerrawupdate (when supported) delivers samples ahead of the
        // rAF-aligned pointermove — and pointermove then repeats the same
        // samples as coalesced events. Whichever stream is live owns Move
        // forwarding: pointermove is used only while no recent rawupdate has
        // been seen, so nothing is ever sent twice.
        el.addEventListener(
            "pointermove",
            (e) => {
                if (performance.now() - this.lastRawUpdateAt < 1000) return;
                this.onPointer(e, EvType.Move);
            },
            opts
        );
        if ("onpointerrawupdate" in el) {
            el.addEventListener(
                "pointerrawupdate",
                (e) => {
                    const pe = e as PointerEvent;
                    if (pe.pointerType === "pen") this.lastRawUpdateAt = performance.now();
                    this.onPointer(pe, EvType.Move);
                },
                opts
            );
        }
    }

    private onPointer(e: PointerEvent, type: EvType): void {
        if (!this.enabled) return;
        if (e.pointerType !== "pen") return;
        e.preventDefault();

        if (type === EvType.Down) {
            try {
                this.surface.setPointerCapture(e.pointerId);
            } catch {
                // Capture is best-effort; clamping handles strays.
            }
        }

        this.onActivity?.();

        const contact = (e.buttons & CONTACT_MASK) !== 0;

        // Hover forwarding disabled: swallow frames that are neither part of
        // a contact stroke nor needed to close one (a non-contact frame right
        // after contact still goes through so the server releases the pen).
        if (
            !this.hoverEnabled &&
            !contact &&
            !this.wasInContact &&
            type !== EvType.Up &&
            type !== EvType.Cancel
        ) {
            return;
        }

        this.batch.length = 0;

        // Coalesced events carry the full 240 Hz Pencil sample stream; the
        // wrapping event alone would cap us at the display refresh rate.
        const coalesced =
            type === EvType.Move && typeof e.getCoalescedEvents === "function"
                ? e.getCoalescedEvents()
                : null;

        if (type === EvType.Move) this.measure(e, coalesced);

        if (coalesced && coalesced.length > 0) {
            for (const ce of coalesced) {
                if (this.batch.length >= MAX_BATCH) break;
                this.batch.push(this.sample(ce, type));
            }
        } else {
            this.batch.push(this.sample(e, type));
        }

        this.flush(type, contact);
    }

    private sample(e: PointerEvent, type: EvType): PenSample {
        const contact = (e.buttons & CONTACT_MASK) !== 0 || type === EvType.Down;

        let flags = 0;
        if (contact && type !== EvType.Up && type !== EvType.Cancel) flags |= FLAG_CONTACT;
        if (e.buttons & BUTTON_BARREL) flags |= FLAG_BARREL;
        if (e.buttons & BUTTON_ERASER || e.button === 5) flags |= FLAG_ERASER;

        const raw = e.pressure;
        const mapped = contact ? applyLut(this.lut, raw) : 0;
        if (contact || raw > 0) this.onPressure?.(raw, mapped);

        return {
            type,
            flags,
            x: (e.clientX - this.area.x) / this.area.w,
            y: (e.clientY - this.area.y) / this.area.h,
            pressure: mapped,
            tiltX: e.tiltX,
            tiltY: e.tiltY,
            twist: e.twist,
        };
    }

    private send(samples: PenSample[], skipWs = false): void {
        // Samples are only numbered when they can actually leave, so the
        // server's loss counter never counts frames that were never sent.
        if (!this.transport.isOnline) return;
        this.transport.sendPen(this.encoder.encode(samples, this.transport.udpReady), skipWs);
    }

    private flush(type: EvType, contact: boolean): void {
        if (this.batch.length === 0) return;

        // Under backpressure (congested Wi-Fi) keep hover updates off the
        // WebSocket — they are cosmetic and would only deepen the queue.
        // Contact samples always go through: they are the stroke.
        const congested =
            !contact && type === EvType.Move && this.transport.bufferedAmount > BACKPRESSURE_LIMIT;
        if (congested && !this.transport.udpReady) return;

        this.send(this.batch, congested);

        if (type === EvType.Down) this.wasInContact = true;
        if (type === EvType.Up || type === EvType.Cancel) this.wasInContact = false;
        if (type === EvType.Move) this.wasInContact = contact;

        if ((type === EvType.Up || type === EvType.Cancel) && this.onPressure) {
            this.onPressure(0, 0);
        }
    }
}
