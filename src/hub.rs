//! The injection thread and the single-controller policy.
//!
//! Exactly one thread owns the synthetic pen device and everything that must
//! be decided in arrival order: which session controls the pen, which samples
//! are new (the same sample can arrive over WebSocket and UDP), and the stage
//! timings. Network threads only hand frames over.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::injector::Injector;
use crate::log;
use crate::monitors::{self, Geometry, Monitor};
use crate::platform::{self, ThreadRole};
use crate::protocol::{LinkStats, PenFrame, ServerMessage};

pub type SessionId = u64;

/// Something a session's writer thread should put on its WebSocket.
pub enum Outbound {
    Text(String),
    /// Reply to a client ping frame, echoing its payload.
    Pong(Vec<u8>),
    /// Another client took over: tell this one, then close it.
    Replaced,
    /// The session is over: send a close frame and stop.
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Via {
    Ws,
    Udp,
}

enum Task {
    Pen { session: SessionId, frame: PenFrame, arrived: Instant, via: Via },
    Attach { session: SessionId, out: Sender<Outbound> },
    Detach { session: SessionId },
    SetGeometry { union: Geometry, rects: Vec<Geometry> },
    Shutdown { done: Sender<()> },
}

struct Shared {
    active: Option<(SessionId, Sender<Outbound>)>,
    /// The monitors the tablet asked for. Kept as requested, not as resolved:
    /// a display that is switched off and on again gets its mapping back.
    requested: Vec<String>,
}

/// Handle to the injection thread, shared by all network threads.
pub struct Hub {
    tasks: Sender<Task>,
    shared: Mutex<Shared>,
}

/// How often the idle injection thread wakes to refresh a held contact.
const KEEP_ALIVE_TICK: Duration = Duration::from_millis(15);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// How often the display layout is checked for changes.
const DISPLAY_POLL: Duration = Duration::from_secs(2);

impl Hub {
    /// Starts the injection thread and creates the pen device on it. With
    /// `dry_run`, frames are accepted and timed but nothing is injected.
    pub fn start(initial_monitor: Option<String>, dry_run: bool) -> Result<Arc<Hub>, String> {
        let monitors = monitors::enumerate();
        let requested: Vec<String> = initial_monitor.into_iter().collect();
        let sel = monitors::selection(&monitors, &requested);

        let (tasks, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (union, rects) = (sel.union, sel.rects);

        thread::Builder::new()
            .name("inject".into())
            .spawn(move || {
                platform::set_thread_role(ThreadRole::Inject);
                let injector = if dry_run {
                    None
                } else {
                    match Injector::new(union, rects) {
                        Ok(inj) => Some(inj),
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    }
                };
                let _ = ready_tx.send(Ok(()));
                // Without this thread the server is a shell that accepts
                // connections and moves nothing. Unwinding has already lifted
                // the pen and destroyed the device; make the failure visible.
                if catch_unwind(AssertUnwindSafe(|| Worker::new(injector).run(rx))).is_err() {
                    log!("The injection thread failed. Pipatab cannot continue; please restart it.");
                    std::process::exit(1);
                }
            })
            .map_err(|e| format!("cannot start the injection thread: {e}"))?;

        ready_rx.recv().map_err(|_| "the injection thread died during startup".to_string())??;
        Ok(Arc::new(Hub { tasks, shared: Mutex::new(Shared { active: None, requested }) }))
    }

    /// The shared state stays usable even if a thread died while holding it:
    /// every critical section leaves it consistent.
    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn submit(&self, task: Task) {
        // The receiver only disappears at shutdown.
        let _ = self.tasks.send(task);
    }

    /// Hands a pen frame to the injection thread.
    pub fn submit_pen(&self, session: SessionId, frame: PenFrame, arrived: Instant, via: Via) {
        self.submit(Task::Pen { session, frame, arrived, via });
    }

    /// Makes `session` the controller, displacing any previous one. The old
    /// session is told why and closed; a contact it left behind is released
    /// before the new controller's first samples (same queue, in order).
    pub fn attach(&self, session: SessionId, out: Sender<Outbound>) {
        let previous = self.shared().active.replace((session, out.clone()));
        if let Some((old, old_out)) = previous
            && old != session
        {
            log!("Session {old} displaced by session {session}");
            let _ = old_out.send(Outbound::Replaced);
        }
        self.submit(Task::Attach { session, out });
    }

    /// Unregisters a session. Only the active controller's exit releases the
    /// pen: a displaced session tears down later, and a pen-up then would cut
    /// its successor's stroke.
    pub fn detach(&self, session: SessionId) {
        {
            let mut shared = self.shared();
            if shared.active.as_ref().is_some_and(|(id, _)| *id == session) {
                shared.active = None;
            }
        }
        self.submit(Task::Detach { session });
    }

    pub fn is_active(&self, session: SessionId) -> bool {
        self.shared().active.as_ref().is_some_and(|(id, _)| *id == session)
    }

    /// Remembers which monitors the tablet wants and maps the pen onto them.
    pub fn select_monitors(&self, ids: &[String]) -> (Vec<Monitor>, Vec<String>) {
        self.shared().requested = ids.to_vec();
        self.apply_selection()
    }

    /// Fresh monitor list and the current selection. Also refreshes the
    /// injector geometry in case the display topology changed underneath us.
    pub fn monitors(&self) -> (Vec<Monitor>, Vec<String>) {
        self.apply_selection()
    }

    /// Re-enumerates displays and points the injector at the union of the
    /// requested monitors that exist right now (the primary one if none do).
    fn apply_selection(&self) -> (Vec<Monitor>, Vec<String>) {
        let requested = self.shared().requested.clone();
        let monitors = monitors::enumerate();
        let sel = monitors::selection(&monitors, &requested);
        log!(
            "Mapping to {} monitor(s) [{}]: union {}x{} at ({},{})",
            sel.ids.len(),
            sel.ids.join(", "),
            sel.union.width,
            sel.union.height,
            sel.union.offset_x,
            sel.union.offset_y
        );
        self.submit(Task::SetGeometry { union: sel.union, rects: sel.rects });
        (monitors, sel.ids)
    }

    /// Watches the display layout for the life of the process. A resolution
    /// change, a monitor switched off, a new arrangement: each moves the
    /// injection coordinates, and a mapping computed before the change would
    /// put the pen in the wrong place until the tablet happened to ask again.
    pub fn watch_displays(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        let spawned = thread::Builder::new().name("displays".into()).spawn(move || {
            let mut known = monitors::layout();
            loop {
                thread::sleep(DISPLAY_POLL);
                let now = monitors::layout();
                // No displays at all is a transient state (session switch,
                // driver restart); wait for a real layout.
                if now.is_empty() || now == known {
                    continue;
                }
                known = now;
                log!("Display layout changed");
                let (monitors, selected) = hub.apply_selection();
                let message = ServerMessage::Monitors { monitors: &monitors, monitor_ids: &selected }.to_json();
                if let Some((_, out)) = &hub.shared().active {
                    let _ = out.send(Outbound::Text(message));
                }
            }
        });
        if let Err(e) = spawned {
            log!("Display changes will not be tracked: {e}");
        }
    }

    /// Releases the pen and destroys the device; returns once that is done.
    pub fn shutdown(&self) {
        let (done, wait) = mpsc::channel();
        self.submit(Task::Shutdown { done });
        let _ = wait.recv_timeout(Duration::from_secs(2));
    }
}

// --- Injection thread --------------------------------------------------------

/// Rolling minimum of (server arrival − client send) over the last few
/// seconds. The two clocks have an unknown offset, so only the excess over
/// this best case is meaningful: it is the delay the network added on top of
/// its own floor. A short window keeps clock drift out of the figure.
struct DelayBaseline {
    buckets: [f64; 8],
    second: u64,
}

impl DelayBaseline {
    fn new() -> Self {
        Self { buckets: [f64::INFINITY; 8], second: 0 }
    }

