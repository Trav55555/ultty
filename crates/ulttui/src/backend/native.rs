//! Native protocol backend for Ultty terminal.

mod actions;
mod keep_in_view;
mod transport;

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use ultty_protocol::{
    AppMessage, ComputedRegionLayout, Content, FrameId, InputEvent, InputType, Key, Modifiers,
    PushedOverride, RegionId, SemanticActionKind, SemanticActionRequest, TerminalMessage,
    CAP_APPEND_CONTENT, CAP_INPUT_CURSOR, CAP_OVERRIDE_PUSH, CAP_REGION_METADATA, CAP_SEMANTICS,
    CAP_SEMANTIC_ACTIONS, CLIENT_DEFAULT_CAPABILITIES, EVENT_KEY, EVENT_MOUSE, EVENT_SCROLL,
    MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};

use crate::event::Event;
use crate::widgets::View;

use super::native_diff::{
    begin_frame_notes, optimize_frame_messages, record_native_key, take_frame_notes,
    FrameCapabilities, FrameNotes, RegionSnapshot, RetainedTree,
};
use transport::{FrameError, ReadOutcome};
use ultty_client::{detect, in_band};

/// The metadata key that carries a region's native key (its widget id),
/// which `ulttyctl regions` shows and tests select regions by.
pub const REGION_ID_METADATA_KEY: &str = "id";

fn effective_metadata(region: &RegionSnapshot) -> impl Iterator<Item = (&str, &str)> {
    region
        .metadata
        .iter()
        .filter(|(key, _)| key != REGION_ID_METADATA_KEY)
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .chain(
            region
                .key
                .as_deref()
                .map(|key| (REGION_ID_METADATA_KEY, key)),
        )
}

/// Name every region this frame creates that has a native key, so tools
/// reading the terminal's scene can find it. A retained region keeps its
/// key, so it is named once.
fn update_region_metadata(
    messages: &mut Vec<AppMessage>,
    previous: &RetainedTree,
    next: &RetainedTree,
) {
    let mut ids: Vec<_> = next.regions.keys().copied().collect();
    ids.sort_by_key(|id| id.0);
    for id in ids {
        let region = &next.regions[&id];
        let prev = previous.regions.get(&id);
        let unchanged =
            prev.is_some_and(|old| effective_metadata(old).eq(effective_metadata(region)));
        if unchanged {
            continue;
        }
        let has_next = effective_metadata(region).next().is_some();
        let has_prev = prev.is_some_and(|old| effective_metadata(old).next().is_some());
        if has_next || has_prev {
            let metadata = effective_metadata(region)
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            messages.push(AppMessage::SetRegionMetadata { id, metadata });
        }
    }
}

/// How long the terminal has to answer `ClientHello` with `SessionReady`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

/// What this backend asks the terminal for: the client defaults, plus
/// pushed overrides (ADR 0023 §9), which it answers through
/// [`NativeBackend::send_override_result`]. A client that does not answer
/// `SetOverride` must not ask for that bit.
pub const REQUESTED_CAPABILITIES: u32 =
    CLIENT_DEFAULT_CAPABILITIES | CAP_OVERRIDE_PUSH | CAP_SEMANTIC_ACTIONS;

pub struct NativeBackend {
    stream: Option<UnixStream>,
    /// The in-band link, when the app talks through its own terminal.
    /// Boxed: it holds terminal settings and buffers the socket path never
    /// uses.
    in_band: Option<Box<in_band::InBandTty>>,
    /// `init` should probe for in-band support instead of using the socket.
    prefer_in_band: bool,
    negotiated_capabilities: u32,
    session_id: u64,
    root_region: RegionId,
    viewport_width: u16,
    viewport_height: u16,
    read_buf: BytesMut,
    write_buf: BytesMut,
    next_frame_id: u32,
    region_layouts: HashMap<RegionId, ComputedRegionLayout>,
    /// How far down this backend has scrolled each region that holds a row
    /// to keep in view; a region not in it is at the top.
    kept_scroll: HashMap<RegionId, f32>,
    /// Regions the terminal retains from the last frame, with stable ids.
    retained: RetainedTree,
    /// The region last reported to the terminal as focused.
    reported_focus: Option<RegionId>,
    pending_events: VecDeque<Event>,
    /// Overrides the terminal pushed (ADR 0023 §9), for the runner to
    /// apply and answer.
    pending_overrides: VecDeque<OverridePush>,
    pending_actions: VecDeque<SemanticActionRequest>,
    action_targets: HashMap<RegionId, actions::ActionTarget>,
    presented_frame: Option<FrameId>,
}

/// A `SetOverride` from the terminal: the request to answer and what to
/// put in force (`None` clears the pushed override).
pub type OverridePush = (u32, Option<PushedOverride>);

impl NativeBackend {
    pub fn new() -> Self {
        Self {
            stream: None,
            in_band: None,
            prefer_in_band: false,
            negotiated_capabilities: 0,
            session_id: 0,
            root_region: RegionId::ROOT,
            viewport_width: 80,
            viewport_height: 24,
            read_buf: BytesMut::with_capacity(4096),
            write_buf: BytesMut::with_capacity(4096),
            next_frame_id: 1,
            region_layouts: HashMap::new(),
            kept_scroll: HashMap::new(),
            retained: RetainedTree::new(),
            reported_focus: None,
            pending_events: VecDeque::new(),
            pending_overrides: VecDeque::new(),
            pending_actions: VecDeque::new(),
            action_targets: HashMap::new(),
            presented_frame: None,
        }
    }

    /// A backend that talks in-band through the app's own terminal
    /// (ADR 0018). [`NativeBackend::init`] fails if the terminal does not
    /// answer the in-band probe.
    pub fn new_in_band() -> Self {
        Self {
            prefer_in_band: true,
            ..Self::new()
        }
    }

    pub fn init(&mut self) -> crate::Result<()> {
        if self.is_connected() {
            return Ok(());
        }
        if self.prefer_in_band {
            return self.init_in_band();
        }
        let socket_path = detect::socket_path()
            .ok_or(crate::Error::NativeUnavailable("ULTTY_SOCKET is not set"))?;

        self.connect_socket(UnixStream::connect(&socket_path)?)
    }

