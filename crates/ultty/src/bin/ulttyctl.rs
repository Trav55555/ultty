use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use std::path::Path;

use ultty::control::audit::RequestSummary;
use ultty::control::format_response;
use ultty::control::paths::{control_dir, ControlEndpoint, InstanceError, InstanceRequest};
use ultty_protocol::control::{
    ControlData, ControlEnvelope, ControlEvent, ControlPermission, ControlRequest, ControlResponse,
    ControlScope, OutputFormat, OwnerRef, PaneState, PaneStatus, SplitDirection, WaitCondition,
};
use ultty_protocol::{Key, Modifiers, OverrideFormat, SemanticActionKind, MAX_OVERRIDE_SOURCE_LEN};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        std::process::exit(0);
    }

    if should_print_version(&args) {
        println!("{}", version_output());
        std::process::exit(0);
    }

    let use_json = args.iter().any(|a| a == "--json");
    let timeout_secs: u64 = args
        .windows(2)
        .find_map(|w| {
            if w[0] == "--read-timeout" {
                w[1].parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(5);

    let args: Vec<String> = args.into_iter().filter(|a| a != "--json").collect();
    let args = remove_flag_with_value(args, "--read-timeout");
    let (args, verbose) = take_switch(args, &["-v", "--verbose"]);
    let verbose = Verbose(verbose);
    let (args, focused) = take_switch(args, &["--focused"]);
    let (args, through_multiplexer) = take_switch(args, &["--through-multiplexer"]);
    let (args, pid_flag) = match take_pid_flag(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    let instance = match instance_request(pid_flag) {
        Ok(instance) => instance,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };
    if args.first().map(String::as_str) == Some("mcp") {
        if args.len() != 1 {
            eprintln!("error: instance flags must precede mcp");
            std::process::exit(2);
        }
        std::process::exit(match run_mcp(instance, verbose) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        });
    }

    let mut request = match parse_cli_request(&args) {
        Ok(request) => request,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    let resolve_focused = match address_input(&mut request, focused, through_multiplexer) {
        Ok(resolve_focused) => resolve_focused,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    let caller_pane = if pid_flag.is_none() { own_pane() } else { None };
    default_split_target(&mut request, caller_pane);
    default_window_target(&mut request, caller_pane);
    let read_timeout = read_timeout_for(&request, timeout_secs);
    let endpoint = match find_instance(instance, verbose) {
        Ok(endpoint) => endpoint,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    };
    let subscribe = matches!(
        request,
        ControlRequest::Subscribe { .. } | ControlRequest::SubscribeV2 { .. }
    );
    let token = read_auth_token(&endpoint.token, verbose);
    if resolve_focused {
        match focused_pane(&endpoint.socket, token.clone(), timeout_secs) {
            Ok(pane) => {
                verbose.note(format_args!("--focused: pane {pane}, as panes reports it"));
                set_target(&mut request, pane).expect("input requests take a pane target");
            }
            Err(e) => {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
        }
    }
    let request = with_auth_token(request, token);
    verbose.request(&request);
    // Always ask for JSON so the reply can be parsed and the exit status set
    // from it; text output is rendered here with the server's formatter.
    let envelope = ControlEnvelope {
        output_format: OutputFormat::Json,
        request,
    };
    let command =
        serde_json::to_string(&envelope).expect("control request envelope should serialize");

    if subscribe {
        verbose.note("streaming events until ultty closes the connection");
        match stream_events(&endpoint.socket, &command, &mut std::io::stdout()) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("error: {}", e);
                std::process::exit(1);
            }
        }
    }

    let started = Instant::now();
    let response = match send_command(&endpoint.socket, &command, read_timeout)
        .and_then(|raw| parse_response(&raw))
        .inspect(|response| verbose.response(response, started.elapsed()))
    {
        Ok(response) => response,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    };
    let format = if use_json {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    };
    if let ControlResponse::Data(
        ControlData::TabOpened {
            warning: Some(warning),
            ..
        }
        | ControlData::PaneOpened {
            warning: Some(warning),
            ..
        }
        | ControlData::WindowOpened {
            warning: Some(warning),
            ..
        },
    ) = &response
    {
        eprintln!("warning: {warning}");
    }
    print!("{}", format_response(&response, format));
    std::process::exit(exit_status(&response));
}

/// Socket read timeout for `request`: long enough to outlast a `wait-for`,
/// which the server answers only when its own timeout runs out.
fn read_timeout_for(request: &ControlRequest, read_timeout_secs: u64) -> u64 {
    const WAIT_FOR_MARGIN_SECS: u64 = 5;
    // The server gives the app 5 s to answer an override push.
    const OVERRIDE_REPLY_SECS: u64 = 5;
    match request {
        ControlRequest::WaitFor { timeout_ms, .. }
        | ControlRequest::RunCommandAndWait { timeout_ms, .. }
        | ControlRequest::WaitJob { timeout_ms, .. } => {
            read_timeout_secs.max(timeout_ms.div_ceil(1000) + WAIT_FOR_MARGIN_SECS)
        }
        ControlRequest::PushOverride { .. }
        | ControlRequest::ClearOverride { .. }
        | ControlRequest::InvokeAction { .. } => {
            read_timeout_secs.max(OVERRIDE_REPLY_SECS + WAIT_FOR_MARGIN_SECS)
        }
        _ => read_timeout_secs,
    }
}

/// Parse the server's JSON reply. An empty reply means the server closed the
/// connection without answering, which is an error, not a silent success.
fn parse_response(raw: &str) -> Result<ControlResponse, String> {
    if raw.trim().is_empty() {
        return Err("ultty closed the connection without replying".to_string());
    }
    serde_json::from_str(raw.trim()).map_err(|e| format!("unreadable reply from ultty: {}", e))
}

/// Whether `response` should make ulttyctl exit non-zero: an error, or a
/// `wait-for` that timed out.
/// ulttyctl's exit status for `response`: 1 for an error or a timed-out
/// wait, the command's own status for `wait-for --command-done`, else 0.
fn exit_status(response: &ControlResponse) -> i32 {
    if response_is_failure(response) {
        return 1;
    }
    match response {
        ControlResponse::Data(ControlData::ProcessJob {
            outcome: ultty_protocol::control::ProcessJobOutcome::Exited { status: code },
            ..
        })
        | ControlResponse::Data(ControlData::WaitEvent {
            event:
                ControlEvent::CommandFinished {
                    exit_code: Some(code),
                    ..
                },
        })
        | ControlResponse::Data(ControlData::LastCommand {
            exit_code: Some(code),
            running: false,
            ..
        })
        | ControlResponse::Data(ControlData::ShellCommandFinished {
            exit_code: Some(code),
            ..
        }) => {
            if (0..=255).contains(code) {
                *code
            } else {
                1
            }
        }
        _ => 0,
    }
}

fn response_is_failure(response: &ControlResponse) -> bool {
    matches!(
        response,
        ControlResponse::Error { .. }
            | ControlResponse::Data(ControlData::WaitTimeout | ControlData::ResyncRequired { .. })
            | ControlResponse::Data(ControlData::ProcessJob {
                outcome: ultty_protocol::control::ProcessJobOutcome::Closed,
                ..
            })
    )
}

/// The instance to ask for: `--pid` exactly, else the Ultty this command
/// runs inside (`ULTTY_PID`), else the newest.
fn instance_request(pid_flag: Option<u32>) -> Result<InstanceRequest, String> {
    select_instance(pid_flag, std::env::var_os("ULTTY_PID"))
}

fn select_instance(
    pid_flag: Option<u32>,
    environment: Option<std::ffi::OsString>,
) -> Result<InstanceRequest, String> {
    if let Some(pid) = pid_flag {
        return Ok(InstanceRequest::Exact(pid));
    }
    Ok(match selected_pid(environment)? {
        Some(pid) => InstanceRequest::Own(pid),
        None => InstanceRequest::Newest,
    })
}

/// Find exactly the selected instance. Only absent selection discovers newest.
fn find_instance(request: InstanceRequest, verbose: Verbose) -> Result<ControlEndpoint, String> {
    let dir = control_dir().map_err(|e| format!("cannot use the control directory: {}", e))?;
    verbose.note(format_args!("control directory {}", dir.display()));
    match ultty::control::paths::find_instance(&dir, request) {
        Ok(found) => {
            verbose.instance(request, &dir, &found.endpoint);
            Ok(found.endpoint)
        }
        Err(e) => Err(instance_error_message(e, request, &dir)),
    }
}

/// `-v`: narrate on stderr how ulttyctl picks an instance and what it
/// sends, without ever printing a token or the text a request carries.
#[derive(Debug, Clone, Copy)]
struct Verbose(bool);

impl Verbose {
    fn note(self, message: impl std::fmt::Display) {
        if self.0 {
            eprintln!("ulttyctl: {message}");
        }
    }

    fn instance(self, request: InstanceRequest, dir: &Path, endpoint: &ControlEndpoint) {
        if !self.0 {
            return;
        }
        let pid = endpoint
            .pid()
            .map_or_else(|| "?".to_owned(), |pid| pid.to_string());
        match request {
            InstanceRequest::Exact(_) => {
                self.note(format_args!("instance pid {pid}, named by --pid"))
            }
            InstanceRequest::Own(_) => self.note(format_args!(
                "instance pid {pid}, named by ULTTY_PID (the ultty this shell runs in)"
            )),
            InstanceRequest::Newest => {
                let skipped: Vec<String> = ultty::control::paths::running_instance_candidates(dir)
                    .into_iter()
                    .take_while(|candidate| candidate != endpoint)
                    .filter_map(|candidate| candidate.pid())
                    .map(|pid| pid.to_string())
                    .collect();
                self.note(format_args!(
                    "instance pid {pid}, the newest listening ultty (no --pid or ULTTY_PID)"
                ));
                if !skipped.is_empty() {
                    self.note(format_args!(
                        "skipped newer sockets that are not listening: pid {}",
                        skipped.join(", ")
                    ));
                }
            }
        }
        self.note(format_args!("socket {}", endpoint.socket.display()));
    }

    fn request(self, request: &ControlRequest) {
        self.note(format_args!("request {}", RequestSummary::of(request)));
    }

    fn response(self, response: &ControlResponse, elapsed: Duration) {
        let kind = match response {
            ControlResponse::Ok => "ok".to_owned(),
            ControlResponse::Text { .. } => "text".to_owned(),
            ControlResponse::Error { code, .. } => format!("error code={code}"),
            ControlResponse::Data(data) => serde_json::to_value(data)
                .ok()
                .and_then(|value| value.get("type")?.as_str().map(str::to_owned))
                .map_or_else(|| "data".to_owned(), |kind| format!("data {kind}")),
        };
        self.note(format_args!(
            "response {kind} in {:.1} ms",
            elapsed.as_secs_f64() * 1000.0
        ));
    }
}

fn instance_error_message(error: InstanceError, request: InstanceRequest, dir: &Path) -> String {
    let named_by = match request {
        InstanceRequest::Own(_) => " (ULTTY_PID)",
        InstanceRequest::Exact(_) => " (--pid)",
        InstanceRequest::Newest => "",
    };
    match error {
        InstanceError::NotListening(pid) => format!(
            "ultty {pid}{named_by} has no control socket yet in {}; not using another instance",
            dir.display()
        ),
        InstanceError::NotRunning(pid) => {
            format!("ultty {pid}{named_by} is not running; refusing to target another instance")
        }
        InstanceError::NoneRunning => format!(
            "no running ultty has a control socket in {} (is it running?)",
            dir.display()
        ),
    }
}

fn selected_pid(value: Option<std::ffi::OsString>) -> Result<Option<u32>, String> {
    value
        .map(|value| {
            value
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|pid| *pid != 0)
                .ok_or_else(|| "ULTTY_PID must select a positive numeric process id".to_string())
        })
        .transpose()
}

/// Read the control auth token that instance wrote at startup, if any.
///
/// `ULTTY_AUTH_TOKEN` overrides the file so scripts can pass a token in
/// explicitly.
fn read_auth_token(token_path: &Path, verbose: Verbose) -> Option<String> {
    if let Ok(token) = std::env::var("ULTTY_AUTH_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            verbose.note("auth token from ULTTY_AUTH_TOKEN");
            return Some(token);
        }
    }
    let token = std::fs::read_to_string(token_path)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty());
    verbose.note(format_args!(
        "auth token file {} ({})",
        token_path.display(),
        if token.is_some() {
            "read"
        } else {
            "missing or empty; sending without a token"
        }
    ));
    token
}

/// Wrap a request so it authenticates in the same round trip.
///
/// An explicit `auth` command is sent as-is, and without a token the
/// request goes out unwrapped (the server will reject it with a clear
/// error rather than ulttyctl guessing).
fn with_auth_token(request: ControlRequest, token: Option<String>) -> ControlRequest {
    match (request, token) {
        (request @ ControlRequest::Authenticate { .. }, _) => request,
        (request, Some(token)) => ControlRequest::WithToken {
            token,
            request: Box::new(request),
        },
        (request, None) => request,
    }
}

