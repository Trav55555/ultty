//! Live multi-pane agent fleet overview powered by `ulttyctl` (`panes`,
//! `subscribe-v2`, `text`, `focus-pane`, `send-text`).
//!
//! Runs as a dual-mode `ulttui` application: renders natively inside Ultty
//! (including through `ultty --attach`) and falls back to ANSI in any terminal.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use ulttui::event::{Event, Key, MouseEventKind};
use ulttui::prelude::*;

/// CLI options for `agent-console fleet`.
#[derive(Debug, Clone)]
pub struct FleetArgs {
    /// Optional explicit Ultty / `ultty-session` PID (`--pid`).
    pub pid: Option<u32>,
    /// Fallback poll interval when no `subscribe-v2` event arrives.
    pub interval: Duration,
    /// Path to `ulttyctl` executable.
    pub ulttyctl: String,
}

impl Default for FleetArgs {
    fn default() -> Self {
        Self {
            pid: None,
            interval: Duration::from_secs(2),
            ulttyctl: std::env::var("ULTTYCTL_BIN").unwrap_or_else(|_| "ulttyctl".to_string()),
        }
    }
}

/// Parse arguments following `agent-console fleet`.
pub fn parse_args(mut args: impl Iterator<Item = String>) -> anyhow::Result<FleetArgs> {
    let mut parsed = FleetArgs::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pid" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--pid requires a numeric process id"))?;
                parsed.pid = Some(raw.parse::<u32>()?);
            }
            "--interval-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--interval-ms requires milliseconds"))?;
                let ms = raw.parse::<u64>()?;
                parsed.interval = Duration::from_millis(ms.clamp(200, 60_000));
            }
            "--ulttyctl" => {
                parsed.ulttyctl = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--ulttyctl requires a path"))?;
            }
            other => anyhow::bail!("unknown fleet option: {other}"),
        }
    }
    Ok(parsed)
}

/// Pane status state serialized by `ulttyctl --json panes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetState {
    Idle,
    Working,
    Waiting,
    Done,
    Error,
}

/// Structured pane status serialized by `ulttyctl --json panes`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FleetStatus {
    pub state: FleetState,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub attention: bool,
}

impl FleetStatus {
    /// Urgency rank matching `ultty_protocol::control::PaneStatus::urgency`.
    pub fn urgency(&self) -> u8 {
        match (self.state, self.attention) {
            (FleetState::Error, _) => 4,
            (FleetState::Waiting, _) | (_, true) => 3,
            (FleetState::Working, _) => 2,
            (FleetState::Done, _) => 1,
            (FleetState::Idle, _) => 0,
        }
    }

    /// Short compact badge for the fleet list.
    pub fn badge(&self) -> &'static str {
        match (self.state, self.attention) {
            (FleetState::Error, _) => "[ERR]",
            (FleetState::Waiting, _) | (_, true) => "[WAIT]",
            (FleetState::Working, _) => "[WORK]",
            (FleetState::Done, _) => "[DONE]",
            (FleetState::Idle, _) => "[IDLE]",
        }
    }
}

/// One pane entry returned by `ulttyctl --json panes`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FleetPane {
    pub id: u64,
    #[serde(default)]
    pub tab_index: usize,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub foreground: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub status: Option<FleetStatus>,
}

impl FleetPane {
    /// Urgency rank used to keep blocked/errored agents at the top of the list.
    pub fn urgency(&self) -> u8 {
        self.status.as_ref().map_or(0, FleetStatus::urgency)
    }

    /// Display name preferring the pane title, else directory basename, else foreground program.
    pub fn display_name(&self) -> String {
        let title = self.title.trim();
        if !title.is_empty() {
            return title.to_string();
        }
        if let Some(cwd) = self.cwd.as_deref() {
            let trimmed = cwd.trim_end_matches('/');
            if let Some(base) = trimmed.rsplit('/').next().filter(|s| !s.is_empty()) {
                return base.to_string();
            }
        }
        self.foreground
            .clone()
            .unwrap_or_else(|| format!("pane {}", self.id))
    }

    /// Single-line list label for the fleet navigation rail.
    pub fn format_row(&self) -> String {
        let badge = self.status.as_ref().map_or("[IDLE]", FleetStatus::badge);
        let name = self.display_name();
        let detail = self
            .status
            .as_ref()
            .map(|s| s.label.trim())
            .filter(|label| !label.is_empty())
            .or(self.foreground.as_deref())
            .unwrap_or("");
        if detail.is_empty() {
            format!("{badge} #{} {name}", self.id)
        } else {
            format!("{badge} #{} {name} — {detail}", self.id)
        }
    }
}