    /// Run the handshake over a connected socket and start the session.
    pub(crate) fn connect_socket(&mut self, stream: UnixStream) -> crate::Result<()> {
        self.pending_actions.clear();
        self.action_targets.clear();
        self.presented_frame = None;
        // Blocking writes. Reads only happen once poll(2) says the socket
        // is readable, so they never wait.
        stream.set_nonblocking(false)?;
        self.stream = Some(stream);

        self.send_client_hello()?;
        self.wait_for_session_ready()?;
        self.send_message(&AppMessage::Subscribe {
            id: self.root_region,
            events: EVENT_KEY | EVENT_MOUSE | EVENT_SCROLL,
        })?;

        self.pending_events.push_back(Event::Resize {
            width: self.viewport_width,
            height: self.viewport_height,
        });

        Ok(())
    }

    /// Probe for in-band support and, if the terminal has it, run the
    /// handshake over the app's own terminal.
    ///
    /// The probe asks the terminal's name and, only if it is Ultty, sends
    /// `ClientHello` followed by DA1 ([`in_band::probe`]). Inside tmux or
    /// screen the multiplexer answers for itself, so apps there fall back
    /// to ANSI, which is right: the outer terminal cannot know where the
    /// pane is.
    fn init_in_band(&mut self) -> crate::Result<()> {
        self.pending_actions.clear();
        self.action_targets.clear();
        self.presented_frame = None;
        let mut tty = in_band::InBandTty::open()?;
        let mut received = Vec::new();
        if !in_band::probe(
            &mut tty,
            &mut received,
            in_band::PROBE_TIMEOUT,
            REQUESTED_CAPABILITIES,
        )? {
            return Err(crate::Error::NativeUnavailable(
                "the terminal does not answer the in-band probe",
            ));
        }
        self.read_buf.extend_from_slice(&received);

        self.in_band = Some(Box::new(tty));
        self.wait_for_session_ready()?;
        self.send_message(&AppMessage::Subscribe {
            id: self.root_region,
            events: EVENT_KEY | EVENT_MOUSE | EVENT_SCROLL,
        })?;
        self.pending_events.push_back(Event::Resize {
            width: self.viewport_width,
            height: self.viewport_height,
        });
        tracing::info!("native mode over the in-band transport");
        Ok(())
    }

    /// Whether this backend talks in-band rather than over the socket.
    pub fn is_in_band(&self) -> bool {
        self.in_band.is_some()
    }

    /// Whether `init` will probe for in-band support rather than use the
    /// socket.
    pub fn prefers_in_band(&self) -> bool {
        self.prefer_in_band
    }

    /// Say goodbye and drop the link. A terminal that has already gone
    /// (it closed the socket, or the tty hung up) is not an error: there is
    /// nobody left to tell.
    pub fn shutdown(&mut self) -> crate::Result<()> {
        if !self.is_connected() {
            return Ok(());
        }
        let sent = self.send_message(&AppMessage::Disconnect);
        self.stream = None;
        self.in_band = None;
        match sent {
            Err(crate::Error::Io(err)) if terminal_gone(&err) => {
                tracing::debug!("the terminal left before the disconnect: {err}");
                Ok(())
            }
            other => other,
        }
    }

    /// Append text to an existing native region without rebuilding a full frame.
    pub fn append_content(
        &mut self,
        region_id: RegionId,
        text: impl Into<String>,
    ) -> crate::Result<()> {
        self.send_message(&AppMessage::AppendContent {
            id: region_id,
            text: text.into(),
        })
    }

    /// Send the changes between the last frame and `view`. A view that
    /// renders the same as the last frame sends nothing at all. The
    /// terminal's reply (its layout) is read when it arrives, through the
    /// event loop's wait; sending a frame never waits for it.
    pub fn render(&mut self, view: &impl View) -> crate::Result<()> {
        self.render_with_actions(view, |_, _| false, None)
    }

    pub(crate) fn render_with_actions(
        &mut self,
        view: &impl View,
        mut supports: impl FnMut(&str, SemanticActionKind) -> bool,
        root_widget: Option<(&str, bool)>,
    ) -> crate::Result<()> {
        let (frame_messages, notes) = self.collect_frame(view, root_widget)?;
        let (mut optimized_messages, next_tree) = optimize_frame_messages(
            &self.retained,
            frame_messages,
            &notes,
            FrameCapabilities {
                append_content: self.supports_capability(CAP_APPEND_CONTENT),
                semantics: self.supports_capability(CAP_SEMANTICS),
                input_cursor: self.supports_capability(CAP_INPUT_CURSOR),
            },
        );
        if self.supports_capability(CAP_REGION_METADATA) {
            update_region_metadata(&mut optimized_messages, &self.retained, &next_tree);
        }
        let kept_scroll =
            keep_in_view::offsets(&next_tree, &self.region_layouts, &self.kept_scroll);
        optimized_messages.extend(keep_in_view::scrolls(
            &next_tree,
            &self.kept_scroll,
            &kept_scroll,
        ));
        let supports_actions = self.supports_capability(CAP_SEMANTIC_ACTIONS)
            && self.supports_capability(CAP_REGION_METADATA);
        let next_targets = if supports_actions {
            actions::collect_targets(&next_tree, &mut supports)
        } else {
            HashMap::new()
        };
        if supports_actions {
            actions::declare_targets(
                &mut optimized_messages,
                &next_tree,
                &self.action_targets,
                &next_targets,
            );
        }
        if !optimized_messages.is_empty() {
            let frame_id = FrameId(self.next_frame_id);
            let next_frame_id =
                self.next_frame_id
                    .checked_add(1)
                    .ok_or(crate::Error::NativeUnavailable(
                        "native frame identity exhausted",
                    ))?;
            self.send_frame(frame_id, &optimized_messages)?;
            self.next_frame_id = next_frame_id;
            self.presented_frame = Some(frame_id);
        }

        self.region_layouts
            .retain(|id, _| next_tree.regions.contains_key(id));
        self.kept_scroll = kept_scroll;
        self.retained = next_tree;
        self.action_targets = next_targets;
        Ok(())
    }

