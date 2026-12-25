# Pipatab

Turn an iPad Pro with Apple Pencil — or an Android tablet with a stylus — into
a wireless graphics tablet for Windows 11.

No screen mirroring — pen input only, like a classic screenless drawing tablet
(think Wacom Intuos), but over Wi-Fi with pressure, tilt, rotation and hover.

```
┌─────────────────────┐   WebSocket (TCP) + data channel (UDP)   ┌──────────────────────────┐
│   iPad Safari/PWA   │ ◄──────────────────────────────────────► │    Windows 11 Server     │
│  PointerEvent API   │  ── pen samples (12 B each), both ways ─► │  Synthetic Pen Device    │
│  coalesced 240 Hz   │  ◄── monitors / pong / timings (JSON) ─── │  Per-Monitor V2 DPI      │
└─────────────────────┘                                           └──────────────────────────┘
```

## Features

- **Full pen fidelity** — pressure (with a custom response curve), tilt X/Y,
  rotation (twist), eraser, barrel button
- **Apple Pencil hover** (iPad Pro M2+) — the cursor moves before the pen touches
- **240 Hz sampling** — coalesced Apple Pencil events, sent immediately over a
  12-byte binary protocol; a full second of drawing is under 3 KB
- **Multi-monitor** — pick any display (or several at once) with a visual layout
  map; real monitor names, correct handling of DPI scaling and L-shaped layouts
- **Custom active area** — resize and reposition the mapped region on the iPad
- **Pressure curve editor** — monotone cubic spline with live pressure readout,
  plus Soft/Linear/Firm presets
- **Robust connection** — heartbeats both ways, exponential-backoff reconnect,
  contact never breaks mid-stroke; a reloaded Safari tab always takes over cleanly
- **Two transports at once** — every pen sample is sent over the WebSocket and
  over an unreliable UDP data channel; the PC uses whichever copy arrives
  first, so one lost Wi-Fi packet no longer stalls the stroke behind it
- **Latency by stage** — the settings panel shows live what each stage adds:
  browser capture, network (per transport) and the server itself
- **Zero install on the tablet** — it's a web app; add it to the Home Screen and
  it runs fullscreen like a native app
- **Single portable .exe** — the web client is embedded in the binary; no
  installer, no drivers, no services

## Requirements

- **PC:** Windows 10 1809 or newer, x64 or ARM64 (uses the Windows pen
  injection API — this is why there is no Linux/macOS server)
- **Tablet:** either of:
  - iPad with Apple Pencil, Safari 16+ (hover requires iPad Pro M2+)
  - Android tablet or phone with an active stylus (S Pen, USI, etc.) reporting
    itself as a pen, in Chrome
- Both devices on the same network

## Quick start

1. Download the latest release from
   [Releases](https://github.com/ilumetric/Pipatab/releases) and unzip it:
   `…windows-amd64.zip` for regular Intel/AMD PCs, `…windows-arm64.zip` for
   Windows-on-ARM devices.
2. Run `Pipatab.exe` on the PC (allow it through the Windows firewall for
   private networks — both TCP and UDP, which is what the firewall prompt
   grants by default).
3. On the tablet, open the URL the server prints
   (e.g. `http://192.168.1.10:1701`) in Safari or Chrome.
4. Add it to the Home Screen (Safari: Share → **Add to Home Screen**; Chrome:
   menu → **Add to Home screen**), then launch it from there — it opens
   fullscreen without browser bars.

All settings (monitor selection, pressure curve, hover, active area) live on the
tablet and survive reconnects and server restarts.

### Server flags

| Flag        | Default   | Description                                                 |
| ----------- | --------- | ----------------------------------------------------------- |
| `-port`     | `1701`    | HTTP/WebSocket port; the UDP transport uses the same number |
| `-bind`     | `0.0.0.0` | Bind address                                                |
| `-code`     | —         | Access code; clients must open `http://…:1701/?code=...`    |
| `-monitor`  | primary   | Initial monitor device name (e.g. `\\.\DISPLAY2`)            |
| `-no-udp`   | —         | Disable the UDP transport; pen data uses the WebSocket only |
| `-dry-run`  | —         | Accept connections and measure, but inject nothing          |
| `-selftest` | —         | Check that pen injection works on this machine, then exit   |
| `-version`  | —         | Print version and exit                                      |

## Building from source

Requires [Rust](https://rustup.rs/) (stable, MSVC toolchain) and
[Node.js](https://nodejs.org/) (for the TypeScript client bundle).

```
build.bat
```

This typechecks and bundles the web client with esbuild, then compiles the Rust
server with the client embedded. The result is a single `Pipatab.exe`.

`cargo test` runs the server's unit tests. `cargo test -- --ignored --nocapture`
additionally draws a real pen stroke into a small window of its own and checks
what Windows delivered to it (needs an interactive desktop).

## Getting the lowest latency

Open the settings panel and move the pen: **Latency by stage** shows where the
time goes on your setup.

- **Network** is the part you can change. Put the PC on a cable, use 5 GHz or
  6 GHz Wi-Fi for the tablet, and stay close to the access point. A USB-C
  Ethernet adapter on the tablet removes Wi-Fi from the picture altogether.
- **Transport** should read `WebSocket + UDP`. If it stays at `WebSocket`, UDP
  is blocked — usually by the firewall rule for `Pipatab.exe` (it must allow
  UDP as well as TCP on private networks).
- **Capture** is decided by the browser and the tablet, and **Server** is a
  fraction of a millisecond; neither needs tuning.
- What comes after Pipatab usually costs more than everything above: the
  painting application's stroke smoothing and the monitor's refresh rate.

## How it works

The server (Rust) creates a single synthetic pen device via the Windows
`InjectSyntheticPointerInput` API on a dedicated thread that runs at
time-critical priority, so a render pinning every core cannot starve the pen.
The web client captures `PointerEvent`s (including coalesced samples at up to
240 Hz), applies the pressure curve locally, and numbers every 12-byte sample.

Each frame is sent twice: over the WebSocket (reliable, but TCP holds back
everything behind a lost packet) and over an unordered, no-retransmit WebRTC
data channel (UDP), where each packet also repeats the last few samples. The
server injects each sample once, from whichever copy arrives first. If UDP is
blocked or drops out, the WebSocket copy is still there — nothing has to be
detected or switched. Under congestion only hover packets are kept off the
WebSocket, never contact ones.

Design notes and the hard-earned quirks of the Win32 pen injection state machine
are documented in [SPEC.md](SPEC.md) (in Russian).

## License

[MIT](LICENSE)
