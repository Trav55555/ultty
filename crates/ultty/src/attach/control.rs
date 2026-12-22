//! Local owner-admin automation for persistent sessions.
//!
//! This endpoint uses the existing control credential, independently of scoped
//! attachment grants and their controller lease. It is never relayed over SSH.

use std::io;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use ultty_protocol::control::{
    ControlData, ControlRequest, ControlResponse, OwnerRef, TabInfo, VersionInfo, WaitCondition,
};

use super::host::HostState;
use super::wire::{Command, LayoutCommand, Reply};
use crate::control::audit::Transport;
use crate::control::auth::{control_request_requires_auth, write_auth_token};
use crate::control::common::{
    buffer_text, build_command_line, control_pane_snapshot, input_acceptance, issue_token_response,
    job_id, job_is_running, key_to_bytes, list_tokens_response, pane_infos_for_client,
    pin_control_target, process_job_response, program_status_response, resolve_control_target,
    revoke_token_response, search_response, send_pty_input, shell_command_response,
    submit_control_shell_command, terminal_info, terminal_working_directory,
};
use crate::control::events::{control_event, open_panes, pane_changes};
use crate::control::wait::{Condition, PendingControlWait, WaitMatcher};
use crate::control::ControlServer;
use crate::event_loop::{ShellCommandOutcome, TerminalEvent};
use crate::terminal_manager::TerminalId;

const MAX_PENDING: usize = 128;
const OPERATIONS: &[&str] = &[
    "describe",
    "with_owner",
    "with_token",
    "authenticate",
    "issue_token",
    "revoke_token",
    "list_tokens",
    "ping",
    "version",
    "batch",
    "list_panes",
    "list_tabs",
    "get_info",
    "get_text",
    "get_selection",
    "last_command",
    "program_status",
    "regions",
    "images",
    "search",
    "send_text",
    "send_raw",
    "send_key",
    "new_tab",
    "split_pane",
    "close_tab",
    "switch_tab",
    "focus_pane",
    "zoom_pane",
    "swap_panes",
    "run_command",
    "run_command_and_wait",
    "job_status",
    "wait_job",
    "wait_for",
    "invoke_action",
    "subscribe",
    "subscribe_v2",
    "set_pane_status",
    "workspace_list",
    "workspace_save",
];

struct PendingAction {
    client: usize,
    session: u64,
    request: u32,
    expires: Instant,
}

/// Existing local control socket backed by a persistent runtime.
pub struct HostControl {
    server: ControlServer,
    waits: Vec<PendingControlWait>,
    actions: Vec<PendingAction>,
    panes: Vec<(TerminalId, Option<u64>)>,
}

impl HostControl {
    /// Bind this process's control endpoint with the attachment owner's epoch.
    /// Create before launching children so inherited `ULTTY_PID` is usable.
    pub fn new(owner: OwnerRef) -> io::Result<Self> {
        let mut server = ControlServer::new_with_owner(owner)?;
        server.set_audit_transport(Transport::SessionHost);
        write_auth_token(server.token_path())?;
        Ok(Self {
            server,
            waits: Vec::new(),
            actions: Vec::new(),
            panes: Vec::new(),
        })
    }

    /// Shared capability store for automatic per-pane token injection (ADR 0032 Slice 2).
    pub fn capability_store(&self) -> crate::control::auth::SharedCapabilityStore {
        self.server.capability_store()
    }

    #[cfg(test)]
    pub(super) fn socket_path(&self) -> &std::path::Path {
        self.server.socket_path()
    }

    pub(crate) fn poll_fd(&self) -> RawFd {
        self.server.poll_fd()
    }

