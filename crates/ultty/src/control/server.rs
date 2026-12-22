use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use polling::{Event, Events, Poller};
use tracing::{debug, error, info, warn};

use ultty_protocol::control::{
    ControlData, ControlEnvelope, ControlEvent, ControlEventRecord, ControlPaneSnapshot,
    ControlPermission, ControlRequest, ControlResponse, ControlScope, EventCursor, OutputFormat,
    OwnerRef, ResyncReason, TokenGrantInfo,
};

use super::audit::{self, AuthOutcome, PeerIdentity, Transport};
use super::auth::{
    read_auth_token, token_matches, CapabilityGrant, ClientAuthority, SharedCapabilityStore,
    CAPABILITY_TOKEN_PREFIX,
};
use super::paths::{control_dir, ControlEndpoint};
use crate::platform::socket::AcceptGate;

const LISTENER_KEY: usize = 0;
const CLIENT_KEY_BASE: usize = 100;

/// Largest request the control socket accepts.
///
/// A request ends at its first newline or when the client half-closes its
/// write side, whichever comes first. One bigger than this gets an error
/// reply instead of growing the buffer.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

const READ_CHUNK: usize = 64 * 1024;

/// Most control clients connected at once; one past that is closed.
const MAX_CLIENTS: usize = 256;

/// How long a client has to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Most event bytes kept for one subscriber that is not reading. A
/// subscriber further behind than this is disconnected.
pub const MAX_SUBSCRIBER_BACKLOG: usize = 1024 * 1024;

/// Most event subscriptions open at once.
pub const MAX_SUBSCRIBERS: usize = 64;

/// Event history is bounded by both record count and serialized bytes.
pub const MAX_EVENT_HISTORY: usize = 512;
/// Maximum bytes retained for resumable notifications.
pub const MAX_EVENT_HISTORY_BYTES: usize = 1024 * 1024;

pub struct ControlServer {
    listener: UnixListener,
    socket_path: PathBuf,
    token_path: PathBuf,
    poller: Poller,
    clients: HashMap<usize, ClientState>,
    next_key: usize,
    pending_requests: Vec<(usize, ControlRequest)>,
    owner: OwnerRef,
    event_sequence: u64,
    history: VecDeque<(ControlEventRecord, Vec<u8>)>,
    history_bytes: usize,
    transport: Transport,
    capabilities: SharedCapabilityStore,
    accepts: AcceptGate,
}

struct ClientState {
    stream: UnixStream,
    connected: Instant,
    /// Who connected, for the audit trail.
    peer: PeerIdentity,
    /// The audit trail has recorded who this client is.
    announced: bool,
    /// Everything this client asked for is a status query, so its
    /// connection and authentication are recorded at DEBUG.
    routine: bool,
    output_format: OutputFormat,
    authority: ClientAuthority,
    /// Request bytes received so far.
    request: Vec<u8>,
    /// The request outgrew [`MAX_REQUEST_BYTES`]; the rest of it is being
    /// read and dropped.
    oversized: bool,
    /// The client has sent its one request and is waiting for the answer.
    ///
    /// It is no longer polled for reading: ulttyctl half-closes its write
    /// side after the request, and that EOF must not count as a disconnect,
    /// or a deferred answer (`wait-for`) would find the client gone and close
    /// the socket unanswered.
    awaiting_response: bool,
    /// Reply bytes the socket has not taken yet. While non-empty the client
    /// is polled for writability; it is closed once the reply is out,
    /// unless it is a subscriber.
    reply: Vec<u8>,
    /// Set once the client subscribed: the connection stays open and gets
    /// events, for this pane only when `Some(Some(pane))`.
    subscription: Option<Option<u64>>,
    subscription_v2: bool,
}

impl ClientState {
    /// Record who this client is, once, at the level its requests deserve.
    fn announce(&mut self, transport: Transport, key: usize, routine: bool) {
        if !self.announced {
            self.announced = true;
            self.routine = routine;
            audit::connection(transport, key, &self.peer, routine);
        }
    }

    /// Write as much of the reply as the socket takes now.
    ///
    /// Returns `Ok(true)` once the whole reply is out.
    fn flush_reply(&mut self) -> io::Result<bool> {
        let mut written = 0;
        let result = loop {
            if written == self.reply.len() {
                break Ok(true);
            }
            match self.stream.write(&self.reply[written..]) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        self.reply.drain(..written);
        result
    }
}

/// What reading a client that is still sending its request produced.
enum ReadOutcome {
    /// More bytes may follow.
    Incomplete,
    /// The request is complete.
    Request(Vec<u8>),
    /// The request outgrew [`MAX_REQUEST_BYTES`].
    TooLarge,
    /// The client went away without sending anything.
    Gone,
}

struct ParsedControlRequest {
    request: ControlRequest,
    output_format: OutputFormat,
}

impl ParsedControlRequest {
    fn new(request: ControlRequest, preferred: OutputFormat) -> Self {
        let mut inner = &request;
        while let ControlRequest::WithToken { request, .. }
        | ControlRequest::WithOwner { request, .. } = inner
        {
            inner = request;
        }
        let output_format = if matches!(inner, ControlRequest::SubscribeV2 { .. }) {
            OutputFormat::Json
        } else {
            preferred
        };
        Self {
            request,
            output_format,
        }
    }
}

impl ControlServer {
    /// Listen on this process's own socket in the private control
    /// directory (see [`super::paths`]).
    pub fn new() -> io::Result<Self> {
        Self::new_in(&control_dir()?)
    }

    /// Listen on this process's own socket inside `dir`, sweeping stale
    /// control sockets and tokens left by dead instances first.
    pub fn new_in(dir: &Path) -> io::Result<Self> {
        Self::new_at(ControlEndpoint::for_pid(dir, std::process::id()))
    }

    /// Bind this process's local privileged control endpoint using an already
    /// established runtime owner, so attach and control share one lifetime.
    pub fn new_with_owner(owner: OwnerRef) -> io::Result<Self> {
        Self::new_at_with_owner(
            ControlEndpoint::for_pid(&control_dir()?, std::process::id()),
            owner,
        )
    }

    fn new_at(endpoint: ControlEndpoint) -> io::Result<Self> {
        Self::new_at_with_owner(endpoint, random_owner()?)
    }

    fn new_at_with_owner(endpoint: ControlEndpoint, owner: OwnerRef) -> io::Result<Self> {
        let should_sweep = endpoint.pid().is_some();
        let ControlEndpoint {
            socket: socket_path,
            token: token_path,
        } = endpoint;
        if should_sweep {
            if let Some(dir) = socket_path.parent() {
                crate::platform::runtime_files::sweep_stale_control_files(dir);
            }
        }
        if socket_path.exists() {
            remove_stale_socket(&socket_path)?;
        }

        let listener = UnixListener::bind(&socket_path)?;
        // Owner-only, like the native protocol sockets; the directory is
        // private as well.
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let poller = Poller::new()?;

        // SAFETY: listener fd is valid and owned by this ControlServer for its lifetime.
        // The poller uses it only for readability notifications.
        unsafe {
            poller.add(&listener, Event::readable(LISTENER_KEY))?;
        }

        info!("Control server listening on {:?}", socket_path);

        Ok(Self {
            listener,
            socket_path,
            token_path,
            poller,
            clients: HashMap::new(),
            next_key: CLIENT_KEY_BASE,
            accepts: AcceptGate::default(),
            pending_requests: Vec::new(),
            owner,
            event_sequence: 0,
            history: VecDeque::new(),
            history_bytes: 0,
            transport: Transport::Local,
            capabilities: SharedCapabilityStore::new(),
        })
    }

    /// Name the socket this server is in the audit trail; the default is
    /// [`Transport::Local`].
    pub fn set_audit_transport(&mut self, transport: Transport) {
        self.transport = transport;
    }

    /// Stable identity for this server lifetime.
    pub fn owner(&self) -> &OwnerRef {
        &self.owner
    }

    /// Describe only operations implemented by a particular control adapter.
    /// The shared wire schema and runtime owner stay identical.
    pub fn description_with_operations(&self, operations: &[&str]) -> ControlResponse {
        ControlResponse::Data(ControlData::Description {
            schema_version: ultty_protocol::control::CONTROL_VERSION,
            owner: self.owner.clone(),
            supported_operations: operations
                .iter()
                .map(|operation| (*operation).to_string())
                .collect(),
        })
    }

    /// Authenticated discovery response for this control implementation.
    pub fn description(&self) -> ControlResponse {
        ControlResponse::Data(ControlData::Description {
            schema_version: ultty_protocol::control::CONTROL_VERSION,
            owner: self.owner.clone(),
            supported_operations: [
                "describe",
                "with_owner",
                "with_token",
                "subscribe_v2",
                "subscribe",
                "ping",
                "version",
                "authenticate",
                "issue_token",
                "revoke_token",
                "list_tokens",
                "batch",
                "send_text",
                "send_key",
                "send_raw",
                "job_status",
                "wait_job",
                "new_tab",
                "list_windows",
                "new_window",
                "close_window",
                "move_tab",
                "toggle_quick",
                "show_quick",
                "hide_quick",
                "run_command",
                "run_command_and_wait",
                "split_pane",
                "close_tab",
                "get_text",
                "get_selection",
                "list_tabs",
                "list_panes",
                "workspace_list",
                "workspace_save",
                "program_status",
                "regions",
                "images",
                "invoke_action",
                "get_info",
                "push_override",
                "clear_override",
                "last_command",
                "search",
                "wait_for",
                "switch_tab",
                "focus_pane",
                "zoom_pane",
                "swap_panes",
                "focus_window",
                "toggle_fullscreen",
                "resize",
                "set_opacity",
                "set_pane_status",
                "screenshot",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        })
    }

    /// Current event boundary, including events with no connected subscribers.
    pub fn cursor(&self) -> EventCursor {
        EventCursor {
            owner: self.owner.clone(),
            sequence: self.event_sequence,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Where this server's auth token lives. The app writes it at start;
    /// the server removes it on shutdown.
    pub fn token_path(&self) -> &Path {
        &self.token_path
    }

    /// A descriptor that is readable whenever [`Self::poll`] has something to
    /// do. A deferred client hanging up does not make it readable.
    pub fn poll_fd(&self) -> RawFd {
        self.poller.as_raw_fd()
    }

    /// File descriptors that should wake the UI loop when readable.
    pub fn readiness_fds(&self) -> Vec<RawFd> {
        let mut fds = Vec::with_capacity(self.clients.len() + 1);
        if self.accepts.retry_at().is_none() {
            fds.push(self.listener.as_raw_fd());
        }
        // A client awaiting its answer stays readable (its EOF) and would
        // wake the loop on every pass.
        fds.extend(
            self.clients
                .values()
                .filter(|client| !client.awaiting_response)
                .map(|client| client.stream.as_raw_fd()),
        );
        fds
    }

    /// File descriptors that should wake the UI loop when writable: clients
    /// whose reply did not fit in the socket buffer.
    pub fn writable_fds(&self) -> Vec<RawFd> {
        self.clients
            .values()
            .filter(|client| !client.reply.is_empty())
            .map(|client| client.stream.as_raw_fd())
            .collect()
    }

    fn is_subscriber(&self, key: usize) -> bool {
        self.clients
            .get(&key)
            .is_some_and(|client| client.subscription.is_some())
    }

    /// Whether any client is subscribed to events.
    pub fn has_subscribers(&self) -> bool {
        self.clients
            .values()
            .any(|client| client.subscription.is_some())
    }

    /// Whether the client `key` has reply bytes still waiting to be written.
    fn is_sending_reply(&self, key: usize) -> bool {
        self.clients
            .get(&key)
            .is_some_and(|client| !client.reply.is_empty())
    }

    pub fn poll(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.prune_disconnected_waiters()?;
        self.prune_silent_clients(Instant::now());
        if self.accepts.is_due(Instant::now()) {
            self.accept_connections()?;
        }
        let mut events = Events::new();
        self.poller.wait(&mut events, timeout)?;

        for event in events.iter() {
            if event.key == LISTENER_KEY {
                self.accept_connections()?;
            } else if self.is_subscriber(event.key) {
                self.service_subscriber(event.key)?;
            } else if self.is_sending_reply(event.key) {
                self.continue_reply(event.key)?;
            } else {
                // A client is either sending its request or sending its
                // reply, never both. Dispatch on that, not on the reported
                // readiness: a peer that writes and closes at once shows up
                // as readable *and* writable, and its request must be read.
                self.handle_client_event(event.key)?;
            }
        }

        Ok(())
    }

    /// Deferred requests are removed from the readiness poller because request
    /// EOF is a valid half-close. Probe only hangup/error, without consuming
    /// data or treating the peer's write EOF as a full disconnect.
    fn prune_disconnected_waiters(&mut self) -> io::Result<()> {
        let mut keys = Vec::new();
        let mut descriptors = Vec::new();
        for (&key, client) in &self.clients {
            if client.awaiting_response && client.reply.is_empty() && client.subscription.is_none()
            {
                keys.push(key);
                descriptors.push(libc::pollfd {
                    fd: client.stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                });
            }
        }
        if descriptors.is_empty() {
            return Ok(());
        }
        // SAFETY: descriptors is a contiguous initialized pollfd array. Each fd
        // remains owned by self.clients, unchanged until this zero-time poll
        // returns. The count is exactly the allocated array length.
        let result = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                0,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(error)
            };
        }
        for (key, descriptor) in keys.into_iter().zip(descriptors) {
            if descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                self.remove_client(key);
            }
        }
        Ok(())
    }