/// Global flags that take no value, which go before the command.
const GLOBAL_SWITCHES: [&str; 4] = ["-v", "--verbose", "--focused", "--through-multiplexer"];

/// Take the switch spelled any of `names` from among the global flags
/// before the command, so text a command takes is never mistaken for it.
fn take_switch(mut args: Vec<String>, names: &[&str]) -> (Vec<String>, bool) {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            name if names.contains(&name) => {
                args.remove(index);
                return (args, true);
            }
            "--pane" | "--window" | "--pid" => index += 2,
            switch if GLOBAL_SWITCHES.contains(&switch) => index += 1,
            _ => break,
        }
    }
    (args, false)
}

/// What [`address_input`] says when input names no pane.
const INPUT_TARGET_REQUIRED: &str = "input commands need a target pane: name a pane with \
--pane N (ulttyctl panes lists them) or pass --focused";

/// Check how `request` is addressed before anything is sent (#241): input
/// commands must name their pane with `--pane`, or ask for the focused
/// one with `--focused`; nothing defaults input to the focused pane, nor
/// to `ULTTY_PANE`, which is ulttyctl's own pane. `--through-multiplexer`
/// lets input pass a tmux, screen or zellij client. Returns whether the
/// focused pane must be looked up and named.
fn address_input(
    request: &mut ControlRequest,
    focused: bool,
    through_multiplexer: bool,
) -> Result<bool, String> {
    if through_multiplexer && !request.set_through_multiplexer(true) {
        return Err("--through-multiplexer only applies to input commands \
            (send-text, send-key, send-raw, run, run-wait)"
            .to_string());
    }
    let Some(input) = request.pty_input() else {
        return Ok(false);
    };
    match (input.target, focused) {
        (Some(_), true) => Err("--focused and --pane both name a pane; pass one".to_string()),
        (Some(_), false) => Ok(false),
        (None, true) => Ok(true),
        (None, false) => Err(INPUT_TARGET_REQUIRED.to_string()),
    }
}

/// The id of the focused pane, as `panes` (`ListPanes`) marks it.
fn focused_pane(socket: &Path, token: Option<String>, timeout_secs: u64) -> Result<u64, String> {
    let envelope = ControlEnvelope {
        output_format: OutputFormat::Json,
        request: with_auth_token(ControlRequest::ListPanes, token),
    };
    let command =
        serde_json::to_string(&envelope).expect("control request envelope should serialize");
    match parse_response(&send_command(socket, &command, timeout_secs)?)? {
        ControlResponse::Data(ControlData::Panes { panes }) => panes
            .iter()
            .find(|pane| pane.focused)
            .map(|pane| pane.id)
            .ok_or_else(|| "--focused: no pane is focused; name one with --pane N".to_string()),
        ControlResponse::Error { code, message } => Err(format!(
            "--focused: listing panes failed (code {code}): {message}"
        )),
        other => Err(format!("--focused: unexpected reply to panes: {other:?}")),
    }
}

/// Take `--pid <pid>` from among the global flags before the command, like
/// `--pane`, so it is never mistaken for text a command takes.
fn take_pid_flag(mut args: Vec<String>) -> Result<(Vec<String>, Option<u32>), String> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "--pid" => {
                let pid = args
                    .get(index + 1)
                    .ok_or_else(|| "--pid requires the pid of a running ultty".to_string())?
                    .parse()
                    .map_err(|_| "--pid requires a numeric pid".to_string())?;
                if pid == 0 {
                    return Err("--pid requires a positive numeric pid".into());
                }
                args.drain(index..index + 2);
                return Ok((args, Some(pid)));
            }
            "--pane" | "--window" => index += 2,
            switch if GLOBAL_SWITCHES.contains(&switch) => index += 1,
            _ => break,
        }
    }
    Ok((args, None))
}

fn remove_flag_with_value(args: Vec<String>, flag: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == flag {
            skip_next = true;
            continue;
        }
        result.push(arg);
    }
    result
}

fn parse_job(args: &[String]) -> Result<u64, String> {
    args.get(1)
        .and_then(|job| job.parse().ok())
        .ok_or_else(|| "a numeric job ID is required".into())
}

fn parse_cli_request(args: &[String]) -> Result<ControlRequest, String> {
    // `--pane <id>` and `--window <id>` come before the command, so they can
    // never be mistaken for part of the text that send-text or search take.
    let mut pane_flag: Option<u64> = None;
    let mut window_flag: Option<u64> = None;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "--pane" => {
                let id = args
                    .get(index + 1)
                    .ok_or_else(|| "--pane requires a pane id (see `ulttyctl panes`)".to_string())?
                    .parse()
                    .map_err(|_| "--pane requires a numeric pane id".to_string())?;
                pane_flag = Some(id);
                index += 2;
            }
            "--window" => {
                let id = args
                    .get(index + 1)
                    .ok_or_else(|| {
                        "--window requires a window id (see `ulttyctl windows`)".to_string()
                    })?
                    .parse()
                    .map_err(|_| "--window requires a numeric window id".to_string())?;
                window_flag = Some(id);
                index += 2;
            }
            _ => break,
        }
    }
    let args = &args[index..];

    let command = args
        .first()
        .ok_or_else(|| "missing command".to_string())?
        .as_str();
    let rest = &args[1..];

    let mut request = match command {
        "ping" => Ok(ControlRequest::Ping),
        "version" => Ok(ControlRequest::Version),
        "info" => Ok(ControlRequest::GetInfo),
        "windows" if rest.is_empty() => Ok(ControlRequest::ListWindows),
        "windows" => Err("usage: windows".to_string()),
        "new-window" => Ok(ControlRequest::NewWindow {
            title: None,
            command: rest.first().cloned(),
            args: rest.iter().skip(1).cloned().collect(),
            working_dir: None,
        }),
        "close-window" => match rest {
            [id] => Ok(ControlRequest::CloseWindow {
                window: id
                    .parse()
                    .map_err(|_| "close-window requires a numeric window id".to_string())?,
            }),
            _ => Err("usage: close-window <window>".to_string()),
        },
        "move-tab" => parse_move_tab(rest),
        "toggle-quick" if rest.is_empty() => Ok(ControlRequest::ToggleQuick {
            activation_token: ultty::control::single_instance::current_activation_token(),
        }),
        "toggle-quick" => Err("usage: toggle-quick".to_string()),
        "show-quick" if rest.is_empty() => Ok(ControlRequest::ShowQuick {
            activation_token: ultty::control::single_instance::current_activation_token(),
        }),
        "show-quick" => Err("usage: show-quick".to_string()),
        "hide-quick" if rest.is_empty() => Ok(ControlRequest::HideQuick),
        "hide-quick" => Err("usage: hide-quick".to_string()),
        "tabs" => Ok(ControlRequest::ListTabs),
        "panes" => Ok(ControlRequest::ListPanes),
        "text" => Ok(ControlRequest::GetText {
            include_scrollback: rest.iter().any(|arg| arg == "--scrollback"),
            scrollback_lines: None,
            target: None,
        }),
        "selection" => Ok(ControlRequest::GetSelection { target: None }),
        "send-text" => {
            let text = rest.join(" ");
            if text.is_empty() {
                Err("send-text requires text".to_string())
            } else {
                Ok(ControlRequest::SendText {
                    text,
                    target: None,
                    through_multiplexer: false,
                })
            }
        }
        "send-key" => {
            let key = parse_key(
                rest.first()
                    .ok_or_else(|| "send-key requires a key".to_string())?,
            )
            .ok_or_else(|| "unknown key".to_string())?;
            let modifiers = parse_modifiers(rest.get(1).map(String::as_str).unwrap_or(""));
            Ok(ControlRequest::SendKey {
                key,
                modifiers,
                target: None,
                through_multiplexer: false,
            })
        }
        "send-raw" => {
            let hex = rest.join("");
            let data = hex_decode(&hex).ok_or_else(|| "send-raw requires valid hex".to_string())?;
            Ok(ControlRequest::SendRaw {
                data,
                target: None,
                through_multiplexer: false,
            })
        }
        "new-tab" => Ok(ControlRequest::NewTab {
            title: None,
            command: rest.first().cloned(),
            args: rest.iter().skip(1).cloned().collect(),
            working_dir: None,
            window: None,
            pane: None,
        }),
        "split" => parse_split(rest),
        "lua" => match rest.first().map(String::as_str) {
            Some("open") => {
                let open = LuaOpen::parse(&rest[1..])?;
                let cwd = std::env::current_dir()
                    .map_err(|e| format!("cannot find the current directory: {e}"))?;
                open.check(&cwd)?;
                Ok(open.request(&lua_runner(), &cwd))
            }
            _ => Err(LuaOpen::USAGE.to_string()),
        },
        "switch-tab" => {
            let index = parse_display_tab_index(
                rest.first()
                    .ok_or_else(|| "switch-tab requires an index".to_string())?,
            )
            .ok_or_else(|| "switch-tab index must be 1 or greater".to_string())?;
            Ok(ControlRequest::SwitchTab { index })
        }
        "close-tab" => Ok(ControlRequest::CloseTab {
            index: rest.first().and_then(|arg| parse_display_tab_index(arg)),
        }),
        "focus" => Ok(ControlRequest::FocusWindow {
            window: None,
            pane: None,
        }),
        "workspace" => match rest {
            [action] if action == "list" => Ok(ControlRequest::WorkspaceList),
            [action, name] if action == "save" => {
                Ok(ControlRequest::WorkspaceSave { name: name.clone() })
            }
            _ => Err(
                "usage: workspace list | workspace save <name>; open with ultty --workspace <name>"
                    .to_string(),
            ),
        },
        "focus-pane" => match rest {
            [target] => Ok(ControlRequest::FocusPane {
                target: pane_id(target)?,
            }),
            _ => Err("usage: focus-pane <pane>".to_string()),
        },
        "zoom-pane" => match rest {
            [target] => Ok(ControlRequest::ZoomPane {
                target: pane_id(target)?,
                zoomed: true,
            }),
            [target, state] if state == "on" || state == "off" => Ok(ControlRequest::ZoomPane {
                target: pane_id(target)?,
                zoomed: state == "on",
            }),
            _ => Err("usage: zoom-pane <pane> [on|off]".to_string()),
        },
        "swap-panes" => match rest {
            [first, second] => Ok(ControlRequest::SwapPanes {
                first: pane_id(first)?,
                second: pane_id(second)?,
            }),
            _ => Err("usage: swap-panes <first> <second>".to_string()),
        },
        "fullscreen" => Ok(ControlRequest::ToggleFullscreen {
            window: None,
            pane: None,
        }),
        "opacity" => {
            let opacity = rest
                .first()
                .ok_or_else(|| "opacity requires a value".to_string())?
                .parse()
                .map_err(|_| "opacity requires a number".to_string())?;
            Ok(ControlRequest::SetOpacity {
                opacity,
                window: None,
                pane: None,
            })
        }
        "run" => {
            let command = rest
                .first()
                .ok_or_else(|| "run requires a command".to_string())?
                .clone();
            Ok(ControlRequest::RunCommand {
                command,
                args: rest.iter().skip(1).cloned().collect(),
                target: None,
                through_multiplexer: false,
            })
        }
        "run-wait" => parse_run_and_wait(rest),
        "program-status" if rest.is_empty() => Ok(ControlRequest::ProgramStatus { target: None }),
        "program-status" => Err("usage: program-status".to_string()),
        "resize" => {
            let width = rest
                .first()
                .ok_or_else(|| "resize requires width and height".to_string())?
                .parse()
                .map_err(|_| "resize width must be a number".to_string())?;
            let height = rest
                .get(1)
                .ok_or_else(|| "resize requires width and height".to_string())?
                .parse()
                .map_err(|_| "resize height must be a number".to_string())?;
            Ok(ControlRequest::Resize {
                width,
                height,
                window: None,
                pane: None,
            })
        }
        "screenshot" => Ok(ControlRequest::Screenshot {
            path: rest.first().cloned(),
            window: None,
            pane: None,
        }),
        "search" => {
            let pattern = rest.join(" ");
            if pattern.is_empty() {
                Err("search requires a pattern".to_string())
            } else {
                Ok(ControlRequest::Search {
                    pattern,
                    regex: false,
                    case_sensitive: false,
                    include_scrollback: true,
                    target: None,
                })
            }
        }
        "wait-for" => parse_wait_for(rest),
        "job-status" => Ok(ControlRequest::JobStatus {
            job: parse_job(args)?,
        }),
        "wait-job" => {
            let job = parse_job(args)?;
            let timeout_ms = match args.get(2).map(String::as_str) {
                None => 30_000,
                Some("--timeout") if args.len() == 4 => args[3]
                    .parse::<u64>()
                    .ok()
                    .filter(|timeout| (1..=86_400_000).contains(timeout))
                    .ok_or("job timeout must be between 1 and 86400000 ms")?,
                _ => return Err("wait-job takes <job> [--timeout <ms>]".into()),
            };
            Ok(ControlRequest::WaitJob { job, timeout_ms })
        }
        "describe" => Ok(ControlRequest::Describe),
        "subscribe" => Ok(ControlRequest::Subscribe { target: None }),
        "subscribe-v2" => {
            let cursor = match args.get(1).map(String::as_str) {
                None => None,
                Some("--cursor") if args.len() == 3 => Some(
                    serde_json::from_str(&args[2])
                        .map_err(|error| format!("invalid event cursor JSON: {error}"))?,
                ),
                _ => return Err("subscribe-v2 takes optional --cursor '<cursor JSON>'".into()),
            };
            Ok(ControlRequest::SubscribeV2 {
                cursor,
                target: None,
            })
        }
        "last-command" => {
            let tail_lines = match rest {
                [] => None,
                [flag, lines] if flag == "--tail" => Some(
                    lines
                        .parse()
                        .map_err(|_| "--tail requires a number of lines".to_string())?,
                ),
                _ => return Err("usage: last-command [--tail <lines>]".to_string()),
            };
            Ok(ControlRequest::LastCommand {
                tail_lines,
                target: None,
            })
        }
        "invoke-action" => match rest {
            [pane, session, generation, region, widget_id, action] => {
                if !ultty_protocol::valid_action_widget_id(widget_id) {
                    return Err("invalid widget identity".into());
                }
                let action = match action.as_str() {
                    "focus" => SemanticActionKind::Focus,
                    "activate" => SemanticActionKind::Activate,
                    _ => return Err("action must be focus or activate".into()),
                };
                Ok(ControlRequest::InvokeAction {
                    target: pane.parse().map_err(|_| "pane must be a numeric ID")?,
                    session: session.parse().map_err(|_| "session must be a numeric ID")?,
                    expected_generation: generation.parse().map_err(|_| "generation must be a numeric ID")?,
                    region: region.parse().map_err(|_| "region must be a u32 ID")?,
                    widget_id: widget_id.clone(), action,
                })
            }
            _ => Err("usage: invoke-action <pane> <session> <generation> <region> <widget-id> <focus|activate>".into()),
        },
        "regions" if rest.is_empty() => Ok(ControlRequest::Regions { target: None }),
        "images" if rest.is_empty() => Ok(ControlRequest::Images { target: None }),
        "images" => Err("usage: images".to_string()),
        "regions" => Err("usage: regions".to_string()),
        "override" => parse_override(rest),
        "status" => parse_status(rest),
        "token" => parse_token(rest),
        "auth" => Ok(ControlRequest::Authenticate {
            token: rest
                .first()
                .ok_or_else(|| "auth requires a token".to_string())?
                .clone(),
        }),
        _ => Err(format!("unknown command: {}", command)),
    }?;

    if let Some(id) = pane_flag {
        set_target(&mut request, id)?;
    }
    if let Some(id) = window_flag {
        set_window_target(&mut request, id)?;
    }
    if matches!(
        request,
        ControlRequest::MoveTab {
            window: None,
            new_window: false,
            ..
        }
    ) {
        return Err("usage: move-tab <tab> --window <id> | --new-window".to_string());
    }
    Ok(request)
}