    /// When the earliest pending wait or semantic action is due.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.waits
            .iter()
            .map(PendingControlWait::deadline)
            .chain(self.actions.iter().map(|action| action.expires))
            .min()
    }

    /// Publish observed events, complete bounded waits, and dispatch ready
    /// clients. Call after runtime processing and before exited-pane cleanup.
    /// Returns whether a request was dispatched.
    pub fn poll(
        &mut self,
        host: &mut HostState,
        events: &[(TerminalId, Vec<TerminalEvent>)],
    ) -> io::Result<bool> {
        self.server.poll(Some(Duration::ZERO))?;
        for (pane, events) in events {
            for event in events {
                if let Some(event) = control_event(*pane, None, event) {
                    self.server.publish(&event);
                }
            }
        }
        self.publish_panes(host);
        self.complete(host, events);
        let requests = self.server.take_pending_requests();
        let dispatched = !requests.is_empty();
        for (client, request) in requests {
            if let Some(response) = self.dispatch(host, client, request, false) {
                self.server.send_response(client, &response);
            }
            self.publish_panes(host);
        }
        Ok(dispatched)
    }

    fn publish_panes(&mut self, host: &HostState) {
        let now: Vec<_> = open_panes(&host.runtime.manager)
            .into_iter()
            .map(|(pane, tab_index, _)| (pane, tab_index, None))
            .collect();
        for event in pane_changes(&self.panes, &now) {
            self.server.publish(&event);
        }
        self.panes = now
            .into_iter()
            .map(|(pane, _, window)| (pane, window))
            .collect();
    }

    fn authenticate(&mut self, client: usize, token: &str) -> bool {
        let valid = self
            .server
            .authenticate(client, token)
            .is_ok_and(|valid| valid);
        if !valid {
            self.server.set_client_authenticated(client, false);
        }
        valid
    }

    fn dispatch(
        &mut self,
        host: &mut HostState,
        client: usize,
        mut request: ControlRequest,
        batch: bool,
    ) -> Option<ControlResponse> {
        // Bound wrapper traversal independently of the serialized request limit.
        for depth in 0..=32 {
            if depth == 32 {
                return Some(error(4, "Control envelope nesting exceeds 32"));
            }
            match request {
                ControlRequest::WithToken {
                    token,
                    request: inner,
                } => {
                    if !self.authenticate(client, &token) {
                        return Some(error(403, "Invalid control token"));
                    }
                    request = *inner;
                }
                ControlRequest::WithOwner {
                    owner,
                    request: inner,
                } => {
                    if &owner != self.server.owner() {
                        return Some(error(
                            409,
                            "Control owner changed; rediscover explicitly before retrying",
                        ));
                    }
                    request = *inner;
                }
                _ => break,
            }
        }
        if control_request_requires_auth(&request) && !self.server.is_client_authenticated(client) {
            return Some(error(403, "Authentication required"));
        }
        if let Err(response) =
            pin_control_target(&self.server, client, &host.runtime.manager, &mut request)
        {
            return Some(response);
        }
        if batch
            && matches!(
                request,
                ControlRequest::Batch { .. }
                    | ControlRequest::Subscribe { .. }
                    | ControlRequest::SubscribeV2 { .. }
                    | ControlRequest::WaitFor { .. }
                    | ControlRequest::WaitJob { .. }
                    | ControlRequest::RunCommandAndWait { .. }
                    | ControlRequest::InvokeAction { .. }
            )
        {
            return Some(error(
                5,
                "Streams, deferred requests and nested batches cannot be used in batches",
            ));
        }
        if matches!(
            request,
            ControlRequest::WaitFor { .. }
                | ControlRequest::WaitJob { .. }
                | ControlRequest::RunCommandAndWait { .. }
                | ControlRequest::InvokeAction { .. }
        ) && self.waits.len() + self.actions.len() >= MAX_PENDING
        {
            return Some(error(12, "Pending control capacity is full"));
        }
        let response = self.execute(host, client, request, batch);
        Some(match response {
            Ok(Some(response)) | Err(response) => response,
            Ok(None) => return None,
        })
    }

    fn execute(
        &mut self,
        host: &mut HostState,
        client: usize,
        request: ControlRequest,
        _batch: bool,
    ) -> Result<Option<ControlResponse>, ControlResponse> {
        let response = match request {
            ControlRequest::Ping => ControlResponse::Data(ControlData::Pong),
            ControlRequest::Version => ControlResponse::Data(ControlData::Version(VersionInfo {
                version: env!("CARGO_PKG_VERSION").into(),
                protocol_version: ultty_protocol::PROTOCOL_VERSION,
                git_hash: option_env!("GIT_HASH").map(String::from),
            })),
            ControlRequest::Describe => self.server.description_with_operations(OPERATIONS),
            ControlRequest::Authenticate { token } => {
                if !self.authenticate(client, &token) {
                    return Err(error(403, "Invalid control token"));
                }
                ControlResponse::Data(ControlData::Authenticated)
            }
            ControlRequest::IssueToken {
                scope,
                permissions,
                label,
                ttl_ms,
            } => issue_token_response(
                &mut self.server,
                &host.runtime.manager,
                scope,
                permissions,
                label,
                ttl_ms,
            ),
            ControlRequest::RevokeToken { id } => revoke_token_response(&mut self.server, id),
            ControlRequest::ListTokens => list_tokens_response(&self.server),
            ControlRequest::Batch { commands } => {
                ControlResponse::Data(ControlData::BatchResults {
                    results: commands
                        .into_iter()
                        .map(|request| {
                            self.dispatch(host, client, request, true)
                                .unwrap_or_else(|| error(5, "Deferred batch member"))
                        })
                        .collect(),
                })
            }
            ControlRequest::ListPanes => ControlResponse::Data(ControlData::Panes {
                panes: pane_infos_for_client(&self.server, client, &host.runtime.manager),
            }),
            ControlRequest::ListTabs => {
                let manager = &host.runtime.manager;
                let active = manager.active_tab().map(|tab| tab.id);
                ControlResponse::Data(ControlData::Tabs {
                    tabs: manager
                        .tabs()
                        .iter()
                        .enumerate()
                        .map(|(index, tab)| TabInfo {
                            index,
                            window: tab.window_id.raw() as u64,
                            title: manager.tab_display_title(tab.id),
                            active: Some(tab.id) == active,
                            pid: manager
                                .terminal(tab.focused_terminal)
                                .map(|terminal| terminal.event_loop.child_pid()),
                            cwd: manager
                                .terminal(tab.focused_terminal)
                                .and_then(terminal_working_directory),
                        })
                        .collect(),
                })
            }
            ControlRequest::GetInfo => {
                let manager = &host.runtime.manager;
                let terminal = manager
                    .focused_terminal()
                    .ok_or_else(|| error(1, "No active terminal"))?;
                let index = manager
                    .tabs()
                    .iter()
                    .position(|tab| Some(tab.id) == manager.active_tab().map(|tab| tab.id))
                    .unwrap_or(0);
                ControlResponse::Data(ControlData::Info(terminal_info(
                    terminal,
                    index,
                    manager.tab_count(),
                )))
            }
            ControlRequest::GetText {
                include_scrollback,
                scrollback_lines,
                target,
            } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let terminal = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .ok_or_else(|| error(6, "Pane closed"))?;
                let history = if include_scrollback {
                    scrollback_lines.unwrap_or(usize::MAX)
                } else {
                    0
                };
                ControlResponse::Text {
                    text: buffer_text(terminal.event_loop.terminal().buffer(), history),
                }
            }
            ControlRequest::GetSelection { target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                ControlResponse::Data(ControlData::Selection {
                    text: host
                        .runtime
                        .manager
                        .terminal(pane)
                        .and_then(|terminal| terminal.event_loop.terminal().selected_text()),
                })
            }
            ControlRequest::ProgramStatus { target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                program_status_response(&host.runtime.manager, pane)
            }
            ControlRequest::LastCommand { tail_lines, target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let last = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .and_then(|terminal| {
                        terminal.event_loop.terminal().last_command(
                            tail_lines.map(|lines| lines.min(usize::MAX as u64) as usize),
                        )
                    })
                    .ok_or_else(|| {
                        error(
                            7,
                            "No command recorded; OSC 133 shell integration is required",
                        )
                    })?;
                ControlResponse::Data(ControlData::LastCommand {
                    command: last.command,
                    output: last.output,
                    exit_code: last.exit_code,
                    running: last.running,
                    output_available: last.output_available,
                })
            }
            ControlRequest::Images { target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let placements = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .map(|terminal| {
                        crate::control::common::image_placements(&terminal.event_loop.terminal())
                    })
                    .unwrap_or_default();
                ControlResponse::Data(ControlData::Images { placements })
            }
            ControlRequest::Regions { target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let tab = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .map(|terminal| terminal.tab_id);
                let scenes = host
                    .runtime
                    .protocol
                    .as_ref()
                    .map(|server| {
                        server
                            .sessions()
                            .filter(|session| {
                                Some(session.tab_id()) == tab
                                    && session.pane().is_none_or(|id| id == pane)
                            })
                            .map(|session| session.describe())
                            .collect()
                    })
                    .unwrap_or_default();
                ControlResponse::Data(ControlData::Regions { scenes })
            }
            ControlRequest::SendRaw { data, target, .. } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                send_pty_input(&mut host.runtime.manager, pane, &data)
            }
            ControlRequest::SendText { text, target, .. } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let terminal = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .ok_or_else(|| error(6, "Pane closed"))?;
                let foreground = terminal.event_loop.foreground_pgrp();
                let tab = terminal.tab_id;
                if let Some(server) = host.runtime.protocol.as_mut() {
                    if server.has_pane_key_subscribers(tab, pane, foreground) {
                        return Ok(Some(input_acceptance(
                            server.send_text_input_to_pane(tab, pane, text, foreground),
                        )));
                    }
                }
                send_pty_input(&mut host.runtime.manager, pane, text.as_bytes())
            }
            ControlRequest::SendKey {
                key,
                modifiers,
                target,
                ..
            } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let terminal = host
                    .runtime
                    .manager
                    .terminal(pane)
                    .ok_or_else(|| error(6, "Pane closed"))?;
                let foreground = terminal.event_loop.foreground_pgrp();
                let tab = terminal.tab_id;
                if let Some(server) = host.runtime.protocol.as_mut() {
                    if server.has_pane_key_subscribers(tab, pane, foreground) {
                        return Ok(Some(input_acceptance(
                            server.send_key_to_pane(tab, pane, key, modifiers, foreground),
                        )));
                    }
                }
                let terminal = host
                    .runtime
                    .manager
                    .terminal_mut(pane)
                    .ok_or_else(|| error(6, "Pane closed"))?;
                let app_cursor = terminal
                    .event_loop
                    .terminal()
                    .modes()
                    .application_cursor_keys;
                let bytes = key_to_bytes(
                    &key,
                    modifiers.contains(ultty_protocol::Modifiers::CTRL),
                    modifiers.contains(ultty_protocol::Modifiers::ALT),
                    app_cursor,
                );
                if bytes.is_empty() {
                    return Err(error(4, "This key has no supported PTY encoding"));
                }
                input_acceptance(terminal.event_loop.send_input(&bytes))
            }
            ControlRequest::RunCommand {
                command,
                args,
                target,
                ..
            } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                send_pty_input(
                    &mut host.runtime.manager,
                    pane,
                    build_command_line(&command, &args).as_bytes(),
                )
            }
            ControlRequest::NewTab {
                title,
                command,
                args,
                working_dir,
                ..
            } => {
                validate_spawn(&command, &args, &working_dir)?;
                let program = command.unwrap_or_else(crate::pty::default_shell);
                let reply = host.execute(&Command::Spawn {
                    program,
                    args,
                    cwd: working_dir,
                });
                let (pane, tab_index, warning) = spawned(host, reply)?;
                if let Some(title) = title {
                    let tab = host.runtime.manager.tabs()[tab_index].id;
                    host.runtime.manager.set_tab_title(tab, &title);
                }
                ControlResponse::Data(ControlData::TabOpened {
                    pane,
                    tab_index,
                    warning,
                })
            }
            ControlRequest::SplitPane {
                direction,
                command,
                args,
                working_dir,
                target,
            } => {
                validate_spawn(&command, &args, &working_dir)?;
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let reply = host.execute(&Command::Layout {
                    command: LayoutCommand::Split {
                        pane: pane.raw() as u64,
                        direction,
                        program: command,
                        args,
                        cwd: working_dir,
                    },
                });
                let (pane, tab_index, warning) = spawned(host, reply)?;
                ControlResponse::Data(ControlData::PaneOpened {
                    pane,
                    tab_index,
                    warning,
                })
            }
            ControlRequest::FocusPane { target } => {
                layout(host, LayoutCommand::Focus { pane: target })?
            }
            ControlRequest::ZoomPane { target, zoomed } => layout(
                host,
                LayoutCommand::Zoom {
                    pane: target,
                    zoomed,
                },
            )?,
            ControlRequest::SwapPanes { first, second } => {
                layout(host, LayoutCommand::Swap { first, second })?
            }
            ControlRequest::SwitchTab { index } => {
                let pane = host
                    .runtime
                    .manager
                    .tabs()
                    .get(index)
                    .map(|tab| tab.focused_terminal)
                    .ok_or_else(|| error(6, "No tab at this index"))?;
                layout(
                    host,
                    LayoutCommand::Focus {
                        pane: pane.raw() as u64,
                    },
                )?
            }
            ControlRequest::CloseTab { index } => {
                let tab = index
                    .and_then(|index| host.runtime.manager.tabs().get(index).map(|tab| tab.id))
                    .or_else(|| {
                        if index.is_none() {
                            host.runtime.manager.active_tab().map(|tab| tab.id)
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| error(6, "No tab at this index"))?;
                host.runtime.manager.close_tab(tab);
                host.runtime.sync_tabs();
                ControlResponse::Ok
            }
            ControlRequest::SetPaneStatus { status, target } => {
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                host.runtime
                    .manager
                    .terminal_mut(pane)
                    .ok_or_else(|| error(6, "Pane closed"))?
                    .status = status.map(|status| status.sanitized());
                ControlResponse::Ok
            }
            ControlRequest::WorkspaceList => ControlResponse::Data(ControlData::Workspaces {
                names: crate::session::SessionData::workspace_names()
                    .map_err(|err| error(2, err.to_string()))?,
            }),
            ControlRequest::WorkspaceSave { name } => {
                host.runtime
                    .manager
                    .to_session_data()
                    .save_named(&name)
                    .map_err(|err| error(2, err.to_string()))?;
                ControlResponse::Ok
            }
            ControlRequest::JobStatus { job } => {
                process_job_response(&host.runtime.manager, job_id(job)?)
            }
            ControlRequest::WaitJob { job, timeout_ms } => {
                let timeout = timeout(timeout_ms)?;
                let pane = job_id(job)?;
                let response = process_job_response(&host.runtime.manager, pane);
                if !job_is_running(&response) {
                    return Ok(Some(response));
                }
                self.waits.push(PendingControlWait::new(
                    client,
                    pane,
                    Condition::ProcessJob,
                    timeout,
                    Instant::now(),
                ));
                return Ok(None);
            }
            ControlRequest::RunCommandAndWait {
                command,
                timeout_ms,
                target,
                ..
            } => {
                let timeout = timeout(timeout_ms)?;
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let sequence =
                    submit_control_shell_command(&mut host.runtime.manager, pane, &command)?;
                self.waits.push(PendingControlWait::new(
                    client,
                    pane,
                    Condition::ShellCommand { sequence },
                    timeout,
                    Instant::now(),
                ));
                return Ok(None);
            }
            ControlRequest::WaitFor {
                pattern,
                regex,
                timeout_ms,
                until,
                target,
            } => {
                let timeout = timeout(timeout_ms)?;
                let pane = resolve_control_target(&host.runtime.manager, target)?;
                let now = Instant::now();
                let condition = match until {
                    WaitCondition::Text => Condition::Text(
                        WaitMatcher::new(&pattern, regex).map_err(|err| error(4, err))?,
                    ),
                    WaitCondition::CommandFinished => Condition::CommandFinished,
                    WaitCondition::Bell => Condition::Bell,
                    WaitCondition::Quiet { ms } => Condition::quiet(self::timeout(ms)?, now),
                };
                let wait = PendingControlWait::new(client, pane, condition, timeout, now);
                if let Some(response) = wait_response(host, &wait, now) {
                    return Ok(Some(response));
                }
                self.waits.push(wait);
                return Ok(None);
            }
            ControlRequest::Subscribe { target } => {
                if target.is_some() {
                    resolve_control_target(&host.runtime.manager, target)?;
                }
                self.server.start_subscription(client, target);
                return Ok(None);
            }
            ControlRequest::SubscribeV2 { cursor, target } => {
                if cursor.is_none() && target.is_some() {
                    resolve_control_target(&host.runtime.manager, target)?;
                }
                let snapshot = if cursor.is_none() {
                    control_pane_snapshot(&host.runtime.manager, target)
                } else {
                    Vec::new()
                };
                self.server
                    .start_subscription_v2(client, target, cursor, snapshot);
                return Ok(None);
            }
            ControlRequest::InvokeAction {
                target,
                session,
                expected_generation,
                region,
                widget_id,
                action,
            } => {
                if !ultty_protocol::valid_action_widget_id(&widget_id) {
                    return Err(error(4, "Invalid semantic widget identity"));
                }
                let pane = resolve_control_target(&host.runtime.manager, Some(target))?;
                let server = host
                    .runtime
                    .protocol
                    .as_mut()
                    .ok_or_else(|| error(8, "No native protocol server"))?;
                let request = server
                    .request_action(
                        session,
                        pane,
                        expected_generation,
                        ultty_protocol::RegionId(region),
                        &widget_id,
                        action,
                    )
                    .map_err(|err| {
                        error(
                            if err.kind() == io::ErrorKind::WouldBlock {
                                12
                            } else {
                                15
                            },
                            format!(
                                "Semantic action dispatch failed: {err}; reinspect before retrying"
                            ),
                        )
                    })?;
                self.actions.push(PendingAction {
                    client,
                    session,
                    request,
                    expires: Instant::now() + Duration::from_secs(5),
                });
                return Ok(None);
            }
            ControlRequest::Search {
                pattern,
                regex,
                case_sensitive,
                include_scrollback,
                target,
            } => search_response(
                &host.runtime.manager,
                pattern,
                regex,
                case_sensitive,
                include_scrollback,
                target,
            ),
            // Window operations and live override relaying require a GUI adapter.
            _ => {
                return Err(error(
                    5,
                    "Operation unsupported by persistent host; inspect Describe",
                ))
            }
        };
        Ok(Some(response))
    }

    fn complete(&mut self, host: &mut HostState, events: &[(TerminalId, Vec<TerminalEvent>)]) {
        let now = Instant::now();
        for mut wait in std::mem::take(&mut self.waits) {
            if !self.server.has_client(wait.client_key()) {
                continue;
            }
            let mut response = None;
            let waiting_pane = wait.pane();
            for (_, events) in events.iter().filter(|(pane, _)| *pane == waiting_pane) {
                for event in events {
                    if wait.observe(event, now) {
                        response = if let TerminalEvent::ShellCommandFinished {
                            sequence,
                            exit_code,
                        } = event
                        {
                            Some(shell_command_response(
                                wait.pane(),
                                *sequence,
                                ShellCommandOutcome::Finished {
                                    exit_code: *exit_code,
                                },
                            ))
                        } else {
                            control_event(wait.pane(), None, event).map(|event| {
                                ControlResponse::Data(ControlData::WaitEvent { event })
                            })
                        };
                        if response.is_some() {
                            break;
                        }
                    }
                }
            }
            if let Some(response) = response.or_else(|| wait_response(host, &wait, now)) {
                self.server.send_response(wait.client_key(), &response);
            } else {
                self.waits.push(wait);
            }
        }
        let results = host
            .runtime
            .protocol
            .as_mut()
            .map(|server| server.take_action_results())
            .unwrap_or_default();
        for action in std::mem::take(&mut self.actions) {
            if !self.server.has_client(action.client) {
                if let Some(server) = host.runtime.protocol.as_mut() {
                    server.cancel_action(action.session, action.request);
                }
                continue;
            }
            let response = if let Some((_, _, refusal)) =
                results.iter().find(|(session, request, _)| {
                    *session == action.session && *request == action.request
                }) {
                Some(match refusal {
                    Some(message) => error(
                        15,
                        format!("Application refused semantic action: {message}"),
                    ),
                    None => ControlResponse::Data(ControlData::ActionApplied {
                        session: action.session,
                        request_id: action.request,
                    }),
                })
            } else if now >= action.expires
                || !host
                    .runtime
                    .protocol
                    .as_ref()
                    .is_some_and(|server| server.has_session_id(action.session))
            {
                Some(error(15, "Semantic action outcome unknown; it may have applied. Reinspect before retrying"))
            } else {
                None
            };
            if let Some(response) = response {
                if let Some(server) = host.runtime.protocol.as_mut() {
                    server.cancel_action(action.session, action.request);
                }
                self.server.send_response(action.client, &response);
            } else {
                self.actions.push(action);
            }
        }
    }
}

