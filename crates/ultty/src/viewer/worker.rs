//! Bounded viewer I/O and explicit recovery, independent of the GPU thread.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::attach::model::SessionSnapshot;
use crate::attach::transport::AttachmentClient;
use crate::attach::wire::{Command, ErrorCode, Reply};

/// How often the worker polls for a snapshot when nothing was just sent.
/// Queued input goes ahead of a due poll, so the next snapshot can already
/// show its echo, but only until the poll is a whole interval late: an input
/// flood cannot starve publication.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(50);
/// Delay of the first poll after a command, long enough for its echo.
const ECHO_DELAY: Duration = Duration::from_millis(2);
/// Least time between receiving a snapshot and asking for the next, so
/// output floods stay coalesced however much is typed.
const CAPTURE_INTERVAL: Duration = Duration::from_millis(16);
/// Undelivered continuing snapshots after which the next request asks for a
/// complete one, which replaces them all.
const MAX_PENDING_DELIVERIES: usize = 16;
const AUTO_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const AUTO_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(15);

/// When the worker next asks for a snapshot: every `interval`, and soon after
/// a command, doubling the delay until it is back to `interval`.
struct PollCadence {
    interval: Duration,
    due: Instant,
    eager: Option<Duration>,
    captured: Option<Instant>,
}

impl PollCadence {
    fn new(interval: Duration, now: Instant) -> Self {
        Self {
            interval,
            due: now,
            eager: None,
            captured: None,
        }
    }

    fn restart(&mut self, now: Instant) {
        *self = Self::new(self.interval, now);
    }

    /// Bring the next poll forward for a command's effect; never postpones it.
    fn command_sent(&mut self, now: Instant) {
        let echo = now + ECHO_DELAY;
        let soonest = self
            .captured
            .map_or(echo, |at| echo.max(at + CAPTURE_INTERVAL));
        self.due = self.due.min(soonest);
        self.eager = Some(ECHO_DELAY * 2);
    }