    /// Accept every waiting client. One that cannot be served is dropped; the
    /// listener keeps being watched, unless `accept` itself failed, when
    /// [`Self::poll`] tries again later.
    fn accept_connections(&mut self) -> io::Result<()> {
        loop {
            let now = Instant::now();
            let listener = &self.listener;
            let Some(stream) = self
                .accepts
                .next(now, || listener.accept().map(|(stream, _)| stream))
            else {
                break;
            };
            if self.clients.len() >= MAX_CLIENTS {
                warn!("Refused a control client: {MAX_CLIENTS} are connected");
                continue;
            }
            let key = self.next_key;
            self.next_key += 1;
            let watched = stream.set_nonblocking(true).and_then(|()| {
                // SAFETY: stream fd is valid and stored in self.clients for its lifetime.
                unsafe { self.poller.add(&stream, Event::readable(key)) }
            });
            if let Err(error) = watched {
                warn!(%error, "Dropped a control connection");
                continue;
            }

            let peer = PeerIdentity::of(&stream);
            self.clients.insert(
                key,
                ClientState {
                    stream,
                    peer,
                    connected: now,
                    announced: false,
                    routine: false,
                    output_format: OutputFormat::Text,
                    authority: ClientAuthority::Unauthenticated,
                    request: Vec::new(),
                    oversized: false,
                    awaiting_response: false,
                    reply: Vec::new(),
                    subscription: None,
                    subscription_v2: false,
                },
            );
            debug!("Control client connected: {}", key);
        }

        if self.accepts.retry_at().is_none() {
            self.poller
                .modify(&self.listener, Event::readable(LISTENER_KEY))?;
        }
        Ok(())
    }

    /// Drop clients that have not finished a request within
    /// [`REQUEST_TIMEOUT`], so silent ones cannot hold every slot.
    fn prune_silent_clients(&mut self, now: Instant) {
        let silent: Vec<usize> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                !client.awaiting_response
                    && client.reply.is_empty()
                    && client.subscription.is_none()
                    && now.saturating_duration_since(client.connected) >= REQUEST_TIMEOUT
            })
            .map(|(&key, _)| key)
            .collect();
        for key in silent {
            debug!("Control client {} sent no request in time", key);
            self.remove_client(key);
        }
    }

    fn handle_client_event(&mut self, key: usize) -> io::Result<()> {
        let transport = self.transport;
        let Some(client) = self.clients.get_mut(&key) else {
            return Ok(());
        };
        if client.awaiting_response {
            return Ok(());
        }

        let data = match read_request(client) {
            Ok(ReadOutcome::Incomplete) => {
                self.poller.modify(&client.stream, Event::readable(key))?;
                return Ok(());
            }
            Ok(ReadOutcome::Gone) => {
                debug!("Control client disconnected: {}", key);
                if !client.announced {
                    audit::connection_without_request(transport, key, &client.peer);
                }
                self.remove_client(key);
                return Ok(());
            }
            Err(e) => {
                error!("Control client error: {}", e);
                self.remove_client(key);
                return Ok(());
            }
            Ok(ReadOutcome::TooLarge) => None,
            Ok(ReadOutcome::Request(data)) => Some(data),
        };

        client.awaiting_response = true;
        if let Err(e) = self.poller.delete(&client.stream) {
            warn!("Failed to stop polling control client {}: {}", key, e);
        }

        let Some(data) = data else {
            warn!("Control client {} sent an oversized request", key);
            client.announce(transport, key, false);
            audit::unreadable_request(transport, key, &client.peer, MAX_REQUEST_BYTES + 1);
            let response = ControlResponse::Error {
                code: 413,
                message: format!("request exceeds {MAX_REQUEST_BYTES} bytes"),
            };
            self.send_response(key, &response);
            return Ok(());
        };

        match parse_request(&data) {
            Some(parsed) => {
                client.output_format = parsed.output_format;
                let summaries = audit::summaries(&parsed.request);
                client.announce(transport, key, summaries.iter().all(|s| s.routine));
                for summary in summaries {
                    audit::request(transport, key, &client.peer, &summary);
                }
                self.pending_requests.push((key, parsed.request));
            }
            None => {
                client.announce(transport, key, false);
                audit::unreadable_request(transport, key, &client.peer, data.len());
                // A client that spoke JSON reads a JSON reply.
                if data.trim_ascii_start().starts_with(b"{") {
                    client.output_format = OutputFormat::Json;
                }
                let response = ControlResponse::Error {
                    code: 400,
                    message: "malformed or unknown request".to_string(),
                };
                self.send_response(key, &response);
            }
        }
        Ok(())
    }

    /// Write more of a reply that filled the socket buffer earlier.
    fn continue_reply(&mut self, key: usize) -> io::Result<()> {
        let Some(client) = self.clients.get_mut(&key) else {
            return Ok(());
        };
        match client.flush_reply() {
            Ok(true) => self.remove_client(key),
            Ok(false) => self.poller.modify(&client.stream, Event::writable(key))?,
            Err(e) => {
                warn!("Failed to send response to client {}: {}", key, e);
                self.remove_client(key);
            }
        }
        Ok(())
    }

    fn remove_client(&mut self, key: usize) {
        if let Some(client) = self.clients.remove(&key) {
            // A client awaiting its answer with nothing left to write is
            // already out of the poller; that delete fails harmlessly.
            let _ = self.poller.delete(&client.stream);
        }
    }

    /// Turn client `key`'s connection into an event stream for `target`
    /// (every pane when `None`), after replying `Subscribed`. Refused with an
    /// error reply when [`MAX_SUBSCRIBERS`] are already open.
    pub fn start_subscription(&mut self, key: usize, target: Option<u64>) {
        let response = ControlResponse::Data(ControlData::Subscribed);
        let Some(client) = self.clients.get(&key) else {
            return;
        };
        let reply = format_response(&response, client.output_format).into_bytes();
        self.install_subscription(key, target, false, reply);
    }

    /// Register a V2 subscriber and enqueue its initial snapshot or replay at
    /// the same owner mutation boundary. Caller must construct `snapshot`
    /// immediately before this call without processing additional updates.
    pub fn start_subscription_v2(
        &mut self,
        key: usize,
        target: Option<u64>,
        cursor: Option<EventCursor>,
        snapshot: Vec<ControlPaneSnapshot>,
    ) {
        self.set_client_format(key, OutputFormat::Json);
        let current = self.cursor();
        let reason = cursor.as_ref().and_then(|cursor| {
            if cursor.owner != self.owner {
                Some(ResyncReason::OwnerChanged)
            } else if cursor.sequence > self.event_sequence {
                Some(ResyncReason::FutureCursor)
            } else if cursor.sequence
                < self
                    .history
                    .front()
                    .map_or(self.event_sequence, |(record, _)| {
                        record.cursor.sequence - 1
                    })
            {
                Some(ResyncReason::HistoryExpired)
            } else {
                None
            }
        });
        if let Some(reason) = reason {
            self.send_response(
                key,
                &ControlResponse::Data(ControlData::ResyncRequired {
                    cursor: current,
                    reason,
                }),
            );
            return;
        }
        let replay: Vec<&[u8]> = cursor
            .as_ref()
            .map(|cursor| {
                self.history
                    .iter()
                    .filter(|(record, _)| {
                        record.cursor.sequence > cursor.sequence
                            && target.is_none_or(|pane| record.event.pane() == Some(pane))
                    })
                    .map(|(_, bytes)| bytes.as_slice())
                    .collect()
            })
            .unwrap_or_default();
        let response = ControlResponse::Data(ControlData::SubscribedV2 {
            cursor: current,
            snapshot: if cursor.is_none() {
                Some(snapshot)
            } else {
                None
            },
            replayed: replay.len(),
        });
        let mut reply = format_response(&response, OutputFormat::Json).into_bytes();
        for line in replay {
            reply.extend_from_slice(line);
        }
        self.install_subscription(key, target, true, reply);
    }

    fn install_subscription(&mut self, key: usize, target: Option<u64>, v2: bool, reply: Vec<u8>) {
        let open = self
            .clients
            .values()
            .filter(|client| client.subscription.is_some())
            .count();
        if open >= MAX_SUBSCRIBERS || reply.len() > MAX_SUBSCRIBER_BACKLOG {
            self.send_response(
                key,
                &ControlResponse::Error {
                    code: 429,
                    message:
                        "subscription count or initial snapshot/replay exceeds bounded capacity"
                            .into(),
                },
            );
            return;
        }
        let Some(client) = self.clients.get_mut(&key) else {
            return;
        };
        client.subscription = Some(target);
        client.subscription_v2 = v2;
        client.awaiting_response = false;
        client.reply.extend_from_slice(&reply);
        // SAFETY: stream stays owned by the client; remove_client deletes it.
        let added = unsafe { self.poller.add(&client.stream, Event::readable(key)) };
        if let Err(error) = added {
            warn!("Failed to poll control subscriber {}: {}", key, error);
            self.remove_client(key);
            return;
        }
        self.flush_subscriber(key);
    }

    /// Send `event` to every subscriber that wants it.
    pub fn publish(&mut self, event: &ControlEvent) {
        let Some(sequence) = self.event_sequence.checked_add(1) else {
            // Refuse further delivery rather than reuse a cursor.
            warn!("Control event sequence exhausted");
            let keys: Vec<_> = self
                .clients
                .iter()
                .filter(|(_, client)| client.subscription_v2)
                .map(|(key, _)| *key)
                .collect();
            for key in keys {
                self.remove_client(key);
            }
            return;
        };
        self.event_sequence = sequence;
        let record = ControlEventRecord {
            cursor: self.cursor(),
            event: event.clone(),
        };
        let Ok(mut sequenced) = serde_json::to_vec(&record) else {
            return;
        };
        sequenced.push(b'\n');
        self.history_bytes += sequenced.len();
        self.history.push_back((record, sequenced.clone()));
        while self.history.len() > MAX_EVENT_HISTORY || self.history_bytes > MAX_EVENT_HISTORY_BYTES
        {
            if let Some((_, removed)) = self.history.pop_front() {
                self.history_bytes -= removed.len();
            }
        }
        let Ok(mut legacy) = serde_json::to_vec(event) else {
            return;
        };
        legacy.push(b'\n');
        let now = Instant::now();
        let expired: Vec<usize> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                client.subscription.is_some()
                    && matches!(client.authority, ClientAuthority::Scoped(id) if self.capabilities.active_grant(id, now).is_none())
            })
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            self.remove_client(key);
        }
        let keys: Vec<usize> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                client
                    .subscription
                    .is_some_and(|target| target.is_none_or(|pane| event.pane() == Some(pane)))
                    && (client.subscription_v2
                        || !matches!(event, ControlEvent::ProgramStatusChanged { .. }))
            })
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            let Some(client) = self.clients.get_mut(&key) else {
                continue;
            };
            let line = if client.subscription_v2 {
                &sequenced
            } else {
                &legacy
            };
            if client.reply.len() + line.len() > MAX_SUBSCRIBER_BACKLOG {
                warn!(
                    "Control subscriber {} fell too far behind; disconnecting",
                    key
                );
                self.remove_client(key);
                continue;
            }
            client.reply.extend_from_slice(line);
            self.flush_subscriber(key);
        }
    }

    /// Write what a subscriber's socket takes now and poll for writability
    /// while some is left. A failed write ends the subscription.
    fn flush_subscriber(&mut self, key: usize) {
        let Some(client) = self.clients.get_mut(&key) else {
            return;
        };
        match client.flush_reply() {
            Ok(done) => {
                let interest = if done {
                    Event::readable(key)
                } else {
                    Event::all(key)
                };
                if let Err(e) = self.poller.modify(&client.stream, interest) {
                    warn!("Failed to poll control subscriber {}: {}", key, e);
                    self.remove_client(key);
                }
            }
            Err(e) => {
                debug!("Control subscriber {} went away: {}", key, e);
                self.remove_client(key);
            }
        }
    }

    /// A subscriber's socket is ready: it closed (the subscription ends),
    /// sent something (ignored), or can take more of its backlog.
    fn service_subscriber(&mut self, key: usize) -> io::Result<()> {
        let Some(client) = self.clients.get_mut(&key) else {
            return Ok(());
        };
        let mut chunk = [0u8; 4096];
        loop {
            match client.stream.read(&mut chunk) {
                Ok(0) => {
                    debug!("Control subscriber {} disconnected", key);
                    self.remove_client(key);
                    return Ok(());
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    debug!("Control subscriber {} failed: {}", key, e);
                    self.remove_client(key);
                    return Ok(());
                }
            }
        }
        self.flush_subscriber(key);
        Ok(())
    }

    pub fn take_pending_requests(&mut self) -> Vec<(usize, ControlRequest)> {
        std::mem::take(&mut self.pending_requests)
    }

    /// Answer a client's request and close the connection once the whole
    /// answer is written. A reply bigger than the socket buffer is finished
    /// from [`ControlServer::poll`] as the client reads it.
    pub fn send_response(&mut self, client_key: usize, response: &ControlResponse) {
        let Some(client) = self.clients.get_mut(&client_key) else {
            return;
        };
        if !client.reply.is_empty() {
            warn!("Control client {} already has a reply", client_key);
            return;
        }
        if let ControlResponse::Error { code, .. } = response {
            audit::refusal(self.transport, client_key, &client.peer, *code);
        }
        client
            .reply
            .extend_from_slice(format_response(response, client.output_format).as_bytes());
        match client.flush_reply() {
            Ok(true) => self.remove_client(client_key),
            Ok(false) => {
                // SAFETY: the stream fd stays valid while the client is in
                // self.clients, and remove_client deletes it from the poller.
                let added = unsafe { self.poller.add(&client.stream, Event::writable(client_key)) };
                if let Err(e) = added {
                    warn!("Failed to poll control client {}: {}", client_key, e);
                    self.remove_client(client_key);
                }
            }
            Err(e) => {
                warn!("Failed to send response to client {}: {}", client_key, e);
                self.remove_client(client_key);
            }
        }
    }

    pub fn set_client_format(&mut self, client_key: usize, format: OutputFormat) {
        if let Some(client) = self.clients.get_mut(&client_key) {
            client.output_format = format;
        }
    }

    /// Check `token` against active scoped capability tokens or this server's
    /// master token file and, when it matches, record the client's authority.
    /// Records the attempt in the audit trail, never the token.
    ///
    /// Fails when the master token file cannot be read for a non-capability
    /// token; then no token matches.
    pub fn authenticate(&mut self, client_key: usize, token: &str) -> io::Result<bool> {
        let trimmed = token.trim();
        if trimmed.starts_with(CAPABILITY_TOKEN_PREFIX) {
            let matched = self.capabilities.match_token(trimmed, Instant::now());
            let outcome = if matched.is_some() {
                AuthOutcome::Accepted
            } else {
                AuthOutcome::WrongToken
            };
            if let Some(client) = self.clients.get_mut(&client_key) {
                audit::authentication(
                    self.transport,
                    client_key,
                    &client.peer,
                    outcome,
                    client.routine,
                );
                client.authority = match matched {
                    Some(id) => ClientAuthority::Scoped(id),
                    None => ClientAuthority::Unauthenticated,
                };
            }
            return Ok(matched.is_some());
        }

        let expected = read_auth_token(&self.token_path);
        let outcome = match &expected {
            Ok(expected) if token_matches(trimmed, expected) => AuthOutcome::Accepted,
            Ok(_) => AuthOutcome::WrongToken,
            Err(_) => AuthOutcome::TokenUnavailable,
        };
        if let Some(client) = self.clients.get_mut(&client_key) {
            audit::authentication(
                self.transport,
                client_key,
                &client.peer,
                outcome,
                client.routine,
            );
            client.authority = if outcome == AuthOutcome::Accepted {
                ClientAuthority::Master
            } else {
                ClientAuthority::Unauthenticated
            };
        }
        expected.map(|_| outcome == AuthOutcome::Accepted)
    }

    /// Record in the audit trail where client `client_key`'s request acts.
    pub fn audit_target(&self, client_key: usize, resolved: &audit::ResolvedTarget<'_>) {
        if let Some(client) = self.clients.get(&client_key) {
            audit::target(self.transport, client_key, &client.peer, resolved);
        }
    }

    /// Record in the audit trail that client `client_key`'s input request
    /// of `kind` was refused, and why.
    pub fn audit_input_refused(
        &self,
        client_key: usize,
        kind: &str,
        refusal: audit::InputRefusal<'_>,
    ) {
        if let Some(client) = self.clients.get(&client_key) {
            audit::input_refused(self.transport, client_key, &client.peer, kind, refusal);
        }
    }

    /// Record in the audit trail that a scoped client's request was refused.
    pub fn audit_scope_denied(
        &self,
        client_key: usize,
        grant_id: u64,
        kind: &str,
        pane: Option<u64>,
        reason: &str,
    ) {
        if let Some(client) = self.clients.get(&client_key) {
            audit::scope_denied(
                self.transport,
                client_key,
                &client.peer,
                grant_id,
                kind,
                pane,
                reason,
            );
        }
    }

    pub fn set_client_authenticated(&mut self, client_key: usize, authenticated: bool) {
        if let Some(client) = self.clients.get_mut(&client_key) {
            client.authority = if authenticated {
                ClientAuthority::Master
            } else {
                ClientAuthority::Unauthenticated
            };
        }
    }

    pub fn is_client_authenticated(&self, client_key: usize) -> bool {
        match self.client_authority(client_key) {
            ClientAuthority::Unauthenticated => false,
            ClientAuthority::Master => true,
            ClientAuthority::Scoped(id) => {
                self.capabilities.active_grant(id, Instant::now()).is_some()
            }
        }
    }

    /// Current authority tier of client `client_key`.
    pub fn client_authority(&self, client_key: usize) -> ClientAuthority {
        self.clients
            .get(&client_key)
            .map(|c| c.authority)
            .unwrap_or(ClientAuthority::Unauthenticated)
    }

    /// Shared handle to this server's capability store for automatic per-pane
    /// token injection and pane-exit revocation (ADR 0032 Slice 2).
    pub fn capability_store(&self) -> SharedCapabilityStore {
        self.capabilities.clone()
    }

    /// Active scoped capability grant held by `client_key`, if any.
    pub fn active_client_grant(&self, client_key: usize) -> Option<CapabilityGrant> {
        match self.client_authority(client_key) {
            ClientAuthority::Scoped(id) => self.capabilities.active_grant(id, Instant::now()),
            ClientAuthority::Unauthenticated | ClientAuthority::Master => None,
        }
    }

    /// Issue a new scoped capability token in memory.
    pub fn issue_capability(
        &mut self,
        scope: ControlScope,
        resolved_tab_id: Option<usize>,
        permissions: Vec<ControlPermission>,
        label: Option<String>,
        ttl: Option<Duration>,
    ) -> Result<(TokenGrantInfo, String), String> {
        self.capabilities.issue(
            scope,
            resolved_tab_id,
            permissions,
            label,
            ttl,
            Instant::now(),
        )
    }

    /// Revoke capability grant `id` immediately, invalidating any connected
    /// client or active event subscriber holding it.
    pub fn revoke_capability(&mut self, id: u64) -> bool {
        let revoked = self.capabilities.revoke(id);
        let mut drop_subscribers = Vec::new();
        for (&key, client) in &mut self.clients {
            if client.authority == ClientAuthority::Scoped(id) {
                client.authority = ClientAuthority::Unauthenticated;
                if client.subscription.is_some() {
                    drop_subscribers.push(key);
                }
            }
        }
        for key in drop_subscribers {
            self.remove_client(key);
        }
        revoked
    }

    /// List all currently active scoped capability grants without secrets.
    pub fn list_capabilities(&self) -> Vec<TokenGrantInfo> {
        self.capabilities.list(Instant::now())
    }

    /// Whether a client is still connected, for releasing deferred work.
    pub fn has_client(&self, client_key: usize) -> bool {
        self.clients.contains_key(&client_key)
    }
}