fn parse_run_and_wait(args: &[String]) -> Result<ControlRequest, String> {
    let (timeout_ms, command) = if args.first().is_some_and(|arg| arg == "--timeout") {
        let timeout = args
            .get(1)
            .and_then(|arg| arg.parse::<u64>().ok())
            .filter(|timeout| (1..=86_400_000).contains(timeout))
            .ok_or_else(|| "--timeout must be between 1 and 86400000 ms".to_string())?;
        (timeout, &args[2..])
    } else {
        (30_000, args)
    };
    if command.is_empty() {
        return Err("usage: run-wait [--timeout <ms>] <shell text>".to_string());
    }
    Ok(ControlRequest::RunCommandAndWait {
        command: command.join(" "),
        timeout_ms,
        target: None,
        through_multiplexer: false,
    })
}

fn pane_id(value: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| "pane id must be a non-negative integer".to_string())
}

const OVERRIDE_USAGE: &str = "usage: override push <file> | override clear";

/// `override push FILE` (Luau when FILE ends in `.luau`, TOML otherwise) or
/// `override clear`: an override for the native app in the pane (ADR 0023
/// §9). The file is read here, so the app sees it even when its directory
/// is not the terminal's.
fn parse_override(args: &[String]) -> Result<ControlRequest, String> {
    match args {
        [push, file] if push == "push" => {
            let path = Path::new(file);
            let source = read_override_source(path)?;
            Ok(ControlRequest::PushOverride {
                format: OverrideFormat::for_path(path),
                source,
                target: None,
            })
        }
        [clear] if clear == "clear" => Ok(ControlRequest::ClearOverride { target: None }),
        _ => Err(OVERRIDE_USAGE.to_string()),
    }
}

/// The text of the override file at `path`, within the push limit.
fn read_override_source(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() > MAX_OVERRIDE_SOURCE_LEN {
        return Err(format!(
            "{}: {} bytes; an override is at most {MAX_OVERRIDE_SOURCE_LEN}",
            path.display(),
            bytes.len()
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{}: not UTF-8 text", path.display()))
}

/// `split [right|down] [cmd args...]`: a pane next to the focused one.
fn parse_split(args: &[String]) -> Result<ControlRequest, String> {
    let (direction, rest) = match args.first().map(String::as_str) {
        Some("right") => (SplitDirection::Right, &args[1..]),
        Some("down") => (SplitDirection::Down, &args[1..]),
        Some(flag) if flag.starts_with('-') => {
            return Err("usage: split [right|down] [cmd] [args]".to_string())
        }
        _ => (SplitDirection::Right, args),
    };
    Ok(ControlRequest::SplitPane {
        direction,
        command: rest.first().cloned(),
        args: rest.iter().skip(1).cloned().collect(),
        working_dir: None,
        target: None,
    })
}

/// `lua open [--split right|down] [--exec CMD]... [--allow-exec] [--log FILE]
/// [--] FILE`: a Luau tool in a pane of its own (ADR 0024 §2).
#[derive(Debug, PartialEq, Default)]
struct LuaOpen {
    script: String,
    split: Option<SplitDirection>,
    /// Command-line prefixes `run{}` may start; `allow_exec` lets it start
    /// anything.
    exec: Vec<String>,
    allow_exec: bool,
    log: Option<String>,
}

impl LuaOpen {
    const USAGE: &'static str =
        "usage: lua open <file> [--split right|down] [--exec <cmd>]... [--allow-exec] [--log <file>]";

    fn parse(args: &[String]) -> Result<Self, String> {
        let mut open = LuaOpen::default();
        let mut script = None;
        let mut options_over = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = |flag: &str| {
                args.next()
                    .cloned()
                    .ok_or_else(|| format!("{flag} needs a value\n{}", Self::USAGE))
            };
            match arg.as_str() {
                "--" if !options_over => options_over = true,
                "--split" if !options_over => {
                    open.split = Some(match value("--split")?.as_str() {
                        "right" => SplitDirection::Right,
                        "down" => SplitDirection::Down,
                        other => return Err(format!("--split takes right or down, not {other}")),
                    })
                }
                "--exec" if !options_over => open.exec.push(value("--exec")?),
                "--allow-exec" if !options_over => open.allow_exec = true,
                "--log" if !options_over => open.log = Some(value("--log")?),
                flag if flag.starts_with('-') && !options_over => {
                    return Err(format!("unknown option {flag}\n{}", Self::USAGE))
                }
                path if script.is_none() => script = Some(path.to_string()),
                extra => return Err(format!("unexpected argument {extra}\n{}", Self::USAGE)),
            }
        }
        open.script = script.ok_or_else(|| Self::USAGE.to_string())?;
        Ok(open)
    }

    /// What ulttui-lua would refuse at startup, checked here so the error
    /// reaches the person who typed the command instead of a pane that
    /// closes: the script must exist in `cwd`, and each grant must pass the
    /// same check ulttui-lua makes.
    fn check(&self, cwd: &Path) -> Result<(), String> {
        if !cwd.join(&self.script).is_file() {
            return Err(format!("{}: no such file", self.script));
        }
        for command in &self.exec {
            ultty_protocol::exec_grant::parse(command)?;
        }
        Ok(())
    }

    /// The request that opens the script with `runner` (the `ulttui-lua`
    /// binary) in `cwd`, the caller's directory, which also makes the script
    /// and log paths absolute. Nobody sees ulttui-lua's stderr in a pane that
    /// closes when it exits, so it is told to hold a startup error on screen
    /// until a key is pressed.
    fn request(&self, runner: &str, cwd: &Path) -> ControlRequest {
        let script = cwd.join(&self.script).display().to_string();
        let mut runner_args = vec!["--wait-on-error".to_string()];
        for command in &self.exec {
            runner_args.extend(["--exec".to_string(), command.clone()]);
        }
        if self.allow_exec {
            runner_args.push("--allow-exec".to_string());
        }
        if let Some(log) = &self.log {
            runner_args.extend(["--log".to_string(), cwd.join(log).display().to_string()]);
        }
        runner_args.push(script);
        let working_dir = Some(cwd.display().to_string());
        match self.split {
            None => ControlRequest::NewTab {
                title: Path::new(&self.script)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                command: Some(runner.to_string()),
                args: runner_args,
                working_dir,
                window: None,
                pane: None,
            },
            // The tool draws natively in its pane (ADR 0025), as in a tab.
            Some(direction) => ControlRequest::SplitPane {
                direction,
                command: Some(runner.to_string()),
                args: runner_args,
                working_dir,
                target: None,
            },
        }
    }
}

/// The `ulttui-lua` binary: the one next to this executable (a build or
/// install directory), else whatever the Ultty process finds on its PATH.
fn lua_runner() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("ulttui-lua")))
        .filter(|path| path.is_file())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "ulttui-lua".to_string())
}

fn parse_wait_for(args: &[String]) -> Result<ControlRequest, String> {
    let mut timeout_ms = 30000;
    let mut until = WaitCondition::Text;
    let mut pattern_parts = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let event = match args[index].as_str() {
            "--command-done" => Some(WaitCondition::CommandFinished),
            "--bell" => Some(WaitCondition::Bell),
            "--quiet" => {
                let ms = args
                    .get(index + 1)
                    .ok_or_else(|| "wait-for --quiet requires milliseconds".to_string())?
                    .parse()
                    .map_err(|_| "wait-for --quiet must be a number".to_string())?;
                index += 1;
                Some(WaitCondition::Quiet { ms })
            }
            _ => None,
        };
        if let Some(event) = event {
            if !until.is_text() {
                return Err("wait-for takes one of --command-done, --bell, --quiet".to_string());
            }
            until = event;
            index += 1;
        } else if args[index] == "--timeout" {
            let timeout = args
                .get(index + 1)
                .ok_or_else(|| "wait-for --timeout requires milliseconds".to_string())?;
            timeout_ms = timeout
                .parse()
                .map_err(|_| "wait-for timeout must be a number".to_string())?;
            index += 2;
        } else {
            pattern_parts.push(args[index].clone());
            index += 1;
        }
    }

    let pattern = pattern_parts.join(" ");
    match (until.is_text(), pattern.is_empty()) {
        (true, true) => Err("wait-for requires a pattern or an event to wait for".to_string()),
        (false, false) => Err("wait-for takes a pattern or an event, not both".to_string()),
        _ => Ok(ControlRequest::WaitFor {
            pattern,
            regex: false,
            timeout_ms,
            until,
            target: None,
        }),
    }
}