    /// Schedule after a poll that did or did not return a snapshot.
    fn polled(&mut self, now: Instant, captured: bool) {
        let mut delay = self.eager.unwrap_or(self.interval);
        self.eager = self
            .eager
            .map(|delay| delay * 2)
            .filter(|delay| *delay < self.interval);
        if captured {
            self.captured = Some(now);
            delay = delay.max(CAPTURE_INTERVAL);
        }
        self.due = now + delay;
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectionState {
    #[default]
    Reconnecting,
    Connected,
    Disconnected,
    Refused,
}

pub(super) enum Action {
    Command(Command),
    Reconnect,
    ClaimControl,
}

pub(super) struct Request {
    pub(super) generation: u64,
    pub(super) action: Action,
}

/// Last complete replacement and connection state, coalesced for the GUI.
#[derive(Default)]
pub(super) struct Delivery {
    /// Snapshots the GUI has not taken, oldest first. Each continuing one
    /// builds on the one before; a complete one replaces all before it.
    pub(super) snapshots: Vec<SessionSnapshot>,
    pub(super) error: Option<String>,
    pub(super) controller: bool,
    pub(super) state: ConnectionState,
    pub(super) generation: u64,
    pub(super) mutations_blocked: bool,
    pub(super) unconfirmed: bool,
    pub(super) control_unavailable: bool,
}

fn fatal(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::Unsupported
    )
}

/// Queue `snapshot` for the GUI behind the ones it continues, where
/// `delivered` is the last sequence queued. A complete snapshot replaces
/// everything still pending, even a chain ending at its own sequence;
/// otherwise a sequence already queued is dropped. Returns whether it queued.
fn queue_delivery(
    pending: &mut Vec<SessionSnapshot>,
    delivered: &mut Option<u64>,
    snapshot: SessionSnapshot,
) -> bool {
    let complete = snapshot.base_sequence.is_none();
    if *delivered == Some(snapshot.sequence) && !(complete && !pending.is_empty()) {
        return false;
    }
    if complete {
        pending.clear();
    }
    *delivered = Some(snapshot.sequence);
    pending.push(snapshot);
    true
}

/// Whether `snapshot` is complete or continues `requested`, the publication
/// the request named. Anything else would grow the queue past the bound
/// that requesting a complete snapshot sets.
fn continues_request(requested: Option<u64>, snapshot: &SessionSnapshot) -> bool {
    snapshot.base_sequence.is_none() || snapshot.base_sequence == requested
}

fn advance_generation(generation: &mut u64) -> bool {
    match generation.checked_add(1) {
        Some(next) => {
            *generation = next;
            true
        }
        None => false,
    }
}

/// Spawn the worker with auto-reconnect disabled for existing unit tests.
#[cfg(test)]
pub(super) fn spawn(
    client: AttachmentClient,
    receiver: mpsc::Receiver<Request>,
    output: Arc<Mutex<Delivery>>,
    closing: Arc<AtomicBool>,
    wake: impl Fn() -> bool + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    spawn_with_options(client, receiver, output, closing, false, false, wake)
}

/// Spawn the viewer I/O worker with explicit `auto_reconnect` policy.
pub(super) fn spawn_with_options(
    client: AttachmentClient,
    receiver: mpsc::Receiver<Request>,
    output: Arc<Mutex<Delivery>>,
    closing: Arc<AtomicBool>,
    auto_reconnect: bool,
    no_images: bool,
    wake: impl Fn() -> bool + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    spawn_with_backoff(
        client,
        receiver,
        output,
        closing,
        auto_reconnect,
        no_images,
        SNAPSHOT_INTERVAL,
        AUTO_RECONNECT_INITIAL_BACKOFF,
        AUTO_RECONNECT_MAX_BACKOFF,
        wake,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_with_backoff(
    mut client: AttachmentClient,
    receiver: mpsc::Receiver<Request>,
    output: Arc<Mutex<Delivery>>,
    closing: Arc<AtomicBool>,
    auto_reconnect: bool,
    no_images: bool,
    snapshot_interval: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
    wake: impl Fn() -> bool + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("ultty-viewer-link".into())
        .spawn(move || {
            let mut generation = 1;
            let mut connected = true;
            let mut refused = false;
            let mut retry = false;
            let mut wants_control = client.controller();
            let mut cadence = PollCadence::new(snapshot_interval, Instant::now());
            let mut after_sequence = None;
            let mut fresh_snapshot = false;
            let mut backoff = initial_backoff;
            let mut next_auto_retry: Option<Instant> = None;
            if let Ok(mut state) = output.lock() {
                state.generation = generation;
            } else {
                return;
            }
            loop {
                if closing.load(Ordering::Acquire) {
                    break;
                }
                if retry {
                    retry = false;
                    client.disconnect();
                    if !advance_generation(&mut generation) {
                        break;
                    }
                    if let Ok(mut state) = output.lock() {
                        state.generation = generation;
                        state.state = ConnectionState::Reconnecting;
                        state.controller = false;
                        state.error = None;
                    } else {
                        break;
                    }
                    // Discard all queued commands, including input typed offline.
                    while receiver.try_recv().is_ok() {}
                    if !wake() {
                        break;
                    }
                    let recovery = client.reconnect().and_then(|_| {
                        if closing.load(Ordering::Acquire) {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        if wants_control && !client.mutations_blocked() {
                            client.claim_verified_control()?;
                        }
                        if closing.load(Ordering::Acquire) {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        Ok(())
                    });
                    if closing.load(Ordering::Acquire) {
                        break;
                    }
                    match recovery {
                        Ok(()) => {
                            connected = true;
                            fresh_snapshot = true;
                            backoff = initial_backoff;
                            next_auto_retry = None;
                            cadence.restart(Instant::now());
                        }
                        Err(error) => {
                            connected = false;
                            refused = fatal(&error);
                            client.disconnect();
                            let can_auto = auto_reconnect
                                && !refused
                                && !client.mutations_blocked()
                                && !client.has_unconfirmed_mutation();
                            if can_auto {
                                next_auto_retry = Some(Instant::now() + backoff);
                                backoff = backoff.saturating_mul(2).min(max_backoff);
                            } else {
                                next_auto_retry = None;
                            }
                            if let Ok(mut state) = output.lock() {
                                state.state = if refused {
                                    ConnectionState::Refused
                                } else {
                                    ConnectionState::Disconnected
                                };
                                state.error = Some(error.to_string());
                                state.unconfirmed = client.has_unconfirmed_mutation();
                                state.mutations_blocked = client.mutations_blocked();
                            } else {
                                break;
                            }
                            if !wake() {
                                break;
                            }
                        }
                    }
                }
                if !connected {
                    if let Some(due) = next_auto_retry {
                        if Instant::now() >= due {
                            retry = true;
                            continue;
                        }
                    }
                    let wait = next_auto_retry.map_or(SNAPSHOT_INTERVAL, |due| {
                        due.saturating_duration_since(Instant::now())
                            .min(SNAPSHOT_INTERVAL)
                    });
                    match receiver.recv_timeout(wait) {
                        Ok(request) if request.generation == generation && !refused => {
                            if matches!(request.action, Action::Reconnect) {
                                backoff = initial_backoff;
                                retry = true;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        _ => {}
                    }
                    continue;
                }
                let now = Instant::now();
                let received = if now < cadence.due {
                    receiver.recv_timeout(cadence.due - now)
                } else if now - cadence.due < snapshot_interval {
                    receiver.try_recv().map_err(|error| match error {
                        mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
                        mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
                    })
                } else {
                    Err(mpsc::RecvTimeoutError::Timeout)
                };
                let command = match received {
                    Ok(request) if request.generation == generation => match request.action {
                        Action::Reconnect => {
                            retry = true;
                            continue;
                        }
                        Action::ClaimControl => {
                            if !client.controller() && !client.mutations_blocked() {
                                wants_control = true;
                                retry = true;
                            }
                            continue;
                        }
                        Action::Command(command) => command,
                    },
                    Ok(_) => continue,
                    Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= cadence.due => {
                        Command::Snapshot {
                            after_sequence,
                            no_images,
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if closing.load(Ordering::Acquire) {
                    break;
                }
                let backlog = output
                    .lock()
                    .is_ok_and(|state| state.snapshots.len() >= MAX_PENDING_DELIVERIES);
                let requested = if fresh_snapshot || backlog {
                    None
                } else {
                    after_sequence
                };
                let command = match command {
                    Command::Snapshot { .. } => Command::Snapshot {
                        no_images,
                        after_sequence: requested,
                    },
                    other => other,
                };
                let snapshot_request = matches!(command, Command::Snapshot { .. });
                let mut result = client.request(command);
                if snapshot_request {
                    let captured = matches!(
                        &result,
                        Ok(response) if matches!(response.reply, Reply::Snapshot { .. })
                    );
                    cadence.polled(Instant::now(), captured);
                } else {
                    cadence.command_sent(Instant::now());
                }
                if let Ok(response) = &result {
                    if let Reply::Snapshot { snapshot } = &response.reply {
                        if snapshot.owner != *client.owner()
                            || after_sequence.is_some_and(|last| snapshot.sequence < last)
                            || !continues_request(requested, snapshot)
                        {
                            result = Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "snapshot owner or sequence changed",
                            ));
                        } else if let Err(error) = snapshot.validate() {
                            result = Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("invalid snapshot: {error}"),
                            ));
                        }
                    }
                }
                let Ok(mut state) = output.lock() else {
                    break;
                };
                let mut changed = false;
                match result {
                    Ok(response) => match response.reply {
                        Reply::Snapshot { snapshot } => {
                            fresh_snapshot = false;
                            changed = queue_delivery(
                                &mut state.snapshots,
                                &mut after_sequence,
                                *snapshot,
                            );
                            changed |= state.state != ConnectionState::Connected
                                || state.controller != client.controller();
                            state.state = ConnectionState::Connected;
                            state.controller = client.controller();
                            state.control_unavailable =
                                wants_control && !state.controller && !client.mutations_blocked();
                            state.mutations_blocked = client.mutations_blocked();
                            state.unconfirmed = client.has_unconfirmed_mutation();
                        }
                        Reply::Unchanged { sequence }
                            if !fresh_snapshot && after_sequence == Some(sequence) => {}
                        Reply::Unchanged { .. } => {
                            connected = false;
                            refused = true;
                            state.error =
                                Some("owner returned an inconsistent unchanged sequence".into());
                            changed = true;
                        }
                        Reply::Error { code, message } => {
                            if matches!(
                                code,
                                ErrorCode::Unauthorized
                                    | ErrorCode::Expired
                                    | ErrorCode::StaleOwner
                                    | ErrorCode::InvalidVersion
                            ) {
                                connected = false;
                                refused = true;
                            }
                            state.error = Some(message);
                            changed = true;
                        }
                        _ => {}
                    },
                    Err(error) => {
                        connected = false;
                        refused = fatal(&error);
                        state.error = Some(error.to_string());
                        changed = true;
                    }
                }
                if !connected {
                    client.disconnect();
                    if !advance_generation(&mut generation) {
                        break;
                    }
                    let can_auto = auto_reconnect
                        && !refused
                        && !client.mutations_blocked()
                        && !client.has_unconfirmed_mutation();
                    if can_auto {
                        next_auto_retry = Some(Instant::now() + backoff);
                        backoff = backoff.saturating_mul(2).min(max_backoff);
                    } else {
                        next_auto_retry = None;
                    }
                    state.generation = generation;
                    state.state = if refused {
                        ConnectionState::Refused
                    } else {
                        ConnectionState::Disconnected
                    };
                    state.controller = false;
                    state.unconfirmed = client.has_unconfirmed_mutation();
                    state.mutations_blocked = client.mutations_blocked();
                }
                drop(state);
                if changed && !wake() {
                    break;
                }
            }
            client.disconnect();
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use ultty_protocol::control::OwnerRef;

    use super::*;
    use crate::attach::model::SNAPSHOT_VERSION;
    use crate::attach::wire::{self, Capability, Request as WireRequest, Response};

    fn snapshot(sequence: u64) -> SessionSnapshot {
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            owner: owner(),
            sequence,
            base_sequence: None,
            viewport: [80, 24],
            cell_pixels: [8, 16],
            active_tab: None,
            tabs: Vec::new(),
            panes: Vec::new(),
        }
    }

    fn owner() -> OwnerRef {
        OwnerRef {
            pid: 1,
            epoch: "a".repeat(64),
        }
    }

    /// Real framing/client correlation, with a controllable fake owner.
    fn fixture(
        first_snapshot: Option<mpsc::Sender<()>>,
        release_snapshot: Option<mpsc::Receiver<()>>,
        input_delay: Duration,
        stop_after_snapshots: Option<usize>,
        unchanged_after_first: bool,
    ) -> (
        AttachmentClient,
        JoinHandle<Vec<Command>>,
        tempfile::TempDir,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hello: WireRequest = wire::read(&mut stream, wire::MAX_REQUEST_BYTES).unwrap();
            assert!(matches!(hello.command, Command::Hello { .. }));
            wire::write(
                &mut stream,
                &Response {
                    id: hello.id,
                    owner: owner(),
                    last_mutation_id: 0,
                    reply: Reply::Welcome {
                        grant_id: 1,
                        version: wire::VERSION,
                        capabilities: vec![Capability::Read, Capability::Input],
                        admin: false,
                        controller: true,
                    },
                },
                wire::MAX_RESPONSE_BYTES,
            )
            .unwrap();
            let mut commands = Vec::new();
            let mut snapshots = 0usize;
            let mut watermark = 0;
            while let Ok(request) = wire::read::<WireRequest>(&mut stream, wire::MAX_REQUEST_BYTES)
            {
                assert_eq!(request.owner, Some(owner()));
                assert_eq!(request.grant_id, Some(1));
                let reply = match &request.command {
                    Command::Snapshot { after_sequence, .. } => {
                        snapshots += 1;
                        if snapshots == 1 {
                            if let Some(ready) = &first_snapshot {
                                ready.send(()).unwrap();
                            }
                            if let Some(release) = &release_snapshot {
                                release.recv_timeout(Duration::from_secs(5)).unwrap();
                            }
                        }
                        assert_eq!(
                            *after_sequence,
                            (snapshots > 1).then_some(if unchanged_after_first {
                                1
                            } else {
                                snapshots as u64 - 1
                            })
                        );
                        if unchanged_after_first && snapshots > 1 {
                            Reply::Unchanged { sequence: 1 }
                        } else {
                            Reply::Snapshot {
                                snapshot: Box::new(snapshot(snapshots as u64)),
                            }
                        }
                    }
                    Command::Input { .. } => {
                        assert_eq!(request.id, watermark + 1);
                        watermark = request.id;
                        std::thread::sleep(input_delay);
                        Reply::Ok
                    }
                    other => panic!("unexpected fixture command: {other:?}"),
                };
                commands.push(request.command);
                wire::write(
                    &mut stream,
                    &Response {
                        id: request.id,
                        owner: owner(),
                        last_mutation_id: watermark,
                        reply,
                    },
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap();
                if stop_after_snapshots.is_some_and(|limit| snapshots >= limit) {
                    break;
                }
            }
            commands
        });
        let client =
            AttachmentClient::connect_at(&endpoint, "fixture", "explicit-test-credential", true)
                .unwrap();
        (client, server, directory)
    }

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn test_polls_back_off_from_a_command_to_the_interval() {
        let start = Instant::now();
        let mut cadence = PollCadence::new(SNAPSHOT_INTERVAL, start);
        cadence.polled(start, false);
        assert_eq!(cadence.due, start + SNAPSHOT_INTERVAL);
        cadence.command_sent(start);
        let mut now = start;
        for delay in [2, 4, 8, 16, 32, 50, 50] {
            assert_eq!(cadence.due, now + millis(delay));
            now = cadence.due;
            cadence.polled(now, false);
        }
    }

    #[test]
    fn test_commands_never_hasten_a_capture_or_postpone_a_poll() {
        let start = Instant::now();
        let mut cadence = PollCadence::new(SNAPSHOT_INTERVAL, start);
        cadence.command_sent(start + millis(1));
        assert_eq!(cadence.due, start, "an overdue poll stays overdue");
        cadence.polled(start, true);
        cadence.command_sent(start);
        assert_eq!(cadence.due, start + CAPTURE_INTERVAL);
        cadence.command_sent(start + millis(15));
        assert_eq!(cadence.due, start + CAPTURE_INTERVAL);
        cadence.polled(cadence.due, true);
        assert_eq!(cadence.due, start + CAPTURE_INTERVAL * 2);
    }

    #[test]
    fn test_worker_polls_right_after_sending_a_command() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (client, server, _directory) =
            fixture(Some(ready_tx), None, Duration::ZERO, Some(2), false);
        let (sender, receiver) = mpsc::sync_channel(1);
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let worker = spawn_with_backoff(
            client,
            receiver,
            Arc::clone(&delivery),
            closing,
            false,
            false,
            Duration::from_secs(60),
            AUTO_RECONNECT_INITIAL_BACKOFF,
            AUTO_RECONNECT_MAX_BACKOFF,
            || true,
        )
        .unwrap();
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        sender
            .send(Request {
                generation: 1,
                action: Action::Command(Command::Input {
                    pane: 7,
                    data: b"x".to_vec(),
                }),
            })
            .unwrap();
        let commands = server.join().unwrap();
        disconnected(&delivery);
        drop(sender);
        worker.join().unwrap();
        assert!(
            matches!(
                commands.as_slice(),
                [
                    Command::Snapshot { .. },
                    Command::Input { .. },
                    Command::Snapshot { .. }
                ]
            ),
            "the echo must not wait for the next interval: {commands:?}"
        );
    }

    #[test]
    fn test_continuing_snapshots_queue_and_a_complete_one_replaces_them() {
        let continuing = |sequence: u64| SessionSnapshot {
            base_sequence: Some(sequence - 1),
            ..snapshot(sequence)
        };
        let (mut pending, mut delivered) = (Vec::new(), None);
        assert!(queue_delivery(&mut pending, &mut delivered, snapshot(1)));
        assert!(queue_delivery(&mut pending, &mut delivered, continuing(2)));
        assert!(queue_delivery(&mut pending, &mut delivered, continuing(3)));
        assert!(!queue_delivery(&mut pending, &mut delivered, continuing(3)));
        let sequences = |pending: &[SessionSnapshot]| -> Vec<u64> {
            pending.iter().map(|snapshot| snapshot.sequence).collect()
        };
        assert_eq!(sequences(&pending), [1, 2, 3]);
        assert!(
            queue_delivery(&mut pending, &mut delivered, snapshot(3)),
            "a complete snapshot collapses a backlog ending at its sequence"
        );
        assert_eq!(sequences(&pending), [3]);
        pending.clear();
        assert!(
            !queue_delivery(&mut pending, &mut delivered, snapshot(3)),
            "the GUI already took sequence 3"
        );
        assert!(queue_delivery(&mut pending, &mut delivered, snapshot(4)));
        assert_eq!((sequences(&pending), delivered), (vec![4], Some(4)));
    }

    #[test]
    fn test_only_complete_snapshots_or_continuations_of_the_request_are_accepted() {
        let continuing = SessionSnapshot {
            base_sequence: Some(2),
            ..snapshot(3)
        };
        assert!(continues_request(Some(2), &continuing));
        assert!(!continues_request(None, &continuing));
        assert!(!continues_request(Some(1), &continuing));
        assert!(continues_request(None, &snapshot(3)));
    }

    fn flood(sender: &mpsc::SyncSender<Request>) {
        for byte in 0..128u8 {
            sender
                .send(Request {
                    generation: 1,
                    action: Action::Command(Command::Input {
                        pane: 7,
                        data: vec![byte],
                    }),
                })
                .unwrap();
        }
    }

    fn disconnected(delivery: &Mutex<Delivery>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while delivery.lock().unwrap().state != ConnectionState::Disconnected {
            assert!(
                Instant::now() < deadline,
                "worker did not observe transport loss"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn test_worker_requests_without_images() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (client, server, _directory) = fixture(
            Some(ready_tx),
            Some(release_rx),
            Duration::ZERO,
            None,
            false,
        );
        let (sender, receiver) = mpsc::sync_channel(128);
        let closing = Arc::new(AtomicBool::new(false));
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let worker = spawn_with_options(
            client,
            receiver,
            delivery,
            Arc::clone(&closing),
            false,
            true,
            || true,
        )
        .unwrap();
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        closing.store(true, Ordering::Release);
        drop(sender);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        let commands = server.join().unwrap();
        assert!(matches!(
            commands[0],
            Command::Snapshot {
                no_images: true,
                ..
            }
        ));
        assert!(commands.iter().all(|command| !matches!(
            command,
            Command::Snapshot {
                no_images: false,
                ..
            }
        )));
    }

    #[test]
    fn test_viewer_worker_close_discards_queued_mutations() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (client, server, _directory) = fixture(
            Some(ready_tx),
            Some(release_rx),
            Duration::ZERO,
            None,
            false,
        );
        let (sender, receiver) = mpsc::sync_channel(128);
        let closing = Arc::new(AtomicBool::new(false));
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let worker = spawn(client, receiver, delivery, Arc::clone(&closing), || true).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        flood(&sender);
        closing.store(true, Ordering::Release);
        drop(sender);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        let commands = server.join().unwrap();
        assert_eq!(
            commands.len(),
            1,
            "closing must discard all 128 not-started mutations"
        );
        assert!(matches!(commands[0], Command::Snapshot { .. }));
    }

    #[test]
    fn test_viewer_worker_sends_queued_input_before_a_due_snapshot() {
        let (client, server, _directory) = fixture(None, None, Duration::ZERO, Some(1), false);
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(Request {
                generation: 1,
                action: Action::Command(Command::Input {
                    pane: 7,
                    data: b"x".to_vec(),
                }),
            })
            .unwrap();
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let worker = spawn(client, receiver, Arc::clone(&delivery), closing, || true).unwrap();
        let commands = server.join().unwrap();
        disconnected(&delivery);
        drop(sender);
        worker.join().unwrap();
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Input { .. }, Command::Snapshot { .. }]
            ),
            "a keystroke must not wait behind the poll that was due when it arrived: {commands:?}"
        );
    }

    #[test]
    fn test_viewer_worker_publication_is_not_starved_by_input_flood() {
        // Two milliseconds per request means 128 queued requests necessarily
        // span several 50ms publication deadlines; the queue stays occupied.
        let (client, server, _directory) =
            fixture(None, None, Duration::from_millis(2), Some(2), false);
        let (sender, receiver) = mpsc::sync_channel(128);
        flood(&sender);
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let worker = spawn(client, receiver, Arc::clone(&delivery), closing, || true).unwrap();
        let commands = server.join().unwrap();
        disconnected(&delivery);
        drop(sender);
        worker.join().unwrap();
        let last = commands
            .iter()
            .rposition(|command| matches!(command, Command::Snapshot { .. }))
            .unwrap();
        let inputs = commands[..last]
            .iter()
            .filter(|command| matches!(command, Command::Input { .. }))
            .count();
        assert!(
            inputs > 0 && inputs < 128,
            "a second snapshot must precede input queue exhaustion"
        );
        let state = delivery.lock().unwrap();
        assert_eq!(state.snapshots.last().unwrap().sequence, 2);
        assert!(
            !state.controller,
            "connection loss must remove local controller affordances"
        );
        assert!(state.error.is_some());
    }

    #[test]
    fn test_viewer_worker_polls_last_revision_without_redelivering_unchanged_state() {
        use std::sync::atomic::AtomicUsize;
        let (client, server, _directory) = fixture(None, None, Duration::ZERO, Some(3), true);
        let (sender, receiver) = mpsc::sync_channel(128);
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let worker = spawn(
            client,
            receiver,
            Arc::clone(&delivery),
            Arc::new(AtomicBool::new(false)),
            move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
                true
            },
        )
        .unwrap();
        let commands = server.join().unwrap();
        disconnected(&delivery);
        drop(sender);
        worker.join().unwrap();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            2,
            "only the initial snapshot and connection loss wake the GUI"
        );
        assert_eq!(
            delivery.lock().unwrap().snapshots.last().unwrap().sequence,
            1
        );
    }
    #[test]
    fn test_idle_reconnect_requires_fresh_snapshot_and_discards_old_generation() {
        for controller in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let endpoint = directory.path().join("recovery.sock");
            let listener = UnixListener::bind(&endpoint).unwrap();
            let server = std::thread::spawn(move || {
                let welcome = |stream: &mut std::os::unix::net::UnixStream,
                               pinned: bool,
                               control: bool| {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let hello: wire::Request = wire::read(stream, wire::MAX_REQUEST_BYTES).unwrap();
                    assert_eq!(hello.owner, pinned.then(owner));
                    assert!(
                        matches!(hello.command, Command::Hello { controller, .. } if controller == control)
                    );
                    wire::write(
                        stream,
                        &Response {
                            id: hello.id,
                            owner: owner(),
                            last_mutation_id: 0,
                            reply: Reply::Welcome {
                                grant_id: 1,
                                version: wire::VERSION,
                                capabilities: vec![Capability::Read, Capability::Input],
                                admin: false,
                                controller: control,
                            },
                        },
                        wire::MAX_RESPONSE_BYTES,
                    )
                    .unwrap();
                };
                let publish = |stream: &mut std::os::unix::net::UnixStream, cursor: Option<u64>| {
                    let request: wire::Request =
                        wire::read(stream, wire::MAX_REQUEST_BYTES).unwrap();
                    assert!(
                        matches!(request.command, Command::Snapshot { after_sequence, no_images: false } if after_sequence == cursor)
                    );
                    wire::write(
                        stream,
                        &Response {
                            id: request.id,
                            owner: owner(),
                            last_mutation_id: 0,
                            reply: Reply::Snapshot {
                                snapshot: Box::new(snapshot(7)),
                            },
                        },
                        wire::MAX_RESPONSE_BYTES,
                    )
                    .unwrap();
                };
                let (mut first, _) = listener.accept().unwrap();
                welcome(&mut first, false, controller);
                publish(&mut first, None);
                drop(first);
                let (mut observer, _) = listener.accept().unwrap();
                welcome(&mut observer, true, false);
                let mut recovered = if controller {
                    let (mut controlling, _) = listener.accept().unwrap();
                    welcome(&mut controlling, true, true);
                    drop(observer);
                    controlling
                } else {
                    observer
                };
                publish(&mut recovered, None);
                while let Ok(request) =
                    wire::read::<wire::Request>(&mut recovered, wire::MAX_REQUEST_BYTES)
                {
                    assert!(
                        matches!(
                            request.command,
                            Command::Snapshot {
                                no_images: false,
                                after_sequence: Some(7)
                            }
                        ),
                        "old-generation input crossed reconnect"
                    );
                    wire::write(
                        &mut recovered,
                        &Response {
                            id: request.id,
                            owner: owner(),
                            last_mutation_id: 0,
                            reply: Reply::Unchanged { sequence: 7 },
                        },
                        wire::MAX_RESPONSE_BYTES,
                    )
                    .unwrap();
                }
            });
            let client =
                AttachmentClient::connect_at(&endpoint, "fixture", "test-token", controller)
                    .unwrap();
            let (sender, receiver) = mpsc::sync_channel(128);
            let delivery = Arc::new(Mutex::new(Delivery::default()));
            let closing = Arc::new(AtomicBool::new(false));
            let worker = spawn(
                client,
                receiver,
                Arc::clone(&delivery),
                Arc::clone(&closing),
                || true,
            )
            .unwrap();
            disconnected(&delivery);
            let generation = {
                let mut state = delivery.lock().unwrap();
                assert_eq!(state.snapshots.pop().unwrap().sequence, 7);
                state.generation
            };
            sender
                .send(Request {
                    generation: generation - 1,
                    action: Action::Command(Command::Input {
                        pane: 7,
                        data: vec![42],
                    }),
                })
                .unwrap();
            sender
                .send(Request {
                    generation,
                    action: Action::Reconnect,
                })
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = delivery.lock().unwrap();
                if state.state == ConnectionState::Connected && state.generation > generation {
                    assert_eq!(state.controller, controller);
                    assert!(
                        state.snapshots.is_empty(),
                        "equal revision need not replace the retained GUI replica"
                    );
                    break;
                }
                drop(state);
                assert!(Instant::now() < deadline, "idle reconnect did not finish");
                std::thread::sleep(Duration::from_millis(1));
            }
            closing.store(true, Ordering::Release);
            drop(sender);
            worker.join().unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn test_auto_reconnect_recovers_clean_disconnect_without_manual_action() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let welcome = |stream: &mut std::os::unix::net::UnixStream, pinned: bool| {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let hello: wire::Request = wire::read(stream, wire::MAX_REQUEST_BYTES).unwrap();
                assert_eq!(hello.owner, pinned.then(owner));
                wire::write(
                    stream,
                    &Response {
                        id: hello.id,
                        owner: owner(),
                        last_mutation_id: 0,
                        reply: Reply::Welcome {
                            grant_id: 1,
                            version: wire::VERSION,
                            capabilities: vec![Capability::Read],
                            admin: false,
                            controller: false,
                        },
                    },
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap();
            };
            let publish = |stream: &mut std::os::unix::net::UnixStream| {
                let request: wire::Request = wire::read(stream, wire::MAX_REQUEST_BYTES).unwrap();
                wire::write(
                    stream,
                    &Response {
                        id: request.id,
                        owner: owner(),
                        last_mutation_id: 0,
                        reply: Reply::Snapshot {
                            snapshot: Box::new(snapshot(7)),
                        },
                    },
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap();
            };
            let (mut first, _) = listener.accept().unwrap();
            welcome(&mut first, false);
            publish(&mut first);
            drop(first);

            let (mut recovered, _) = listener.accept().unwrap();
            welcome(&mut recovered, true);
            publish(&mut recovered);
            while let Ok(request) =
                wire::read::<wire::Request>(&mut recovered, wire::MAX_REQUEST_BYTES)
            {
                wire::write(
                    &mut recovered,
                    &Response {
                        id: request.id,
                        owner: owner(),
                        last_mutation_id: 0,
                        reply: Reply::Unchanged { sequence: 7 },
                    },
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap();
            }
        });

        let client =
            AttachmentClient::connect_at(&endpoint, "fixture", "test-token", false).unwrap();
        let (sender, receiver) = mpsc::sync_channel(128);
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let worker = spawn_with_backoff(
            client,
            receiver,
            Arc::clone(&delivery),
            Arc::clone(&closing),
            true,
            false,
            SNAPSHOT_INTERVAL,
            Duration::from_millis(20),
            Duration::from_millis(100),
            || true,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = delivery.lock().unwrap();
            if state.state == ConnectionState::Connected && state.generation >= 3 {
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "auto-reconnect did not recover");
            std::thread::sleep(Duration::from_millis(10));
        }

        closing.store(true, Ordering::Release);
        drop(sender);
        worker.join().unwrap();
        server.join().unwrap();
    }
}