fn random_owner() -> io::Result<OwnerRef> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let epoch = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(OwnerRef {
        pid: std::process::id(),
        epoch,
    })
}

/// Read what the client has sent so far and decide whether its request is
/// complete: it ends at the first newline, or at EOF when the client
/// half-closes.
///
/// An oversized request is read to its end and dropped, so the client is
/// done writing and reads the error reply instead of having its write fail.
fn read_request(client: &mut ClientState) -> io::Result<ReadOutcome> {
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        let n = match client.stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(ReadOutcome::Incomplete),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Ok(if client.oversized {
                ReadOutcome::TooLarge
            } else if client.request.is_empty() {
                ReadOutcome::Gone
            } else {
                ReadOutcome::Request(std::mem::take(&mut client.request))
            });
        }
        let received = &chunk[..n];
        let newline = received.iter().position(|&b| b == b'\n');
        if !client.oversized {
            let end = newline.unwrap_or(n);
            client.request.extend_from_slice(&received[..end]);
            if client.request.len() > MAX_REQUEST_BYTES {
                client.oversized = true;
                client.request = Vec::new();
            }
        }
        if newline.is_some() {
            return Ok(if client.oversized {
                ReadOutcome::TooLarge
            } else {
                ReadOutcome::Request(std::mem::take(&mut client.request))
            });
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.token_path);
        info!("Control server shut down");
    }
}

fn remove_stale_socket(socket_path: &Path) -> io::Result<()> {
    match UnixStream::connect(socket_path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "socket already has an active listener: {}",
                socket_path.display()
            ),
        )),
        Err(_) => fs::remove_file(socket_path),
    }
}

/// Parse one client request.
///
/// A request starting with `{` is JSON: either a [`ControlEnvelope`] or a
/// bare [`ControlRequest`]. Anything else is a whitespace-separated text
/// command such as `send-text hello`. A text command may carry a leading
/// `token <hex> ` prefix (for example `token abc123 send-text hello`), which
/// authenticates the connection and parses into
/// [`ControlRequest::WithToken`]; a malformed prefix rejects the request.
fn parse_request(data: &[u8]) -> Option<ParsedControlRequest> {
    let text = std::str::from_utf8(data).ok()?.trim();

    if text.starts_with('{') {
        if let Ok(envelope) = serde_json::from_str::<ControlEnvelope>(text) {
            return Some(ParsedControlRequest::new(
                envelope.request,
                envelope.output_format,
            ));
        }

        return serde_json::from_str::<ControlRequest>(text)
            .ok()
            .map(|request| ParsedControlRequest::new(request, OutputFormat::Text));
    }

    let request = parse_text_request(text)?;

    Some(ParsedControlRequest::new(request, OutputFormat::Text))
}

/// Parse a text-mode command line, honouring an optional `token <hex>` prefix.
fn parse_text_request(text: &str) -> Option<ControlRequest> {
    let (first, after_first) = split_word(text);
    if first != "token" {
        return parse_text_command(text);
    }

    let (token, command) = split_word(after_first);
    let hex_body = token.strip_prefix(CAPABILITY_TOKEN_PREFIX).unwrap_or(token);
    let token_is_hex = !hex_body.is_empty() && hex_body.bytes().all(|b| b.is_ascii_hexdigit());
    if !token_is_hex || command.is_empty() {
        return None;
    }

    // `parse_text_command` has no `token` arm, so the prefix cannot nest.
    let request = parse_text_command(command)?;
    Some(ControlRequest::WithToken {
        token: token.to_string(),
        request: Box::new(request),
    })
}

/// Split off the first whitespace-delimited word; both halves are trimmed
/// of leading whitespace.
fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (&text[..end], text[end..].trim_start())
}