    /// Tell the terminal which region has focus. Semantic sessions resolve
    /// the exact widget identity; older sessions use its native key.
    /// Only for the terminal's view of the app (`ulttyctl
    /// regions`); key routing in the app does not depend on it. Sends
    /// nothing while the focused region is unchanged.
    pub fn report_focus(&mut self, widget_id: Option<&str>) -> crate::Result<()> {
        if !self.is_connected() {
            return Ok(());
        }
        let region = if self.supports_capability(CAP_SEMANTIC_ACTIONS) {
            widget_id.and_then(|widget_id| {
                self.action_targets.iter().find_map(|(id, target)| {
                    (target.widget_id == widget_id
                        && target.actions.contains(&SemanticActionKind::Focus))
                    .then_some(*id)
                })
            })
        } else {
            widget_id.and_then(|key| self.retained.region_with_key(key))
        };
        if region == self.reported_focus {
            return Ok(());
        }
        self.reported_focus = region;
        match region {
            Some(id) => self.send_message(&AppMessage::Focus { id }),
            None => self.send_message(&AppMessage::Blur),
        }
    }

    /// Walk the view tree into provisional-id messages, noting the native
    /// key of every region created along the way.
    fn collect_frame(
        &self,
        view: &impl View,
        root_widget: Option<(&str, bool)>,
    ) -> crate::Result<(Vec<AppMessage>, FrameNotes)> {
        begin_frame_notes();
        let walked = self.render_view_tree(view);
        let mut notes = take_frame_notes();
        if let Some((id, focusable)) = root_widget {
            notes.widgets.insert(
                RegionId(1),
                super::native_diff::WidgetIdentity {
                    id: id.to_owned(),
                    focusable,
                },
            );
        }
        walked.map(|messages| (messages, notes))
    }

    fn render_view_tree(&self, view: &impl View) -> crate::Result<Vec<AppMessage>> {
        let mut messages = Vec::new();
        let mut next_id = 1u32;
        let region_id = RegionId::new(next_id);
        next_id += 1;

        // Root view fills the entire viewport — use absolute cells since
        // the ROOT parent region has height:auto and percentage heights
        // cannot resolve against an auto-height parent.
        let mut constraints = view.constraints();
        constraints.width = ultty_protocol::Dimension::Cells(self.viewport_width as f32);
        constraints.height = ultty_protocol::Dimension::Cells(self.viewport_height as f32);
        // Opaque background so native app covers the PTY terminal content
        let mut style = view.style();
        if style.bg.is_none() {
            let theme = crate::theme::Theme::current();
            style.bg = Some(theme.background);
        }
        style.opacity = 1.0;

        messages.push(AppMessage::CreateRegion {
            id: region_id,
            parent: self.root_region,
            insert_index: -1,
            constraints,
            style,
        });
        if let Some(key) = view.native_key() {
            record_native_key(region_id, key);
        }
        super::native_diff::record_native_metadata(region_id, view.native_metadata());

        if let Some(widget_id) = view.widget_id() {
            super::native_diff::record_widget(region_id, widget_id, view.is_focusable());
        }
        let content = view.content();
        crate::widgets::send_semantics(
            &mut |message| {
                messages.push(message.clone());
                Ok(())
            },
            region_id,
            view.semantics(),
            &content,
        )?;
        if content != Content::None {
            messages.push(AppMessage::SetContent {
                id: region_id,
                content,
            });
        }

        if let Some((sx, sy)) = view.scroll_offset() {
            messages.push(AppMessage::Scroll {
                id: region_id,
                x: sx,
                y: sy,
                animate: false,
            });
        }

        let mut sink = |msg: &AppMessage| -> crate::Result<()> {
            messages.push(msg.clone());
            Ok(())
        };
        for i in 0..view.children_count() {
            view.render_child_native(i, &mut sink, region_id, &mut next_id)?;
        }

        Ok(messages)
    }

    fn supports_capability(&self, capability: u32) -> bool {
        self.negotiated_capabilities & capability != 0
    }

    /// The socket or terminal the terminal's messages arrive on.
    pub fn wait_fd(&self) -> Option<RawFd> {
        match (&self.stream, &self.in_band) {
            (_, Some(tty)) => Some(tty.input_fd()),
            (Some(stream), None) => Some(stream.as_raw_fd()),
            (None, None) => None,
        }
    }

    /// Whether events were read ahead (with a message that carried several,
    /// or an earlier read).
    pub fn has_pending_events(&self) -> bool {
        !self.pending_events.is_empty()
            || !self.pending_overrides.is_empty()
            || !self.pending_actions.is_empty()
    }

    /// The next override the terminal pushed, if any (ADR 0023 §9).
    pub fn take_override_push(&mut self) -> Option<OverridePush> {
        self.pending_overrides.pop_front()
    }

    /// Answer a `SetOverride`: `error` is why it was not applied, if it
    /// was not.
    pub fn send_override_result(
        &mut self,
        request_id: u32,
        error: Option<String>,
    ) -> crate::Result<()> {
        self.send_message(&AppMessage::OverrideResult { request_id, error })
    }

    /// When the next in-band heartbeat is due.
    pub fn deadline(&self) -> Option<Instant> {
        self.in_band.as_ref().map(|tty| tty.heartbeat_at())
    }

    /// The next event, from what the terminal has sent so far. Never waits.
    pub fn poll_event(&mut self) -> crate::Result<Option<Event>> {
        if self.in_band.as_ref().is_some_and(|tty| tty.heartbeat_due()) {
            // An unsolicited Pong tells the terminal an idle app is alive.
            self.send_message(&AppMessage::Pong)?;
        }
        self.process_pending_messages()?;

        if let Some(event) = self.pending_events.pop_front() {
            return Ok(Some(event));
        }

        Ok(None)
    }

    fn send_client_hello(&mut self) -> crate::Result<()> {
        let msg = AppMessage::ClientHello {
            version: PROTOCOL_VERSION,
            requested_capabilities: REQUESTED_CAPABILITIES,
        };
        self.send_message(&msg)
    }