/// `token issue (--pane <id> | --tab <n>) [--read] [--input] [--label <text>] [--ttl <secs>]`,
/// `token revoke <id>`, or `token list`.
fn parse_token(args: &[String]) -> Result<ControlRequest, String> {
    const USAGE: &str = "usage: token issue (--pane <id> | --tab <n>) [--read] [--input] [--label <text>] [--ttl <secs>] | token revoke <id> | token list";

    match args.first().map(String::as_str) {
        Some("list") if args.len() == 1 => Ok(ControlRequest::ListTokens),
        Some("revoke") => match &args[1..] {
            [id] => Ok(ControlRequest::RevokeToken {
                id: id
                    .parse()
                    .map_err(|_| "token revoke requires a numeric grant id".to_string())?,
            }),
            _ => Err("usage: token revoke <id>".to_string()),
        },
        Some("issue") => {
            let mut scope: Option<ControlScope> = None;
            let mut permissions: Vec<ControlPermission> = Vec::new();
            let mut label: Option<String> = None;
            let mut ttl_ms: Option<u64> = None;
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--pane" => {
                        if scope.is_some() {
                            return Err(
                                "token issue accepts either --pane <id> or --tab <n>, not both"
                                    .to_string(),
                            );
                        }
                        let raw = args
                            .get(index + 1)
                            .ok_or_else(|| "--pane requires a numeric pane id".to_string())?;
                        let pane = pane_id(raw)?;
                        scope = Some(ControlScope::Pane { pane });
                        index += 2;
                    }
                    "--tab" => {
                        if scope.is_some() {
                            return Err(
                                "token issue accepts either --pane <id> or --tab <n>, not both"
                                    .to_string(),
                            );
                        }
                        let raw = args
                            .get(index + 1)
                            .ok_or_else(|| "--tab requires a tab number (1-indexed)".to_string())?;
                        let tab = parse_display_tab_index(raw)
                            .ok_or_else(|| "--tab must be 1 or greater".to_string())?;
                        scope = Some(ControlScope::Tab { tab: tab as u64 });
                        index += 2;
                    }
                    "--read" => {
                        if !permissions.contains(&ControlPermission::Read) {
                            permissions.push(ControlPermission::Read);
                        }
                        index += 1;
                    }
                    "--input" => {
                        if !permissions.contains(&ControlPermission::Input) {
                            permissions.push(ControlPermission::Input);
                        }
                        index += 1;
                    }
                    "--label" => {
                        let text = args
                            .get(index + 1)
                            .ok_or_else(|| "--label requires text".to_string())?;
                        label = Some(text.clone());
                        index += 2;
                    }
                    "--ttl" => {
                        let raw = args
                            .get(index + 1)
                            .ok_or_else(|| "--ttl requires seconds".to_string())?;
                        let secs: u64 =
                            raw.parse().ok().filter(|secs| *secs > 0).ok_or_else(|| {
                                "--ttl must be a positive number of seconds".to_string()
                            })?;
                        ttl_ms = Some(
                            secs.checked_mul(1000)
                                .ok_or_else(|| "--ttl is too large".to_string())?,
                        );
                        index += 2;
                    }
                    other => return Err(format!("unknown token issue option: {other}; {USAGE}")),
                }
            }
            let scope =
                scope.ok_or_else(|| "token issue requires --pane <id> or --tab <n>".to_string())?;
            if permissions.is_empty() {
                permissions.push(ControlPermission::Read);
            }
            Ok(ControlRequest::IssueToken {
                scope,
                permissions,
                label,
                ttl_ms,
            })
        }
        _ => Err(USAGE.to_string()),
    }
}

/// `status clear`, or `status <state> [label...] [--progress <0-1|N%>]
/// [--attention]`.
fn parse_status(args: &[String]) -> Result<ControlRequest, String> {
    let state = match args.first().map(String::as_str) {
        Some("clear") if args.len() == 1 => {
            return Ok(ControlRequest::SetPaneStatus {
                status: None,
                target: None,
            })
        }
        Some("idle") => PaneState::Idle,
        Some("working") => PaneState::Working,
        Some("waiting") => PaneState::Waiting,
        Some("done") => PaneState::Done,
        Some("error") => PaneState::Error,
        _ => return Err("status takes idle, working, waiting, done, error or clear".to_string()),
    };
    let mut status = PaneStatus {
        state,
        label: String::new(),
        progress: None,
        attention: false,
    };
    let mut label = Vec::new();
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--attention" => status.attention = true,
            "--progress" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--progress requires a value".to_string())?;
                status.progress = Some(parse_progress(value)?);
                index += 1;
            }
            word => label.push(word),
        }
        index += 1;
    }
    status.label = label.join(" ");
    Ok(ControlRequest::SetPaneStatus {
        status: Some(status),
        target: None,
    })
}

/// A fraction from 0 to 1, or a percentage such as `40%`.
fn parse_progress(value: &str) -> Result<f32, String> {
    let (number, scale) = match value.strip_suffix('%') {
        Some(percent) => (percent, 100.0),
        None => (value, 1.0),
    };
    number
        .parse::<f32>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| (n / scale).clamp(0.0, 1.0))
        .ok_or_else(|| format!("--progress must be 0-1 or a percentage, not {value}"))
}

/// Point a pane-scoped or window-scoped request at pane `id`; other requests refuse `--pane`.
fn set_target(request: &mut ControlRequest, id: u64) -> Result<(), String> {
    match request {
        ControlRequest::GetText { target, .. }
        | ControlRequest::GetSelection { target }
        | ControlRequest::SendText { target, .. }
        | ControlRequest::SendKey { target, .. }
        | ControlRequest::SendRaw { target, .. }
        | ControlRequest::RunCommand { target, .. }
        | ControlRequest::RunCommandAndWait { target, .. }
        | ControlRequest::ProgramStatus { target }
        | ControlRequest::Search { target, .. }
        | ControlRequest::WaitFor { target, .. }
        | ControlRequest::Subscribe { target }
        | ControlRequest::SubscribeV2 { target, .. }
        | ControlRequest::SetPaneStatus { target, .. }
        | ControlRequest::LastCommand { target, .. }
        | ControlRequest::Regions { target }
        | ControlRequest::Images { target }
        | ControlRequest::PushOverride { target, .. }
        | ControlRequest::ClearOverride { target }
        | ControlRequest::SplitPane { target, .. } => {
            *target = Some(id);
            Ok(())
        }
        ControlRequest::NewTab { pane, .. }
        | ControlRequest::FocusWindow { pane, .. }
        | ControlRequest::ToggleFullscreen { pane, .. }
        | ControlRequest::Resize { pane, .. }
        | ControlRequest::SetOpacity { pane, .. }
        | ControlRequest::Screenshot { pane, .. } => {
            *pane = Some(id);
            Ok(())
        }
        _ => Err("--pane only applies to pane commands, window commands (focus, fullscreen, opacity, resize, screenshot), new-tab, split and lua open".to_string()),
    }
}

fn parse_move_tab(args: &[String]) -> Result<ControlRequest, String> {
    let tab = args
        .first()
        .ok_or_else(|| "usage: move-tab <tab> --window <id> | --new-window".to_string())
        .and_then(|value| {
            parse_display_tab_index(value)
                .ok_or_else(|| "move-tab index must be 1 or greater".to_string())
        })?;
    match &args[1..] {
        [] => Ok(ControlRequest::MoveTab {
            tab,
            window: None,
            new_window: false,
        }),
        [flag] if flag == "--new-window" => Ok(ControlRequest::MoveTab {
            tab,
            window: None,
            new_window: true,
        }),
        [flag, id] if flag == "--window" => Ok(ControlRequest::MoveTab {
            tab,
            window: Some(
                id.parse()
                    .map_err(|_| "--window requires a numeric window id".to_string())?,
            ),
            new_window: false,
        }),
        _ => Err("usage: move-tab <tab> --window <id> | --new-window".to_string()),
    }
}

/// Point a window-scoped request at window `id`; other requests refuse `--window`.
fn set_window_target(request: &mut ControlRequest, id: u64) -> Result<(), String> {
    match request {
        ControlRequest::NewTab { window, .. }
        | ControlRequest::FocusWindow { window, .. }
        | ControlRequest::ToggleFullscreen { window, .. }
        | ControlRequest::Resize { window, .. }
        | ControlRequest::SetOpacity { window, .. }
        | ControlRequest::Screenshot { window, .. } => {
            *window = Some(id);
            Ok(())
        }
        ControlRequest::MoveTab {
            window,
            new_window: false,
            ..
        } if window.is_none() => {
            *window = Some(id);
            Ok(())
        }
        ControlRequest::MoveTab { .. } => {
            Err("move-tab accepts either --window <id> or --new-window, not both".to_string())
        }
        _ => Err(
            "--window only applies to focus, fullscreen, opacity, resize, screenshot, new-tab, move-tab and lua open"
                .to_string(),
        ),
    }
}

/// A `split` (or `lua open --split`) with no `--pane` splits the pane this
/// ulttyctl runs in, when Ultty told it which (`ULTTY_PANE`); otherwise the
/// server uses the focused pane.
fn default_split_target(request: &mut ControlRequest, own_pane: Option<u64>) {
    if let ControlRequest::SplitPane { target: None, .. } = request {
        if let Some(pane) = own_pane {
            let _ = set_target(request, pane);
        }
    }
}

/// Window commands and `new-tab` with neither `--window` nor `--pane` target
/// the window holding `ULTTY_PANE` when set; otherwise the server uses the
/// last focused window (ADR 0027).
fn default_window_target(request: &mut ControlRequest, own_pane: Option<u64>) {
    let Some(caller_pane) = own_pane else {
        return;
    };
    match request {
        ControlRequest::NewTab {
            window: None,
            pane: pane @ None,
            ..
        }
        | ControlRequest::FocusWindow {
            window: None,
            pane: pane @ None,
        }
        | ControlRequest::ToggleFullscreen {
            window: None,
            pane: pane @ None,
        }
        | ControlRequest::Resize {
            window: None,
            pane: pane @ None,
            ..
        }
        | ControlRequest::SetOpacity {
            window: None,
            pane: pane @ None,
            ..
        }
        | ControlRequest::Screenshot {
            window: None,
            pane: pane @ None,
            ..
        } => {
            *pane = Some(caller_pane);
        }
        _ => {}
    }
}

fn own_pane() -> Option<u64> {
    std::env::var("ULTTY_PANE").ok()?.trim().parse().ok()
}

fn parse_key(s: &str) -> Option<Key> {
    match s.to_lowercase().as_str() {
        "enter" | "return" => Some(Key::Enter),
        "tab" => Some(Key::Tab),
        "escape" | "esc" => Some(Key::Escape),
        "backspace" => Some(Key::Backspace),
        "delete" | "del" => Some(Key::Delete),
        "insert" | "ins" => Some(Key::Insert),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "pgup" => Some(Key::PageUp),
        "pagedown" | "pgdn" => Some(Key::PageDown),
        "up" => Some(Key::Up),
        "down" => Some(Key::Down),
        "left" => Some(Key::Left),
        "right" => Some(Key::Right),
        "space" => Some(Key::Char(' ')),
        s if s.starts_with('f') && s.len() <= 3 => {
            let n: u8 = s[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                Some(Key::Function(n))
            } else {
                None
            }
        }
        s if s.len() == 1 => Some(Key::Char(s.chars().next()?)),
        _ => None,
    }
}

fn parse_display_tab_index(s: &str) -> Option<usize> {
    s.parse::<usize>().ok()?.checked_sub(1)
}

fn parse_modifiers(s: &str) -> Modifiers {
    let mut mods = Modifiers::NONE;
    let lower = s.to_lowercase();
    if lower.contains("shift") {
        mods = mods.union(Modifiers::SHIFT);
    }
    if lower.contains("ctrl") || lower.contains("control") {
        mods = mods.union(Modifiers::CTRL);
    }
    if lower.contains("alt") {
        mods = mods.union(Modifiers::ALT);
    }
    if lower.contains("meta") || lower.contains("super") || lower.contains("cmd") {
        mods = mods.union(Modifiers::META);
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

fn should_print_version(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--version" || arg == "-V")
}

fn version_output() -> String {
    format!("ulttyctl {}", env!("CARGO_PKG_VERSION"))
}

fn send_command(socket_path: &Path, command: &str, timeout_secs: u64) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("failed to connect to ultty (is it running?): {}", e))?;

    stream
        .set_read_timeout(Some(Duration::from_secs(timeout_secs)))
        .map_err(|e| format!("failed to set timeout: {}", e))?;

    stream
        .write_all(command.as_bytes())
        .map_err(|e| format!("failed to send command: {}", e))?;

    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| format!("failed to shutdown write: {}", e))?;

    read_response(&mut stream, timeout_secs)
}

/// The owner and credential selected once for a tool workflow. Holding
/// both prevents rediscovery or a replaced token from silently changing it.
struct PinnedInstance {
    endpoint: ControlEndpoint,
    token: Option<String>,
    owner: OwnerRef,
    verbose: Verbose,
}

impl PinnedInstance {
    fn discover(instance: InstanceRequest, verbose: Verbose) -> Result<Self, String> {
        let endpoint = find_instance(instance, verbose)?;
        let token = read_auth_token(&endpoint.token, verbose);
        let mut pinned = Self::discover_at(endpoint, token)?;
        pinned.verbose = verbose;
        Ok(pinned)
    }

    fn discover_at(endpoint: ControlEndpoint, token: Option<String>) -> Result<Self, String> {
        let envelope = ControlEnvelope {
            output_format: OutputFormat::Json,
            request: with_auth_token(ControlRequest::Describe, token.clone()),
        };
        let command = serde_json::to_string(&envelope).map_err(|error| error.to_string())?;
        let response =
            send_command(&endpoint.socket, &command, 10).and_then(|raw| parse_response(&raw))?;
        match response {
            ControlResponse::Data(ControlData::Description {
                schema_version: 2,
                owner,
                supported_operations,
            }) if supported_operations
                .iter()
                .any(|operation| operation == "with_owner") =>
            {
                Ok(Self {
                    endpoint,
                    token,
                    owner,
                    verbose: Verbose(false),
                })
            }
            other => Err(format!(
                "owner discovery failed; control schema 2 required: {other:?}"
            )),
        }
    }

    fn send(&self, request: ControlRequest) -> Result<ControlResponse, String> {
        const MCP_READ_TIMEOUT_SECS: u64 = 10;
        let read_timeout = read_timeout_for(&request, MCP_READ_TIMEOUT_SECS);
        let envelope = ControlEnvelope {
            output_format: OutputFormat::Json,
            request: with_auth_token(
                ControlRequest::WithOwner {
                    owner: self.owner.clone(),
                    request: Box::new(request),
                },
                self.token.clone(),
            ),
        };
        let command = serde_json::to_string(&envelope)
            .map_err(|e| format!("failed to encode request: {e}"))?;
        self.verbose.request(&envelope.request);
        let started = Instant::now();
        send_command(&self.endpoint.socket, &command, read_timeout)
            .and_then(|raw| parse_response(&raw))
            .inspect(|response| self.verbose.response(response, started.elapsed()))
    }
}