fn wait_response(
    host: &HostState,
    wait: &PendingControlWait,
    now: Instant,
) -> Option<ControlResponse> {
    if wait.is_process_job() {
        let response = process_job_response(&host.runtime.manager, wait.pane());
        if !job_is_running(&response) {
            return Some(response);
        }
    } else {
        let Some(terminal) = host.runtime.manager.terminal(wait.pane()) else {
            return Some(error(6, "Pane closed while waiting"));
        };
        if let Some(sequence) = wait.command_sequence() {
            if let Some(outcome) = terminal.event_loop.shell_command_result(sequence) {
                return Some(shell_command_response(wait.pane(), sequence, outcome));
            }
        }
        if let Some(matcher) = wait.matcher() {
            let terminal = terminal.event_loop.terminal();
            let buffer = terminal.buffer();
            for line in 0..buffer.total_lines() {
                if let Some(col) = buffer
                    .row_at(line)
                    .and_then(|row| matcher.find_in(&row.text_trimmed()))
                {
                    return Some(ControlResponse::Data(ControlData::WaitMatched {
                        line,
                        col,
                    }));
                }
            }
        }
        if wait.is_quiet(now) {
            return Some(ControlResponse::Data(ControlData::WaitQuiet));
        }
    }
    wait.is_expired(now)
        .then_some(ControlResponse::Data(ControlData::WaitTimeout))
}

