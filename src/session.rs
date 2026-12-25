//! One WebSocket client: a reader thread (this one) and a writer thread.
//!
//! The reader blocks on the socket with no timeout and forwards pen frames
//! the moment they arrive. Everything outbound — control replies, stats,
//! keep-alive pings, the "replaced" notice — is funnelled through the writer
//! thread, the socket's only writer.

use std::io::{BufReader, Read};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::hub::{Outbound, SessionId, Via};
use crate::log;
use crate::platform::{self, ThreadRole};
use crate::protocol::{ControlMessage, ServerMessage, parse_pen_frame};
use crate::server::Context;
use crate::ws::{self, Message};

/// The client pings every 2 s, so this is five missed pings: the client is
/// gone even if TCP has not noticed. Until then a pen that was touching stays
/// down on the PC, so the limit is kept short. The client applies its own
/// (8 s) and reconnects on its side.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(5);

/// Pen frames are a few hundred bytes and control messages are tiny;
/// anything larger is a broken or hostile client.
const MAX_MESSAGE_SIZE: usize = 64 * 1024;

/// A session's registration with the hub. Dropping it — on a normal exit or
/// while unwinding from a panic — releases the pen if this session held it
/// and stops the writer, so a failed session can never leave the pen down.
struct Registration<'a> {
    ctx: &'a Context,
    id: SessionId,
    out: Sender<Outbound>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.ctx.hub.detach(self.id);
        if let Some(rtc) = &self.ctx.rtc {
            rtc.drop_session(self.id);
        }
        let _ = self.out.send(Outbound::Close);
    }
}

/// Runs a session to completion on the calling thread. `input` is the socket
/// preceded by any bytes already read past the HTTP upgrade request.
pub fn run(ctx: &Context, stream: TcpStream, input: impl Read, peer: SocketAddr) {
    let id: SessionId = ctx.next_session.fetch_add(1, Ordering::Relaxed);
    log!("Client connected: {peer} (session {id})");

    let Ok(writer_stream) = stream.try_clone() else { return };
    let _ = writer_stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let started = Instant::now();
    let last_rx = Arc::new(AtomicU64::new(0));
    let (out, out_rx) = mpsc::channel::<Outbound>();

    let writer = {
        let last_rx = Arc::clone(&last_rx);
        thread::Builder::new()
            .name(format!("ws-write-{id}"))
            .spawn(move || write_loop(writer_stream, out_rx, started, last_rx))
    };
    let Ok(writer) = writer else { return };

    platform::set_thread_role(ThreadRole::Network);
    ctx.hub.attach(id, out.clone());
    let registration = Registration { ctx, id, out: out.clone() };

    // Handshake: current monitor list and selection.
    let (monitors, selected) = ctx.hub.monitors();
    send(&out, ServerMessage::Welcome {
        version: ctx.version,
        monitors: &monitors,
        monitor_ids: &selected,
        udp: ctx.rtc.is_some(),
    });

    // The address this client reached us on — the one address we know for
    // certain it can also send UDP to.
    let local_ip = stream.local_addr().ok().map(|a| a.ip());

    // One socket read usually brings a whole frame (or several); without the
    // buffer each frame costs three system calls: header, mask, payload.
    let mut input = BufReader::with_capacity(16 * 1024, input);
    let mut reader = ws::Reader::default();
    while let Ok(message) = reader.read(&mut input, MAX_MESSAGE_SIZE) {
        last_rx.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);

        match message {
            Message::Binary(data) => {
                let arrived = Instant::now();
                if let Some(frame) = parse_pen_frame(&data) {
                    ctx.hub.submit_pen(id, frame, arrived, Via::Ws);
                }
            }
            Message::Text(text) => {
                let Ok(msg) = serde_json::from_str::<ControlMessage>(&text) else { continue };
                match msg.kind.as_str() {
                    "ping" => send(&out, ServerMessage::Pong { t: msg.t }),
                    "monitors" => {
                        let (monitors, selected) = ctx.hub.monitors();
                        send(&out, ServerMessage::Monitors { monitors: &monitors, monitor_ids: &selected });
                    }
                    "selectMonitors" if ctx.hub.is_active(id) => {
                        let (monitors, selected) = ctx.hub.select_monitors(&msg.monitor_ids);
                        send(&out, ServerMessage::Monitors { monitors: &monitors, monitor_ids: &selected });
                    }
                    "rtcOffer" => {
                        if let (Some(rtc), Some(ip)) = (&ctx.rtc, local_ip) {
                            rtc.offer(id, msg.sdp, ip, out.clone());
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                let _ = out.send(Outbound::Pong(payload));
            }
            Message::Pong => {}
            Message::Close => break,
        }
    }

    drop(registration);
    let _ = writer.join();
    let _ = stream.shutdown(Shutdown::Both);
    log!("Client disconnected: {peer} (session {id})");
}

fn send(out: &Sender<Outbound>, msg: ServerMessage) {
    let _ = out.send(Outbound::Text(msg.to_json()));
}

/// Sole writer of the socket. Ends — and shuts the socket down, which
/// unblocks the reader — on any write error, on a stale connection, or when
/// told to close.
fn write_loop(mut stream: TcpStream, rx: Receiver<Outbound>, started: Instant, last_rx: Arc<AtomicU64>) {
    let mut last_ping = Instant::now();
    loop {
        let result = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Outbound::Text(text)) => ws::write_text(&mut stream, &text),
            Ok(Outbound::Pong(payload)) => ws::write_pong(&mut stream, &payload),
            Ok(Outbound::Replaced) => {
                let _ = ws::write_text(&mut stream, &ServerMessage::Replaced.to_json());
                let _ = ws::write_close(&mut stream);
                break;
            }
            Ok(Outbound::Close) | Err(RecvTimeoutError::Disconnected) => {
                let _ = ws::write_close(&mut stream);
                break;
            }
            Err(RecvTimeoutError::Timeout) => Ok(()),
        };
        if result.is_err() {
            break;
        }

        let now_ms = started.elapsed().as_millis() as u64;
        if now_ms.saturating_sub(last_rx.load(Ordering::Relaxed)) > READ_TIMEOUT.as_millis() as u64 {
            break; // dead link that TCP has not reported
        }
        if last_ping.elapsed() >= PING_INTERVAL {
            last_ping = Instant::now();
            if ws::write_ping(&mut stream).is_err() {
                break;
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}