/// Parse a text-mode command without any authentication prefix.
fn parse_text_command(text: &str) -> Option<ControlRequest> {
    let mut parts = text.split_whitespace();
    let cmd = parts.next()?;

    match cmd {
        "ping" => Some(ControlRequest::Ping),
        "version" => Some(ControlRequest::Version),
        "info" => Some(ControlRequest::GetInfo),
        "tabs" => Some(ControlRequest::ListTabs),
        "panes" => Some(ControlRequest::ListPanes),
        "text" => {
            let include_scrollback = parts.next() == Some("--scrollback");
            Some(ControlRequest::GetText {
                include_scrollback,
                scrollback_lines: None,
                target: None,
            })
        }
        "selection" => Some(ControlRequest::GetSelection { target: None }),
        "send-text" => {
            let text: String = parts.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                None
            } else {
                Some(ControlRequest::SendText {
                    text,
                    target: None,
                    through_multiplexer: false,
                })
            }
        }
        "send-key" => {
            let key_str = parts.next()?;
            let key = parse_key(key_str)?;
            let modifiers = parse_modifiers(parts.next().unwrap_or(""));
            Some(ControlRequest::SendKey {
                key,
                modifiers,
                target: None,
                through_multiplexer: false,
            })
        }
        "new-tab" => {
            let command = parts.next().map(String::from);
            let args: Vec<String> = parts.map(String::from).collect();
            Some(ControlRequest::NewTab {
                title: None,
                command,
                args,
                working_dir: None,
                window: None,
                pane: None,
            })
        }
        "windows" => Some(ControlRequest::ListWindows),
        "new-window" => {
            let command = parts.next().map(String::from);
            let args: Vec<String> = parts.map(String::from).collect();
            Some(ControlRequest::NewWindow {
                title: None,
                command,
                args,
                working_dir: None,
            })
        }
        "close-window" => {
            let window = parts.next()?.parse().ok()?;
            Some(ControlRequest::CloseWindow { window })
        }
        "move-tab" => {
            let tab = parse_display_tab_index(parts.next()?)?;
            match parts.next()? {
                "--new-window" if parts.next().is_none() => Some(ControlRequest::MoveTab {
                    tab,
                    window: None,
                    new_window: true,
                }),
                "--window" => {
                    let window = parts.next()?.parse().ok()?;
                    parts.next().is_none().then_some(ControlRequest::MoveTab {
                        tab,
                        window: Some(window),
                        new_window: false,
                    })
                }
                _ => None,
            }
        }
        "toggle-quick" if parts.next().is_none() => Some(ControlRequest::ToggleQuick {
            activation_token: None,
        }),
        "show-quick" if parts.next().is_none() => Some(ControlRequest::ShowQuick {
            activation_token: None,
        }),
        "hide-quick" if parts.next().is_none() => Some(ControlRequest::HideQuick),
        "switch-tab" => {
            let index = parse_display_tab_index(parts.next()?)?;
            Some(ControlRequest::SwitchTab { index })
        }
        "close-tab" => {
            let index = parts.next().and_then(parse_display_tab_index);
            Some(ControlRequest::CloseTab { index })
        }
        "focus" => Some(ControlRequest::FocusWindow {
            window: None,
            pane: None,
        }),
        "fullscreen" => Some(ControlRequest::ToggleFullscreen {
            window: None,
            pane: None,
        }),
        "opacity" => {
            let opacity = parts.next()?.parse().ok()?;
            Some(ControlRequest::SetOpacity {
                opacity,
                window: None,
                pane: None,
            })
        }
        "send-raw" => {
            let hex_str: String = parts.collect::<Vec<_>>().join("");
            let data = hex_decode(&hex_str)?;
            Some(ControlRequest::SendRaw {
                data,
                target: None,
                through_multiplexer: false,
            })
        }
        "run" => {
            let command = parts.next()?.to_string();
            let args: Vec<String> = parts.map(String::from).collect();
            Some(ControlRequest::RunCommand {
                command,
                args,
                target: None,
                through_multiplexer: false,
            })
        }
        "resize" => {
            let width: u32 = parts.next()?.parse().ok()?;
            let height: u32 = parts.next()?.parse().ok()?;
            Some(ControlRequest::Resize {
                width,
                height,
                window: None,
                pane: None,
            })
        }
        "screenshot" => {
            let path = parts.next().map(String::from);
            Some(ControlRequest::Screenshot {
                path,
                window: None,
                pane: None,
            })
        }
        "search" => {
            let pattern: String = parts.collect::<Vec<_>>().join(" ");
            if pattern.is_empty() {
                None
            } else {
                Some(ControlRequest::Search {
                    pattern,
                    regex: false,
                    case_sensitive: false,
                    include_scrollback: true,
                    target: None,
                })
            }
        }
        "wait-for" => {
            let rest: Vec<&str> = parts.collect();
            let mut timeout_ms = 30000u64;
            let mut pattern_parts = Vec::new();

            for (i, part) in rest.iter().enumerate() {
                if *part == "--timeout" {
                    if let Some(t) = rest.get(i + 1) {
                        timeout_ms = t.parse().unwrap_or(30000);
                    }
                    break;
                }
                pattern_parts.push(*part);
            }

            let pattern = pattern_parts.join(" ");
            if pattern.is_empty() {
                None
            } else {
                Some(ControlRequest::WaitFor {
                    pattern,
                    regex: false,
                    timeout_ms,
                    until: Default::default(),
                    target: None,
                })
            }
        }
        "auth" => {
            let token = parts.next()?.to_string();
            Some(ControlRequest::Authenticate { token })
        }
        _ => None,
    }
}

#[cfg(test)]
fn parse_request_only(data: &[u8]) -> Option<ControlRequest> {
    parse_request(data).map(|parsed| parsed.request)
}

pub(crate) fn parse_key(s: &str) -> Option<ultty_protocol::Key> {
    match s.to_lowercase().as_str() {
        "enter" | "return" => Some(ultty_protocol::Key::Enter),
        "tab" => Some(ultty_protocol::Key::Tab),
        "escape" | "esc" => Some(ultty_protocol::Key::Escape),
        "backspace" => Some(ultty_protocol::Key::Backspace),
        "delete" | "del" => Some(ultty_protocol::Key::Delete),
        "insert" | "ins" => Some(ultty_protocol::Key::Insert),
        "home" => Some(ultty_protocol::Key::Home),
        "end" => Some(ultty_protocol::Key::End),
        "pageup" | "pgup" => Some(ultty_protocol::Key::PageUp),
        "pagedown" | "pgdn" => Some(ultty_protocol::Key::PageDown),
        "up" => Some(ultty_protocol::Key::Up),
        "down" => Some(ultty_protocol::Key::Down),
        "left" => Some(ultty_protocol::Key::Left),
        "right" => Some(ultty_protocol::Key::Right),
        "space" => Some(ultty_protocol::Key::Char(' ')),
        s if s.starts_with('f') && s.len() <= 3 => {
            let n: u8 = s[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                Some(ultty_protocol::Key::Function(n))
            } else {
                None
            }
        }
        s if s.len() == 1 => Some(ultty_protocol::Key::Char(s.chars().next()?)),
        _ => None,
    }
}

fn parse_display_tab_index(s: &str) -> Option<usize> {
    s.parse::<usize>().ok()?.checked_sub(1)
}