    fn wait_for_session_ready(&mut self) -> crate::Result<()> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            // What is already buffered first: the in-band probe may have
            // read the whole answer.
            while let Some(msg) = self.next_decoded_message()? {
                match msg {
                    TerminalMessage::ServerHello {
                        version,
                        capabilities,
                    } => {
                        if version < MIN_PROTOCOL_VERSION {
                            return Err(crate::Error::Handshake(format!(
                                "protocol version {version} is older than the minimum {MIN_PROTOCOL_VERSION}"
                            )));
                        }
                        self.negotiated_capabilities = capabilities;
                    }
                    TerminalMessage::SessionReady {
                        session_id,
                        root_region,
                        width,
                        height,
                    } => {
                        self.session_id = session_id;
                        self.root_region = root_region;
                        self.retained.reserve(root_region);
                        self.viewport_width = width;
                        self.viewport_height = height;
                        return Ok(());
                    }
                    _ => {}
                }
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(crate::Error::Handshake(
                    "timed out waiting for SessionReady".to_string(),
                ));
            };
            if self.read_available(remaining)? == ReadOutcome::Closed {
                return Err(crate::Error::Handshake(
                    "the terminal closed the connection".to_string(),
                ));
            }
        }
    }

    /// Next well-formed buffered message, skipping (and logging) malformed
    /// frames so one bad frame from the terminal does not take the app down.
    fn next_decoded_message(&mut self) -> crate::Result<Option<TerminalMessage>> {
        loop {
            match self.try_decode_message() {
                Ok(msg) => return Ok(msg),
                Err(err @ FrameError::Malformed { .. }) => {
                    tracing::warn!("skipping {err}");
                }
                Err(FrameError::BadMagic(magic)) => return Err(crate::Error::BadFrameMagic(magic)),
            }
        }
    }

    fn process_pending_messages(&mut self) -> crate::Result<()> {
        if !self.is_connected() {
            return Ok(());
        }

        let outcome = self.read_available(Duration::ZERO)?;
        let mut laid_out = false;

        while let Some(msg) = self.next_decoded_message()? {
            match msg {
                TerminalMessage::LayoutComputed { regions, .. } => {
                    self.region_layouts = regions
                        .into_iter()
                        .map(|layout| (layout.id, layout))
                        .collect();
                    laid_out = true;
                }
                TerminalMessage::Resize(resize) => {
                    self.viewport_width = resize.width;
                    self.viewport_height = resize.height;
                    self.pending_events.push_back(Event::Resize {
                        width: resize.width,
                        height: resize.height,
                    });
                }
                TerminalMessage::Input(input) => {
                    self.enqueue_input_event(input);
                }
                TerminalMessage::Focus(focus) => {
                    if focus.focused {
                        self.pending_events.push_back(Event::FocusGained);
                    } else {
                        self.pending_events.push_back(Event::FocusLost);
                    }
                }
                TerminalMessage::Scroll(_scroll) => {
                    // Scroll position updates from the terminal are informational;
                    // the app already knows its own scroll state.
                }
                // The terminal pings after 30 s without a message from the
                // app and drops the session 10 s later without an answer. A
                // ping read just before the terminal closed cannot be
                // answered; the close itself becomes the Quit below.
                TerminalMessage::Ping => match self.send_message(&AppMessage::Pong) {
                    Err(crate::Error::Io(err)) if terminal_gone(&err) => {}
                    other => other?,
                },
                TerminalMessage::InvokeAction(request) => {
                    if self.pending_actions.len() >= 64 {
                        self.send_action_result(
                            request.request_id,
                            Some("application action queue is full".into()),
                        )?;
                    } else {
                        self.pending_actions.push_back(request);
                    }
                }
                TerminalMessage::SetOverride { request_id, pushed } => {
                    self.pending_overrides.push_back((request_id, pushed));
                }
                _ => {}
            }
        }

        if outcome == ReadOutcome::Closed {
            tracing::info!("terminal closed the native connection; quitting");
            self.stream = None;
            self.in_band = None;
            self.pending_actions.clear();
            self.action_targets.clear();
            self.presented_frame = None;
            self.pending_events.push_back(Event::TransportClosed);
        } else if laid_out {
            self.scroll_kept_rows_into_view()?;
        }

        Ok(())
    }

    /// Scroll the rows to keep in view onto the screen after a new layout:
    /// the first one, which the frame could not know, or a resize.
    fn scroll_kept_rows_into_view(&mut self) -> crate::Result<()> {
        let next = keep_in_view::offsets(&self.retained, &self.region_layouts, &self.kept_scroll);
        for scroll in keep_in_view::scrolls(&self.retained, &self.kept_scroll, &next) {
            match self.send_message(&scroll) {
                Err(crate::Error::Io(err)) if terminal_gone(&err) => {}
                other => other?,
            }
        }
        self.kept_scroll = next;
        Ok(())
    }

    /// Where a point in a region is in the viewport. Layouts are unscrolled,
    /// so what the region's ancestors are scrolled by is taken off.
    fn viewport_coords(&self, region_id: RegionId, local_x: f32, local_y: f32) -> (u16, u16) {
        let (ox, oy) = self
            .region_layouts
            .get(&region_id)
            .map_or((0.0, 0.0), |layout| (layout.x, layout.y));
        let (sx, sy) =
            keep_in_view::scrolled_by_ancestors(&self.retained, &self.kept_scroll, region_id);
        let (ox, oy) = (ox - sx, oy - sy);
        let x = (ox + local_x).max(0.0).min(f32::from(u16::MAX)) as u16;
        let y = (oy + local_y).max(0.0).min(f32::from(u16::MAX)) as u16;
        (x, y)
    }

    fn click_target_id(&self, region_id: RegionId) -> Option<String> {
        let mut current = region_id;
        for _ in 0..=self.retained.regions.len() {
            let snapshot = self.retained.regions.get(&current)?;
            if let Some(widget) = &snapshot.widget {
                return Some(widget.id.clone());
            }
            if let Some(key) = &snapshot.key {
                return Some(key.clone());
            }
            if snapshot.parent == current || snapshot.parent == self.root_region {
                return None;
            }
            current = snapshot.parent;
        }
        None
    }

    fn enqueue_input_event(&mut self, input: InputEvent) {
        let click_id = match input.event_type {
            InputType::MouseDown {
                button: ultty_protocol::MouseButton::Left,
            } => self.click_target_id(input.region_id),
            _ => None,
        };
        if let Some(event) = self.convert_input_event(input) {
            self.pending_events.push_back(event);
        }
        if let Some(id) = click_id {
            self.pending_events.push_back(Event::Click { id });
        }
    }

    fn convert_input_event(&mut self, input: InputEvent) -> Option<Event> {
        let (x, y) = self.viewport_coords(input.region_id, input.x, input.y);
        match input.event_type {
            InputType::KeyDown {
                key: Key::Char('c' | 'C'),
                modifiers,
            } if modifiers == Modifiers::CTRL => Some(Event::Quit),
            InputType::KeyDown { key, modifiers } => Some(Event::Key(crate::event::KeyEvent {
                key: self.convert_key(key),
                modifiers: self.convert_modifiers(modifiers),
                focused_id: None,
            })),
            InputType::MouseDown { button } => Some(Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Down(Self::convert_mouse_button(button)),
                x,
                y,
                modifiers: self.convert_modifiers(input.modifiers),
            })),
            InputType::MouseUp { button } => Some(Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Up(Self::convert_mouse_button(button)),
                x,
                y,
                modifiers: self.convert_modifiers(input.modifiers),
            })),
            InputType::MouseMove => Some(Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Moved,
                x,
                y,
                modifiers: self.convert_modifiers(input.modifiers),
            })),
            InputType::MouseScroll { delta_y, .. } => {
                let kind = if delta_y > 0.0 {
                    crate::event::MouseEventKind::ScrollUp
                } else if delta_y < 0.0 {
                    crate::event::MouseEventKind::ScrollDown
                } else {
                    return None;
                };
                Some(Event::Mouse(crate::event::MouseEvent {
                    kind,
                    x,
                    y,
                    modifiers: self.convert_modifiers(input.modifiers),
                }))
            }
            InputType::TextInput { text } => Some(Event::Paste {
                text,
                focused_id: None,
            }),
            _ => None,
        }
    }

    fn convert_mouse_button(button: ultty_protocol::MouseButton) -> crate::event::MouseButton {
        match button {
            ultty_protocol::MouseButton::Left => crate::event::MouseButton::Left,
            ultty_protocol::MouseButton::Middle => crate::event::MouseButton::Middle,
            ultty_protocol::MouseButton::Right => crate::event::MouseButton::Right,
            _ => crate::event::MouseButton::Left,
        }
    }

    fn convert_key(&self, key: Key) -> crate::event::Key {
        match key {
            Key::Char(c) => crate::event::Key::Char(c),
            Key::Function(n) => crate::event::Key::F(n),
            Key::Escape => crate::event::Key::Escape,
            Key::Enter => crate::event::Key::Enter,
            Key::Tab => crate::event::Key::Tab,
            Key::Backspace => crate::event::Key::Backspace,
            Key::Delete => crate::event::Key::Delete,
            Key::Insert => crate::event::Key::Insert,
            Key::Home => crate::event::Key::Home,
            Key::End => crate::event::Key::End,
            Key::PageUp => crate::event::Key::PageUp,
            Key::PageDown => crate::event::Key::PageDown,
            Key::Up => crate::event::Key::Up,
            Key::Down => crate::event::Key::Down,
            Key::Left => crate::event::Key::Left,
            Key::Right => crate::event::Key::Right,
        }
    }

    fn convert_modifiers(&self, mods: Modifiers) -> crate::event::Modifiers {
        crate::event::Modifiers {
            shift: mods.shift(),
            ctrl: mods.ctrl(),
            alt: mods.alt(),
            meta: mods.meta(),
        }
    }
}