/// Serve MCP on stdin and stdout, pinned to the initial owner and token.
/// Restart MCP explicitly to select a different terminal owner.
fn run_mcp(instance: InstanceRequest, verbose: Verbose) -> std::io::Result<()> {
    let owner = PinnedInstance::discover(instance, verbose).map_err(std::io::Error::other)?;
    let mut send = |request| owner.send(request);
    // Screenshots go to the private control directory, not a shared /tmp.
    let screenshot_dir = control_dir().ok();
    let stdin = std::io::stdin();
    ultty::control::mcp::serve(
        stdin.lock(),
        std::io::stdout().lock(),
        &mut send,
        screenshot_dir.as_deref(),
    )
}

/// Subscribe and copy each event line to `out` until Ultty closes the
/// stream. The write side stays open: shutting it down ends a subscription.
fn stream_events(socket_path: &Path, command: &str, out: &mut impl Write) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("failed to connect to ultty (is it running?): {}", e))?;
    stream
        .write_all(format!("{command}\n").as_bytes())
        .map_err(|e| format!("failed to send command: {}", e))?;
    let mut lines = BufReader::new(stream).lines();
    let first = lines
        .next()
        .ok_or_else(|| "ultty closed the connection without answering".to_string())?
        .map_err(|e| format!("failed to read reply: {}", e))?;
    match parse_response(&first)? {
        ControlResponse::Data(ControlData::Subscribed) => {}
        ControlResponse::Data(ControlData::SubscribedV2 { .. }) => {
            writeln!(out, "{first}")
                .and_then(|()| out.flush())
                .map_err(|error| format!("failed to write snapshot: {error}"))?;
        }
        other => {
            return Err(format_response(&other, OutputFormat::Text)
                .trim()
                .to_string())
        }
    }
    for line in lines {
        let line = line.map_err(|e| format!("failed to read event: {}", e))?;
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| format!("failed to write event: {}", e))?;
    }
    Ok(())
}

fn read_response(stream: &mut UnixStream, timeout_secs: u64) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut response = Vec::new();
    let mut buf = [0_u8; 4096];

    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && !response.is_empty() =>
            {
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("failed to read response: {}", e)),
        }
    }

    String::from_utf8(response).map_err(|e| format!("response was not valid UTF-8: {}", e))
}