pub(crate) fn parse_modifiers(s: &str) -> ultty_protocol::Modifiers {
    let mut mods = ultty_protocol::Modifiers::NONE;
    let lower = s.to_lowercase();
    if lower.contains("shift") {
        mods = mods.union(ultty_protocol::Modifiers::SHIFT);
    }
    if lower.contains("ctrl") || lower.contains("control") {
        mods = mods.union(ultty_protocol::Modifiers::CTRL);
    }
    if lower.contains("alt") {
        mods = mods.union(ultty_protocol::Modifiers::ALT);
    }
    if lower.contains("meta") || lower.contains("super") || lower.contains("cmd") {
        mods = mods.union(ultty_protocol::Modifiers::META);
    }
    mods
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let hex = hex.trim();
    if hex.len() & 1 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

/// Render `response` as the control socket sends it in `format`.
pub fn format_response(response: &ControlResponse, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return serde_json::to_string(response)
            .unwrap_or_else(|_| r#"{"error":"serialize failed"}"#.to_string())
            + "\n";
    }

    match response {
        ControlResponse::Ok => "OK\n".to_string(),
        ControlResponse::Text { text } => format!("{}\n", text),
        ControlResponse::Data(data) => match data {
            ControlData::Pong => "PONG\n".to_string(),
            ControlData::Version(v) => {
                format!("ultty {} (protocol v{})\n", v.version, v.protocol_version)
            }
            ControlData::Info(info) => {
                format!(
                    "{}x{} tab:{}/{} cursor:({},{}) focused:{}\n",
                    info.cols,
                    info.rows,
                    info.current_tab + 1,
                    info.tab_count,
                    info.cursor_col,
                    info.cursor_row,
                    info.focused
                )
            }
            ControlData::Windows { windows } => {
                let mut out = String::new();
                for window in windows {
                    let marker = if window.focused { "*" } else { " " };
                    let tabs = window
                        .tabs
                        .iter()
                        .map(|index| (index + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let role = match (window.quick, window.visible) {
                        (true, true) => " [quick]",
                        (true, false) => " [quick,hidden]",
                        (false, false) => " [hidden]",
                        (false, true) => "",
                    };
                    out.push_str(&format!(
                        "{}{} {}x{} tabs:[{}]{} {}\n",
                        marker, window.id, window.width, window.height, tabs, role, window.title
                    ));
                }
                out
            }
            ControlData::WindowOpened { window, .. } | ControlData::TabMoved { window, .. } => {
                format!("{window}\n")
            }
            ControlData::QuickToggled { visible, .. } => {
                if *visible {
                    "shown\n".to_string()
                } else {
                    "hidden\n".to_string()
                }
            }
            ControlData::Tabs { tabs } => {
                let mut out = String::new();
                for tab in tabs {
                    let marker = if tab.active { "*" } else { " " };
                    out.push_str(&format!("{}{}: {}\n", marker, tab.index + 1, tab.title));
                }
                out
            }
            ControlData::Panes { panes } => {
                let mut out = String::new();
                for pane in panes {
                    let marker = if pane.focused { "*" } else { " " };
                    let label = [pane.foreground.as_deref(), Some(pane.title.as_str())]
                        .into_iter()
                        .chain([pane.cwd.as_deref()])
                        .flatten()
                        .find(|label| !label.is_empty())
                        .unwrap_or("");
                    out.push_str(&format!(
                        "{}{} tab:{} {}x{} {}",
                        marker,
                        pane.id,
                        pane.tab_index + 1,
                        pane.cols,
                        pane.rows,
                        label
                    ));
                    if let Some(status) = &pane.status {
                        let state = serde_json::to_value(status.state)
                            .ok()
                            .and_then(|state| state.as_str().map(str::to_string))
                            .unwrap_or_default();
                        let mut detail = status.label.clone();
                        if let Some(progress) = status.progress {
                            detail = format!("{detail} {:.0}%", progress * 100.0);
                        }
                        out.push_str(&format!(" [{}: {}]", state, detail.trim()));
                    }
                    out.push('\n');
                }
                out
            }
            ControlData::Workspaces { names } => {
                if names.is_empty() {
                    "(no saved workspaces)\n".to_string()
                } else {
                    names.join("\n") + "\n"
                }
            }
            ControlData::Selection { text } => match text {
                Some(text) => format!("{}\n", text),
                None => "(no selection)\n".to_string(),
            },
            ControlData::ScreenshotSaved { path } => format!("Screenshot saved: {}\n", path),
            ControlData::ScreenshotData { data } => {
                format!("Screenshot data: {} bytes\n", data.len())
            }
            ControlData::SearchResults { matches } => {
                if matches.is_empty() {
                    "(no matches)\n".to_string()
                } else {
                    let mut out = format!("{} match(es):\n", matches.len());
                    for m in matches {
                        out.push_str(&format!("  {}:{}: {}\n", m.line + 1, m.col + 1, m.text));
                    }
                    out
                }
            }
            ControlData::BatchResults { results } => {
                let mut out = format!("{} result(s):\n", results.len());
                for (i, r) in results.iter().enumerate() {
                    out.push_str(&format!(
                        "[{}] {}",
                        i + 1,
                        format_response(r, OutputFormat::Text)
                    ));
                }
                out
            }
            ControlData::Authenticated => "AUTHENTICATED\n".to_string(),
            ControlData::TokenIssued { token, .. } => format!("{token}\n"),
            ControlData::Tokens { grants } => {
                if grants.is_empty() {
                    "(no active capability tokens)\n".to_string()
                } else {
                    let mut out = String::new();
                    for grant in grants {
                        let scope = match grant.scope {
                            ControlScope::Pane { pane } => format!("pane:{pane}"),
                            ControlScope::Tab { tab } => format!("tab:{}", tab + 1),
                        };
                        let perms: Vec<&str> = grant
                            .permissions
                            .iter()
                            .map(|p| match p {
                                ControlPermission::Read => "read",
                                ControlPermission::Input => "input",
                            })
                            .collect();
                        out.push_str(&format!("#{} {} [{}]", grant.id, scope, perms.join(",")));
                        if let Some(ms) = grant.expires_in_ms {
                            out.push_str(&format!(" ttl={}s", ms.div_ceil(1000)));
                        }
                        if let Some(ref label) = grant.label {
                            out.push_str(&format!(" {label}"));
                        }
                        out.push('\n');
                    }
                    out
                }
            }
            ControlData::WaitMatched { line, col } => {
                format!("MATCHED at {}:{}\n", line + 1, col + 1)
            }
            ControlData::WaitTimeout => "TIMEOUT\n".to_string(),
            ControlData::ShellCommandFinished {
                sequence,
                exit_code,
                ..
            } => match exit_code {
                Some(code) => format!("SUBMISSION {sequence} FINISHED exit {code}\n"),
                None => format!("SUBMISSION {sequence} FINISHED\n"),
            },
            ControlData::ActionApplied { .. }
            | ControlData::ProcessJob { .. }
            | ControlData::Description { .. }
            | ControlData::SubscribedV2 { .. }
            | ControlData::ResyncRequired { .. }
            | ControlData::ProgramStatus { .. } => serde_json::to_string(data)
                .map(|text| text + "\n")
                .unwrap_or_else(|error| format!("ERROR: cannot encode program status: {error}\n")),
            ControlData::Subscribed => "SUBSCRIBED\n".to_string(),
            ControlData::WaitEvent { event } => match event {
                ControlEvent::CommandFinished {
                    exit_code: Some(code),
                    ..
                } => format!("COMMAND FINISHED exit {code}\n"),
                ControlEvent::CommandFinished { .. } => "COMMAND FINISHED\n".to_string(),
                ControlEvent::Bell { .. } => "BELL\n".to_string(),
                other => format!(
                    "{}\n",
                    serde_json::to_string(other).unwrap_or_else(|_| "EVENT".to_string())
                ),
            },
            ControlData::WaitQuiet => "QUIET\n".to_string(),
            // Just the id, so a script can write P=$(ulttyctl new-tab ...).
            ControlData::TabOpened { pane, .. } | ControlData::PaneOpened { pane, .. } => {
                format!("{pane}\n")
            }
            ControlData::LastCommand {
                command,
                output,
                exit_code,
                running,
                output_available,
            } => {
                let mut out = format!("$ {command}\n");
                if *output_available {
                    if !output.is_empty() {
                        out.push_str(output);
                        out.push('\n');
                    }
                } else {
                    out.push_str("(output no longer on screen or in scrollback)\n");
                }
                match (running, exit_code) {
                    (true, _) => out.push_str("[running]\n"),
                    (false, Some(code)) => out.push_str(&format!("[exit {code}]\n")),
                    (false, None) => out.push_str("[finished]\n"),
                }
                out
            }
            ControlData::Regions { scenes } => format_regions(scenes),
            ControlData::Images { placements } => {
                let mut out = String::new();
                for p in placements {
                    out.push_str(&format!(
                        "{} image={} placement={} row={} col={} {}x{} cells z={} {}x{} px\n",
                        p.protocol,
                        p.image,
                        p.placement,
                        p.row,
                        p.col,
                        p.cols,
                        p.rows,
                        p.z,
                        p.width,
                        p.height
                    ));
                }
                out
            }
        },
        ControlResponse::Error { code, message } => {
            format!("ERROR {}: {}\n", code, message)
        }
    }
}

/// Characters of a region's text the text format shows; `--json` has it all.
const REGION_TEXT_PREVIEW: usize = 60;

/// One line per region, indented by depth: id, content kind, accessibility
/// role (and liveness when live), position and size in cells, scroll when
/// scrolled, metadata, the accessible label when it is not just the text,
/// and the start of its text.
fn format_regions(scenes: &[ultty_protocol::control::NativeScene]) -> String {
    use std::fmt::Write as _;
    if scenes.is_empty() {
        return "(no native app in this tab)\n".to_string();
    }
    let mut out = String::new();
    for scene in scenes {
        let transport = if scene.in_band { "in-band" } else { "socket" };
        let _ = write!(out, "session {} ({transport})", scene.session);
        if scene.shown_generation != 0 {
            let _ = write!(out, ", generation {}", scene.shown_generation);
        }
        if let Some(focused) = scene.focused {
            let _ = write!(out, ", focus #{focused}");
        }
        out.push('\n');
        for region in &scene.regions {
            format_region(&mut out, region, 0);
        }
        for surface in &scene.surfaces {
            let _ = write!(
                out,
                "surface #{} ({} rows, {}",
                surface.id, surface.rows, surface.state
            );
            if let Some(line) = surface.anchor_line {
                let _ = write!(out, " at line {line}");
            }
            out.push_str(")\n");
            for region in &surface.regions {
                format_region(&mut out, region, 1);
            }
        }
    }
    out
}

/// One line of `ulttyctl regions`, indented by depth plus `indent` levels.
fn format_region(out: &mut String, region: &ultty_protocol::control::RegionInfo, indent: usize) {
    use std::fmt::Write as _;
    let _ = write!(
        out,
        "{:indent$}#{} {}",
        "",
        region.id,
        region.content,
        indent = (region.depth + indent) * 2
    );
    match (region.role.as_str(), region.live.as_str()) {
        ("", _) => {}
        (role, "off") => {
            let _ = write!(out, " ({role})");
        }
        (role, live) => {
            let _ = write!(out, " ({role}, {live})");
        }
    }
    let _ = write!(
        out,
        " {},{} {}x{}",
        region.x, region.y, region.width, region.height,
    );
    if region.scroll_x != 0.0 || region.scroll_y != 0.0 {
        let _ = write!(out, " scroll {},{}", region.scroll_x, region.scroll_y);
    }
    for (key, value) in &region.metadata {
        let _ = write!(out, " {key}={value}");
    }
    if let Some(label) = region
        .label
        .as_deref()
        .filter(|label| region.text.as_deref() != Some(*label))
    {
        let _ = write!(out, " label={label:?}");
    }
    if let Some(text) = region.text.as_deref().filter(|text| !text.is_empty()) {
        let first_line = text.lines().next().unwrap_or("");
        let mut preview: String = first_line.chars().take(REGION_TEXT_PREVIEW).collect();
        if preview.len() < text.len() {
            preview.push_str("...");
        }
        let _ = write!(out, " {preview:?}");
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    fn test_socket_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ultty-control-server-{}-{}-{}.sock",
            name,
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ))
    }

    fn test_endpoint(name: &str) -> ControlEndpoint {
        let socket = test_socket_path(name);
        ControlEndpoint {
            token: socket.with_extension("token"),
            socket,
        }
    }

    fn test_server(name: &str) -> ControlServer {
        ControlServer::new_at(test_endpoint(name)).unwrap()
    }

    #[test]
    fn socket_is_owner_only() {
        let server = test_server("mode");
        let mode = fs::metadata(server.socket_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_client_that_never_asks_is_dropped_and_the_count_is_capped() {
        let mut server = test_server("silent");
        let held: Vec<_> = (0..=MAX_CLIENTS)
            .map(|_| {
                let client = UnixStream::connect(server.socket_path()).unwrap();
                server.poll(Some(Duration::ZERO)).unwrap();
                client
            })
            .collect();
        assert_eq!(server.clients.len(), MAX_CLIENTS);

        let now = Instant::now();
        server.prune_silent_clients(now);
        assert_eq!(server.clients.len(), MAX_CLIENTS);
        server.prune_silent_clients(now + REQUEST_TIMEOUT);
        assert!(server.clients.is_empty());
        drop(held);
    }

    #[test]
    fn two_instances_listen_side_by_side_and_clean_up_only_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let first = ControlServer::new_at(ControlEndpoint::for_pid(dir.path(), 1)).unwrap();
        let second = ControlServer::new_at(ControlEndpoint::for_pid(dir.path(), 2)).unwrap();
        fs::write(first.token_path(), "a").unwrap();
        fs::write(second.token_path(), "b").unwrap();

        let (second_socket, second_token) = (
            second.socket_path().to_path_buf(),
            second.token_path().to_path_buf(),
        );
        drop(second);
        assert!(!second_socket.exists() && !second_token.exists());

        assert!(UnixStream::connect(first.socket_path()).is_ok());
        assert!(first.token_path().exists());
    }

    #[test]
    fn startup_sweeps_stale_control_sockets_and_tokens_and_preserves_live_ones() {
        let dir = tempfile::tempdir().unwrap();
        let reaped = || {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            child.wait().unwrap();
            child.id()
        };
        let dead_pair = ControlEndpoint::for_pid(dir.path(), reaped());
        drop(UnixListener::bind(&dead_pair.socket).unwrap());
        fs::write(&dead_pair.token, "dead-pair").unwrap();

        let dead_token_only = ControlEndpoint::for_pid(dir.path(), reaped());
        fs::write(&dead_token_only.token, "orphan-token").unwrap();

        let dead_socket_only = ControlEndpoint::for_pid(dir.path(), reaped());
        drop(UnixListener::bind(&dead_socket_only.socket).unwrap());

        let live = ControlEndpoint::for_pid(dir.path(), 1);
        let _live_listener = UnixListener::bind(&live.socket).unwrap();
        fs::write(&live.token, "live-token").unwrap();

        let shared_token = dir.path().join("ultty-auth.token");
        fs::write(&shared_token, "shared").unwrap();

        let own = ControlEndpoint::for_pid(dir.path(), std::process::id());
        fs::write(&own.token, "own-token").unwrap();

        let server = ControlServer::new_in(dir.path()).unwrap();

        assert!(!dead_pair.socket.exists());
        assert!(!dead_pair.token.exists());
        assert!(!dead_token_only.token.exists());
        assert!(!dead_socket_only.socket.exists());
        assert!(live.socket.exists());
        assert!(live.token.exists());
        assert!(shared_token.exists());
        assert!(own.token.exists());
        assert!(server.socket_path().exists());

        let socket_path = server.socket_path().to_path_buf();
        let token_path = server.token_path().to_path_buf();
        drop(server);
        assert!(!socket_path.exists());
        assert!(!token_path.exists());
    }

    #[test]
    fn readiness_fds_include_listener_and_clients() {
        let mut server = test_server("readiness");
        let listener_fd = server.listener.as_raw_fd();
        assert_eq!(server.readiness_fds(), vec![listener_fd]);

        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        writeln!(client, "ping").unwrap();
        server.poll(Some(Duration::from_millis(100))).unwrap();

        let fds = server.readiness_fds();
        assert!(fds.contains(&listener_fd));
        assert_eq!(fds.len(), 2);
    }

    fn poll_until_pending(server: &mut ControlServer) -> Vec<(usize, ControlRequest)> {
        let deadline = Instant::now() + Duration::from_secs(1);

        loop {
            server.poll(Some(Duration::from_millis(10))).unwrap();
            let pending = server.take_pending_requests();
            if !pending.is_empty() {
                return pending;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pending control request"
            );
        }
    }

    #[test]
    fn hex_decode_valid() {
        assert_eq!(hex_decode("1b5b41"), Some(vec![0x1b, 0x5b, 0x41]));
        assert_eq!(hex_decode("00ff"), Some(vec![0x00, 0xff]));
        assert_eq!(hex_decode(""), Some(vec![]));
    }

    #[test]
    fn hex_decode_invalid() {
        assert_eq!(hex_decode("1b5"), None); // odd length
        assert_eq!(hex_decode("zz"), None); // invalid hex
    }

    #[test]
    fn parse_ping() {
        assert_eq!(parse_request_only(b"ping"), Some(ControlRequest::Ping));
        assert_eq!(
            parse_request_only(b"panes"),
            Some(ControlRequest::ListPanes)
        );
    }

    #[test]
    fn parse_version() {
        assert_eq!(
            parse_request_only(b"version"),
            Some(ControlRequest::Version)
        );
    }

    #[test]
    fn parse_send_text() {
        assert_eq!(
            parse_request_only(b"send-text hello world"),
            Some(ControlRequest::SendText {
                text: "hello world".to_string(),
                target: None,
                through_multiplexer: false,
            })
        );
    }

    #[test]
    fn parse_send_raw() {
        assert_eq!(
            parse_request_only(b"send-raw 1b5b41"),
            Some(ControlRequest::SendRaw {
                data: vec![0x1b, 0x5b, 0x41],
                target: None,
                through_multiplexer: false,
            })
        );
    }

    #[test]
    fn parse_resize() {
        assert_eq!(
            parse_request_only(b"resize 1920 1080"),
            Some(ControlRequest::Resize {
                width: 1920,
                height: 1080,
                window: None,
                pane: None,
            })
        );
    }

    #[test]
    fn parse_window_text_commands() {
        assert_eq!(
            parse_request_only(b"windows"),
            Some(ControlRequest::ListWindows)
        );
        assert_eq!(
            parse_request_only(b"new-window htop -d 5"),
            Some(ControlRequest::NewWindow {
                title: None,
                command: Some("htop".to_string()),
                args: vec!["-d".to_string(), "5".to_string()],
                working_dir: None,
            })
        );
        assert_eq!(
            parse_request_only(b"close-window 2"),
            Some(ControlRequest::CloseWindow { window: 2 })
        );
        assert_eq!(parse_request_only(b"close-window"), None);
        assert_eq!(
            parse_request_only(b"move-tab 2 --window 1"),
            Some(ControlRequest::MoveTab {
                tab: 1,
                window: Some(1),
                new_window: false,
            })
        );
        assert_eq!(
            parse_request_only(b"move-tab 2 --new-window"),
            Some(ControlRequest::MoveTab {
                tab: 1,
                window: None,
                new_window: true,
            })
        );
        assert_eq!(parse_request_only(b"move-tab 0 --new-window"), None);
        assert_eq!(parse_request_only(b"move-tab 2"), None);
        assert_eq!(
            parse_request_only(b"toggle-quick"),
            Some(ControlRequest::ToggleQuick {
                activation_token: None,
            })
        );
        assert_eq!(
            parse_request_only(b"show-quick"),
            Some(ControlRequest::ShowQuick {
                activation_token: None,
            })
        );
        assert_eq!(
            parse_request_only(b"hide-quick"),
            Some(ControlRequest::HideQuick)
        );
        assert_eq!(parse_request_only(b"toggle-quick extra"), None);
    }

    #[test]
    fn parse_unknown_returns_none() {
        assert_eq!(parse_request_only(b"nonexistent-command"), None);
    }

    #[test]
    fn parse_token_prefix_wraps_request_in_with_token() {
        let parsed = parse_request(b"token abc123 send-text hello world").unwrap();

        assert_eq!(
            parsed.request,
            ControlRequest::WithToken {
                token: "abc123".to_string(),
                request: Box::new(ControlRequest::SendText {
                    text: "hello world".to_string(),
                    target: None,
                    through_multiplexer: false,
                }),
            }
        );
        assert_eq!(parsed.output_format, OutputFormat::Text);
    }

    #[test]
    fn parse_token_prefix_tolerates_extra_whitespace() {
        assert_eq!(
            parse_request_only(b"  token   0F  ping \n"),
            Some(ControlRequest::WithToken {
                token: "0F".to_string(),
                request: Box::new(ControlRequest::Ping),
            })
        );
    }

    #[test]
    fn parse_token_prefix_rejects_malformed_prefixes() {
        // No token, no command.
        assert_eq!(parse_request_only(b"token"), None);
        // Token without a command.
        assert_eq!(parse_request_only(b"token abc123"), None);
        // Token is not hex.
        assert_eq!(parse_request_only(b"token xyz ping"), None);
        // Command after the prefix is unknown.
        assert_eq!(parse_request_only(b"token abc123 nonexistent"), None);
        // Prefix cannot nest.
        assert_eq!(parse_request_only(b"token abc123 token abc123 ping"), None);
        // "token" must be its own word.
        assert_eq!(parse_request_only(b"tokenabc123 ping"), None);
    }

    #[test]
    fn parse_wait_for_with_timeout() {
        assert_eq!(
            parse_request_only(b"wait-for $ --timeout 5000"),
            Some(ControlRequest::WaitFor {
                pattern: "$".to_string(),
                regex: false,
                timeout_ms: 5000,
                until: Default::default(),
                target: None,
            })
        );
    }

    #[test]
    fn parse_search() {
        assert_eq!(
            parse_request_only(b"search error log"),
            Some(ControlRequest::Search {
                pattern: "error log".to_string(),
                regex: false,
                case_sensitive: false,
                include_scrollback: true,
                target: None,
            })
        );
    }

    #[test]
    fn parse_tab_commands_use_display_indices() {
        assert_eq!(
            parse_request_only(b"switch-tab 2"),
            Some(ControlRequest::SwitchTab { index: 1 })
        );
        assert_eq!(
            parse_request_only(b"close-tab 2"),
            Some(ControlRequest::CloseTab { index: Some(1) })
        );
        assert_eq!(
            parse_request_only(b"close-tab"),
            Some(ControlRequest::CloseTab { index: None })
        );
        assert_eq!(parse_request_only(b"switch-tab 0"), None);
    }

    #[test]
    fn parse_send_key() {
        let req = parse_request_only(b"send-key enter");
        assert!(req.is_some());
        if let Some(ControlRequest::SendKey { key, .. }) = req {
            assert_eq!(key, ultty_protocol::Key::Enter);
        }
    }

    #[test]
    fn parse_json_envelope_sets_output_format() {
        let json = serde_json::to_vec(&ControlEnvelope {
            output_format: OutputFormat::Json,
            request: ControlRequest::Ping,
        })
        .unwrap();

        let parsed = parse_request(&json).unwrap();

        assert_eq!(parsed.request, ControlRequest::Ping);
        assert_eq!(parsed.output_format, OutputFormat::Json);
    }

    #[test]
    fn format_pong_text() {
        let response = ControlResponse::Data(ControlData::Pong);
        assert_eq!(format_response(&response, OutputFormat::Text), "PONG\n");
    }

    #[test]
    fn format_panes_text_marks_focus_and_prefers_the_foreground_process() {
        use ultty_protocol::control::PaneInfo;
        let pane = |id, focused, title: &str, foreground: Option<&str>| PaneInfo {
            id,
            tab_index: 0,
            window: 0,
            active: focused,
            focused,
            title: title.to_string(),
            foreground: foreground.map(str::to_string),
            pid: None,
            cwd: None,
            cols: 40,
            rows: 24,
            status: None,
        };
        let response = ControlResponse::Data(ControlData::Panes {
            panes: vec![
                pane(3, true, "~/src", Some("vim")),
                PaneInfo {
                    status: Some(ultty_protocol::control::PaneStatus {
                        state: ultty_protocol::control::PaneState::Working,
                        label: "make".to_string(),
                        progress: Some(0.25),
                        attention: false,
                    }),
                    ..pane(5, false, "build log", None)
                },
                PaneInfo {
                    cwd: Some("/srv".to_string()),
                    ..pane(8, false, "", None)
                },
            ],
        });
        assert_eq!(
            format_response(&response, OutputFormat::Text),
            "*3 tab:1 40x24 vim\n 5 tab:1 40x24 build log [working: make 25%]\n 8 tab:1 40x24 /srv\n"
        );
    }

    #[test]
    fn format_regions_text_indents_by_depth_and_previews_text() {
        use ultty_protocol::control::{NativeScene, RegionInfo, SurfaceInfo};
        let region = |id, parent, depth, content: &str, text: Option<&str>| RegionInfo {
            role: content.to_string(),
            label: None,
            live: "off".to_string(),
            id,
            parent,
            depth,
            x: 0.0,
            y: id as f32,
            width: 80.0,
            height: 1.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            content: content.to_string(),
            text: text.map(str::to_string),
            metadata: Default::default(),
        };
        let mut log = region(2, Some(0), 1, "text", Some(&"x".repeat(70)));
        log.scroll_y = 3.0;
        log.metadata.insert("id".to_string(), "log".to_string());
        log.role = "log".to_string();
        log.live = "polite".to_string();
        log.label = Some("Build log".to_string());
        let mut root = region(0, None, 0, "none", None);
        root.role = "group".to_string();
        let mut title = region(1, Some(0), 1, "text", Some("Build"));
        title.label = Some("Build".to_string());
        let mut card = region(7, None, 0, "none", None);
        card.role = "group".to_string();
        let scenes = vec![NativeScene {
            session: 4,
            shown_generation: 0,
            in_band: true,
            focused: Some(3),
            regions: vec![
                root,
                title,
                log,
                region(3, Some(0), 1, "input", Some("ls\nmore")),
            ],
            surfaces: vec![SurfaceInfo {
                id: 7,
                rows: 2,
                state: "unplaced".to_string(),
                anchor_line: None,
                regions: vec![card, region(8, Some(7), 1, "text", Some("cargo test"))],
            }],
        }];
        assert_eq!(
            format_response(
                &ControlResponse::Data(ControlData::Regions { scenes }),
                OutputFormat::Text
            ),
            format!(
                "session 4 (in-band), focus #3\n\
                 #0 none (group) 0,0 80x1\n\
                 \x20 #1 text (text) 0,1 80x1 \"Build\"\n\
                 \x20 #2 text (log, polite) 0,2 80x1 scroll 0,3 id=log label=\"Build log\" \"{}...\"\n\
                 \x20 #3 input (input) 0,3 80x1 \"ls...\"\n\
                 surface #7 (2 rows, unplaced)\n\
                 \x20 #7 none (group) 0,7 80x1\n\
                 \x20   #8 text (text) 0,8 80x1 \"cargo test\"\n",
                "x".repeat(60)
            )
        );
        assert_eq!(
            format_response(
                &ControlResponse::Data(ControlData::Regions { scenes: vec![] }),
                OutputFormat::Text
            ),
            "(no native app in this tab)\n"
        );
    }

    #[test]
    fn format_last_command_text_shows_how_it_ended() {
        let last = |output: &str, exit_code, running, output_available| {
            format_response(
                &ControlResponse::Data(ControlData::LastCommand {
                    command: "make test".to_string(),
                    output: output.to_string(),
                    exit_code,
                    running,
                    output_available,
                }),
                OutputFormat::Text,
            )
        };
        assert_eq!(
            last("1 failed", Some(2), false, true),
            "$ make test\n1 failed\n[exit 2]\n"
        );
        assert_eq!(last("", None, true, true), "$ make test\n[running]\n");
        assert_eq!(
            last("", Some(0), false, false),
            "$ make test\n(output no longer on screen or in scrollback)\n[exit 0]\n"
        );
    }

    #[test]
    fn format_error_text() {
        let response = ControlResponse::Error {
            code: 404,
            message: "not found".to_string(),
        };
        assert_eq!(
            format_response(&response, OutputFormat::Text),
            "ERROR 404: not found\n"
        );
    }

    #[test]
    fn format_json_output() {
        let response = ControlResponse::Data(ControlData::Pong);
        let json = format_response(&response, OutputFormat::Json);
        assert!(json.contains("Pong") || json.contains("pong"));
    }

    /// A push at the source limit always fits the request cap, even when
    /// every byte of it is a control character JSON escapes six-fold, so a
    /// user meets the source limit and never the request cap.
    #[test]
    fn a_largest_override_push_fits_under_the_request_cap() {
        use ultty_protocol::{OverrideFormat, MAX_OVERRIDE_SOURCE_LEN};
        let envelope = ControlEnvelope {
            output_format: OutputFormat::Json,
            request: ControlRequest::WithToken {
                token: "f".repeat(64),
                request: Box::new(ControlRequest::PushOverride {
                    format: OverrideFormat::Luau,
                    source: "\u{1}".repeat(MAX_OVERRIDE_SOURCE_LEN),
                    target: Some(u64::MAX),
                }),
            },
        };
        let json = serde_json::to_vec(&envelope).unwrap();
        assert!(
            json.len() <= MAX_REQUEST_BYTES,
            "{} bytes of request for {MAX_OVERRIDE_SOURCE_LEN} of source",
            json.len()
        );
        let parsed = parse_request(&json).expect("the request parses");
        assert!(matches!(parsed.request, ControlRequest::WithToken { .. }));
    }

    #[test]
    fn send_response_removes_one_shot_client() {
        let mut server = test_server("remove-client");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();

        client.write_all(b"ping").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let pending = poll_until_pending(&mut server);
        assert_eq!(pending.len(), 1);
        let (client_key, request) = pending[0].clone();
        assert_eq!(request, ControlRequest::Ping);
        assert!(server.clients.contains_key(&client_key));

        server.send_response(client_key, &ControlResponse::Data(ControlData::Pong));

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();

        assert_eq!(response, "PONG\n");
        assert!(!server.clients.contains_key(&client_key));
    }

    #[test]
    fn test_deferred_disconnect_sweep_preserves_half_closed_response_reader() {
        let mut server = test_server("defer-close");
        let mut closed = UnixStream::connect(server.socket_path()).unwrap();
        closed.write_all(b"ping\n").unwrap();
        let pending = poll_until_pending(&mut server);
        let closed_key = pending[0].0;
        let mut half_closed = UnixStream::connect(server.socket_path()).unwrap();
        half_closed.write_all(b"ping").unwrap();
        half_closed.shutdown(std::net::Shutdown::Write).unwrap();
        let pending = poll_until_pending(&mut server);
        let half_closed_key = pending[0].0;
        drop(closed);
        server.poll(Some(Duration::ZERO)).unwrap();
        assert!(!server.has_client(closed_key));
        assert!(server.has_client(half_closed_key));
        server.send_response(half_closed_key, &ControlResponse::Data(ControlData::Pong));
        let mut response = String::new();
        half_closed.read_to_string(&mut response).unwrap();
        assert_eq!(response, "PONG\n");
    }

    #[test]
    fn deferred_answer_survives_client_half_close() {
        let mut server = test_server("half-close");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();

        client.write_all(b"wait-for DONE").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let pending = poll_until_pending(&mut server);
        let (client_key, _) = pending[0].clone();

        // Polling past the client's EOF, as the UI loop does while a
        // wait-for is pending, must keep the client.
        for _ in 0..5 {
            server.poll(Some(Duration::from_millis(10))).unwrap();
        }
        assert!(server.clients.contains_key(&client_key));
        assert_eq!(server.readiness_fds(), vec![server.listener.as_raw_fd()]);

        server.send_response(
            client_key,
            &ControlResponse::Data(ControlData::WaitMatched { line: 0, col: 0 }),
        );

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert_eq!(response, "MATCHED at 1:1\n");
        assert!(server.clients.is_empty());
    }

    #[test]
    fn a_client_that_closes_right_after_writing_is_still_heard() {
        // Fire-and-forget scripts (`nc -q0`, a send and close) hang up as
        // soon as the request is written. The hang-up makes the socket
        // report writable too; the request must still be read and run.
        let mut server = test_server("write-and-close");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client.write_all(b"send-text hi\n").unwrap();
        drop(client);

        let pending = poll_until_pending(&mut server);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].1,
            ControlRequest::SendText {
                text: "hi".to_string(),
                target: None,
                through_multiplexer: false,
            }
        );
    }

    #[test]
    fn repeated_one_shot_clients_do_not_accumulate() {
        let mut server = test_server("repeated-clients");

        for _ in 0..3 {
            let mut client = UnixStream::connect(server.socket_path()).unwrap();
            client.write_all(b"ping").unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();

            let pending = poll_until_pending(&mut server);
            assert_eq!(pending.len(), 1);
            let (client_key, request) = pending[0].clone();
            assert_eq!(request, ControlRequest::Ping);

            server.send_response(client_key, &ControlResponse::Data(ControlData::Pong));

            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert_eq!(response, "PONG\n");
            assert!(server.clients.is_empty());
        }
    }

    /// Poll the server until `client` finishes reading in its own thread.
    fn read_reply_while_polling(server: &mut ControlServer, mut client: UnixStream) -> String {
        let reader = std::thread::spawn(move || {
            let mut reply = String::new();
            client.read_to_string(&mut reply).map(|_| reply)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() {
            assert!(Instant::now() < deadline, "timed out waiting for reply");
            server.poll(Some(Duration::from_millis(10))).unwrap();
        }
        reader.join().unwrap().unwrap()
    }

    fn json_request(request: ControlRequest) -> Vec<u8> {
        serde_json::to_vec(&ControlEnvelope {
            output_format: OutputFormat::Json,
            request,
        })
        .unwrap()
    }

    /// Connect, send `subscribe` for `target` without closing the write
    /// side, and start the subscription the way the app does.
    fn subscribe(server: &mut ControlServer, target: Option<u64>) -> BufReader<UnixStream> {
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = json_request(ControlRequest::Subscribe { target });
        request.push(b'\n');
        client.write_all(&request).unwrap();
        let pending = poll_until_pending(server);
        assert_eq!(pending[0].1, ControlRequest::Subscribe { target });
        server.start_subscription(pending[0].0, target);
        BufReader::new(client)
    }

    fn next_line(reader: &mut BufReader<UnixStream>) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    fn subscribe_v2(
        server: &mut ControlServer,
        cursor: Option<EventCursor>,
        target: Option<u64>,
    ) -> BufReader<UnixStream> {
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = json_request(ControlRequest::SubscribeV2 {
            cursor: cursor.clone(),
            target,
        });
        bytes.push(b'\n');
        client.write_all(&bytes).unwrap();
        let pending = poll_until_pending(server);
        server.start_subscription_v2(pending[0].0, target, cursor, Vec::new());
        BufReader::new(client)
    }

    fn response_line(reader: &mut BufReader<UnixStream>) -> ControlResponse {
        serde_json::from_str(&next_line(reader)).unwrap()
    }

    #[test]
    fn test_v2_refusals_are_json_even_when_text_is_requested() {
        let mut server = test_server("v2-text-refusal");
        let mut stale = server.cursor();
        stale.owner.epoch = "old".into();
        let request = ControlRequest::WithToken {
            token: "invalid".into(),
            request: Box::new(ControlRequest::SubscribeV2 {
                cursor: Some(stale.clone()),
                target: None,
            }),
        };
        let encoded = serde_json::to_vec(&ControlEnvelope {
            output_format: OutputFormat::Text,
            request,
        })
        .unwrap();
        assert_eq!(
            parse_request(&encoded).unwrap().output_format,
            OutputFormat::Json
        );
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&encoded).unwrap();
        client.write_all(b"\n").unwrap();
        let pending = poll_until_pending(&mut server);
        server.send_response(
            pending[0].0,
            &ControlResponse::Error {
                code: 403,
                message: "invalid token".into(),
            },
        );
        assert!(matches!(
            response_line(&mut BufReader::new(client)),
            ControlResponse::Error { code: 403, .. }
        ));
        let mut stream = subscribe_v2(&mut server, Some(stale), None);
        assert!(matches!(
            response_line(&mut stream),
            ControlResponse::Data(ControlData::ResyncRequired {
                reason: ResyncReason::OwnerChanged,
                ..
            })
        ));
    }

    #[test]
    fn test_v2_snapshot_registration_and_disconnected_replay() {
        let mut server = test_server("v2-replay");
        let mut stream = subscribe_v2(&mut server, None, Some(7));
        let ControlResponse::Data(ControlData::SubscribedV2 {
            cursor,
            snapshot,
            replayed,
        }) = response_line(&mut stream)
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot, Some(Vec::new()));
        assert_eq!(replayed, 0);
        drop(stream);
        server.publish(&ControlEvent::Bell {
            pane: 1,
            window: None,
        });
        server.publish(&ControlEvent::ProgramStatusChanged {
            pane: 7,
            generation: 2,
            reason: ultty_protocol::control::StatusChangeReason::Report,
            window: None,
        });
        let mut resumed = subscribe_v2(&mut server, Some(cursor), Some(7));
        assert!(matches!(
            response_line(&mut resumed),
            ControlResponse::Data(ControlData::SubscribedV2 {
                snapshot: None,
                replayed: 1,
                ..
            })
        ));
        let record: ControlEventRecord = serde_json::from_str(&next_line(&mut resumed)).unwrap();
        assert_eq!(record.cursor.sequence, 2);
        assert!(matches!(
            record.event,
            ControlEvent::ProgramStatusChanged { pane: 7, .. }
        ));
        server.publish(&ControlEvent::Bell {
            pane: 7,
            window: None,
        });
        let record: ControlEventRecord = serde_json::from_str(&next_line(&mut resumed)).unwrap();
        assert_eq!(record.cursor.sequence, 3);
    }

    #[test]
    fn test_v2_refuses_stale_owner_expired_and_future_cursors() {
        let mut server = test_server("v2-resync");
        let mut stale = server.cursor();
        stale.owner.epoch = "old-owner".into();
        let mut stream = subscribe_v2(&mut server, Some(stale), None);
        assert!(matches!(
            response_line(&mut stream),
            ControlResponse::Data(ControlData::ResyncRequired {
                reason: ResyncReason::OwnerChanged,
                ..
            })
        ));
        let mut future = server.cursor();
        future.sequence = 1;
        let mut stream = subscribe_v2(&mut server, Some(future), None);
        assert!(matches!(
            response_line(&mut stream),
            ControlResponse::Data(ControlData::ResyncRequired {
                reason: ResyncReason::FutureCursor,
                ..
            })
        ));
        let expired = server.cursor();
        for _ in 0..=MAX_EVENT_HISTORY {
            server.publish(&ControlEvent::Bell {
                pane: 1,
                window: None,
            });
        }
        assert_eq!(server.history.len(), MAX_EVENT_HISTORY);
        assert!(server.history_bytes <= MAX_EVENT_HISTORY_BYTES);
        let mut stream = subscribe_v2(&mut server, Some(expired), None);
        assert!(matches!(
            response_line(&mut stream),
            ControlResponse::Data(ControlData::ResyncRequired {
                reason: ResyncReason::HistoryExpired,
                ..
            })
        ));
    }

    #[test]
    fn test_legacy_subscribe_keeps_its_original_event_family() {
        let mut server = test_server("legacy-status");
        let mut stream = subscribe(&mut server, None);
        response_line(&mut stream);
        server.publish(&ControlEvent::ProgramStatusChanged {
            pane: 7,
            generation: 1,
            reason: ultty_protocol::control::StatusChangeReason::Report,
            window: None,
        });
        server.publish(&ControlEvent::Bell {
            pane: 7,
            window: None,
        });
        assert_eq!(next_line(&mut stream), "{\"event\":\"bell\",\"pane\":7}\n");
    }

    #[test]
    fn test_describe_owner_epoch_changes_across_lifetimes() {
        let server = test_server("owner-lifetime");
        let before = server.owner().clone();
        assert_eq!(before.epoch.len(), 64);
        drop(server);
        let server = test_server("owner-lifetime");
        assert_eq!(before.pid, server.owner().pid);
        assert_ne!(before.epoch, server.owner().epoch);
        let ControlResponse::Data(ControlData::Description {
            schema_version,
            supported_operations,
            ..
        }) = server.description()
        else {
            panic!("expected Description");
        };
        assert_eq!(schema_version, 2);
        for op in [
            "list_windows",
            "new_window",
            "close_window",
            "move_tab",
            "images",
        ] {
            assert!(
                supported_operations.iter().any(|item| item == op),
                "missing operation {op}"
            );
        }
    }

    #[test]
    fn subscriber_gets_an_ack_then_one_event_per_line() {
        let mut server = test_server("subscribe-events");
        let mut events = subscribe(&mut server, None);
        assert!(server.has_subscribers());
        assert_eq!(
            next_line(&mut events),
            format_response(
                &ControlResponse::Data(ControlData::Subscribed),
                OutputFormat::Json
            )
        );

        server.publish(&ControlEvent::Bell {
            pane: 2,
            window: None,
        });
        server.publish(&ControlEvent::CommandFinished {
            pane: 5,
            exit_code: Some(0),
            window: None,
        });
        server.publish(&ControlEvent::WindowOpened { window: 1 });
        server.publish(&ControlEvent::WindowClosed { window: 1 });
        assert_eq!(next_line(&mut events), "{\"event\":\"bell\",\"pane\":2}\n");
        assert_eq!(
            next_line(&mut events),
            "{\"event\":\"command_finished\",\"pane\":5,\"exit_code\":0}\n"
        );
        assert_eq!(
            next_line(&mut events),
            "{\"event\":\"window_opened\",\"window\":1}\n"
        );
        assert_eq!(
            next_line(&mut events),
            "{\"event\":\"window_closed\",\"window\":1}\n"
        );
    }

    #[test]
    fn pane_subscriber_hears_only_its_pane() {
        let mut server = test_server("subscribe-pane");
        let mut events = subscribe(&mut server, Some(7));
        next_line(&mut events);

        server.publish(&ControlEvent::WindowOpened { window: 1 });
        server.publish(&ControlEvent::Bell {
            pane: 1,
            window: Some(0),
        });
        server.publish(&ControlEvent::Bell {
            pane: 7,
            window: None,
        });
        assert_eq!(next_line(&mut events), "{\"event\":\"bell\",\"pane\":7}\n");
    }

    #[test]
    fn closing_the_connection_ends_the_subscription() {
        let mut server = test_server("subscribe-close");
        let events = subscribe(&mut server, None);
        drop(events);

        let deadline = Instant::now() + Duration::from_secs(2);
        while server.has_subscribers() {
            assert!(Instant::now() < deadline, "subscriber was never dropped");
            server.poll(Some(Duration::from_millis(10))).unwrap();
        }
    }

    #[test]
    fn subscriber_that_stops_reading_is_disconnected_not_buffered_forever() {
        let mut server = test_server("subscribe-backlog");
        let _events = subscribe(&mut server, None);
        let event = ControlEvent::Notification {
            pane: 1,
            title: String::new(),
            body: "x".repeat(64 * 1024),
            window: None,
        };
        // The socket buffer takes some; the backlog limit takes the rest.
        for _ in 0..(4 * MAX_SUBSCRIBER_BACKLOG / (64 * 1024)) {
            server.publish(&event);
        }
        assert!(!server.has_subscribers());
    }

    #[test]
    fn subscriptions_beyond_the_limit_are_refused() {
        let mut server = test_server("subscribe-limit");
        let _open: Vec<_> = (0..MAX_SUBSCRIBERS)
            .map(|_| subscribe(&mut server, None))
            .collect();
        let mut refused = subscribe(&mut server, None);
        assert!(next_line(&mut refused).contains("\"code\":429"));
    }

    #[test]
    fn request_larger_than_one_read_is_answered() {
        let mut server = test_server("large-request");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        let text = "x".repeat(5000);

        client
            .write_all(&json_request(ControlRequest::SendText {
                text: text.clone(),
                target: None,
                through_multiplexer: false,
            }))
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let pending = poll_until_pending(&mut server);
        assert_eq!(
            pending[0].1,
            ControlRequest::SendText {
                text,
                target: None,
                through_multiplexer: false
            }
        );
        server.send_response(pending[0].0, &ControlResponse::Ok);
        assert_eq!(
            read_reply_while_polling(&mut server, client),
            format_response(&ControlResponse::Ok, OutputFormat::Json)
        );
    }

    #[test]
    fn request_split_across_writes_ends_at_newline() {
        let mut server = test_server("split-request");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();

        client.write_all(b"send-text hel").unwrap();
        for _ in 0..3 {
            server.poll(Some(Duration::from_millis(10))).unwrap();
        }
        assert!(server.take_pending_requests().is_empty());

        // No half-close: the newline ends the request.
        client.write_all(b"lo\n").unwrap();
        let pending = poll_until_pending(&mut server);
        assert_eq!(
            pending[0].1,
            ControlRequest::SendText {
                text: "hello".to_string(),
                target: None,
                through_multiplexer: false,
            }
        );
    }

    #[test]
    fn reply_larger_than_socket_buffer_arrives_intact() {
        let mut server = test_server("large-reply");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client.write_all(b"text --scrollback").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let pending = poll_until_pending(&mut server);

        let text: String = (0..9000)
            .map(|i| format!("line {i:05} of scrollback\n"))
            .collect();
        assert!(text.len() > 200 * 1024);
        server.send_response(pending[0].0, &ControlResponse::Text { text: text.clone() });

        assert_eq!(
            read_reply_while_polling(&mut server, client),
            format!("{text}\n")
        );
        assert!(server.clients.is_empty());
    }

    #[test]
    fn malformed_json_request_gets_json_error() {
        let mut server = test_server("malformed");
        let client = UnixStream::connect(server.socket_path()).unwrap();
        // What `ulttyctl opacity NaN` sends: NaN serialises as null.
        (&client)
            .write_all(
                br#"{"output_format":"json","request":{"type":"set_opacity","opacity":null}}"#,
            )
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let reply = read_reply_while_polling(&mut server, client);
        let response: ControlResponse = serde_json::from_str(reply.trim()).unwrap();
        assert!(
            matches!(response, ControlResponse::Error { code: 400, .. }),
            "{response:?}"
        );
        assert!(server.take_pending_requests().is_empty());
    }

    #[test]
    fn unknown_text_request_gets_text_error() {
        let mut server = test_server("unknown-text");
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client.write_all(b"frobnicate\n").unwrap();

        let reply = read_reply_while_polling(&mut server, client);
        assert!(reply.starts_with("ERROR 400:"), "{reply}");
    }

    #[test]
    fn oversized_request_gets_error_instead_of_growing() {
        let mut server = test_server("oversized");
        let client = UnixStream::connect(server.socket_path()).unwrap();
        let mut writer = client.try_clone().unwrap();
        let sender = std::thread::spawn(move || {
            // The server drains the whole request, so the write completes.
            writer
                .write_all(&vec![b'a'; MAX_REQUEST_BYTES + 2 * READ_CHUNK])
                .unwrap();
            writer.shutdown(std::net::Shutdown::Write).unwrap();
        });

        let reply = read_reply_while_polling(&mut server, client);
        sender.join().unwrap();
        assert!(reply.starts_with("ERROR 413:"), "{reply}");
        assert!(server.take_pending_requests().is_empty());
    }

    /// Collects everything a test subscriber writes.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Send `request` as one client and answer it the way the app does for
    /// a token-carrying request: authenticate, then pin its pane target in
    /// `manager` and accept, or refuse. Returns the reply and the accepted
    /// request as pinned.
    fn exchange_with_auth(
        server: &mut ControlServer,
        manager: &crate::terminal_manager::TerminalManager,
        request: &[u8],
    ) -> (String, Option<ControlRequest>) {
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client.write_all(request).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut accepted = None;
        for (key, mut request) in poll_until_pending(server) {
            let response = match &request {
                ControlRequest::WithToken { token, .. }
                    if server.authenticate(key, token).unwrap() =>
                {
                    match super::super::common::pin_control_target(
                        server,
                        key,
                        manager,
                        &mut request,
                    ) {
                        Ok(()) => {
                            accepted = Some(request);
                            ControlResponse::Data(ControlData::Pong)
                        }
                        Err(refusal) => refusal,
                    }
                }
                _ => ControlResponse::Error {
                    code: 403,
                    message: "Invalid token".into(),
                },
            };
            server.send_response(key, &response);
        }
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        (reply, accepted)
    }

    /// The pane target of a pinned `with_token` request.
    fn pinned_target(request: Option<ControlRequest>) -> Option<u64> {
        match request {
            Some(ControlRequest::WithToken { request, .. }) => match *request {
                ControlRequest::SendText { target, .. }
                | ControlRequest::GetText { target, .. } => target,
                other => panic!("unexpected request {other:?}"),
            },
            other => panic!("unexpected request {other:?}"),
        }
    }

    /// Run `body` with `subscriber` as this thread's default.
    ///
    /// While only one dispatcher exists, tracing caches a callsite's
    /// interest from whichever thread reaches it first; another test's
    /// thread, with no subscriber, would cache the audit callsites as
    /// disabled. A second live dispatcher makes tracing consult every
    /// dispatcher instead.
    fn with_test_subscriber<T>(
        subscriber: impl tracing::Subscriber + Send + Sync + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::subscriber::with_default(subscriber, body)
    }

    #[test]
    fn test_audit_trail_records_peer_auth_and_lengths_but_never_secrets() {
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let captured = captured.clone();
                move || captured.clone()
            })
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let mut manager = crate::terminal_manager::TerminalManager::new(80, 24).unwrap();
        let focused = manager.focused_terminal_id().unwrap().raw() as u64;
        let other = manager.split_horizontal().unwrap().unwrap().raw() as u64;
        assert_eq!(
            manager.focused_terminal_id().unwrap().raw() as u64,
            focused,
            "the split keeps focus where it was"
        );
        let token = with_test_subscriber(subscriber, || {
            let mut server = test_server("audit");
            let token = super::super::auth::write_auth_token(server.token_path()).unwrap();
            drop(UnixStream::connect(server.socket_path()).unwrap());
            server.poll(Some(Duration::from_millis(50))).unwrap();

            let (refused, _) = exchange_with_auth(
                &mut server,
                &manager,
                b"token deadbeef send-text secret-xyz-typed",
            );
            assert!(refused.starts_with("ERROR 403"), "{refused}");
            let typed = json_request(ControlRequest::WithToken {
                token: token.clone(),
                request: Box::new(ControlRequest::SendText {
                    text: "secret-xyz-typed".into(),
                    target: Some(other),
                    through_multiplexer: false,
                }),
            });
            let (accepted, pinned) = exchange_with_auth(&mut server, &manager, &typed);
            assert!(accepted.contains("pong"), "{accepted}");
            assert_eq!(pinned_target(pinned), Some(other));
            let untargeted = json_request(ControlRequest::WithToken {
                token: token.clone(),
                request: Box::new(ControlRequest::GetText {
                    include_scrollback: false,
                    scrollback_lines: None,
                    target: None,
                }),
            });
            let (_, pinned) = exchange_with_auth(&mut server, &manager, &untargeted);
            assert_eq!(
                pinned_target(pinned),
                Some(focused),
                "the handler gets the pane the audit trail recorded"
            );
            let run = json_request(ControlRequest::WithToken {
                token: token.clone(),
                request: Box::new(ControlRequest::RunCommand {
                    command: "export API_KEY=secret-xyz-command".into(),
                    args: Vec::new(),
                    target: None,
                    through_multiplexer: false,
                }),
            });
            let (refused, pinned) = exchange_with_auth(&mut server, &manager, &run);
            assert!(refused.contains("\"code\":16"), "{refused}");
            assert!(pinned.is_none(), "untargeted input is refused, not pinned");
            let ping = json_request(ControlRequest::WithToken {
                token: token.clone(),
                request: Box::new(ControlRequest::Ping),
            });
            exchange_with_auth(&mut server, &manager, &ping);
            token
        });
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();

        // SAFETY: `getuid` and `getgid` are thread-safe POSIX queries with no preconditions.
        let (uid, gid) = unsafe { (nix::libc::getuid(), nix::libc::getgid()) };
        let peer = format!(
            "peer_pid={} peer_uid={} peer_gid={} peer_exe={}",
            std::process::id(),
            uid,
            gid,
            std::env::current_exe().unwrap().display()
        );
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("ultty::audit"))
            .collect();
        let line_with = |needle: &str| {
            lines
                .iter()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("no audit line with {needle:?} in:\n{log}"))
                .to_string()
        };
        let connections: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("control connection conn="))
            .collect();
        assert_eq!(connections.len(), 5, "{log}");
        assert_eq!(
            connections
                .iter()
                .filter(|line| line.contains(" DEBUG "))
                .count(),
            1,
            "only the status query's connection is DEBUG:\n{log}"
        );
        assert!(
            line_with("kind=ping with_token=true").contains(" DEBUG "),
            "{log}"
        );
        assert!(
            line_with("control connection conn=").contains(&peer),
            "{log}"
        );
        assert!(
            line_with("closed without a request").contains(" DEBUG "),
            "{log}"
        );
        assert!(line_with("authentication failed reason=wrong_token").contains(" WARN "));
        assert!(line_with("refused code=403").contains(" WARN "));
        assert!(line_with("authentication succeeded").contains(" INFO "));
        let typed = line_with(&format!(
            "kind=send_text pane={other} bytes=16 with_token=true"
        ));
        assert!(
            typed.contains(" INFO ") && typed.contains("transport=local"),
            "{typed}"
        );
        assert!(line_with("kind=run_command bytes=33 with_token=true").contains(" INFO "));
        let explicit = line_with(&format!(
            "control target kind=send_text target=explicit pane={other} fg="
        ));
        assert!(explicit.contains(" INFO "), "{explicit}");
        let untargeted = line_with(&format!(
            "control target kind=get_text target=focused pane={focused} fg="
        ));
        assert!(untargeted.contains(" INFO "), "{untargeted}");
        assert!(
            !untargeted.contains("fg=-"),
            "the focused shell's name is recorded:\n{untargeted}"
        );
        let refused = line_with("control input refused reason=target_required kind=run_command");
        assert!(refused.contains(" WARN "), "{refused}");
        line_with("control request refused code=16");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("control target"))
                .count(),
            2,
            "no target line for the refused requests or the ping:\n{log}"
        );
        assert!(
            !log.contains("secret-xyz"),
            "a secret reached the log:\n{log}"
        );
        assert!(!log.contains(&token), "the token reached the log:\n{log}");
        assert!(
            !log.contains("deadbeef"),
            "a presented token reached the log:\n{log}"
        );
    }
}