    /// Records one raw delay and returns its excess over the baseline.
    fn excess(&mut self, raw_delay_ms: f64, second: u64) -> f64 {
        if second != self.second {
            let steps = second.saturating_sub(self.second).min(self.buckets.len() as u64);
            for i in 1..=steps {
                let idx = ((self.second + i) % self.buckets.len() as u64) as usize;
                self.buckets[idx] = f64::INFINITY;
            }
            self.second = second;
        }
        let idx = (second % self.buckets.len() as u64) as usize;
        self.buckets[idx] = self.buckets[idx].min(raw_delay_ms);
        let floor = self.buckets.iter().copied().fold(f64::INFINITY, f64::min);
        (raw_delay_ms - floor).max(0.0)
    }
}

#[derive(Default)]
struct LinkAccum {
    frames: u32,
    first: u32,
    sum: f64,
    max: f64,
}

impl LinkAccum {
    fn take(&mut self) -> LinkStats {
        let s = LinkStats {
            frames: self.frames,
            first: self.first,
            avg: if self.frames > 0 { self.sum / self.frames as f64 } else { 0.0 },
            max: self.max,
        };
        *self = Self::default();
        s
    }
}

#[derive(Default)]
struct StageStats {
    samples: u32,
    lost: u32,
    served: u32,
    srv_sum_us: f64,
    srv_max_us: f64,
    ws: LinkAccum,
    udp: LinkAccum,
}

struct Worker {
    injector: Option<Injector>,
    active: Option<(SessionId, Sender<Outbound>)>,
    /// Sequence number of the last sample taken from the active session.
    last_seq: Option<u32>,
    epoch: Instant,
    baseline: DelayBaseline,
    stats: StageStats,
    stats_since: Instant,
}

impl Worker {
    fn new(injector: Option<Injector>) -> Self {
        let now = Instant::now();
        Self {
            injector,
            active: None,
            last_seq: None,
            epoch: now,
            baseline: DelayBaseline::new(),
            stats: StageStats::default(),
            stats_since: now,
        }
    }