fn print_help() {
    println!(
        r#"ulttyctl - control ultty from the command line

USAGE:
    ulttyctl [FLAGS] <command> [args...]

GLOBAL FLAGS:
    --json                  Output in JSON format
    --read-timeout <secs>   Socket read timeout in seconds (default: 5;
                            wait-for always waits out its own timeout)
    --pane <id>             Act on pane <id> (from `panes`) instead of the
                            focused one (or its owning window for window
                            commands and new-tab). Goes before the command.
                            Input commands need it, or --focused
    --focused               Send input to the focused pane: ulttyctl looks it
                            up with `panes` and names it. Input commands
                            refuse to run without --pane or --focused, so a
                            script never types into whatever pane has focus
                            by accident (#241). Goes before the command
    --through-multiplexer   Send input even when the pane's foreground
                            program is a tmux, screen or zellij client, which
                            forwards it to its own active pane, one Ultty
                            cannot see. Refused without it. Goes before the
                            command
    --window <id>           Act on window <id> (from `windows`) instead of the
                            window holding --pane/$ULTTY_PANE or the last
                            focused window. Goes before the command; applies to
                            focus, fullscreen, opacity, resize, screenshot,
                            new-tab and lua open
    --pid <pid>             Talk only to the ultty with this pid; fail if it
                            is not running or not listening yet, never use
                            another. Goes before the command
    -v, --verbose           Explain on stderr which ultty was chosen and why,
                            the socket and token file used (never the token),
                            each request (text as a byte count only) and the
                            reply with its round-trip time. Goes before the
                            command
    -V, --version           Show ulttyctl version without connecting to Ultty
    -h, --help              Show this help

INPUT COMMANDS (need --pane <id> or --focused):
    send-text <text>        Send text as if typed
    send-key <key> [mods]   Send a key press (e.g., send-key enter, send-key a ctrl)
    send-raw <hex>          Send raw bytes (hex-encoded, e.g., send-raw 1b5b41)

TAB COMMANDS:
    new-tab [cmd] [args]    Create new tab with optional command (prints the
                            new pane's id)
    split [right|down] [cmd] [args]
                            Open a pane next to the focused one, running cmd
                            or a shell (prints the new pane's id)
    switch-tab <n>          Switch to tab number n (1-indexed)
    close-tab [n]           Close tab n (or current if omitted)
    tabs                    List all tabs
    panes                   List every pane with its id (* marks the focused one)

QUERY COMMANDS:
    info                    Get terminal info (size, cursor, etc.)
    text [--scrollback]     Get visible text (optionally with scrollback)
    selection               Get current selection
    search <pattern>        Search for pattern in scrollback
    images                  Image placements (sixel and Kitty graphics) on the
                            pane's active screen, scrollback included; no
                            pixel data
    last-command [--tail <lines>]
                            The last command the shell ran and its output
                            (needs OSC 133 shell integration); exits with
                            the command's status
    invoke-action <pane> <session> <generation> <region> <widget-id> <focus|activate>
                            Request a declared native action against exact IDs;
                            success requires application acknowledgement
    regions                 The native apps in the pane's tab: each region
                            by depth with its content kind, accessibility
                            role, position and size in cells, metadata and
                            text (all of it with --json)

WAIT COMMANDS:
    wait-for <pattern> [--timeout <ms>]
                            Wait for pattern to appear (default 30s timeout)
    wait-for --command-done | --bell | --quiet <ms> [--timeout <ms>]
                            Wait for the next command to finish (exits with
                            its status; needs shell integration), the next
                            bell, or <ms> without output
    describe                Control schema, owner epoch and supported operations
    subscribe-v2 [--cursor '<cursor JSON>']
                            Snapshot plus sequenced events, or bounded replay;
                            expired cursors require a new snapshot
    subscribe               Print events as JSON lines until ultty exits:
                            pane_opened, pane_closed, command_started,
                            command_finished (needs shell integration),
                            bell, notification, title_changed, process_exited

WINDOW COMMANDS:
    windows                 List all open windows (* marks the focused one)
    new-window [cmd] [args] Open a new window in the running process (prints
                            the new window's id)
    close-window <id>       Close window <id>
    move-tab <n> --window <id> | --new-window
                            Move tab n (1-indexed) to window <id> or detach it
                            into a new window (prints the destination window id)
    toggle-quick            Toggle the quick terminal (show or hide)
    show-quick              Show the quick terminal (creating it if needed)
    hide-quick              Hide the quick terminal, keeping its tabs alive
    focus                   Focus the target ultty window
    fullscreen              Toggle fullscreen on the target window
    opacity <0.0-1.0>       Set target window opacity
    resize <width> <height> Resize the target window (pixels); fails, naming
                            the size it has, if it does not reach it within 2 s

EXECUTION:
    run <command> [args]    Type shell text and Enter; acknowledges input acceptance
    run-wait [--timeout <ms>] <shell text>
                            Submit at an empty integrated prompt and wait for
                            the command's fenced completion
    job-status <job>        Inspect a direct child (spawned pane ID is its job ID)
    wait-job <job> [--timeout <ms>]
                            Wait by job ID, including an already completed child;
                            exits with its status, fails if explicitly closed

LUA TOOLS (docs/lua.md):
    lua open <file> [--split right|down] [--exec <cmd>]... [--allow-exec]
             [--log <file>]
                            Run a Luau script with ulttui-lua in a new tab
                            or a split pane, in this directory, and print
                            its pane's id. run{{}} may start only
                            command lines beginning with an --exec <cmd>,
                            e.g. --exec 'ulttyctl --json panes'; a bare
                            program name allows any arguments. A grant on
                            a shell, env, sudo, an interpreter or bare
                            ulttyctl is refused before any pane opens: say
                            --allow-exec. If the tool still cannot start,
                            its pane shows why until a key is pressed

STATUS:
    status <state> [label] [--progress <0-1|N%>] [--attention]
                            Show what this pane is doing in the tab bar:
                            idle, working, waiting, done or error.
                            --attention marks an unfocused window urgent
    status clear            Remove the pane's status

MCP:
    mcp                     Serve the tools above to an AI agent over MCP
                            (stdio). For Claude Code:
                            claude mcp add ultty -- ulttyctl mcp

AUTHENTICATION:
    Inside an ultty window, ulttyctl talks to that window's ultty (found
    through ULTTY_PID, which ultty sets for its shells) and to no other:
    while that ultty runs but has no control socket yet, commands fail.
    Only once it has exited (say, in a tmux session that outlived it) does
    ulttyctl use the most recently started ultty instead, and it says so on
    stderr. Without ULTTY_PID it uses the most recently started ultty;
    --pid <pid> names one exactly and never falls back. Each ultty listens on $XDG_RUNTIME_DIR/ultty-ctl-<pid>.sock (or, without
    XDG_RUNTIME_DIR, in a private ultty-<uid> directory under $TMPDIR or
    /tmp). Every command is authenticated automatically with the token that
    instance writes next to it, ultty-auth-<pid>.token (override with the
    ULTTY_AUTH_TOKEN environment variable).
    auth <token>            Check a token explicitly
    token issue (--pane <id> | --tab <n>) [--read] [--input] [--label <text>] [--ttl <secs>]
                            Issue a revocable pane- or tab-scoped capability token
                            (master token only; defaults to --read; pass via ULTTY_AUTH_TOKEN)
    token revoke <id>       Immediately revoke a scoped capability token
    token list              List active scoped capability tokens (without secrets)

OTHER:
    ping                    Test connection
    version                 Show version info
    screenshot [path]       Take screenshot (auto-timestamps if no path given)

KEYS:
    Named keys: enter, tab, escape, backspace, delete, insert, home, end,
                pageup, pagedown, up, down, left, right, space, f1-f12
    Single characters: a, b, 1, etc.
    Modifiers: ctrl, shift, alt, meta/super/cmd (combine: ctrl+shift)

EXAMPLES:
    ulttyctl --pane 3 send-text "ls -la"
    ulttyctl --pane 3 send-key enter
    ulttyctl --focused send-key c ctrl
    ulttyctl --pane 3 send-raw 1b5b41  # send ESC [ A (up arrow)
    ulttyctl new-tab htop
    ulttyctl switch-tab 2
    ulttyctl text --scrollback
    ulttyctl search "error"
    ulttyctl wait-for "$ " --timeout 5000
    ulttyctl resize 1920 1080
    ulttyctl --pane 3 run nvim src/main.rs  # types shell text plus Enter
    ulttyctl --json info

EXIT STATUS:
    0 on success, 1 when Ultty reports an error, a wait-for times out, or
    Ultty cannot be reached, 2 for a bad command line.

TARGETS AND INPUT:
    ULTTY_PID selects one window strictly. If it is invalid or unavailable,
    the command fails. Without it, discover the newest running window.
    MCP pins its initial window and token; restart MCP to select another.
    Input (send-text, send-key, send-raw, run, run-wait) needs --pane <id>
    or --focused; it never defaults to the focused pane or to $ULTTY_PANE.
    It stops at a pane running a tmux, screen or zellij client unless
    --through-multiplexer is given.
    Input success means queue acceptance, not execution or completion.
    run types shell text; new-tab and split preserve process argument boundaries.
    run-wait [--timeout <ms>] <shell text> requires an observed empty OSC 133
    prompt, submits one printable line and waits for its fenced completion.
    Timeout does not cancel the command. program-status reads current OSC 7501
    records; status changes are coalescible notifications to query again.
    focus-pane <pane>, zoom-pane <pane> [on|off], swap-panes <first> <second>
    use explicit pane IDs; swapping is limited to one tab.
    workspace list | workspace save <name> manages saved layout recipes.
    Open one with ultty --workspace <name>; it starts fresh shells.
"#
    );
}

#[cfg(test)]
mod tests {
    use super::{
        address_input, default_split_target, default_window_target, exit_status, parse_cli_request,
        parse_response, read_response, read_timeout_for, response_is_failure, select_instance,
        selected_pid, should_print_version, take_pid_flag, take_switch, version_output,
        with_auth_token, LuaOpen, PinnedInstance, Verbose,
    };

    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    use ultty_protocol::control::{
        ControlData, ControlEvent, ControlRequest, ControlResponse, OwnerRef, PaneState,
        PaneStatus, SplitDirection, WaitCondition,
    };
    use ultty_protocol::OverrideFormat;

    #[test]
    fn test_invoke_action_cli_preserves_exact_target_and_waits_for_ack() {
        let args =
            ["invoke-action", "1", "2", "3", "4", "increment", "activate"].map(str::to_string);
        let request = parse_cli_request(&args).unwrap();
        assert_eq!(
            request,
            ControlRequest::InvokeAction {
                target: 1,
                session: 2,
                expected_generation: 3,
                region: 4,
                widget_id: "increment".into(),
                action: ultty_protocol::SemanticActionKind::Activate
            }
        );
        assert!(read_timeout_for(&request, 1) >= 10);
        let mut bad = args.clone();
        bad[4] = "4294967296".into();
        assert!(parse_cli_request(&bad).is_err());
        let mut bad = args.clone();
        bad[6] = "edit".into();
        assert!(parse_cli_request(&bad).is_err());
        let mut bad = args;
        bad[5] = String::new();
        assert!(parse_cli_request(&bad).is_err());
    }

    #[test]
    fn test_versioned_and_job_cli_requests() {
        let words = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse_cli_request(&words(&["describe"])).unwrap(),
            ControlRequest::Describe
        );
        assert_eq!(
            parse_cli_request(&words(&["job-status", "7"])).unwrap(),
            ControlRequest::JobStatus { job: 7 }
        );
        assert_eq!(
            parse_cli_request(&words(&["wait-job", "7", "--timeout", "50"])).unwrap(),
            ControlRequest::WaitJob {
                job: 7,
                timeout_ms: 50
            }
        );
        assert_eq!(
            parse_cli_request(&words(&["subscribe-v2"])).unwrap(),
            ControlRequest::SubscribeV2 {
                cursor: None,
                target: None
            }
        );
        assert!(parse_cli_request(&words(&["subscribe-v2", "--cursor", "bad"])).is_err());
    }

    #[test]
    fn test_owner_selection_distinguishes_missing_and_invalid_environment() {
        assert_eq!(selected_pid(None).unwrap(), None);
        assert_eq!(selected_pid(Some("42".into())).unwrap(), Some(42));
        for value in ["", "zero", "0", "-1", "4294967296"] {
            assert!(selected_pid(Some(value.into())).is_err(), "{value:?}");
        }
    }

    #[test]
    fn test_pid_flag_selection_overrides_environment_and_pins_mcp_target() {
        use ultty::control::paths::InstanceRequest;
        assert_eq!(select_instance(None, None), Ok(InstanceRequest::Newest));
        assert_eq!(
            select_instance(None, Some("42".into())),
            Ok(InstanceRequest::Own(42))
        );
        assert!(select_instance(None, Some("invalid".into())).is_err());
        assert_eq!(
            select_instance(Some(7), Some("invalid".into())),
            Ok(InstanceRequest::Exact(7))
        );
        let (command, pid) = take_pid_flag(args("--pid 7 mcp")).unwrap();
        assert_eq!(command, args("mcp"));
        assert_eq!(
            select_instance(pid, Some("42".into())),
            Ok(InstanceRequest::Exact(7))
        );
    }

    #[test]
    fn test_fenced_run_and_workspace_cli_contracts() {
        let words = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| part.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse_cli_request(&words(&[
                "--pane",
                "7",
                "run-wait",
                "--timeout",
                "50",
                "false"
            ]))
            .unwrap(),
            ControlRequest::RunCommandAndWait {
                command: "false".to_string(),
                timeout_ms: 50,
                target: Some(7),
                through_multiplexer: false,
            }
        );
        assert_eq!(
            parse_cli_request(&words(&["--pane", "7", "program-status"])).unwrap(),
            ControlRequest::ProgramStatus { target: Some(7) }
        );
        assert_eq!(
            parse_cli_request(&words(&["focus-pane", "7"])).unwrap(),
            ControlRequest::FocusPane { target: 7 }
        );
        assert_eq!(
            parse_cli_request(&words(&["zoom-pane", "7", "off"])).unwrap(),
            ControlRequest::ZoomPane {
                target: 7,
                zoomed: false
            }
        );
        assert_eq!(
            parse_cli_request(&words(&["swap-panes", "7", "8"])).unwrap(),
            ControlRequest::SwapPanes {
                first: 7,
                second: 8
            }
        );
        assert_eq!(
            parse_cli_request(&words(&["workspace", "save", "work"])).unwrap(),
            ControlRequest::WorkspaceSave {
                name: "work".to_string()
            }
        );
        assert_eq!(
            parse_cli_request(&words(&["workspace", "list"])).unwrap(),
            ControlRequest::WorkspaceList
        );
        assert!(parse_cli_request(&words(&["run-wait", "--timeout", "0", "false"])).is_err());
        assert_eq!(
            exit_status(&ControlResponse::Data(ControlData::ShellCommandFinished {
                pane: 7,
                sequence: 1,
                exit_code: Some(7)
            })),
            7
        );
    }

    #[test]
    fn test_mcp_authenticated_discovery_pins_epoch_and_rejects_older_schema() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use ultty::control::paths::ControlEndpoint;
        use ultty_protocol::control::ControlEnvelope;
        for schema_version in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = ControlEndpoint::for_pid(dir.path(), 100);
            let listener = UnixListener::bind(&endpoint.socket).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let envelope: ControlEnvelope = serde_json::from_str(&line).unwrap();
                assert!(
                    matches!(envelope.request, ControlRequest::WithToken { token, request } if token == "original" && *request == ControlRequest::Describe)
                );
                let response = ControlResponse::Data(ControlData::Description {
                    schema_version,
                    owner: OwnerRef {
                        pid: 100,
                        epoch: "initial-epoch".into(),
                    },
                    supported_operations: vec!["with_owner".into()],
                });
                writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
                drop(stream);
                if schema_version == 2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
                    let envelope: ControlEnvelope = serde_json::from_str(&line).unwrap();
                    let ControlRequest::WithToken { token, request } = envelope.request else {
                        panic!("missing auth");
                    };
                    assert_eq!(token, "original");
                    assert!(
                        matches!(*request, ControlRequest::WithOwner { owner, request } if owner.epoch == "initial-epoch" && *request == ControlRequest::GetInfo)
                    );
                    writeln!(
                        stream,
                        "{}",
                        serde_json::to_string(&ControlResponse::Error {
                            code: 409,
                            message: "owner changed".into()
                        })
                        .unwrap()
                    )
                    .unwrap();
                }
            });
            let owner = PinnedInstance::discover_at(endpoint.clone(), Some("original".into()));
            if schema_version == 2 {
                std::fs::write(&endpoint.token, "replacement").unwrap();
                assert!(matches!(
                    owner.unwrap().send(ControlRequest::GetInfo).unwrap(),
                    ControlResponse::Error { code: 409, .. }
                ));
            } else {
                assert!(owner.is_err());
            }
            server.join().unwrap();
        }
        assert_eq!(
            exit_status(&ControlResponse::Data(ControlData::ProcessJob {
                job: 1,
                pid: 10,
                outcome: ultty_protocol::control::ProcessJobOutcome::Closed
            })),
            1
        );
    }

    #[test]
    fn test_pinned_mcp_owner_keeps_its_original_token() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use ultty::control::paths::ControlEndpoint;
        use ultty_protocol::control::ControlEnvelope;

        let dir = tempfile::tempdir().unwrap();
        let endpoint = ControlEndpoint::for_pid(dir.path(), 100);
        let listener = UnixListener::bind(&endpoint.socket).unwrap();
        std::fs::write(&endpoint.token, "replacement-token").unwrap();
        let owner = PinnedInstance {
            endpoint,
            token: Some("original-token".to_string()),
            owner: OwnerRef {
                pid: 100,
                epoch: "pinned-epoch".into(),
            },
            verbose: Verbose(false),
        };
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            let envelope: ControlEnvelope = serde_json::from_str(&request).unwrap();
            let ControlRequest::WithToken { token, request } = envelope.request else {
                panic!("missing auth");
            };
            assert_eq!(token, "original-token");
            assert!(
                matches!(*request, ControlRequest::WithOwner { owner, .. } if owner.epoch == "pinned-epoch")
            );
            stream
                .write_all(b"{\"status\":\"error\",\"code\":403,\"message\":\"stale owner\"}\n")
                .unwrap();
        });
        assert!(matches!(
            owner.send(ControlRequest::GetInfo).unwrap(),
            ControlResponse::Error { code: 403, .. }
        ));
        server.join().unwrap();
    }

    #[test]
    fn test_pinned_mcp_owner_does_not_discover_another_window() {
        use std::os::unix::net::UnixListener;
        use ultty::control::paths::ControlEndpoint;

        let dir = tempfile::tempdir().unwrap();
        let newer = ControlEndpoint::for_pid(dir.path(), 200);
        let listener = UnixListener::bind(&newer.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let owner = PinnedInstance {
            endpoint: ControlEndpoint::for_pid(dir.path(), 100),
            token: Some("original-token".to_string()),
            owner: OwnerRef {
                pid: 100,
                epoch: "pinned-epoch".into(),
            },
            verbose: Verbose(false),
        };
        assert!(owner.send(ControlRequest::GetInfo).is_err());
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }
    #[test]
    fn read_response_retries_until_delayed_writer_closes() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();

        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            writer.write_all(b"OK\n").unwrap();
        });

        let response = read_response(&mut reader, 1).unwrap();
        handle.join().unwrap();

        assert_eq!(response, "OK\n");
    }

    #[test]
    fn read_response_returns_without_waiting_for_writer_to_close() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();

        let handle = thread::spawn(move || {
            writer.write_all(b"PONG\n").unwrap();
            thread::sleep(Duration::from_millis(200));
        });

        let response = read_response(&mut reader, 1).unwrap();
        handle.join().unwrap();

        assert_eq!(response, "PONG\n");
    }

    #[test]
    fn version_flag_is_detected() {
        assert!(should_print_version(&["--version".to_string()]));
        assert!(should_print_version(&["-V".to_string()]));
        assert!(should_print_version(&[
            "--read-timeout".to_string(),
            "1".to_string(),
            "--version".to_string()
        ]));
    }

    #[test]
    fn unrelated_args_do_not_request_version() {
        assert!(!should_print_version(&["version".to_string()]));
        assert!(!should_print_version(&["ping".to_string()]));
    }

    #[test]
    fn version_output_includes_binary_name_and_package_version() {
        assert_eq!(
            version_output(),
            format!("ulttyctl {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn parse_cli_request_preserves_run_argument_boundaries() {
        let request = parse_cli_request(&[
            "run".to_string(),
            "/usr/bin/env".to_string(),
            "bash".to_string(),
            "-lc".to_string(),
            "printf 'hello world\\n'".to_string(),
        ])
        .unwrap();

        assert_eq!(
            request,
            ControlRequest::RunCommand {
                command: "/usr/bin/env".to_string(),
                args: vec![
                    "bash".to_string(),
                    "-lc".to_string(),
                    "printf 'hello world\\n'".to_string(),
                ],
                target: None,
                through_multiplexer: false,
            }
        );
    }

    #[test]
    fn requests_are_wrapped_with_the_auth_token() {
        let wrapped = with_auth_token(ControlRequest::GetInfo, Some("secret".to_string()));

        assert_eq!(
            wrapped,
            ControlRequest::WithToken {
                token: "secret".to_string(),
                request: Box::new(ControlRequest::GetInfo),
            }
        );
    }

    #[test]
    fn explicit_auth_command_is_not_wrapped() {
        let request = ControlRequest::Authenticate {
            token: "given".to_string(),
        };

        assert_eq!(
            with_auth_token(request.clone(), Some("secret".to_string())),
            request
        );
    }

    #[test]
    fn requests_without_a_token_are_sent_unwrapped() {
        assert_eq!(
            with_auth_token(ControlRequest::Ping, None),
            ControlRequest::Ping
        );
    }

    #[test]
    fn override_push_reads_the_file_and_takes_its_format_from_the_name() {
        let dir = std::env::temp_dir().join(format!("ulttyctl-override-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = dir.join("try.toml");
        let luau = dir.join("try.luau");
        std::fs::write(&toml, "[widget.a]\nhidden = true\n").unwrap();
        std::fs::write(&luau, "return {}").unwrap();

        let args = |file: &Path| {
            vec![
                "--pane".to_string(),
                "3".to_string(),
                "override".to_string(),
                "push".to_string(),
                file.display().to_string(),
            ]
        };
        assert_eq!(
            parse_cli_request(&args(&toml)).unwrap(),
            ControlRequest::PushOverride {
                format: OverrideFormat::Toml,
                source: "[widget.a]\nhidden = true\n".to_string(),
                target: Some(3),
            }
        );
        assert_eq!(
            parse_cli_request(&args(&luau)).unwrap(),
            ControlRequest::PushOverride {
                format: OverrideFormat::Luau,
                source: "return {}".to_string(),
                target: Some(3),
            }
        );
        assert_eq!(
            parse_cli_request(&["override".to_string(), "clear".to_string()]).unwrap(),
            ControlRequest::ClearOverride { target: None }
        );

        let missing = parse_cli_request(&args(&dir.join("absent.toml"))).unwrap_err();
        assert!(missing.contains("absent.toml"), "{missing}");
        let usage = parse_cli_request(&["override".to_string()]).unwrap_err();
        assert!(usage.starts_with("usage: override"), "{usage}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The source limit is the one a user meets: a file of exactly the
    /// limit is sent, one byte more is refused here with its size.
    #[test]
    fn override_push_refuses_a_file_over_the_source_limit_and_sends_one_at_it() {
        use ultty_protocol::MAX_OVERRIDE_SOURCE_LEN;
        let dir =
            std::env::temp_dir().join(format!("ulttyctl-override-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join("at.toml");
        let over = dir.join("over.toml");
        std::fs::write(&at, "#".repeat(MAX_OVERRIDE_SOURCE_LEN)).unwrap();
        std::fs::write(&over, "#".repeat(MAX_OVERRIDE_SOURCE_LEN + 1)).unwrap();
        let args = |file: &Path| {
            vec![
                "override".to_string(),
                "push".to_string(),
                file.display().to_string(),
            ]
        };

        match parse_cli_request(&args(&at)).unwrap() {
            ControlRequest::PushOverride { source, .. } => {
                assert_eq!(source.len(), MAX_OVERRIDE_SOURCE_LEN)
            }
            other => panic!("{other:?}"),
        }
        let refused = parse_cli_request(&args(&over)).unwrap_err();
        assert!(
            refused.contains("over.toml")
                && refused.contains(&(MAX_OVERRIDE_SOURCE_LEN + 1).to_string()),
            "{refused}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn override_requests_wait_long_enough_for_the_app_to_answer() {
        let clear = ControlRequest::ClearOverride { target: None };
        assert_eq!(read_timeout_for(&clear, 5), 10);
        assert_eq!(read_timeout_for(&clear, 30), 30);
    }

    #[test]
    fn parse_cli_request_parses_json_query_command() {
        assert_eq!(
            parse_cli_request(&["info".to_string()]).unwrap(),
            ControlRequest::GetInfo
        );
        assert_eq!(
            parse_cli_request(&["panes".to_string()]).unwrap(),
            ControlRequest::ListPanes
        );
    }

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn verbose_flag_is_taken_only_before_the_command() {
        let verbose = ["-v", "--verbose"];
        assert_eq!(take_switch(args("-v ping"), &verbose), (args("ping"), true));
        assert_eq!(
            take_switch(args("--pid 42 --verbose --pane 3 text"), &verbose),
            (args("--pid 42 --pane 3 text"), true)
        );
        assert_eq!(
            take_switch(args("send-text -v"), &verbose),
            (args("send-text -v"), false)
        );
    }

    #[test]
    fn input_switches_are_taken_from_among_the_global_flags() {
        assert_eq!(
            take_switch(args("-v --focused --pid 4 send-text hi"), &["--focused"]),
            (args("-v --pid 4 send-text hi"), true)
        );
        assert_eq!(
            take_switch(
                args("--focused --through-multiplexer --pane 2 send-text hi"),
                &["--through-multiplexer"]
            ),
            (args("--focused --pane 2 send-text hi"), true)
        );
        assert_eq!(
            take_switch(args("send-text --focused"), &["--focused"]),
            (args("send-text --focused"), false)
        );
        assert_eq!(
            take_pid_flag(args("--focused --pid 42 send-text hi")),
            Ok((args("--focused send-text hi"), Some(42)))
        );
    }

    /// #241: input names its pane, or asks for the focused one; it never
    /// falls to the focused pane, or to `ULTTY_PANE`, by default.
    #[test]
    fn input_commands_need_pane_or_focused() {
        for line in [
            "send-text hi",
            "send-key enter",
            "send-raw 1b",
            "run ls",
            "run-wait ls",
        ] {
            let mut request = parse_cli_request(&args(line)).unwrap();
            let error = address_input(&mut request, false, false).unwrap_err();
            assert!(
                error.contains("--pane N") && error.contains("--focused"),
                "{line}: {error}"
            );
            assert_eq!(address_input(&mut request, true, false), Ok(true), "{line}");
            let mut named = parse_cli_request(&args(&format!("--pane 4 {line}"))).unwrap();
            assert_eq!(address_input(&mut named, false, false), Ok(false), "{line}");
            assert!(address_input(&mut named, true, false).is_err(), "{line}");
            assert_eq!(address_input(&mut named, false, true), Ok(false), "{line}");
            assert_eq!(
                named.pty_input().map(|input| input.through_multiplexer),
                Some(true),
                "{line}"
            );
        }
        let mut read = parse_cli_request(&args("text")).unwrap();
        assert_eq!(address_input(&mut read, false, false), Ok(false));
        assert_eq!(address_input(&mut read, true, false), Ok(false));
        assert!(address_input(&mut read, false, true).is_err());
    }

    #[test]
    fn pid_flag_is_taken_only_before_the_command() {
        assert_eq!(
            take_pid_flag(args("--pid 42 ping")),
            Ok((args("ping"), Some(42)))
        );
        assert_eq!(
            take_pid_flag(args("--pane 3 --pid 42 text")),
            Ok((args("--pane 3 text"), Some(42)))
        );
        // After the command it is the command's own text.
        assert_eq!(
            take_pid_flag(args("send-text --pid 42")),
            Ok((args("send-text --pid 42"), None))
        );
        assert!(take_pid_flag(args("--pid")).is_err());
        assert!(take_pid_flag(args("--pid me ping")).is_err());
        assert!(take_pid_flag(args("--pid 0 ping")).is_err());
    }

    #[test]
    fn leading_pane_flag_targets_pane_scoped_commands() {
        assert_eq!(
            parse_cli_request(&args("--pane 3 send-text hi there")).unwrap(),
            ControlRequest::SendText {
                text: "hi there".to_string(),
                target: Some(3),
                through_multiplexer: false,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--pane 3 selection")).unwrap(),
            ControlRequest::GetSelection { target: Some(3) }
        );
    }

    #[test]
    fn wait_for_takes_a_pattern_or_one_event() {
        let until = |line: &str| match parse_cli_request(&args(line)).unwrap() {
            ControlRequest::WaitFor { until, .. } => until,
            other => panic!("{other:?}"),
        };
        assert_eq!(until("wait-for ready"), WaitCondition::Text);
        assert_eq!(
            until("wait-for --command-done"),
            WaitCondition::CommandFinished
        );
        assert_eq!(until("wait-for --bell --timeout 5"), WaitCondition::Bell);
        assert_eq!(
            until("wait-for --quiet 300"),
            WaitCondition::Quiet { ms: 300 }
        );
        for bad in [
            "wait-for",
            "wait-for ready --bell",
            "wait-for --bell --command-done",
            "wait-for --quiet",
        ] {
            assert!(parse_cli_request(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn command_done_exits_with_the_commands_status() {
        let finished = |exit_code| {
            ControlResponse::Data(ControlData::WaitEvent {
                event: ControlEvent::CommandFinished {
                    pane: 0,
                    exit_code,
                    window: None,
                },
            })
        };
        assert_eq!(exit_status(&finished(Some(0))), 0);
        assert_eq!(exit_status(&finished(Some(3))), 3);
        assert_eq!(exit_status(&finished(Some(-1))), 1);
        assert_eq!(exit_status(&finished(None)), 0);
        assert_eq!(
            exit_status(&ControlResponse::Data(ControlData::WaitTimeout)),
            1
        );
    }

    #[test]
    fn status_takes_a_state_label_progress_and_attention() {
        assert_eq!(
            parse_cli_request(&args(
                "--pane 2 status waiting need a review --attention --progress 40%"
            ))
            .unwrap(),
            ControlRequest::SetPaneStatus {
                status: Some(PaneStatus {
                    state: PaneState::Waiting,
                    label: "need a review".to_string(),
                    progress: Some(0.4),
                    attention: true,
                }),
                target: Some(2),
            }
        );
        assert_eq!(
            parse_cli_request(&args("status clear")).unwrap(),
            ControlRequest::SetPaneStatus {
                status: None,
                target: None
            }
        );
        for bad in [
            "status",
            "status busy",
            "status working --progress",
            "status working --progress x",
        ] {
            assert!(parse_cli_request(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn regions_takes_a_pane_and_no_arguments() {
        assert_eq!(
            parse_cli_request(&args("--pane 3 regions")).unwrap(),
            ControlRequest::Regions { target: Some(3) }
        );
        assert!(parse_cli_request(&args("regions extra")).is_err());
    }

    #[test]
    fn images_takes_a_pane_and_no_arguments() {
        assert_eq!(
            parse_cli_request(&args("--pane 3 images")).unwrap(),
            ControlRequest::Images { target: Some(3) }
        );
        assert!(parse_cli_request(&args("images extra")).is_err());
    }

    #[test]
    fn last_command_takes_a_tail_and_exits_with_the_commands_status() {
        assert_eq!(
            parse_cli_request(&args("--pane 1 last-command --tail 20")).unwrap(),
            ControlRequest::LastCommand {
                tail_lines: Some(20),
                target: Some(1),
            }
        );
        assert!(parse_cli_request(&args("last-command --tail")).is_err());
        assert!(parse_cli_request(&args("last-command extra")).is_err());

        let last = |exit_code, running| {
            ControlResponse::Data(ControlData::LastCommand {
                command: "make".to_string(),
                output: String::new(),
                exit_code,
                running,
                output_available: true,
            })
        };
        assert_eq!(exit_status(&last(Some(2), false)), 2);
        assert_eq!(exit_status(&last(None, true)), 0);
    }

    #[test]
    fn pane_flag_after_the_command_is_just_text() {
        assert_eq!(
            parse_cli_request(&args("send-text --pane 3")).unwrap(),
            ControlRequest::SendText {
                text: "--pane 3".to_string(),
                target: None,
                through_multiplexer: false,
            }
        );
    }

    #[test]
    fn pane_flag_is_refused_where_it_cannot_apply() {
        assert!(parse_cli_request(&args("--pane 3 tabs")).is_err());
        assert!(parse_cli_request(&args("--pane x text")).is_err());
        assert!(parse_cli_request(&args("--pane")).is_err());
    }

    #[test]
    fn split_defaults_to_the_right_and_takes_a_command() {
        assert_eq!(
            parse_cli_request(&args("split")).unwrap(),
            ControlRequest::SplitPane {
                direction: SplitDirection::Right,
                command: None,
                args: Vec::new(),
                working_dir: None,
                target: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--pane 3 split down htop -d 10")).unwrap(),
            ControlRequest::SplitPane {
                direction: SplitDirection::Down,
                command: Some("htop".to_string()),
                args: vec!["-d".to_string(), "10".to_string()],
                working_dir: None,
                target: Some(3),
            }
        );
        // A program called `right` would be ambiguous; a flag is an error.
        assert!(parse_cli_request(&args("split --down")).is_err());
    }

    #[test]
    fn split_targets_the_callers_own_pane_unless_told_otherwise() {
        let mut request = parse_cli_request(&args("split")).unwrap();
        default_split_target(&mut request, Some(7));
        assert!(matches!(
            request,
            ControlRequest::SplitPane {
                target: Some(7),
                ..
            }
        ));

        let mut request = parse_cli_request(&args("--pane 3 split")).unwrap();
        default_split_target(&mut request, Some(7));
        assert!(matches!(
            request,
            ControlRequest::SplitPane {
                target: Some(3),
                ..
            }
        ));

        let mut request = parse_cli_request(&args("split")).unwrap();
        default_split_target(&mut request, None);
        assert!(matches!(
            request,
            ControlRequest::SplitPane { target: None, .. }
        ));

        // Only splits: a new tab has no pane to be next to.
        let mut request = parse_cli_request(&args("new-tab")).unwrap();
        default_split_target(&mut request, Some(7));
        assert_eq!(request, parse_cli_request(&args("new-tab")).unwrap());
    }

    #[test]
    fn lua_open_parses_its_grants_and_placement() {
        assert_eq!(
            LuaOpen::parse(&args("tool.luau")).unwrap(),
            LuaOpen {
                script: "tool.luau".to_string(),
                ..LuaOpen::default()
            }
        );
        assert_eq!(
            LuaOpen::parse(&args(
                "--split down --exec git --log l.log tool.luau --exec ulttyctl --allow-exec"
            ))
            .unwrap(),
            LuaOpen {
                script: "tool.luau".to_string(),
                split: Some(SplitDirection::Down),
                exec: vec!["git".to_string(), "ulttyctl".to_string()],
                allow_exec: true,
                log: Some("l.log".to_string()),
            }
        );
        // A grant with spaces is one argument, kept whole for ulttui-lua.
        let open = LuaOpen::parse(&[
            "--exec".to_string(),
            "ulttyctl --json panes".to_string(),
            "tool.luau".to_string(),
        ])
        .unwrap();
        assert_eq!(open.exec, ["ulttyctl --json panes"]);
        // `--` ends the options, so a file called `--help` can be opened.
        assert_eq!(
            LuaOpen::parse(&args("--exec git -- --help")).unwrap(),
            LuaOpen {
                script: "--help".to_string(),
                exec: vec!["git".to_string()],
                ..LuaOpen::default()
            }
        );
        for bad in [
            "",
            "--exec",
            "--exec git",
            "--split left tool.luau",
            "--split",
            "--trust tool.luau",
            "a.luau b.luau",
            "-- a.luau b.luau",
        ] {
            assert!(LuaOpen::parse(&args(bad)).is_err(), "{bad:?}");
        }
        assert!(parse_cli_request(&args("lua")).is_err());
        assert!(parse_cli_request(&args("lua close x.luau")).is_err());
        assert!(parse_cli_request(&args("lua open /nonexistent/x.luau")).is_err());
    }

    #[test]
    fn lua_open_refuses_before_opening_what_ulttui_lua_would_refuse() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tool.luau"), "return {}").unwrap();
        let check = |line: &str| LuaOpen::parse(&args(line)).unwrap().check(dir.path());

        assert_eq!(check("tool.luau"), Ok(()));
        assert_eq!(check("--exec git --allow-exec tool.luau"), Ok(()));
        let one_command = LuaOpen::parse(&[
            "--exec".to_string(),
            "ulttyctl --json panes".to_string(),
            "tool.luau".to_string(),
        ])
        .unwrap();
        assert_eq!(one_command.check(dir.path()), Ok(()));

        assert_eq!(
            check("missing.luau"),
            Err("missing.luau: no such file".into())
        );
        // A grant on a program runner is refused with ulttui-lua's own words,
        // which name the flag to use instead.
        for refused in ["sh", "/usr/bin/env", "python3", "ulttyctl"] {
            let error = check(&format!("--exec git --exec {refused} tool.luau")).unwrap_err();
            assert_eq!(
                error,
                ultty_protocol::exec_grant::parse(refused).unwrap_err()
            );
            assert!(error.contains("--allow-exec"), "{error}");
        }
        // --allow-exec does not excuse a refused grant: ulttui-lua still
        // refuses it, so the pane would only show an error.
        assert!(check("--exec sh --allow-exec tool.luau").is_err());
    }

    #[test]
    fn lua_open_runs_the_script_in_the_callers_directory_with_its_grants() {
        let open = LuaOpen::parse(&args("--exec ulttyctl --log l.log tools/panes.luau")).unwrap();
        assert_eq!(
            open.request("/opt/ultty/ulttui-lua", std::path::Path::new("/home/me")),
            ControlRequest::NewTab {
                title: Some("panes.luau".to_string()),
                command: Some("/opt/ultty/ulttui-lua".to_string()),
                args: args(
                    "--wait-on-error --exec ulttyctl --log /home/me/l.log /home/me/tools/panes.luau"
                ),
                working_dir: Some("/home/me".to_string()),
                window: None,
                pane: None,
            }
        );
        let open = LuaOpen::parse(&args("--allow-exec --log /var/l.log /abs/tool.luau")).unwrap();
        assert_eq!(
            open.request("ulttui-lua", std::path::Path::new("/home/me")),
            ControlRequest::NewTab {
                title: Some("tool.luau".to_string()),
                command: Some("ulttui-lua".to_string()),
                args: args("--wait-on-error --allow-exec --log /var/l.log /abs/tool.luau"),
                working_dir: Some("/home/me".to_string()),
                window: None,
                pane: None,
            }
        );
    }

    #[test]
    fn lua_open_in_a_split_draws_natively_and_takes_a_pane() {
        let open = LuaOpen::parse(&args("--split right --exec git tool.luau")).unwrap();
        assert_eq!(
            open.request("/a=b/ulttui-lua", std::path::Path::new("/w")),
            ControlRequest::SplitPane {
                direction: SplitDirection::Right,
                command: Some("/a=b/ulttui-lua".to_string()),
                // No `--ansi`: the tool draws natively in its pane (ADR 0025).
                args: args("--wait-on-error --exec git /w/tool.luau"),
                working_dir: Some("/w".to_string()),
                target: None,
            }
        );
        // `--pane` names the pane to split next to; the file must exist for
        // the full command line, so use this one.
        let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/lua/hello.luau")
            .display()
            .to_string();
        match parse_cli_request(&args(&format!("--pane 5 lua open --split down {here}"))).unwrap() {
            ControlRequest::SplitPane {
                direction: SplitDirection::Down,
                target: Some(5),
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match parse_cli_request(&args(&format!("--pane 5 lua open {here}"))).unwrap() {
            ControlRequest::NewTab {
                window: None,
                pane: Some(5),
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match parse_cli_request(&args(&format!("--window 2 lua open {here}"))).unwrap() {
            ControlRequest::NewTab {
                window: Some(2),
                pane: None,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn window_commands_and_global_window_flag_parse_and_validate() {
        assert_eq!(
            parse_cli_request(&args("windows")).unwrap(),
            ControlRequest::ListWindows
        );
        assert!(parse_cli_request(&args("windows extra")).is_err());

        assert_eq!(
            parse_cli_request(&args("new-window")).unwrap(),
            ControlRequest::NewWindow {
                title: None,
                command: None,
                args: Vec::new(),
                working_dir: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("new-window htop -d 5")).unwrap(),
            ControlRequest::NewWindow {
                title: None,
                command: Some("htop".to_string()),
                args: vec!["-d".to_string(), "5".to_string()],
                working_dir: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("close-window 2")).unwrap(),
            ControlRequest::CloseWindow { window: 2 }
        );
        assert!(parse_cli_request(&args("close-window")).is_err());
        assert!(parse_cli_request(&args("close-window nope")).is_err());

        assert_eq!(
            parse_cli_request(&args("move-tab 2 --window 1")).unwrap(),
            ControlRequest::MoveTab {
                tab: 1,
                window: Some(1),
                new_window: false,
            }
        );
        assert_eq!(
            parse_cli_request(&args("move-tab 2 --new-window")).unwrap(),
            ControlRequest::MoveTab {
                tab: 1,
                window: None,
                new_window: true,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--window 1 move-tab 2")).unwrap(),
            ControlRequest::MoveTab {
                tab: 1,
                window: Some(1),
                new_window: false,
            }
        );
        for bad in [
            "move-tab",
            "move-tab 0 --new-window",
            "move-tab 2",
            "move-tab 2 --window nope",
            "move-tab 2 --window 1 --new-window",
            "--window 1 move-tab 2 --new-window",
            "--window 1 move-tab 2 --window 2",
            "toggle-quick extra",
            "show-quick extra",
            "hide-quick extra",
            "--window 1 toggle-quick",
            "--pane 1 hide-quick",
        ] {
            assert!(parse_cli_request(&args(bad)).is_err(), "{bad}");
        }
        assert!(matches!(
            parse_cli_request(&args("toggle-quick")).unwrap(),
            ControlRequest::ToggleQuick { .. }
        ));
        assert!(matches!(
            parse_cli_request(&args("show-quick")).unwrap(),
            ControlRequest::ShowQuick { .. }
        ));
        assert_eq!(
            parse_cli_request(&args("hide-quick")).unwrap(),
            ControlRequest::HideQuick
        );

        assert_eq!(
            parse_cli_request(&args("--window 3 focus")).unwrap(),
            ControlRequest::FocusWindow {
                window: Some(3),
                pane: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--pane 9 fullscreen")).unwrap(),
            ControlRequest::ToggleFullscreen {
                window: None,
                pane: Some(9),
            }
        );
        assert_eq!(
            parse_cli_request(&args("--window 1 --pane 9 resize 1024 768")).unwrap(),
            ControlRequest::Resize {
                width: 1024,
                height: 768,
                window: Some(1),
                pane: Some(9),
            }
        );
        assert_eq!(
            parse_cli_request(&args("--window 2 opacity 0.85")).unwrap(),
            ControlRequest::SetOpacity {
                opacity: 0.85,
                window: Some(2),
                pane: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--window 2 screenshot out.png")).unwrap(),
            ControlRequest::Screenshot {
                path: Some("out.png".to_string()),
                window: Some(2),
                pane: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args("--window 2 new-tab sh -c true")).unwrap(),
            ControlRequest::NewTab {
                title: None,
                command: Some("sh".to_string()),
                args: vec!["-c".to_string(), "true".to_string()],
                working_dir: None,
                window: Some(2),
                pane: None,
            }
        );

        assert_eq!(
            take_pid_flag(args("--window 2 --pid 42 focus")),
            Ok((args("--window 2 focus"), Some(42)))
        );
        assert_eq!(
            parse_cli_request(&args("send-text --window 2")).unwrap(),
            ControlRequest::SendText {
                text: "--window 2".to_string(),
                target: None,
                through_multiplexer: false,
            }
        );
        assert!(parse_cli_request(&args("--window 2 tabs")).is_err());
        assert!(parse_cli_request(&args("--window 2 text")).is_err());
        assert!(parse_cli_request(&args("--window nope focus")).is_err());
        assert!(parse_cli_request(&args("--window")).is_err());
    }

    #[test]
    fn window_commands_and_new_tab_fall_back_to_callers_pane_window() {
        let mut req = parse_cli_request(&args("new-tab")).unwrap();
        default_window_target(&mut req, Some(7));
        assert!(matches!(
            req,
            ControlRequest::NewTab {
                window: None,
                pane: Some(7),
                ..
            }
        ));

        let mut req = parse_cli_request(&args("--window 1 new-tab")).unwrap();
        default_window_target(&mut req, Some(7));
        assert!(matches!(
            req,
            ControlRequest::NewTab {
                window: Some(1),
                pane: None,
                ..
            }
        ));

        let mut req = parse_cli_request(&args("resize 900 700")).unwrap();
        default_window_target(&mut req, Some(7));
        assert!(matches!(
            req,
            ControlRequest::Resize {
                window: None,
                pane: Some(7),
                ..
            }
        ));

        let mut req = parse_cli_request(&args("--pane 4 focus")).unwrap();
        default_window_target(&mut req, Some(7));
        assert!(matches!(
            req,
            ControlRequest::FocusWindow {
                window: None,
                pane: Some(4),
            }
        ));
    }

    #[test]
    fn empty_reply_is_an_error() {
        assert!(parse_response("").is_err());
        assert!(parse_response("\n").is_err());
    }

    #[test]
    fn reply_parses_as_control_response() {
        let raw = serde_json::to_string(&ControlResponse::Data(ControlData::Pong)).unwrap();
        assert_eq!(
            parse_response(&format!("{raw}\n")),
            Ok(ControlResponse::Data(ControlData::Pong))
        );
    }

    #[test]
    fn errors_and_wait_timeouts_fail() {
        assert!(response_is_failure(&ControlResponse::Error {
            code: 403,
            message: "Authentication required".to_string(),
        }));
        assert!(response_is_failure(&ControlResponse::Data(
            ControlData::WaitTimeout
        )));
        assert!(!response_is_failure(&ControlResponse::Data(
            ControlData::WaitMatched { line: 0, col: 0 }
        )));
        assert!(!response_is_failure(&ControlResponse::Text {
            text: "ERROR on screen".to_string(),
        }));
    }

    #[test]
    fn wait_for_read_timeout_outlasts_the_wait() {
        let wait = ControlRequest::WaitFor {
            pattern: "DONE".to_string(),
            regex: false,
            timeout_ms: 10_000,
            until: Default::default(),
            target: None,
        };
        assert_eq!(read_timeout_for(&wait, 5), 15);
        assert_eq!(read_timeout_for(&wait, 60), 60);
        assert_eq!(read_timeout_for(&ControlRequest::Ping, 5), 5);
    }

    #[test]
    fn test_parse_token_commands() {
        use super::{ControlPermission, ControlScope};

        assert_eq!(
            parse_cli_request(&args("token issue --pane 4")).unwrap(),
            ControlRequest::IssueToken {
                scope: ControlScope::Pane { pane: 4 },
                permissions: vec![ControlPermission::Read],
                label: None,
                ttl_ms: None,
            }
        );
        assert_eq!(
            parse_cli_request(&args(
                "token issue --pane 4 --read --input --label bot --ttl 60"
            ))
            .unwrap(),
            ControlRequest::IssueToken {
                scope: ControlScope::Pane { pane: 4 },
                permissions: vec![ControlPermission::Read, ControlPermission::Input],
                label: Some("bot".to_string()),
                ttl_ms: Some(60_000),
            }
        );
        assert_eq!(
            parse_cli_request(&args("token issue --tab 2 --input")).unwrap(),
            ControlRequest::IssueToken {
                scope: ControlScope::Tab { tab: 1 },
                permissions: vec![ControlPermission::Input],
                label: None,
                ttl_ms: None,
            }
        );
        assert!(parse_cli_request(&args("token issue --pane 1 --tab 1")).is_err());
        assert!(parse_cli_request(&args("token issue")).is_err());
        assert!(parse_cli_request(&args("token issue --tab 0")).is_err());
        assert!(parse_cli_request(&args("token issue --pane 1 --ttl 0")).is_err());
        assert_eq!(
            parse_cli_request(&args("token revoke 7")).unwrap(),
            ControlRequest::RevokeToken { id: 7 }
        );
        assert_eq!(
            parse_cli_request(&args("token list")).unwrap(),
            ControlRequest::ListTokens
        );
    }
}