/// Whether a write failed because the terminal's end is closed.
fn terminal_gone(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::NotConnected
    ) || err.raw_os_error() == Some(libc::EIO)
}

impl Default for NativeBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use bytes::BytesMut;
    use ultty_protocol::{
        AppMessage, ComputedRegionLayout, Content, Decode, Encode, RegionId, WidgetContent,
    };

    use super::NativeBackend;
    use crate::widgets::{Button, Column};

    #[test]
    fn native_control_c_is_a_quit_request_only_without_other_modifiers() {
        use crate::event::Event;
        use ultty_protocol::{InputEvent, InputType, Key, Modifiers, RegionId};

        let mut backend = NativeBackend::new();
        let mut convert = |key, modifiers| {
            backend.convert_input_event(InputEvent {
                region_id: RegionId(1),
                event_type: InputType::KeyDown { key, modifiers },
                x: 0.0,
                y: 0.0,
                modifiers,
            })
        };
        assert!(matches!(
            convert(Key::Char('c'), Modifiers::CTRL),
            Some(Event::Quit)
        ));
        assert!(matches!(
            convert(Key::Char('C'), Modifiers::CTRL),
            Some(Event::Quit)
        ));
        for modifiers in [
            Modifiers::NONE,
            Modifiers::CTRL.union(Modifiers::ALT),
            Modifiers::CTRL.union(Modifiers::META),
            Modifiers::CTRL.union(Modifiers::SHIFT),
        ] {
            assert!(matches!(
                convert(Key::Char('c'), modifiers),
                Some(Event::Key(_))
            ));
        }
        assert!(matches!(
            convert(Key::Char('x'), Modifiers::CTRL),
            Some(Event::Key(_))
        ));
    }

    /// Backend writing into one end of a socket pair; returns the reader end.
    fn backend_over_pair() -> (NativeBackend, UnixStream) {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.set_nonblocking(true).unwrap();
        let mut backend = NativeBackend::new();
        backend.stream = Some(writer);
        (backend, reader)
    }

    fn drain_messages(reader: &mut UnixStream) -> Vec<AppMessage> {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("read failed: {e}"),
            }
        }
        let mut cursor = &bytes[..];
        let mut messages = Vec::new();
        while !cursor.is_empty() {
            messages.push(AppMessage::decode(&mut cursor).unwrap());
        }
        messages
    }

    fn button_labels(messages: &[AppMessage]) -> Vec<(RegionId, String)> {
        messages
            .iter()
            .filter_map(|m| match m {
                AppMessage::SetContent {
                    id,
                    content: Content::Widget(WidgetContent::Button(button)),
                } => Some((*id, button.label.clone())),
                _ => None,
            })
            .collect()
    }

    fn buttons(labels: &[&str]) -> Column {
        labels.iter().fold(Column::new(), |col, label| {
            col.child(Button::new(*label).id(*label))
        })
    }

    use std::time::Duration;

    use ultty_protocol::TerminalMessage;

    #[test]
    fn socket_handshake_finishes_as_soon_as_the_terminal_answers() {
        use ultty_protocol::Encode;
        let (app_side, mut terminal) = UnixStream::pair().unwrap();
        let fake = std::thread::spawn(move || {
            let mut hello = [0u8; 14];
            terminal.read_exact(&mut hello).unwrap();
            // This backend answers SetOverride, so it asks for pushes.
            let decoded = <AppMessage as ultty_protocol::Decode>::decode(&mut &hello[..]).unwrap();
            assert!(
                matches!(
                    decoded,
                    AppMessage::ClientHello { requested_capabilities, .. }
                        if requested_capabilities & ultty_protocol::CAP_OVERRIDE_PUSH != 0
                ),
                "{decoded:?}"
            );
            for msg in [
                TerminalMessage::ServerHello {
                    version: ultty_protocol::PROTOCOL_VERSION,
                    capabilities: ultty_protocol::CLIENT_DEFAULT_CAPABILITIES,
                },
                TerminalMessage::SessionReady {
                    session_id: 1,
                    root_region: RegionId::ROOT,
                    width: 80,
                    height: 24,
                },
            ] {
                std::io::Write::write_all(&mut terminal, &msg.encode_to_bytes()).unwrap();
            }
            terminal
        });
        let mut backend = NativeBackend::new();
        let started = std::time::Instant::now();
        backend.connect_socket(app_side).unwrap();
        let elapsed = started.elapsed();
        let _terminal = fake.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(500),
            "handshake took {elapsed:?}"
        );
    }

    /// The in-band probe can read the terminal's whole answer before the
    /// handshake looks for it; it must not then wait for more.
    #[test]
    fn a_session_ready_already_read_ends_the_handshake_at_once() {
        use ultty_protocol::Encode;
        let (mut backend, _terminal) = backend_over_pair();
        for msg in [
            TerminalMessage::ServerHello {
                version: ultty_protocol::PROTOCOL_VERSION,
                capabilities: ultty_protocol::CLIENT_DEFAULT_CAPABILITIES,
            },
            TerminalMessage::SessionReady {
                session_id: 1,
                root_region: RegionId::ROOT,
                width: 80,
                height: 24,
            },
        ] {
            backend.read_buf.extend_from_slice(&msg.encode_to_bytes());
        }
        let started = std::time::Instant::now();
        backend.wait_for_session_ready().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "handshake took {elapsed:?}"
        );
    }

    /// The terminal pings an app that has sent nothing for 30 s and closes
    /// the session if no pong comes back within 10 s, so an idle app that
    /// ignores the ping is gone 40 s after its last frame.
    #[test]
    fn a_ping_from_the_terminal_is_answered_with_a_pong() {
        use ultty_protocol::Encode;
        let (mut backend, mut terminal) = backend_over_pair();
        std::io::Write::write_all(&mut terminal, &TerminalMessage::Ping.encode_to_bytes()).unwrap();
        assert!(backend.poll_event().unwrap().is_none());
        assert_eq!(drain_messages(&mut terminal), [AppMessage::Pong]);
    }

    #[test]
    fn shutting_down_after_the_terminal_left_is_not_an_error() {
        let (mut backend, terminal) = backend_over_pair();
        drop(terminal);
        backend.shutdown().unwrap();
        assert!(backend.wait_fd().is_none());
    }

    #[test]
    fn rerendering_an_unchanged_view_sends_nothing() {
        let (mut backend, mut reader) = backend_over_pair();
        backend.render(&buttons(&["a", "b"])).unwrap();
        assert!(!drain_messages(&mut reader).is_empty());

        backend.render(&buttons(&["a", "b"])).unwrap();
        let second = drain_messages(&mut reader);
        assert!(second.is_empty(), "an unchanged view sent {second:?}");

        backend.render(&buttons(&["a", "c"])).unwrap();
        let third = drain_messages(&mut reader);
        assert!(matches!(third.first(), Some(AppMessage::BeginFrame { .. })));
        assert!(matches!(third.last(), Some(AppMessage::EndFrame { .. })));
    }

    #[test]
    fn keyed_widgets_keep_region_ids_when_a_sibling_is_prepended() {
        let (mut backend, mut reader) = backend_over_pair();

        backend.render(&buttons(&["a", "b", "c"])).unwrap();
        let first = drain_messages(&mut reader);
        let first_ids = button_labels(&first);
        assert_eq!(first_ids.len(), 3);

        backend.render(&buttons(&["x", "a", "b", "c"])).unwrap();
        let second = drain_messages(&mut reader);

        let sent = button_labels(&second);
        assert_eq!(sent.len(), 1, "only the new button's content is sent");
        assert_eq!(sent[0].1, "x");
        assert!(second
            .iter()
            .all(|m| !matches!(m, AppMessage::DeleteRegion { .. })));
        assert!(matches!(
            second
                .iter()
                .find(|m| matches!(m, AppMessage::CreateRegion { .. })),
            Some(AppMessage::CreateRegion {
                insert_index: 0,
                ..
            })
        ));

        let column = backend.retained.children_of(backend.root_region)[0];
        let retained_children = backend.retained.children_of(column);
        assert_eq!(retained_children.len(), 4);
        assert_eq!(retained_children[0], sent[0].0);
        for (index, (id, _)) in first_ids.iter().enumerate() {
            assert_eq!(retained_children[index + 1], *id);
        }
    }

    fn names(messages: &[AppMessage]) -> Vec<(RegionId, String)> {
        messages
            .iter()
            .filter_map(|m| match m {
                AppMessage::SetRegionMetadata { id, metadata } => {
                    Some((*id, metadata[0].1.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn new_keyed_regions_are_named_once_when_the_terminal_takes_metadata() {
        let (mut backend, mut reader) = backend_over_pair();
        backend.render(&buttons(&["a"])).unwrap();
        assert!(
            names(&drain_messages(&mut reader)).is_empty(),
            "not negotiated"
        );

        let (mut backend, mut reader) = backend_over_pair();
        backend.negotiated_capabilities = ultty_protocol::CAP_REGION_METADATA;
        backend.render(&buttons(&["a", "b"])).unwrap();
        let first = drain_messages(&mut reader);
        let labels = button_labels(&first);
        assert_eq!(
            names(&first),
            vec![
                (labels[0].0, "a".to_string()),
                (labels[1].0, "b".to_string())
            ]
        );
        assert!(matches!(first.last(), Some(AppMessage::EndFrame { .. })));

        backend.render(&buttons(&["a", "b", "c"])).unwrap();
        let second = drain_messages(&mut reader);
        assert_eq!(
            names(&second),
            vec![(button_labels(&second)[0].0, "c".to_string())]
        );
    }

    #[test]
    fn metadata_updates_and_clears_on_retained_regions() {
        struct MetadataView(Option<&'static str>);
        impl crate::widgets::View for MetadataView {
            fn native_key(&self) -> Option<&str> {
                Some("stable")
            }
            fn native_metadata(&self) -> Vec<(String, String)> {
                self.0
                    .map(|value| vec![("selection".into(), value.into())])
                    .unwrap_or_default()
            }
        }
        let (mut backend, mut reader) = backend_over_pair();
        backend.negotiated_capabilities = ultty_protocol::CAP_REGION_METADATA;
        backend.render(&MetadataView(Some("first"))).unwrap();
        let first = drain_messages(&mut reader);
        let (id, metadata) = first
            .iter()
            .find_map(|message| match message {
                AppMessage::SetRegionMetadata { id, metadata } => Some((*id, metadata)),
                _ => None,
            })
            .unwrap();
        assert!(metadata.contains(&("id".into(), "stable".into())));
        assert!(metadata.contains(&("selection".into(), "first".into())));
        backend.render(&MetadataView(Some("second"))).unwrap();
        let second = drain_messages(&mut reader);
        assert!(second.iter().any(|message| matches!(message, AppMessage::SetRegionMetadata { id: sent, metadata } if *sent == id && metadata.contains(&("selection".into(), "second".into())) && metadata.contains(&("id".into(), "stable".into())))));
        backend.render(&MetadataView(None)).unwrap();
        let third = drain_messages(&mut reader);
        assert!(third.iter().any(|message| matches!(message, AppMessage::SetRegionMetadata { id: sent, metadata } if *sent == id && metadata == &vec![("id".into(), "stable".into())])));
        backend.render(&MetadataView(None)).unwrap();
        assert!(!drain_messages(&mut reader)
            .iter()
            .any(|message| matches!(message, AppMessage::SetRegionMetadata { .. })));
    }

    fn semantics_sent(messages: &[AppMessage]) -> Vec<ultty_protocol::Semantics> {
        messages
            .iter()
            .filter_map(|m| match m {
                AppMessage::SetSemantics { semantics, .. } => Some(semantics.clone()),
                _ => None,
            })
            .collect()
    }

    fn checkbox(checked: bool) -> Column {
        Column::new().child(crate::widgets::Checkbox::new("Accept").checked(checked))
    }

    #[test]
    fn semantics_go_once_when_negotiated_again_on_change_and_never_for_the_default() {
        use ultty_protocol::{Role, Toggled};

        let (mut backend, mut reader) = backend_over_pair();
        backend.render(&checkbox(false)).unwrap();
        assert!(
            semantics_sent(&drain_messages(&mut reader)).is_empty(),
            "not negotiated"
        );

        let (mut backend, mut reader) = backend_over_pair();
        backend.negotiated_capabilities = ultty_protocol::CAP_SEMANTICS;
        backend.render(&checkbox(false)).unwrap();
        let first = semantics_sent(&drain_messages(&mut reader));
        assert_eq!(
            first.len(),
            1,
            "the column is a group, as derived: {first:?}"
        );
        assert_eq!(first[0].role, Role::Checkbox);
        assert_eq!(first[0].toggled, Toggled::False);

        backend.render(&checkbox(false)).unwrap();
        assert!(drain_messages(&mut reader).is_empty());

        backend.render(&checkbox(true)).unwrap();
        let changed = semantics_sent(&drain_messages(&mut reader));
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].toggled, Toggled::True);

        // A button says nothing its content does not: nothing is sent.
        let (mut backend, mut reader) = backend_over_pair();
        backend.negotiated_capabilities = ultty_protocol::CAP_SEMANTICS;
        backend.render(&buttons(&["a", "b"])).unwrap();
        assert!(semantics_sent(&drain_messages(&mut reader)).is_empty());
    }

    #[test]
    fn focus_is_reported_when_it_moves_to_another_region() {
        let (mut backend, mut reader) = backend_over_pair();
        backend.render(&buttons(&["a", "b"])).unwrap();
        let ids = button_labels(&drain_messages(&mut reader));

        backend.report_focus(Some("b")).unwrap();
        assert_eq!(
            drain_messages(&mut reader),
            vec![AppMessage::Focus { id: ids[1].0 }]
        );
        backend.report_focus(Some("b")).unwrap();
        assert!(
            drain_messages(&mut reader).is_empty(),
            "unchanged focus is not resent"
        );
        backend.report_focus(Some("missing")).unwrap();
        assert_eq!(drain_messages(&mut reader), vec![AppMessage::Blur]);
    }

    #[test]
    fn left_mouse_down_translates_coords_and_emits_click_for_widget() {
        use crate::event::Event;
        use ultty_protocol::{ComputedRegionLayout, InputEvent, InputType, Modifiers};

        let (mut backend, mut reader) = backend_over_pair();
        backend.render(&buttons(&["alpha", "beta"])).unwrap();
        let ids = button_labels(&drain_messages(&mut reader));
        let beta_region = ids[1].0;
        backend.region_layouts.insert(
            beta_region,
            ComputedRegionLayout {
                id: beta_region,
                x: 12.0,
                y: 4.0,
                width: 10.0,
                height: 1.0,
                content_x: 12.0,
                content_y: 4.0,
                content_width: 10.0,
                content_height: 1.0,
                visible: true,
            },
        );

        backend.enqueue_input_event(InputEvent {
            region_id: beta_region,
            event_type: InputType::MouseDown {
                button: ultty_protocol::MouseButton::Left,
            },
            x: 3.0,
            y: 0.0,
            modifiers: Modifiers::NONE,
        });

        let first = backend.pending_events.pop_front().unwrap();
        assert!(matches!(
            first,
            Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Down(crate::event::MouseButton::Left),
                x: 15,
                y: 4,
                ..
            })
        ));
        let second = backend.pending_events.pop_front().unwrap();
        assert!(matches!(second, Event::Click { ref id } if id == "beta"));
        assert!(backend.pending_events.is_empty());

        backend.enqueue_input_event(InputEvent {
            region_id: beta_region,
            event_type: InputType::MouseDown {
                button: ultty_protocol::MouseButton::Right,
            },
            x: 1.0,
            y: 0.0,
            modifiers: Modifiers::NONE,
        });
        assert!(matches!(
            backend.pending_events.pop_front(),
            Some(Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Down(crate::event::MouseButton::Right),
                x: 13,
                y: 4,
                ..
            }))
        ));
        assert!(backend.pending_events.is_empty());
    }

    /// The layout the terminal would report for the list `backend` shows, at
    /// `height` rows: its items one below the other inside its border.
    fn list_layout(backend: &NativeBackend, height: f32) -> TerminalMessage {
        let list = backend.retained.children_of(backend.root_region)[0];
        let place = |id, y, height, pad| ComputedRegionLayout {
            id,
            x: pad,
            y,
            width: 20.0,
            height,
            content_x: 1.0,
            content_y: y + 1.0 - pad,
            content_width: 18.0,
            content_height: height - 2.0 * (1.0 - pad),
            visible: true,
        };
        let items = backend.retained.children_of(list).iter().enumerate();
        let mut regions = vec![place(list, 0.0, height, 0.0)];
        regions.extend(items.map(|(i, &id)| place(id, 1.0 + i as f32, 1.0, 1.0)));
        TerminalMessage::LayoutComputed {
            frame_id: None,
            trigger: ultty_protocol::LayoutTrigger::Resize,
            regions,
        }
    }

    /// Send the backend the layout of its list and let it read it.
    fn lay_out(backend: &mut NativeBackend, terminal: &mut UnixStream, height: f32) {
        let mut buf = BytesMut::new();
        list_layout(backend, height).encode(&mut buf);
        terminal.write_all(&buf).unwrap();
        backend.process_pending_messages().unwrap();
    }

    fn scrolls_sent(terminal: &mut UnixStream) -> Vec<f32> {
        drain_messages(terminal)
            .iter()
            .filter_map(|message| match message {
                AppMessage::Scroll { y, .. } => Some(*y),
                _ => None,
            })
            .collect()
    }

    fn numbered(items: usize, selected: usize) -> crate::widgets::List<String> {
        crate::widgets::List::new()
            .items((0..items).map(|n| format!("item {n}")).collect())
            .selected(selected)
    }

    /// 20 items in a list that shows 5: it scrolls once its layout is known,
    /// then in the frame that moves the selection, only as far as it must.
    #[test]
    fn a_list_scrolls_to_keep_its_selected_item_on_screen() {
        let (mut backend, mut terminal) = backend_over_pair();
        backend.render(&numbered(20, 9)).unwrap();
        assert_eq!(scrolls_sent(&mut terminal), [], "not laid out yet");
        lay_out(&mut backend, &mut terminal, 7.0);
        assert_eq!(
            scrolls_sent(&mut terminal),
            [5.0],
            "item 9 is the last shown"
        );
        lay_out(&mut backend, &mut terminal, 7.0);
        assert_eq!(scrolls_sent(&mut terminal), [], "nothing moved");

        let mut select = |selected| {
            backend.render(&numbered(20, selected)).unwrap();
            scrolls_sent(&mut terminal)
        };
        assert_eq!(select(10), [6.0]);
        assert_eq!(select(6), [], "still on screen");
        assert_eq!(select(5), [5.0]);
        assert_eq!(select(19), [15.0]);
        assert_eq!(select(0), [0.0]);
    }

    #[test]
    fn a_resized_or_shorter_list_shows_its_selection_and_no_empty_rows() {
        let (mut backend, mut terminal) = backend_over_pair();
        backend.render(&numbered(20, 9)).unwrap();
        lay_out(&mut backend, &mut terminal, 7.0);
        lay_out(&mut backend, &mut terminal, 5.0);
        assert_eq!(scrolls_sent(&mut terminal), [5.0, 7.0], "a smaller window");
        lay_out(&mut backend, &mut terminal, 2.0);
        assert_eq!(scrolls_sent(&mut terminal), [], "no room for any item");
        lay_out(&mut backend, &mut terminal, 17.0);
        assert_eq!(scrolls_sent(&mut terminal), [5.0], "the last items fill it");

        lay_out(&mut backend, &mut terminal, 7.0);
        backend.render(&numbered(7, 5)).unwrap();
        assert_eq!(scrolls_sent(&mut terminal), [2.0], "7 items, 5 shown");
        assert_eq!(
            backend.region_layouts.len(),
            8,
            "gone regions are forgotten"
        );
        backend.render(&numbered(0, 0)).unwrap();
        assert_eq!(scrolls_sent(&mut terminal), [0.0]);
    }

    /// A scroll view that takes the list's region starts where it says, and
    /// its own scroll is left alone.
    #[test]
    fn a_view_that_sets_its_own_scroll_keeps_it() {
        let (mut backend, mut terminal) = backend_over_pair();
        backend.render(&numbered(20, 9)).unwrap();
        lay_out(&mut backend, &mut terminal, 7.0);
        assert_eq!(scrolls_sent(&mut terminal), [5.0]);
        let mut scroll = crate::widgets::ScrollView::new().child(buttons(&["a", "b"]));
        scroll.set_content_height(20.0);
        scroll.scroll_to(3.0);
        backend.render(&scroll).unwrap();
        assert_eq!(scrolls_sent(&mut terminal), [3.0]);
        assert!(backend.kept_scroll.is_empty());
    }

    #[test]
    fn the_mouse_over_a_scrolled_item_is_where_the_item_is_drawn() {
        let (mut backend, mut terminal) = backend_over_pair();
        backend.render(&numbered(20, 9)).unwrap();
        lay_out(&mut backend, &mut terminal, 7.0);
        let list = backend.retained.children_of(backend.root_region)[0];
        let ninth = backend.retained.children_of(list)[9];
        assert_eq!(backend.viewport_coords(ninth, 2.0, 0.0), (3, 5));
        assert_eq!(backend.viewport_coords(list, 2.0, 0.0), (2, 0));
    }
}
