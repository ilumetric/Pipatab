# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [3.0.0] - 2026-12-25

The server is rewritten in Rust and pen data gains a second, loss-tolerant
transport. Flags and the way you use Pipatab are unchanged.

> If the tablet still has the old page open, reload it once after updating the
> PC (or close and reopen the Home Screen app). From this version on the page
> reloads itself when the server it talks to has been updated.

### Added

- UDP transport: every pen sample is now also sent over an unreliable WebRTC
  data channel, and the server uses whichever copy arrives first. A lost Wi-Fi
  packet no longer holds back the samples behind it, and each packet repeats
  the last ~130 ms of samples so a burst of lost packets leaves no hole in the
  stroke. Falls back to the WebSocket alone, with nothing to configure, when
  UDP is unavailable (`-no-udp` turns it off). The UDP port is the same number
  as the TCP one
- "Latency by stage" card in the settings panel: pen sample rate, browser event
  rate and capture delay, network delay per transport, how often UDP arrived
  first, server time per frame and lost samples
- The mapping follows the display layout: a resolution change, a monitor
  switched off or rearranged is picked up within two seconds, and a monitor
  that comes back gets its mapping back
- `-dry-run` (accept connections and measure without injecting) and `-selftest`
  (verify that pen injection works on this machine)

### Changed

- The server is rewritten in Rust. The pen injection state machine is ported
  as it was; the Go implementation is in the history up to v2.1.0
- The process runs at high priority and the injection thread at time-critical
  priority, and opts out of Windows 11 background throttling, so heavy CPU
  load on the PC (rendering, baking) or a minimised console window no longer
  delays the pen
- TCP acknowledgements are sent immediately instead of being delayed, which
  removes a class of stalls on the WebSocket path
- A tablet that vanishes mid-stroke (out of range, battery) releases the pen
  on the PC after 10 seconds instead of 20
- Pen frames carry a sequence number and a send timestamp (protocol frame type
  `0x02`); page and server must be from the same build, as before

### Fixed

- The eraser now erases. Windows silently ignored the eraser flag unless the
  pen had entered range inverted, so eraser strokes arrived as ordinary ink
- Latency (round trip) readout no longer depends on the browser reporting whole
  milliseconds

## [2.1.0] - 2026-08-16

### Added

- Windows ARM64 release builds (`Pipatab-v*-windows-arm64.zip`)
- PNG home-screen icons: fixes the blank iPad Home Screen icon (Safari cannot
  use SVG for `apple-touch-icon`) and enables proper PWA install on Android

### Changed

- Android tablets/phones with an active stylus (S Pen, USI) in Chrome are now
  a documented, supported client alongside the iPad

## [2.0.1] - 2026-08-15

### Changed

- Binary renamed to `Pipatab.exe` (was `pipatab.exe`); release archive renamed
  accordingly
- The executable now has an application icon

## [2.0.0] - 2026-08-15

First public release. Complete rewrite of the original Rust prototype in Go +
TypeScript.

### Added

- Binary pen protocol: 12 bytes per event, immediate send, coalesced 240 Hz
  Apple Pencil samples
- Pressure curve editor (monotone cubic spline) with Soft/Linear/Firm presets
  and live pressure readout
- Apple Pencil hover support (iPad Pro M2+), toggleable
- Multi-monitor support with a visual layout map, real monitor names, and
  multi-display union mapping
- Custom active area with corner handles
- Access code protection (`-code` flag)
- Per-Monitor V2 DPI awareness
- Robust reconnect: heartbeats both ways, exponential backoff, stroke-safe
  contact recovery, single-active-session takeover
- Single-binary distribution: web client embedded via `go:embed`

[Unreleased]: https://github.com/ilumetric/Pipatab/compare/v3.0.0...HEAD
[3.0.0]: https://github.com/ilumetric/Pipatab/compare/v2.1.0...v3.0.0
[2.1.0]: https://github.com/ilumetric/Pipatab/compare/v2.0.1...v2.1.0
[2.0.1]: https://github.com/ilumetric/Pipatab/compare/v2.0.0...v2.0.1
[2.0.0]: https://github.com/ilumetric/Pipatab/releases/tag/v2.0.0