#[derive(Deserialize)]
struct PanesEnvelope {
    status: String,
    #[serde(default)]
    data: Option<PanesData>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct PanesData {
    #[serde(default)]
    panes: Vec<FleetPane>,
}

#[derive(Deserialize)]
struct TextEnvelope {
    status: String,
    #[serde(default)]
    text: Option<String>,
}

/// Parse the JSON output of `ulttyctl --json panes` and sort panes by urgency.
pub fn parse_panes_json(raw: &str) -> anyhow::Result<Vec<FleetPane>> {
    let envelope: PanesEnvelope = serde_json::from_str(raw)?;
    if envelope.status != "data" {
        anyhow::bail!(
            "{}",
            envelope
                .message
                .unwrap_or_else(|| format!("unexpected control status: {}", envelope.status))
        );
    }
    let mut panes = envelope.data.map(|d| d.panes).unwrap_or_default();
    sort_by_urgency(&mut panes);
    Ok(panes)
}

/// Sort panes highest urgency first, breaking ties by tab index then pane ID.
pub fn sort_by_urgency(panes: &mut [FleetPane]) {
    panes.sort_by(|a, b| {
        b.urgency()
            .cmp(&a.urgency())
            .then_with(|| a.tab_index.cmp(&b.tab_index))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Extract the last `max_lines` non-empty lines from pane text for compact preview.
pub fn tail_preview(raw_text: &str, max_lines: usize) -> String {
    let non_empty: Vec<&str> = raw_text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(max_lines);
    non_empty[start..].join("\n")
}

/// Summary counts `(attention, working, done, total)` across all fleet panes.
pub fn summary_counts(panes: &[FleetPane]) -> (usize, usize, usize, usize) {
    let mut attention = 0;
    let mut working = 0;
    let mut done = 0;
    for pane in panes {
        match pane.urgency() {
            3 | 4 => attention += 1,
            2 => working += 1,
            1 => done += 1,
            _ => {}
        }
    }
    (attention, working, done, panes.len())
}

struct ControlBridge {
    ulttyctl: String,
    pid: Option<u32>,
}

impl ControlBridge {
    fn base_cmd(&self) -> Command {
        let mut cmd = Command::new(&self.ulttyctl);
        if let Some(pid) = self.pid {
            cmd.arg("--pid").arg(pid.to_string());
        }
        cmd
    }

    fn list_panes(&self) -> anyhow::Result<Vec<FleetPane>> {
        let out = self.base_cmd().args(["--json", "panes"]).output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            anyhow::bail!(
                "{}",
                if err.is_empty() {
                    "ulttyctl panes failed".to_string()
                } else {
                    err
                }
            );
        }
        let mut panes = parse_panes_json(&String::from_utf8_lossy(&out.stdout))?;
        if let Some(own_pane) = std::env::var("ULTTY_PANE")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            if panes.len() > 1 {
                panes.retain(|pane| pane.id != own_pane);
            }
        }
        Ok(panes)
    }

    fn read_preview(&self, pane_id: u64) -> String {
        let Ok(out) = self
            .base_cmd()
            .args(["--json", "--pane", &pane_id.to_string(), "text"])
            .output()
        else {
            return "(preview unavailable)".to_string();
        };
        if !out.status.success() {
            return "(preview unavailable)".to_string();
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        match serde_json::from_str::<TextEnvelope>(&raw) {
            Ok(env) if env.status == "text" => {
                let preview = tail_preview(env.text.as_deref().unwrap_or(""), 22);
                if preview.is_empty() {
                    "(empty pane)".to_string()
                } else {
                    preview
                }
            }
            _ => "(preview unavailable)".to_string(),
        }
    }

    fn focus_pane(&self, pane_id: u64) -> anyhow::Result<()> {
        let out = self
            .base_cmd()
            .args(["focus-pane", &pane_id.to_string()])
            .output()?;
        if !out.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn send_reply(&self, pane_id: u64, text: &str) -> anyhow::Result<()> {
        let payload = format!("{text}\n");
        let out = self
            .base_cmd()
            .args(["--pane", &pane_id.to_string(), "send-text", &payload])
            .output()?;
        if !out.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn spawn_subscriber(&self, dirty: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
        let ulttyctl = self.ulttyctl.clone();
        let pid = self.pid;
        thread::spawn(move || {
            let mut cmd = Command::new(&ulttyctl);
            if let Some(pid) = pid {
                cmd.arg("--pid").arg(pid.to_string());
            }
            let Ok(mut child) = cmd
                .arg("subscribe-v2")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if line.is_ok() {
                        dirty.store(true, Ordering::Release);
                    } else {
                        break;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

enum FleetMessage {
    MoveUp,
    MoveDown,
    SelectOrJump(u64),
    Jump,
    Refresh,
    StartReply,
    ReplyChar(char),
    ReplyBackspace,
    SubmitReply,
    CancelReply,
    Tick,
    Quit,
}

struct FleetApp {
    bridge: ControlBridge,
    interval: Duration,
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    panes: Vec<FleetPane>,
    selected: usize,
    preview: String,
    feedback: String,
    composing: bool,
    draft: String,
}

impl FleetApp {
    fn new(args: FleetArgs) -> Self {
        let dirty = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let bridge = ControlBridge {
            ulttyctl: args.ulttyctl,
            pid: args.pid,
        };
        bridge.spawn_subscriber(Arc::clone(&dirty), Arc::clone(&stop));
        let mut app = Self {
            bridge,
            interval: args.interval,
            dirty,
            stop,
            panes: Vec::new(),
            selected: 0,
            preview: String::new(),
            feedback: "connected via ulttyctl subscribe-v2".to_string(),
            composing: false,
            draft: String::new(),
        };
        app.refresh();
        app
    }

    fn selected_pane(&self) -> Option<&FleetPane> {
        self.panes.get(self.selected)
    }

    fn refresh(&mut self) {
        let prev_id = self.selected_pane().map(|p| p.id);
        match self.bridge.list_panes() {
            Ok(panes) => {
                self.panes = panes;
                if let Some(prev_id) = prev_id {
                    if let Some(pos) = self.panes.iter().position(|p| p.id == prev_id) {
                        self.selected = pos;
                    } else {
                        self.selected = self.selected.min(self.panes.len().saturating_sub(1));
                    }
                } else {
                    self.selected = 0;
                }
                self.refresh_preview();
            }
            Err(error) => {
                self.feedback = format!("refresh error: {error}");
            }
        }
    }

    fn refresh_preview(&mut self) {
        if let Some(pane) = self.selected_pane() {
            self.preview = self.bridge.read_preview(pane.id);
        } else {
            self.preview = "(no panes)".to_string();
        }
    }
}

impl Drop for FleetApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Application for FleetApp {
    type Message = FleetMessage;

    fn update(&mut self, msg: FleetMessage) -> Cmd<FleetMessage> {
        match msg {
            FleetMessage::MoveUp => {
                self.selected = self.selected.saturating_sub(1);
                self.refresh_preview();
                Cmd::none()
            }
            FleetMessage::MoveDown => {
                if self.selected + 1 < self.panes.len() {
                    self.selected += 1;
                    self.refresh_preview();
                }
                Cmd::none()
            }
            FleetMessage::SelectOrJump(pane_id) => {
                if let Some(pos) = self.panes.iter().position(|pane| pane.id == pane_id) {
                    if self.selected == pos {
                        match self.bridge.focus_pane(pane_id) {
                            Ok(()) => self.feedback = format!("focused pane #{pane_id}"),
                            Err(error) => self.feedback = format!("focus failed: {error}"),
                        }
                    } else {
                        self.selected = pos;
                        self.refresh_preview();
                    }
                }
                Cmd::none()
            }
            FleetMessage::Jump => {
                if let Some(pane) = self.selected_pane().cloned() {
                    match self.bridge.focus_pane(pane.id) {
                        Ok(()) => self.feedback = format!("focused pane #{}", pane.id),
                        Err(error) => self.feedback = format!("focus failed: {error}"),
                    }
                }
                Cmd::none()
            }
            FleetMessage::Refresh => {
                self.dirty.store(false, Ordering::Release);
                self.refresh();
                Cmd::none()
            }
            FleetMessage::StartReply => {
                if self.selected_pane().is_some() {
                    self.composing = true;
                    self.draft.clear();
                }
                Cmd::none()
            }
            FleetMessage::ReplyChar(ch) => {
                self.draft.push(ch);
                Cmd::none()
            }
            FleetMessage::ReplyBackspace => {
                self.draft.pop();
                Cmd::none()
            }
            FleetMessage::CancelReply => {
                self.composing = false;
                self.draft.clear();
                Cmd::none()
            }
            FleetMessage::SubmitReply => {
                if let Some(pane) = self.selected_pane().cloned() {
                    let reply = self.draft.trim().to_string();
                    self.composing = false;
                    self.draft.clear();
                    if !reply.is_empty() {
                        match self.bridge.send_reply(pane.id, &reply) {
                            Ok(()) => {
                                self.feedback = format!("sent reply to pane #{}", pane.id);
                                self.refresh_preview();
                            }
                            Err(error) => self.feedback = format!("send failed: {error}"),
                        }
                    }
                }
                Cmd::none()
            }
            FleetMessage::Tick => {
                if self.dirty.swap(false, Ordering::AcqRel) || !self.composing {
                    self.refresh();
                }
                Cmd::none()
            }
            FleetMessage::Quit => Cmd::Quit,
        }
    }

    fn subscriptions(&self) -> Sub<FleetMessage> {
        Sub::every(self.interval, || FleetMessage::Tick)
    }

    fn on_event(&mut self, event: &Event) -> Option<FleetMessage> {
        match event {
            Event::Click { id } if !self.composing => {
                if let Some(raw) = id.strip_prefix("fleet-pane-") {
                    return raw.parse::<u64>().ok().map(FleetMessage::SelectOrJump);
                }
                match id.as_str() {
                    "fleet-focus" => Some(FleetMessage::Jump),
                    "fleet-reply" => Some(FleetMessage::StartReply),
                    "fleet-refresh" => Some(FleetMessage::Refresh),
                    _ => None,
                }
            }
            Event::Mouse(mouse) if !self.composing => match mouse.kind {
                MouseEventKind::ScrollUp => Some(FleetMessage::MoveUp),
                MouseEventKind::ScrollDown => Some(FleetMessage::MoveDown),
                _ => None,
            },
            Event::Key(key_event) => {
                if key_event.modifiers.ctrl && key_event.key == Key::Char('c') {
                    return Some(FleetMessage::Quit);
                }
                if self.composing {
                    return match key_event.key {
                        Key::Escape => Some(FleetMessage::CancelReply),
                        Key::Enter => Some(FleetMessage::SubmitReply),
                        Key::Backspace => Some(FleetMessage::ReplyBackspace),
                        Key::Char(ch) if !key_event.modifiers.ctrl && !key_event.modifiers.alt => {
                            Some(FleetMessage::ReplyChar(ch))
                        }
                        _ => None,
                    };
                }
                match key_event.key {
                    Key::Char('q') => Some(FleetMessage::Quit),
                    Key::Char('k') | Key::Up => Some(FleetMessage::MoveUp),
                    Key::Char('j') | Key::Down => Some(FleetMessage::MoveDown),
                    Key::Enter => Some(FleetMessage::Jump),
                    Key::Char('i') => Some(FleetMessage::StartReply),
                    Key::Char('r') => Some(FleetMessage::Refresh),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn view(&self) -> impl View {
        let (attention, working, done, total) = summary_counts(&self.panes);
        let mut rail = Column::new().width(Dimension::Percent(40.0));
        if self.panes.is_empty() {
            rail = rail.child(Muted::new("(no panes found)"));
        } else {
            for (index, pane) in self.panes.iter().enumerate() {
                let mut button =
                    Button::new(pane.format_row()).id(format!("fleet-pane-{}", pane.id));
                if index == self.selected {
                    button = button.primary();
                } else if pane
                    .status
                    .as_ref()
                    .is_some_and(|status| status.state == FleetState::Error)
                {
                    button = button.danger();
                }
                rail = rail.child(button);
            }
        }

        let detail_header = self.selected_pane().map_or_else(
            || "No pane selected".to_string(),
            |pane| {
                let cwd = pane.cwd.as_deref().unwrap_or("-");
                let fg = pane.foreground.as_deref().unwrap_or("-");
                format!(
                    "#{} {}  |  fg: {}  |  cwd: {}",
                    pane.id,
                    pane.display_name(),
                    fg,
                    cwd
                )
            },
        );

        let footer = if self.composing {
            format!(
                "reply to #{}: {}_   (Enter send · Esc cancel)",
                self.selected_pane().map_or(0, |p| p.id),
                self.draft
            )
        } else {
            format!(
                "click / j/k navigate · click again / Enter focus · i reply · r refresh · q quit   |   {}",
                self.feedback
            )
        };

        Column::new()
            .flex_grow(1.0)
            .child(
                Row::new()
                    .gap(2.0)
                    .child(Title::new("Ultty Fleet"))
                    .child(Muted::new(format!(
                        "{attention} needs you · {working} working · {done} done · {total} panes"
                    ))),
            )
            .child(Divider::horizontal())
            .child(
                Row::new().flex_grow(1.0).child(rail).child(
                    Column::new()
                        .flex_grow(1.0)
                        .padding(1.0)
                        .child(Title::new(detail_header))
                        .child(
                            Row::new()
                                .gap(1.0)
                                .child(Button::new("Focus [Enter]").id("fleet-focus").primary())
                                .child(Button::new("Reply [i]").id("fleet-reply"))
                                .child(Button::new("Refresh [r]").id("fleet-refresh")),
                        )
                        .child(Text::new(self.preview.clone())),
                ),
            )
            .child(Divider::horizontal())
            .child(Muted::new(footer))
    }
}

/// Launch the interactive dual-mode fleet console.
pub fn run(args: FleetArgs) -> anyhow::Result<()> {
    FleetApp::new(args).run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_panes_json_sorts_by_urgency() {
        let raw = r#"{
            "status": "data",
            "data": {
                "type": "panes",
                "panes": [
                    {"id": 1, "tab_index": 0, "title": "shell", "cwd": "/home/trav/brain-2"},
                    {"id": 2, "tab_index": 1, "title": "porygon", "foreground": "claude", "status": {"state": "working", "label": "tests"}},
                    {"id": 3, "tab_index": 2, "title": "next-os", "foreground": "agy", "status": {"state": "waiting", "label": "approve push", "attention": true}},
                    {"id": 4, "tab_index": 3, "title": "ultty", "status": {"state": "error", "label": "clippy failed"}}
                ]
            }
        }"#;
        let panes = parse_panes_json(raw).unwrap();
        let ids: Vec<u64> = panes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![4, 3, 2, 1]);
        assert_eq!(summary_counts(&panes), (2, 1, 0, 4));
        assert!(panes[0].format_row().starts_with("[ERR] #4 ultty"));
        assert!(panes[1].format_row().starts_with("[WAIT] #3 next-os"));
    }

    #[test]
    fn test_tail_preview_keeps_last_non_empty_lines() {
        let preview = tail_preview("one\n\ntwo\nthree\n   \nfour\n", 2);
        assert_eq!(preview, "three\nfour");
    }

    #[test]
    fn test_display_name_falls_back_to_cwd_basename() {
        let pane = FleetPane {
            id: 9,
            tab_index: 0,
            active: true,
            focused: false,
            title: String::new(),
            foreground: Some("zsh".to_string()),
            cwd: Some("/home/travers/projects/tui-terminal/".to_string()),
            status: None,
        };
        assert_eq!(pane.display_name(), "tui-terminal");
    }

    #[test]
    fn test_click_and_scroll_events_map_to_fleet_messages() {
        let mut app = FleetApp {
            bridge: ControlBridge {
                ulttyctl: "ulttyctl".to_string(),
                pid: None,
            },
            interval: Duration::from_secs(2),
            dirty: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(true)),
            panes: Vec::new(),
            selected: 0,
            preview: String::new(),
            feedback: String::new(),
            composing: false,
            draft: String::new(),
        };

        assert!(matches!(
            app.on_event(&Event::Click {
                id: "fleet-pane-42".to_string(),
            }),
            Some(FleetMessage::SelectOrJump(42))
        ));
        assert!(matches!(
            app.on_event(&Event::Click {
                id: "fleet-focus".to_string(),
            }),
            Some(FleetMessage::Jump)
        ));
        assert!(matches!(
            app.on_event(&Event::Click {
                id: "fleet-reply".to_string(),
            }),
            Some(FleetMessage::StartReply)
        ));
        assert!(matches!(
            app.on_event(&Event::Mouse(ulttui::event::MouseEvent {
                kind: MouseEventKind::ScrollDown,
                x: 2,
                y: 3,
                modifiers: ulttui::event::Modifiers::default(),
            })),
            Some(FleetMessage::MoveDown)
        ));
        assert!(matches!(
            app.on_event(&Event::Mouse(ulttui::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                x: 2,
                y: 3,
                modifiers: ulttui::event::Modifiers::default(),
            })),
            Some(FleetMessage::MoveUp)
        ));
    }
}