    fn run(mut self, rx: Receiver<Task>) {
        loop {
            match rx.recv_timeout(KEEP_ALIVE_TICK) {
                Ok(Task::Shutdown { done }) => {
                    self.injector = None; // lifts the pen and destroys the device
                    let _ = done.send(());
                    return;
                }
                Ok(task) => self.handle(task),
                Err(RecvTimeoutError::Timeout) => {
                    // A motionless pen produces no client events; keep the
                    // contact warm inside Windows.
                    if let Some(inj) = &mut self.injector {
                        inj.keep_alive();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.stats_since.elapsed() >= STATS_INTERVAL {
                self.report();
            }
        }
    }

    fn handle(&mut self, task: Task) {
        match task {
            Task::Pen { session, frame, arrived, via } => self.pen(session, frame, arrived, via),
            Task::Attach { session, out } => {
                if let Some(inj) = &mut self.injector {
                    inj.force_pen_up();
                }
                self.active = Some((session, out));
                self.last_seq = None;
                self.baseline = DelayBaseline::new();
                self.stats = StageStats::default();
            }
            Task::Detach { session } => {
                if self.active.as_ref().is_some_and(|(id, _)| *id == session) {
                    self.active = None;
                    if let Some(inj) = &mut self.injector {
                        inj.force_pen_up();
                    }
                }
            }
            Task::SetGeometry { union, rects } => {
                if let Some(inj) = &mut self.injector {
                    inj.set_geometry(union, rects);
                }
            }
            Task::Shutdown { .. } => unreachable!("handled by run()"),
        }
    }

    fn pen(&mut self, session: SessionId, frame: PenFrame, arrived: Instant, via: Via) {
        if self.active.as_ref().is_none_or(|(id, _)| *id != session) {
            return;
        }

        // Network stage: how much later than the best case did this copy arrive?
        let arrived_ms = arrived.duration_since(self.epoch).as_secs_f64() * 1000.0;
        let excess = self.baseline.excess(arrived_ms - frame.sent_ms, arrived_ms as u64 / 1000);
        let link = match via {
            Via::Ws => &mut self.stats.ws,
            Via::Udp => &mut self.stats.udp,
        };
        link.frames += 1;
        link.sum += excess;
        link.max = link.max.max(excess);

        // Take only samples not seen yet. Sequence numbers wrap, so compare
        // by signed distance.
        let mut fresh = 0u32;
        for (i, ev) in frame.events.iter().enumerate() {
            let seq = frame.first_seq.wrapping_add(i as u32);
            if let Some(last) = self.last_seq {
                let ahead = seq.wrapping_sub(last) as i32;
                if ahead <= 0 {
                    continue; // duplicate from the other transport, or stale
                }
                self.stats.lost += ahead as u32 - 1;
            }
            self.last_seq = Some(seq);
            fresh += 1;
            if let Some(inj) = &mut self.injector {
                inj.inject(ev);
            }
        }
        if fresh == 0 {
            return;
        }

        match via {
            Via::Ws => self.stats.ws.first += 1,
            Via::Udp => self.stats.udp.first += 1,
        }
        // Server stage: socket read → last sample handed to Windows.
        let served_us = arrived.elapsed().as_secs_f64() * 1e6;
        self.stats.samples += fresh;
        self.stats.served += 1;
        self.stats.srv_sum_us += served_us;
        self.stats.srv_max_us = self.stats.srv_max_us.max(served_us);
    }

    fn report(&mut self) {
        self.stats_since = Instant::now();
        let st = std::mem::take(&mut self.stats);
        let (mut ws, mut udp) = (st.ws, st.udp);
        if ws.frames + udp.frames == 0 {
            return;
        }
        let Some((_, out)) = &self.active else { return };
        let msg = ServerMessage::Stats {
            samples: st.samples,
            lost: st.lost,
            srv_avg: if st.served > 0 { st.srv_sum_us / st.served as f64 } else { 0.0 },
            srv_max: st.srv_max_us,
            ws: ws.take(),
            udp: udp.take(),
        };
        let _ = out.send(Outbound::Text(msg.to_json()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{EV_MOVE, PenEvent};

    fn frame(first_seq: u32, count: usize, sent_ms: f64) -> PenFrame {
        let ev = PenEvent { kind: EV_MOVE, flags: 0, x: 0, y: 0, pressure: 0, tilt_x: 0, tilt_y: 0, twist: 0 };
        PenFrame { first_seq, sent_ms, events: vec![ev; count] }
    }

    fn worker() -> (Worker, Receiver<Outbound>) {
        let (tx, rx) = mpsc::channel();
        let mut w = Worker::new(None);
        w.handle(Task::Attach { session: 1, out: tx });
        (w, rx)
    }

    #[test]
    fn duplicate_samples_from_the_second_transport_are_dropped() {
        let (mut w, _rx) = worker();
        let now = Instant::now();
        w.pen(1, frame(10, 4, 0.0), now, Via::Udp);
        w.pen(1, frame(10, 4, 0.0), now, Via::Ws); // same samples, slower path
        assert_eq!(w.stats.samples, 4);
        assert_eq!((w.stats.udp.first, w.stats.ws.first), (1, 0));
        assert_eq!((w.stats.udp.frames, w.stats.ws.frames), (1, 1));
        assert_eq!(w.stats.lost, 0);
    }

    #[test]
    fn redundant_prefix_fills_a_lost_packet() {
        let (mut w, _rx) = worker();
        let now = Instant::now();
        w.pen(1, frame(0, 4, 0.0), now, Via::Udp); // 0..3
        // Packet with 4..7 is lost; the next one repeats them before 8..11.
        w.pen(1, frame(4, 8, 0.0), now, Via::Udp);
        assert_eq!(w.stats.samples, 12);
        assert_eq!(w.stats.lost, 0);
    }

    #[test]
    fn gaps_are_counted_and_late_samples_ignored() {
        let (mut w, _rx) = worker();
        let now = Instant::now();
        w.pen(1, frame(0, 2, 0.0), now, Via::Udp); // 0,1
        w.pen(1, frame(5, 2, 0.0), now, Via::Udp); // 5,6 — 2,3,4 missing
        assert_eq!(w.stats.lost, 3);
        w.pen(1, frame(2, 3, 0.0), now, Via::Ws); // arrives too late
        assert_eq!(w.stats.samples, 4);
    }

    #[test]
    fn sequence_numbers_wrap() {
        let (mut w, _rx) = worker();
        let now = Instant::now();
        w.pen(1, frame(u32::MAX - 1, 4, 0.0), now, Via::Ws); // MAX-1, MAX, 0, 1
        w.pen(1, frame(2, 1, 0.0), now, Via::Ws);
        assert_eq!(w.stats.samples, 5);
        assert_eq!(w.stats.lost, 0);
    }

    #[test]
    fn frames_from_a_displaced_session_are_ignored() {
        let (mut w, _rx) = worker();
        w.pen(2, frame(0, 4, 0.0), Instant::now(), Via::Ws);
        assert_eq!(w.stats.samples, 0);
        assert_eq!(w.stats.ws.frames, 0);
    }

    #[test]
    fn baseline_reports_delay_above_the_best_case() {
        let mut b = DelayBaseline::new();
        assert_eq!(b.excess(1000.0, 0), 0.0);
        assert_eq!(b.excess(1004.0, 0), 4.0);
        assert_eq!(b.excess(999.0, 1), 0.0); // new best case
        assert_eq!(b.excess(1000.0, 1), 1.0);
        // After the window has passed, old minima are forgotten.
        assert_eq!(b.excess(1050.0, 20), 0.0);
    }

    #[test]
    fn stats_report_goes_to_the_active_session() {
        let (mut w, rx) = worker();
        w.pen(1, frame(0, 4, 0.0), Instant::now(), Via::Ws);
        w.report();
        let Ok(Outbound::Text(json)) = rx.try_recv() else { panic!("no stats message") };
        assert!(json.starts_with(r#"{"type":"stats","samples":4,"lost":0,"#), "{json}");
        assert!(json.contains(r#""ws":{"frames":1,"first":1,"#), "{json}");
        w.report(); // nothing new: stays quiet
        assert!(rx.try_recv().is_err());
    }
}