fn timeout(ms: u64) -> Result<Duration, ControlResponse> {
    if ms == 0 || ms > 86_400_000 {
        return Err(error(4, "Timeout must be between 1 and 86400000 ms"));
    }
    Ok(Duration::from_millis(ms))
}

fn error(code: u16, message: impl Into<String>) -> ControlResponse {
    ControlResponse::Error {
        code,
        message: message.into(),
    }
}

fn validate_spawn(
    command: &Option<String>,
    args: &[String],
    cwd: &Option<String>,
) -> Result<(), ControlResponse> {
    if command.is_none() && (!args.is_empty() || cwd.is_some()) {
        return Err(error(4, "args and working_dir require an explicit command"));
    }
    Ok(())
}

fn layout(
    host: &mut HostState,
    command: LayoutCommand,
) -> Result<ControlResponse, ControlResponse> {
    match host.execute(&Command::Layout { command }) {
        Reply::Error { message, .. } => Err(error(2, message)),
        _ => Ok(ControlResponse::Ok),
    }
}

fn spawned(
    host: &HostState,
    reply: Reply,
) -> Result<(u64, usize, Option<String>), ControlResponse> {
    match reply {
        Reply::Applied {
            pane: Some(pane),
            warning,
            ..
        } => host
            .runtime
            .manager
            .tabs()
            .iter()
            .position(|tab| tab.terminals.iter().any(|id| id.raw() as u64 == pane))
            .map(|index| (pane, index, warning))
            .ok_or_else(|| error(2, "Spawned pane no longer exists")),
        Reply::Error { message, .. } => Err(error(2, message)),
        _ => Err(error(2, "Spawn returned no pane identity")),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    use super::*;
    use crate::control::auth::read_auth_token;
    use crate::runtime::SessionRuntime;
    use crate::terminal_manager::TerminalManager;
    use ultty_protocol::control::{ControlEnvelope, OutputFormat};

    fn exchange(
        bridge: &mut HostControl,
        host: &mut HostState,
        request: ControlRequest,
    ) -> ControlResponse {
        let mut stream = UnixStream::connect(bridge.server.socket_path()).unwrap();
        let command = serde_json::to_vec(&ControlEnvelope {
            output_format: OutputFormat::Json,
            request,
        })
        .unwrap();
        stream.write_all(&command).unwrap();
        stream.write_all(b"\n").unwrap();
        stream.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut bytes = Vec::new();
        loop {
            let events = host.step(Instant::now(), false).unwrap();
            bridge.poll(host, &events).unwrap();
            host.runtime.cleanup_exited();
            let mut part = [0u8; 4096];
            match stream.read(&mut part) {
                Ok(0) => panic!("control stream closed before response"),
                Ok(len) => bytes.extend_from_slice(&part[..len]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("control read failed: {error}"),
            }
            if bytes.contains(&b'\n') {
                return serde_json::from_slice(&bytes).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "control response deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A host's control socket is named after the process, so tests that
    /// open one take turns.
    static HOST_SOCKET: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) fn host_socket_turn() -> std::sync::MutexGuard<'static, ()> {
        HOST_SOCKET
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn test_pending_waits_set_the_next_deadline() {
        let mut fixture = Fixture::new();
        let pane = fixture.open(Path::new("/bin/sh"), "sleep 30", &[]);
        assert_eq!(fixture.bridge.next_deadline(), None);
        let request = ControlRequest::WithToken {
            token: fixture.token.clone(),
            request: Box::new(ControlRequest::WaitFor {
                pattern: String::new(),
                regex: false,
                timeout_ms: 60_000,
                until: ultty_protocol::control::WaitCondition::Bell,
                target: Some(pane),
            }),
        };
        let mut stream = UnixStream::connect(fixture.bridge.server.socket_path()).unwrap();
        let envelope = ControlEnvelope {
            output_format: OutputFormat::Json,
            request,
        };
        stream
            .write_all(&serde_json::to_vec(&envelope).unwrap())
            .unwrap();
        stream.write_all(b"\n").unwrap();
        let asked = Instant::now();
        while fixture.bridge.next_deadline().is_none() {
            assert!(asked.elapsed() < Duration::from_secs(30));
            fixture.bridge.poll(&mut fixture.host, &[]).unwrap();
        }
        let deadline = fixture.bridge.next_deadline().unwrap();
        assert!(deadline >= asked + Duration::from_secs(60));
        assert!(deadline <= Instant::now() + Duration::from_secs(60));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_serving_host_with_nothing_due_sleeps() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};

        let _turn = host_socket_turn();
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let server = crate::attach::transport::Server::bind_at(directory.path(), "idle").unwrap();
        let owner = super::super::auth::new_owner().unwrap();
        let authority = super::super::auth::Authority::new("idle", owner.clone()).unwrap();
        let control = HostControl::new(owner.clone()).unwrap();
        let runtime = SessionRuntime::new(TerminalManager::empty(80, 24), None, (80, 24)).unwrap();
        let host = HostState::new(runtime, owner, [80, 24]).unwrap();
        // SAFETY: gettid has no preconditions and cannot fail.
        let thread = unsafe { libc::syscall(libc::SYS_gettid) };
        let status = format!("/proc/self/task/{thread}/status");
        let sleeps = move || -> u64 {
            std::fs::read_to_string(&status)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        let shutdown = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                let before = sleeps();
                std::thread::sleep(Duration::from_secs(2));
                let woken = sleeps() - before;
                shutdown.store(true, Ordering::Release);
                woken
            });
            crate::attach::host::serve_until(host, server, authority, control, &shutdown).unwrap();
            let woken = watcher.join().unwrap();
            assert!(
                woken < 40,
                "an idle host slept and woke {woken} times in 2 s"
            );
        });
    }

    #[test]
    fn test_host_control_real_dispatch_owner_capabilities_and_retained_job() {
        let _turn = host_socket_turn();
        let owner = super::super::auth::new_owner().unwrap();
        let runtime = SessionRuntime::new(TerminalManager::empty(80, 24), None, (80, 24)).unwrap();
        let mut host = HostState::new(runtime, owner.clone(), [80, 24]).unwrap();
        let mut bridge = HostControl::new(owner.clone()).unwrap();
        let token = read_auth_token(bridge.server.token_path()).unwrap();
        let authenticated = |request| ControlRequest::WithToken {
            token: token.clone(),
            request: Box::new(ControlRequest::WithOwner {
                owner: owner.clone(),
                request: Box::new(request),
            }),
        };
        assert!(matches!(
            exchange(&mut bridge, &mut host, ControlRequest::Describe),
            ControlResponse::Error { code: 403, .. }
        ));
        let description = exchange(
            &mut bridge,
            &mut host,
            authenticated(ControlRequest::Describe),
        );
        let ControlResponse::Data(ControlData::Description {
            owner: discovered,
            supported_operations,
            ..
        }) = description
        else {
            panic!("missing description");
        };
        assert_eq!(discovered, owner);
        assert!(supported_operations
            .iter()
            .any(|operation| operation == "invoke_action"));
        assert!(supported_operations
            .iter()
            .any(|operation| operation == "images"));
        assert!(!supported_operations
            .iter()
            .any(|operation| operation == "screenshot"));
        let wrong = ControlRequest::WithToken {
            token: token.clone(),
            request: Box::new(ControlRequest::WithOwner {
                owner: OwnerRef {
                    epoch: "wrong".into(),
                    ..owner.clone()
                },
                request: Box::new(ControlRequest::NewTab {
                    title: None,
                    command: Some("/bin/true".into()),
                    args: Vec::new(),
                    working_dir: None,
                    window: None,
                    pane: None,
                }),
            }),
        };
        assert!(matches!(
            exchange(&mut bridge, &mut host, wrong),
            ControlResponse::Error { code: 409, .. }
        ));
        assert_eq!(host.runtime.manager.tab_count(), 0);
        let opened = exchange(
            &mut bridge,
            &mut host,
            authenticated(ControlRequest::NewTab {
                title: Some("instant".into()),
                command: Some("/bin/sh".into()),
                args: vec!["-c".into(), "exit 7".into()],
                working_dir: None,
                window: None,
                pane: None,
            }),
        );
        let ControlResponse::Data(ControlData::TabOpened { pane, .. }) = opened else {
            panic!("spawn failed: {opened:?}");
        };
        let response = exchange(
            &mut bridge,
            &mut host,
            authenticated(ControlRequest::WaitJob {
                job: pane,
                timeout_ms: 1000,
            }),
        );
        assert!(
            matches!(response, ControlResponse::Data(ControlData::ProcessJob { job, outcome: ultty_protocol::control::ProcessJobOutcome::Exited { status: 7 }, .. }) if job == pane)
        );
        let repeated = exchange(
            &mut bridge,
            &mut host,
            authenticated(ControlRequest::JobStatus { job: pane }),
        );
        assert_eq!(response, repeated);
        assert!(matches!(
            exchange(
                &mut bridge,
                &mut host,
                authenticated(ControlRequest::Screenshot {
                    path: None,
                    window: None,
                    pane: None,
                })
            ),
            ControlResponse::Error { code: 5, .. }
        ));
    }

    /// A session host with one authenticated control bridge; `authenticated`
    /// wraps a request in its token and owner.
    struct Fixture {
        host: HostState,
        bridge: HostControl,
        token: String,
        owner: OwnerRef,
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_pane_policy(crate::config::PaneTokenPolicy::Off)
        }

        fn with_pane_policy(policy: crate::config::PaneTokenPolicy) -> Self {
            let turn = host_socket_turn();
            let owner = super::super::auth::new_owner().unwrap();
            let bridge = HostControl::new(owner.clone()).unwrap();
            let mut manager = TerminalManager::empty(80, 24);
            manager.set_pane_token_policy(policy, Some(bridge.capability_store()));
            let runtime = SessionRuntime::new(manager, None, (80, 24)).unwrap();
            let host = HostState::new(runtime, owner.clone(), [80, 24]).unwrap();
            let token = read_auth_token(bridge.server.token_path()).unwrap();
            Self {
                host,
                bridge,
                token,
                owner,
                _turn: turn,
            }
        }

        fn send(&mut self, request: ControlRequest) -> ControlResponse {
            let token = self.token.clone();
            self.send_with_token(&token, request)
        }

        fn send_with_token(&mut self, token: &str, request: ControlRequest) -> ControlResponse {
            let request = ControlRequest::WithToken {
                token: token.to_string(),
                request: Box::new(ControlRequest::WithOwner {
                    owner: self.owner.clone(),
                    request: Box::new(request),
                }),
            };
            exchange(&mut self.bridge, &mut self.host, request)
        }

        /// Open a tab running `program -c script args...`. Unless `program`
        /// is named like a shell, which `ListPanes` never reports, wait
        /// until it is the pane's foreground program.
        fn open(&mut self, program: &Path, script: &str, args: &[&Path]) -> u64 {
            let mut argv = vec!["-c".to_string(), script.to_string()];
            argv.push(program.display().to_string());
            argv.extend(args.iter().map(|arg| arg.display().to_string()));
            let opened = self.send(ControlRequest::NewTab {
                title: None,
                command: Some(program.display().to_string()),
                args: argv,
                working_dir: None,
                window: None,
                pane: None,
            });
            let ControlResponse::Data(ControlData::TabOpened { pane, .. }) = opened else {
                panic!("spawn failed: {opened:?}");
            };
            let name = program.file_name().unwrap().to_str().unwrap().to_string();
            if name == "sh" {
                return pane;
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let ControlResponse::Data(ControlData::Panes { panes }) =
                    self.send(ControlRequest::ListPanes)
                else {
                    panic!("no pane list");
                };
                let foreground = panes
                    .iter()
                    .find(|info| info.id == pane)
                    .and_then(|info| info.foreground.clone());
                if foreground.as_deref() == Some(name.as_str()) {
                    return pane;
                }
                assert!(
                    Instant::now() < deadline,
                    "pane {pane} never ran {name}: {foreground:?}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Pump the host until `sink` holds `expected`, or fail.
        fn await_sink(&mut self, sink: &Path, expected: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let events = self.host.step(Instant::now(), false).unwrap();
                self.bridge.poll(&mut self.host, &events).unwrap();
                let got = std::fs::read_to_string(sink).unwrap_or_default();
                if got == expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{} holds {got:?}, not {expected:?}",
                    sink.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// A pane script that appends each line it reads to `$1`, so what was
    /// typed into the pane can be read back.
    const SINK: &str = r#"while IFS= read -r line; do printf '%s\n' "$line" >> "$1"; done"#;

    /// A copy of a POSIX shell named `name`, so a pane can run a program whose
    /// process name is `name` without the real program. On macOS `/bin/sh` is a
    /// trampoline that re-execs `/bin/bash`, so copy `/bin/bash` directly.
    fn shell_named(dir: &Path, name: &str) -> std::path::PathBuf {
        let source = if cfg!(target_os = "macos") {
            "/bin/bash"
        } else {
            "/bin/sh"
        };
        let path = dir.join(name);
        std::fs::copy(source, &path).unwrap();
        path
    }

    fn send_text(text: &str, target: Option<u64>, through_multiplexer: bool) -> ControlRequest {
        ControlRequest::SendText {
            text: text.to_string(),
            target,
            through_multiplexer,
        }
    }

    fn untargeted_inputs() -> Vec<ControlRequest> {
        vec![
            send_text("untargeted\n", None, false),
            ControlRequest::SendKey {
                key: ultty_protocol::Key::Enter,
                modifiers: ultty_protocol::Modifiers::default(),
                target: None,
                through_multiplexer: true,
            },
            ControlRequest::SendRaw {
                data: b"raw\n".to_vec(),
                target: None,
                through_multiplexer: false,
            },
            ControlRequest::RunCommand {
                command: "echo".into(),
                args: vec!["run".into()],
                target: None,
                through_multiplexer: false,
            },
            ControlRequest::RunCommandAndWait {
                command: "echo wait".into(),
                timeout_ms: 1000,
                target: None,
                through_multiplexer: false,
            },
        ]
    }

    /// #241: input that names no pane reaches no PTY, alone or in a batch;
    /// named input, and reading without a target, still work.
    #[test]
    fn test_host_refuses_untargeted_input_before_any_pty() {
        let dir = tempfile::tempdir().unwrap();
        let sink = dir.path().join("sink");
        let mut fixture = Fixture::new();
        let pane = fixture.open(&shell_named(dir.path(), "reader"), SINK, &[&sink]);

        for request in untargeted_inputs() {
            let response = fixture.send(request.clone());
            let ControlResponse::Error { code, message } = response else {
                panic!("{request:?} was not refused: {response:?}");
            };
            assert_eq!(code, crate::control::common::TARGET_REQUIRED, "{message}");
            assert!(
                message.contains("--pane N") && message.contains("--focused"),
                "{message}"
            );
        }
        let batch = fixture.send(ControlRequest::Batch {
            commands: vec![
                send_text("batched-untargeted\n", None, false),
                send_text("batched\n", Some(pane), false),
            ],
        });
        let ControlResponse::Data(ControlData::BatchResults { results }) = batch else {
            panic!("batch failed: {batch:?}");
        };
        assert!(
            matches!(
                results.as_slice(),
                [
                    ControlResponse::Error {
                        code: crate::control::common::TARGET_REQUIRED,
                        ..
                    },
                    ControlResponse::Ok
                ]
            ),
            "{results:?}"
        );
        assert_eq!(
            fixture.send(send_text("named\n", Some(pane), false)),
            ControlResponse::Ok
        );
        fixture.await_sink(&sink, "batched\nnamed\n");

        let read = fixture.send(ControlRequest::GetText {
            include_scrollback: false,
            scrollback_lines: None,
            target: None,
        });
        assert!(
            matches!(read, ControlResponse::Text { .. }),
            "reading the focused pane needs no target: {read:?}"
        );
    }

    /// #241: input stops at a tmux, screen or zellij client unless the
    /// request asks to go through it; other programs are not refused.
    #[test]
    fn test_host_refuses_input_to_a_multiplexer_client_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        for name in ["tmux", "screen", "zellij"] {
            let sink = dir.path().join(format!("{name}.sink"));
            let pane = fixture.open(&shell_named(dir.path(), name), SINK, &[&sink]);
            for request in [
                send_text("stopped\n", Some(pane), false),
                ControlRequest::RunCommand {
                    command: "echo".into(),
                    args: Vec::new(),
                    target: Some(pane),
                    through_multiplexer: false,
                },
            ] {
                let response = fixture.send(request);
                let ControlResponse::Error { code, message } = response else {
                    panic!("input to {name} was not refused: {response:?}");
                };
                assert_eq!(
                    code,
                    crate::control::common::MULTIPLEXER_TARGET,
                    "{message}"
                );
                assert!(
                    message.contains(&format!("forwarded by {name}"))
                        && message.contains("--through-multiplexer"),
                    "{message}"
                );
            }
            assert_eq!(
                fixture.send(send_text("through\n", Some(pane), true)),
                ControlResponse::Ok
            );
            fixture.await_sink(&sink, "through\n");
        }

        let sink = dir.path().join("sh.sink");
        let pane = fixture.open(Path::new("/bin/sh"), SINK, &[&sink]);
        assert_eq!(
            fixture.send(send_text("plain\n", Some(pane), false)),
            ControlResponse::Ok
        );
        fixture.await_sink(&sink, "plain\n");
    }

    #[test]
    fn test_host_scoped_pane_capability_enforces_scope_and_permissions() {
        use crate::control::auth::SCOPE_DENIED;
        use ultty_protocol::control::{ControlPermission, ControlScope};

        let dir = tempfile::tempdir().unwrap();
        let sink_a = dir.path().join("a.sink");
        let sink_b = dir.path().join("b.sink");
        let mut fixture = Fixture::new();
        let pane_a = fixture.open(Path::new("/bin/sh"), SINK, &[&sink_a]);
        let pane_b = fixture.open(Path::new("/bin/sh"), SINK, &[&sink_b]);

        let issued_read = fixture.send(ControlRequest::IssueToken {
            scope: ControlScope::Pane { pane: pane_a },
            permissions: vec![ControlPermission::Read],
            label: Some("observer".into()),
            ttl_ms: None,
        });
        let ControlResponse::Data(ControlData::TokenIssued {
            grant: read_grant,
            token: read_token,
        }) = issued_read
        else {
            panic!("issue read token failed: {issued_read:?}");
        };

        let listed = fixture.send_with_token(&read_token, ControlRequest::ListPanes);
        let ControlResponse::Data(ControlData::Panes { panes }) = listed else {
            panic!("scoped list_panes failed: {listed:?}");
        };
        let ids: Vec<u64> = panes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![pane_a]);

        assert!(matches!(
            fixture.send_with_token(
                &read_token,
                ControlRequest::GetText {
                    include_scrollback: false,
                    scrollback_lines: None,
                    target: Some(pane_a),
                },
            ),
            ControlResponse::Text { .. }
        ));

        for denied in [
            ControlRequest::GetText {
                include_scrollback: false,
                scrollback_lines: None,
                target: Some(pane_b),
            },
            send_text("nope\n", Some(pane_a), false),
            send_text("nope\n", None, false),
            ControlRequest::ListTokens,
            ControlRequest::RevokeToken { id: read_grant.id },
            ControlRequest::IssueToken {
                scope: ControlScope::Pane { pane: pane_a },
                permissions: vec![ControlPermission::Input],
                label: None,
                ttl_ms: None,
            },
            ControlRequest::CloseTab { index: None },
            ControlRequest::GetInfo,
            ControlRequest::Subscribe { target: None },
        ] {
            let reply = fixture.send_with_token(&read_token, denied.clone());
            assert!(
                matches!(reply, ControlResponse::Error { code, .. } if code == SCOPE_DENIED),
                "expected SCOPE_DENIED for {denied:?}, got {reply:?}"
            );
        }

        let tokens_reply = fixture.send(ControlRequest::ListTokens);
        let json = serde_json::to_string(&tokens_reply).unwrap();
        assert!(!json.contains(&read_token), "list_tokens leaked secret");
        assert!(matches!(
            tokens_reply,
            ControlResponse::Data(ControlData::Tokens { ref grants }) if grants.len() == 1 && grants[0].id == read_grant.id
        ));

        let issued_rw = fixture.send(ControlRequest::IssueToken {
            scope: ControlScope::Pane { pane: pane_a },
            permissions: vec![ControlPermission::Read, ControlPermission::Input],
            label: Some("agent".into()),
            ttl_ms: None,
        });
        let ControlResponse::Data(ControlData::TokenIssued {
            grant: rw_grant,
            token: rw_token,
        }) = issued_rw
        else {
            panic!("issue rw token failed: {issued_rw:?}");
        };

        assert_eq!(
            fixture.send_with_token(&rw_token, send_text("scoped-ok\n", Some(pane_a), false)),
            ControlResponse::Ok
        );
        fixture.await_sink(&sink_a, "scoped-ok\n");

        assert!(matches!(
            fixture.send_with_token(&rw_token, send_text("blocked\n", Some(pane_b), false)),
            ControlResponse::Error { code, .. } if code == SCOPE_DENIED
        ));
        assert!(matches!(
            fixture.send_with_token(&rw_token, send_text("untargeted\n", None, false)),
            ControlResponse::Error {
                code: crate::control::common::TARGET_REQUIRED,
                ..
            }
        ));

        assert_eq!(
            fixture.send(ControlRequest::RevokeToken { id: rw_grant.id }),
            ControlResponse::Ok
        );
        assert!(matches!(
            fixture.send_with_token(&rw_token, ControlRequest::ListPanes),
            ControlResponse::Error { code: 403, .. }
        ));
    }

    #[test]
    fn test_host_scoped_tab_capability_pins_tab_identity_across_splits_and_closes() {
        use crate::control::auth::SCOPE_DENIED;
        use ultty_protocol::control::{ControlPermission, ControlScope, SplitDirection};

        let dir = tempfile::tempdir().unwrap();
        let sink_a = dir.path().join("tab0_a.sink");
        let sink_b = dir.path().join("tab1_b.sink");
        let mut fixture = Fixture::new();
        let pane_a = fixture.open(Path::new("/bin/sh"), SINK, &[&sink_a]);
        let pane_b = fixture.open(Path::new("/bin/sh"), SINK, &[&sink_b]);

        let split_reply = fixture.send(ControlRequest::SplitPane {
            direction: SplitDirection::Right,
            command: Some("/bin/sh".into()),
            args: vec![
                "-c".into(),
                SINK.into(),
                "/bin/sh".into(),
                sink_a.display().to_string(),
            ],
            working_dir: None,
            target: Some(pane_a),
        });
        let ControlResponse::Data(ControlData::PaneOpened {
            pane: pane_a2,
            tab_index: tab0_idx,
            ..
        }) = split_reply
        else {
            panic!("split failed: {split_reply:?}");
        };

        let issued = fixture.send(ControlRequest::IssueToken {
            scope: ControlScope::Tab {
                tab: tab0_idx as u64,
            },
            permissions: vec![ControlPermission::Read, ControlPermission::Input],
            label: Some("tab-agent".into()),
            ttl_ms: None,
        });
        let ControlResponse::Data(ControlData::TokenIssued { token, .. }) = issued else {
            panic!("issue tab token failed: {issued:?}");
        };

        let ControlResponse::Data(ControlData::Panes { panes }) =
            fixture.send_with_token(&token, ControlRequest::ListPanes)
        else {
            panic!("list_panes failed");
        };
        let ids: Vec<u64> = panes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![pane_a, pane_a2]);

        assert_eq!(
            fixture.send_with_token(&token, send_text("from-a\n", Some(pane_a), false)),
            ControlResponse::Ok
        );
        assert_eq!(
            fixture.send_with_token(&token, send_text("from-a2\n", Some(pane_a2), false)),
            ControlResponse::Ok
        );
        assert!(matches!(
            fixture.send_with_token(&token, send_text("no-tab1\n", Some(pane_b), false)),
            ControlResponse::Error { code, .. } if code == SCOPE_DENIED
        ));

        assert_eq!(
            fixture.send(ControlRequest::CloseTab {
                index: Some(tab0_idx),
            }),
            ControlResponse::Ok
        );
        let ControlResponse::Data(ControlData::Panes { panes }) =
            fixture.send_with_token(&token, ControlRequest::ListPanes)
        else {
            panic!("list_panes after close failed");
        };
        assert!(
            panes.is_empty(),
            "closing tab 0 must not shift tab-0 token onto tab 1: {panes:?}"
        );
        assert!(matches!(
            fixture.send_with_token(&token, send_text("no-shift\n", Some(pane_b), false)),
            ControlResponse::Error { code, .. } if code == SCOPE_DENIED
        ));
    }

    /// ADR 0032 Slice 2: when `scoped_pane_tokens` is enabled, each newly
    /// spawned pane automatically receives a pane-scoped `ULTTY_AUTH_TOKEN`
    /// that can inspect/drive only its own pane and is revoked when closed.
    #[test]
    fn test_host_auto_injects_pane_scoped_token_and_revokes_on_close() {
        use crate::config::PaneTokenPolicy;
        use crate::control::auth::{CAPABILITY_TOKEN_PREFIX, SCOPE_DENIED};
        use ultty_protocol::control::{PaneState, PaneStatus};

        const DUMP_TOKEN: &str = "printf '%s\\n' \"$ULTTY_AUTH_TOKEN\" > \"$1\"; sleep 30";

        let dir = tempfile::tempdir().unwrap();
        let tok_a_path = dir.path().join("tok_a");
        let tok_b_path = dir.path().join("tok_b");
        let mut fixture = Fixture::with_pane_policy(PaneTokenPolicy::ReadInput);

        let pane_a = fixture.open(Path::new("/bin/sh"), DUMP_TOKEN, &[&tok_a_path]);
        let pane_b = fixture.open(Path::new("/bin/sh"), DUMP_TOKEN, &[&tok_b_path]);

        let deadline = Instant::now() + Duration::from_secs(5);
        let tok_a = loop {
            if let Ok(text) = std::fs::read_to_string(&tok_a_path) {
                let trimmed = text.trim().to_string();
                if trimmed.starts_with(CAPABILITY_TOKEN_PREFIX) {
                    break trimmed;
                }
            }
            assert!(
                Instant::now() < deadline,
                "pane A never wrote ULTTY_AUTH_TOKEN"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let tok_b = loop {
            if let Ok(text) = std::fs::read_to_string(&tok_b_path) {
                let trimmed = text.trim().to_string();
                if trimmed.starts_with(CAPABILITY_TOKEN_PREFIX) {
                    break trimmed;
                }
            }
            assert!(
                Instant::now() < deadline,
                "pane B never wrote ULTTY_AUTH_TOKEN"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_ne!(tok_a, tok_b);

        let ControlResponse::Data(ControlData::Panes { panes }) =
            fixture.send_with_token(&tok_a, ControlRequest::ListPanes)
        else {
            panic!("pane A list_panes failed");
        };
        assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), vec![pane_a]);

        assert_eq!(
            fixture.send_with_token(
                &tok_a,
                ControlRequest::SetPaneStatus {
                    target: Some(pane_a),
                    status: Some(PaneStatus {
                        state: PaneState::Working,
                        label: "building".into(),
                        progress: None,
                        attention: false,
                    }),
                },
            ),
            ControlResponse::Ok
        );

        assert!(matches!(
            fixture.send_with_token(&tok_a, send_text("nope\n", Some(pane_b), false)),
            ControlResponse::Error { code, .. } if code == SCOPE_DENIED
        ));
        assert!(matches!(
            fixture.send_with_token(&tok_a, ControlRequest::ListTokens),
            ControlResponse::Error { code, .. } if code == SCOPE_DENIED
        ));

        let ControlResponse::Data(ControlData::Panes { panes: all_panes }) =
            fixture.send(ControlRequest::ListPanes)
        else {
            panic!("master list_panes failed");
        };
        let tab_a = all_panes.iter().find(|p| p.id == pane_a).unwrap().tab_index;
        assert_eq!(
            fixture.send(ControlRequest::CloseTab { index: Some(tab_a) }),
            ControlResponse::Ok
        );
        assert!(matches!(
            fixture.send_with_token(&tok_a, ControlRequest::ListPanes),
            ControlResponse::Error { code: 403, .. }
        ));
        assert!(matches!(
            fixture.send_with_token(&tok_b, ControlRequest::ListPanes),
            ControlResponse::Data(ControlData::Panes { .. })
        ));
    }

    /// ADR 0032 Slice 3: input to an `ssh` pane whose live OSC title indicates
    /// a remote multiplexer (`tmux`) is refused with `MULTIPLEXER_TARGET`
    /// unless `through_multiplexer: true` is set.
    #[test]
    fn test_host_refuses_input_to_remote_multiplexer_over_ssh_unless_asked() {
        const SSH_TMUX_TITLE: &str = "printf '\\033]2;work - tmux\\007'; cat >> \"$1\"";

        let dir = tempfile::tempdir().unwrap();
        let sink = dir.path().join("ssh.sink");
        let mut fixture = Fixture::new();
        let pane = fixture.open(&shell_named(dir.path(), "ssh"), SSH_TMUX_TITLE, &[&sink]);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let _ = fixture.host.step(Instant::now(), false);
            if let ControlResponse::Data(ControlData::Panes { panes }) =
                fixture.send(ControlRequest::ListPanes)
            {
                if panes
                    .iter()
                    .any(|p| p.id == pane && p.title == "work - tmux")
                {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "pane never received OSC title");
            std::thread::sleep(Duration::from_millis(20));
        }

        let response = fixture.send(send_text("blocked\n", Some(pane), false));
        let ControlResponse::Error { code, message } = response else {
            panic!("remote tmux over ssh was not refused: {response:?}");
        };
        assert_eq!(
            code,
            crate::control::common::MULTIPLEXER_TARGET,
            "{message}"
        );
        assert!(
            message.contains("remote tmux session (via ssh)")
                && message.contains("--through-multiplexer"),
            "{message}"
        );

        assert_eq!(
            fixture.send(send_text("allowed\n", Some(pane), true)),
            ControlResponse::Ok
        );
        fixture.await_sink(&sink, "allowed\n");
    }
}
