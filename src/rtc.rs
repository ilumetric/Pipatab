//! UDP transport: an unreliable, unordered WebRTC data channel.
//!
//! TCP delivers in order, so one lost Wi-Fi packet holds back every pen
//! sample behind it until the retransmission lands. The data channel has no
//! such queue. The client sends each frame on both transports and the
//! injection thread takes whichever copy arrives first, so this path can only
//! ever make things faster: if UDP is blocked or dies, the WebSocket copy is
//! still there and nothing needs to be detected or switched.
//!
//! Signalling rides the session's WebSocket: the client sends an SDP offer,
//! we answer with a single host candidate — the address the client already
//! reached us on.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::hub::{Hub, Outbound, SessionId, Via};
use crate::log;
use crate::platform::{self, ThreadRole};
use crate::protocol::{ServerMessage, parse_pen_frame};

enum Command {
    Offer { session: SessionId, sdp: String, local_ip: IpAddr, reply: Sender<Outbound> },
    Drop { session: SessionId },
}

/// Handle to the UDP transport thread.
pub struct RtcHandle {
    commands: Sender<Command>,
}

impl RtcHandle {
    /// Answers a client's offer; the answer is delivered through `reply`.
    pub fn offer(&self, session: SessionId, sdp: String, local_ip: IpAddr, reply: Sender<Outbound>) {
        let _ = self.commands.send(Command::Offer { session, sdp, local_ip, reply });
    }

    pub fn drop_session(&self, session: SessionId) {
        let _ = self.commands.send(Command::Drop { session });
    }
}

/// Longest the loop sleeps in the socket: bounds how late a signalling
/// command is noticed. Pen data wakes the socket immediately regardless.
const MAX_WAIT: Duration = Duration::from_millis(100);

/// Binds the UDP socket and starts the transport thread.
pub fn start(hub: Arc<Hub>, bind: &str, port: u16) -> Result<RtcHandle, String> {
    let socket = UdpSocket::bind((bind, port)).map_err(|e| format!("cannot bind UDP {bind}:{port}: {e}"))?;
    str0m::crypto::from_feature_flags().install_process_default();

    let (commands, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rtc".into())
        .spawn(move || {
            platform::set_thread_role(ThreadRole::Network);
            // This thread parses whatever arrives on an open UDP port. If
            // that ever trips a bug, drop the connection and start clean:
            // the WebSocket keeps carrying the pen meanwhile, and the client
            // negotiates a new data channel by itself.
            while catch_unwind(AssertUnwindSafe(|| run(&socket, port, &rx, &hub))).is_err() {
                log!("UDP transport hit an internal error and was restarted");
                thread::sleep(Duration::from_secs(1));
            }
        })
        .map_err(|e| format!("cannot start the UDP thread: {e}"))?;
    Ok(RtcHandle { commands })
}

/// The one live peer connection: it belongs to the session that last asked.
struct Peer {
    session: SessionId,
    rtc: Rtc,
    /// Our candidate address, reported as the destination of inbound packets.
    local: SocketAddr,
    /// When the datagram currently being processed was read.
    received_at: Instant,
}

fn run(socket: &UdpSocket, port: u16, commands: &Receiver<Command>, hub: &Hub) {
    let mut peer: Option<Peer> = None;
    let mut buf = vec![0u8; 2000];

    loop {
        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Offer { session, sdp, local_ip, reply } => {
                    match accept(session, &sdp, SocketAddr::new(local_ip, port)) {
                        Ok((new_peer, answer)) => {
                            let _ = reply.send(Outbound::Text(ServerMessage::RtcAnswer { sdp: &answer }.to_json()));
                            peer = Some(new_peer);
                        }
                        Err(e) => log!("UDP transport: offer from session {session} rejected: {e}"),
                    }
                }
                Command::Drop { session } => {
                    if peer.as_ref().is_some_and(|p| p.session == session) {
                        peer = None;
                    }
                }
            }
        }

        // Flush everything the peer wants to send and learn when it next
        // needs attention.
        let wait = match &mut peer {
            Some(p) => match drive(p, socket, hub) {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => {
                    peer = None;
                    MAX_WAIT
                }
            },
            None => MAX_WAIT,
        };
        // A zero timeout means "block forever" to the OS; never pass it.
        let _ = socket.set_read_timeout(Some(wait.clamp(Duration::from_millis(1), MAX_WAIT)));

        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                let Some(p) = &mut peer else { continue };
                p.received_at = Instant::now();
                let Ok(contents) = buf[..n].try_into() else { continue };
                let input = Input::Receive(
                    p.received_at,
                    Receive { proto: Protocol::Udp, source, destination: p.local, contents },
                );
                if p.rtc.accepts(&input) && p.rtc.handle_input(input).is_err() {
                    peer = None;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if let Some(p) = &mut peer
                    && p.rtc.handle_input(Input::Timeout(Instant::now())).is_err()
                {
                    peer = None;
                }
            }
            // Windows reports an ICMP "port unreachable" for an earlier send
            // as a reset on the next receive. It says nothing about the
            // socket itself.
            Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn accept(session: SessionId, sdp: &str, local: SocketAddr) -> Result<(Peer, String), String> {
    let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| format!("bad SDP: {e}"))?;
    // ICE-lite: we are a server with one known address and only answer the
    // client's connectivity checks.
    let mut rtc = RtcConfig::new().set_ice_lite(true).build(Instant::now());
    let candidate = Candidate::host(local, "udp").map_err(|e| format!("bad candidate {local}: {e}"))?;
    rtc.add_local_candidate(candidate);
    let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| format!("cannot accept offer: {e}"))?;
    Ok((Peer { session, rtc, local, received_at: Instant::now() }, answer.to_sdp_string()))
}

/// Runs the peer until it has nothing more to do right now. Returns the time
/// it next needs to be woken, or `None` when the connection is finished.
fn drive(peer: &mut Peer, socket: &UdpSocket, hub: &Hub) -> Option<Instant> {
    loop {
        if !peer.rtc.is_alive() {
            return None;
        }
        match peer.rtc.poll_output().ok()? {
            Output::Timeout(deadline) => return Some(deadline),
            Output::Transmit(packet) => {
                let _ = socket.send_to(&packet.contents, packet.destination);
            }
            Output::Event(Event::ChannelData(data)) => {
                if let Some(frame) = parse_pen_frame(&data.data) {
                    hub.submit_pen(peer.session, frame, peer.received_at, Via::Udp);
                }
            }
            Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => return None,
            Output::Event(Event::ChannelOpen(_, label)) => {
                log!("UDP transport up for session {} (channel \"{label}\")", peer.session);
            }
            Output::Event(_) => {}
        }
    }
}
