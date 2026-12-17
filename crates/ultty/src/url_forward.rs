//! Opening a remote pane's loopback links on this machine through an SSH
//! local forward (`behavior.remote_url_forwarding`).
//!
//! A server that a program in a pane running `ssh devbox` prints as
//! `http://localhost:3000/` listens on `devbox`, not here. With the setting
//! on, a Ctrl+click on such a link starts (or reuses) `ssh -N -L
//! 127.0.0.1:<free port>:localhost:3000 -- devbox`, waits until the local
//! port accepts connections, and opens `http://127.0.0.1:<free port>/`.
//!
//! Only explicit opens get here, never hover. Only loopback targets with an
//! explicit port are forwarded ([`LoopbackTarget::parse`]). The destination
//! comes only from the pane's foreground `ssh` command line
//! ([`ssh_destination`]), never from anything the remote host prints. When a
//! loopback link from an `ssh` pane cannot be forwarded, nothing opens: the
//! local `localhost` is the wrong machine.
//!
//! Ready means `ssh` accepts connections on the local port, not that the
//! remote port does: `ssh` accepts first and only then asks the remote host,
//! so a link to a remote port nothing listens on still opens, and the
//! browser shows the refusal.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::attach::remote::valid_host;
use crate::config::RemoteUrlForwarding;
use crate::control::common::transport_destination_index;
use crate::url::UrlDetector;

/// How long a new forward has to start accepting connections. Long enough
/// for a fresh connection through a jump host to authenticate; nothing
/// blocks on it but the forward's own thread.
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one readiness probe waits for the local port to answer.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Pause between readiness probes.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A link target on the remote host's loopback interface: `http` or `https`,
/// host `localhost`, an IPv4 address in 127.0.0.0/8 or `[::1]`, an explicit
/// port and no user info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackTarget {
    /// `http` or `https`, lowercase.
    scheme: String,
    /// `localhost`, the IPv4 address, or `[::1]`, as `ssh -L` takes it.
    host: String,
    port: u16,
    /// Path, query and fragment exactly as written, possibly empty.
    rest: String,
}

impl LoopbackTarget {
    /// The loopback target `url` names, or `None` for any other link.
    ///
    /// Look-alikes are refused: `localhost.evil.com`, `127.0.0.1.nip.io`,
    /// `0.0.0.0`, `user@localhost`, a missing or zero port, and any other
    /// scheme.
    pub fn parse(url: &str) -> Option<Self> {
        if url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            return None;
        }
        let (scheme, after_scheme) = url.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let (authority, rest) = after_scheme.split_at(authority_end);
        if authority.contains('@') {
            return None;
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (address, after_address) = bracketed.split_once(']')?;
                if address != "::1" {
                    return None;
                }
                ("[::1]".to_string(), after_address.strip_prefix(':')?)
            }
            None => {
                let (host, port) = authority.rsplit_once(':')?;
                (loopback_host_name(host)?, port)
            }
        };
        Some(Self {
            scheme,
            host,
            port: explicit_port(port)?,
            rest: rest.to_string(),
        })
    }

    /// The host the remote end of the forward connects to.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port the remote end of the forward connects to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The link rewritten to reach this target through a forward listening
    /// on `127.0.0.1:local_port`, keeping path, query and fragment.
    pub fn local_url(&self, local_port: u16) -> String {
        format!("{}://127.0.0.1:{local_port}{}", self.scheme, self.rest)
    }
}

impl fmt::Display for LoopbackTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// `localhost` (any case) as `localhost`, or a 127.0.0.0/8 address in its
/// canonical form; `None` for any other host.
fn loopback_host_name(host: &str) -> Option<String> {
    if host.eq_ignore_ascii_case("localhost") {
        return Some("localhost".to_string());
    }
    host.parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_loopback)
        .map(|address| address.to_string())
}

/// A port written as 1 to 65535 in decimal digits only.
fn explicit_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse().ok().filter(|port| *port != 0)
}

/// The destination of an `ssh` command line (`argv[0]` first), if it has a
/// valid one ([`valid_host`]).
pub fn ssh_destination(cmdline: &[String]) -> Option<&str> {
    let destination = cmdline.get(transport_destination_index("ssh", cmdline)?)?;
    valid_host(destination).then_some(destination.as_str())
}

/// The arguments of the `ssh` that forwards `127.0.0.1:local_port` to
/// `target` as seen from `destination`. No shell, no agent forwarding, no
/// local commands, no prompts, and an exit if the forward cannot be set up.
/// It never joins a shared `ControlMaster` connection, which would keep the
/// forward open after this process is killed.
pub fn forward_args(destination: &str, target: &LoopbackTarget, local_port: u16) -> Vec<String> {
    [
        "-N",
        "-T",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "BatchMode=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "PermitLocalCommand=no",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-L",
    ]
    .into_iter()
    .map(str::to_string)
    .chain([
        format!("127.0.0.1:{local_port}:{}:{}", target.host, target.port),
        "--".to_string(),
        destination.to_string(),
    ])
    .collect()
}

/// How a Ctrl+clicked link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkRoute {
    /// As it is, on this machine.
    Local,
    /// Through a forward to `target` from `destination`.
    Forward {
        destination: String,
        target: LoopbackTarget,
    },
    /// Not at all: the link is a loopback target in a pane running `ssh`,
    /// but the pane's ssh destination could not be read.
    NoDestination,
}

/// How to open `url`, Ctrl+clicked in a pane whose foreground program is
/// `program()` with command line `cmdline()`. Each is asked only when the
/// answer depends on it.
pub fn route(
    setting: RemoteUrlForwarding,
    url: &str,
    program: impl FnOnce() -> Option<String>,
    cmdline: impl FnOnce() -> Option<Vec<String>>,
) -> LinkRoute {
    if setting == RemoteUrlForwarding::Off {
        return LinkRoute::Local;
    }
    let Some(target) = LoopbackTarget::parse(url) else {
        return LinkRoute::Local;
    };
    if program().as_deref() != Some("ssh") {
        return LinkRoute::Local;
    }
    match cmdline().as_deref().and_then(ssh_destination) {
        Some(destination) => LinkRoute::Forward {
            destination: destination.to_string(),
            target,
        },
        None => LinkRoute::NoDestination,
    }
}

/// Why a forwarded link did not open.
#[derive(Debug, thiserror::Error)]
pub enum ForwardError {
    /// The pane that owns the forwards closed.
    #[error("the pane closed before the forward was ready")]
    Closed,
    /// No local port could be reserved.
    #[error("no free local port: {0}")]
    Port(io::Error),
    /// `ssh` could not be started.
    #[error("could not start ssh: {0}")]
    Spawn(io::Error),
    /// `ssh` exited before the forward accepted a connection.
    #[error("ssh exited ({0}) before the forward was ready")]
    Exited(ExitStatus),
    /// The forward did not accept a connection in time.
    #[error("the forward did not accept connections within {0:?}")]
    NotReady(Duration),
}

/// What a forward is: the same remote target from the same destination.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ForwardKey {
    destination: String,
    host: String,
    port: u16,
}

/// A running `ssh -N -L` and the local port it listens on. Dropping it
/// kills and reaps the process.
#[derive(Debug)]
struct Forward {
    child: Child,
    local_port: u16,
    /// Whether the local port has accepted a connection.
    ready: bool,
}

impl Forward {
    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        if let Err(error) = self.child.kill() {
            tracing::debug!("Could not kill an SSH forward: {error}");
        }
        if let Err(error) = self.child.wait() {
            tracing::debug!("Could not reap an SSH forward: {error}");
        }
    }
}

/// The SSH forwards one pane started, reused while they run. Dropping it
/// (when the pane closes, or Ultty exits) kills and reaps every one,
/// including one still starting.
///
/// Only forward threads lock it, and never while waiting for a forward, so
/// closing a pane does not wait on a slow `ssh`.
#[derive(Debug)]
pub struct UrlForwards {
    /// The program run in place of `ssh`, with arguments put before the
    /// forward's own.
    ssh: Vec<OsString>,
    ready_timeout: Duration,
    live: Mutex<HashMap<ForwardKey, Forward>>,
}

impl Default for UrlForwards {
    fn default() -> Self {
        Self::new()
    }
}

impl UrlForwards {
    /// Forwards made with the `ssh` on `PATH`.
    pub fn new() -> Self {
        Self::with_ssh_command(vec![OsString::from("ssh")], READY_TIMEOUT)
    }

    /// Forwards made by running `command` (a program and any leading
    /// arguments) in place of `ssh`, each given `ready_timeout` to accept
    /// connections.
    pub fn with_ssh_command(command: Vec<OsString>, ready_timeout: Duration) -> Self {
        Self {
            ssh: command,
            ready_timeout,
            live: Mutex::new(HashMap::new()),
        }
    }

    fn live(&self) -> MutexGuard<'_, HashMap<ForwardKey, Forward>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The local port of the running forward for `key`, started now if there
    /// is none, and whether it has accepted a connection yet.
    fn start(
        &self,
        key: &ForwardKey,
        target: &LoopbackTarget,
    ) -> Result<(u16, bool), ForwardError> {
        let mut live = self.live();
        if let Some(forward) = live.get_mut(key) {
            if forward.running() {
                return Ok((forward.local_port, forward.ready));
            }
            live.remove(key);
        }
        let local_port = free_local_port().map_err(ForwardError::Port)?;
        let (program, leading) = self
            .ssh
            .split_first()
            .ok_or_else(|| ForwardError::Spawn(io::ErrorKind::NotFound.into()))?;
        let child = Command::new(program)
            .args(leading)
            .args(forward_args(&key.destination, target, local_port))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ForwardError::Spawn)?;
        tracing::info!(
            destination = %key.destination,
            local_port,
            "Started an SSH forward to {target} for a remote link"
        );
        live.insert(
            key.clone(),
            Forward {
                child,
                local_port,
                ready: false,
            },
        );
        Ok((local_port, false))
    }

    /// Whether the forward for `key` on `local_port` still runs. One that
    /// exited is forgotten.
    fn check_running(&self, key: &ForwardKey, local_port: u16) -> Result<(), ForwardError> {
        let mut live = self.live();
        let Some(forward) = live.get_mut(key).filter(|f| f.local_port == local_port) else {
            return Err(ForwardError::Closed);
        };
        match forward.child.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => {
                live.remove(key);
                Err(ForwardError::Exited(status))
            }
            Err(error) => {
                live.remove(key);
                Err(ForwardError::Spawn(error))
            }
        }
    }

    /// Mark the forward for `key` on `local_port` ready, or kill it.
    fn settle(&self, key: &ForwardKey, local_port: u16, ready: bool) {
        let mut live = self.live();
        if ready {
            if let Some(forward) = live.get_mut(key).filter(|f| f.local_port == local_port) {
                forward.ready = true;
            }
        } else if live.get(key).is_some_and(|f| f.local_port == local_port) {
            live.remove(key);
        }
    }
}

/// A local port that was free a moment ago.
fn free_local_port() -> io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

/// The URL that reaches `target` from `destination` through a forward owned
/// by `forwards`, started if none runs, once it accepts connections.
///
/// Blocks for up to the forward's ready timeout, so call it off the UI
/// thread. A forward that exits or does not become ready is killed. Fails
/// with [`ForwardError::Closed`] if `forwards` is dropped meanwhile.
pub fn forwarded_url(
    forwards: &Weak<UrlForwards>,
    destination: &str,
    target: &LoopbackTarget,
) -> Result<String, ForwardError> {
    let key = ForwardKey {
        destination: destination.to_string(),
        host: target.host.clone(),
        port: target.port,
    };
    let (local_port, ready, timeout) = {
        let owner = forwards.upgrade().ok_or(ForwardError::Closed)?;
        let (local_port, ready) = owner.start(&key, target)?;
        (local_port, ready, owner.ready_timeout)
    };
    if !ready {
        wait_until_ready(forwards, &key, local_port, timeout)?;
    }
    Ok(target.local_url(local_port))
}

fn wait_until_ready(
    forwards: &Weak<UrlForwards>,
    key: &ForwardKey,
    local_port: u16,
    timeout: Duration,
) -> Result<(), ForwardError> {
    let deadline = Instant::now() + timeout;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, local_port));
    loop {
        let accepted = TcpStream::connect_timeout(&address, PROBE_TIMEOUT).is_ok();
        let owner = forwards.upgrade().ok_or(ForwardError::Closed)?;
        owner.check_running(key, local_port)?;
        if accepted {
            owner.settle(key, local_port, true);
            return Ok(());
        }
        if Instant::now() >= deadline {
            owner.settle(key, local_port, false);
            return Err(ForwardError::NotReady(timeout));
        }
        drop(owner);
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Open `target` from `destination` through a forward owned by `forwards`,
/// on a background thread, as Ctrl+click opens links. Failures are logged;
/// nothing opens locally in their place.
pub fn open_in_background(
    forwards: &Arc<UrlForwards>,
    destination: String,
    target: LoopbackTarget,
) {
    let forwards = Arc::downgrade(forwards);
    let spawned = std::thread::Builder::new()
        .name("url-forward".into())
        .spawn(
            move || match forwarded_url(&forwards, &destination, &target) {
                Ok(url) => match UrlDetector::open_url(&url) {
                    Ok(()) => tracing::info!("Opened {target} on {destination} as {url}"),
                    Err(error) => tracing::warn!("{error}"),
                },
                Err(error) => {
                    tracing::warn!("Did not open {target} on {destination}: {error}");
                }
            },
        );
    if let Err(error) = spawned {
        tracing::warn!("Could not start a thread to forward a remote link: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    fn target(url: &str) -> LoopbackTarget {
        LoopbackTarget::parse(url).unwrap_or_else(|| panic!("{url} is a loopback target"))
    }

    #[test]
    fn loopback_targets_with_a_port_are_accepted() {
        for (url, host, port) in [
            ("http://localhost:3000", "localhost", 3000),
            ("http://localhost:3000/x", "localhost", 3000),
            ("https://LOCALHOST:8443/", "localhost", 8443),
            ("HTTP://127.0.0.1:8080/", "127.0.0.1", 8080),
            ("http://127.1.2.3:1?q", "127.1.2.3", 1),
            ("http://[::1]:5173/#top", "[::1]", 5173),
            ("http://localhost:65535", "localhost", 65535),
        ] {
            let target = target(url);
            assert_eq!((target.host(), target.port()), (host, port), "{url}");
        }
    }

    #[test]
    fn other_links_are_not_loopback_targets() {
        for url in [
            "http://localhost/",
            "http://localhost:/",
            "http://localhost:0/",
            "http://localhost:65536/",
            "http://localhost:+80/",
            "http://localhost:80x/",
            "http://user@localhost:3000/",
            "http://user:pass@127.0.0.1:3000/",
            "http://localhost:3000@evil.com/",
            "http://localhost.evil.com:3000/",
            "http://evil.com:3000/?localhost:3000",
            "http://127.0.0.1.nip.io:3000/",
            "http://0.0.0.0:3000/",
            "http://128.0.0.1:3000/",
            "http://127.0.0.01:3000/",
            "http://[::]:3000/",
            "http://[::2]:3000/",
            "http://[::1]/",
            "http://[0:0:0:0:0:0:0:1]:3000/",
            "http://localhost.:3000/",
            "ftp://localhost:21/",
            "file://localhost:1/etc/passwd",
            "javascript://localhost:1/",
            "localhost:3000",
            "http://localhost:3000/a b",
            "http://localhost:3000/\n",
            "",
        ] {
            assert_eq!(LoopbackTarget::parse(url), None, "{url:?}");
        }
    }

    #[test]
    fn the_local_url_keeps_path_query_and_fragment() {
        assert_eq!(
            target("http://localhost:3000/a/b?x=1&y=%20#frag").local_url(40001),
            "http://127.0.0.1:40001/a/b?x=1&y=%20#frag"
        );
        assert_eq!(
            target("HTTPS://[::1]:8443?only=query").local_url(40002),
            "https://127.0.0.1:40002?only=query"
        );
        assert_eq!(
            target("http://127.0.0.1:8080#f").local_url(40003),
            "http://127.0.0.1:40003#f"
        );
        assert_eq!(
            target("http://localhost:3000").local_url(40004),
            "http://127.0.0.1:40004"
        );
    }

    #[test]
    fn the_forward_binds_this_hosts_loopback_on_its_own_connection_and_runs_no_command() {
        assert_eq!(
            forward_args("user@devbox", &target("http://localhost:3000/x"), 40001),
            argv(&[
                "-N",
                "-T",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "BatchMode=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-L",
                "127.0.0.1:40001:localhost:3000",
                "--",
                "user@devbox",
            ])
        );
        let v6 = forward_args("devbox", &target("http://[::1]:5173/"), 40002);
        assert_eq!(
            v6[v6.len() - 3..],
            argv(&["127.0.0.1:40002:[::1]:5173", "--", "devbox"])
        );
        let v4 = forward_args("devbox", &target("http://127.0.0.2:8080/"), 40003);
        assert_eq!(v4[v4.len() - 3], "127.0.0.1:40003:127.0.0.2:8080");
    }

    #[test]
    fn the_destination_comes_from_the_ssh_command_line() {
        for (cmdline, destination) in [
            (&["ssh", "host"][..], "host"),
            (&["/usr/bin/ssh", "host"], "host"),
            (&["ssh", "-p", "2222", "user@host"], "user@host"),
            (&["ssh", "-p2222", "user@host"], "user@host"),
            (&["ssh", "-i", "key", "-J", "jump", "host", "cmd"], "host"),
            (&["ssh", "-vt", "-l", "me", "host", "tmux", "a"], "host"),
            (&["ssh", "--", "host"], "host"),
            (&["ssh", "-oFoo=bar", "host"], "host"),
            (&["ssh", "-o", "Foo=bar", "host"], "host"),
            (&["ssh", "-A", "host.example.com"], "host.example.com"),
        ] {
            assert_eq!(
                ssh_destination(&argv(cmdline)),
                Some(destination),
                "{cmdline:?}"
            );
        }
    }

    #[test]
    fn a_command_line_without_a_valid_destination_has_none() {
        for cmdline in [
            &["ssh"][..],
            &[],
            &["ssh", "-v"],
            &["ssh", "-p", "2222"],
            &["ssh", "-i", "key"],
            &["ssh", "--"],
            &["ssh", "--", "-oProxyCommand=sh"],
            &["ssh", "-", "host"],
            &["ssh", "host;rm"],
            &["ssh", "ssh://host"],
            &["ssh", "$(id)"],
        ] {
            assert_eq!(ssh_destination(&argv(cmdline)), None, "{cmdline:?}");
        }
    }

    fn route_for(
        setting: RemoteUrlForwarding,
        url: &str,
        program: Option<&str>,
        cmdline: Option<&[&str]>,
    ) -> LinkRoute {
        route(
            setting,
            url,
            || program.map(str::to_string),
            || cmdline.map(argv),
        )
    }

    #[test]
    fn a_loopback_link_in_an_ssh_pane_is_forwarded_when_the_setting_is_on() {
        assert_eq!(
            route_for(
                RemoteUrlForwarding::On,
                "http://localhost:3000/x",
                Some("ssh"),
                Some(&["ssh", "-p", "2222", "me@devbox"]),
            ),
            LinkRoute::Forward {
                destination: "me@devbox".to_string(),
                target: target("http://localhost:3000/x"),
            }
        );
    }

    #[test]
    fn links_open_as_today_unless_forwarding_applies() {
        let ssh = Some(&["ssh", "devbox"][..]);
        for (setting, url, program) in [
            (
                RemoteUrlForwarding::Off,
                "http://localhost:3000/",
                Some("ssh"),
            ),
            (RemoteUrlForwarding::On, "https://example.com/", Some("ssh")),
            (RemoteUrlForwarding::On, "http://localhost/", Some("ssh")),
            (
                RemoteUrlForwarding::On,
                "http://localhost:3000/",
                Some("zsh"),
            ),
            (
                RemoteUrlForwarding::On,
                "http://localhost:3000/",
                Some("mosh-client"),
            ),
            (
                RemoteUrlForwarding::On,
                "http://localhost:3000/",
                Some("tmux: client"),
            ),
            (RemoteUrlForwarding::On, "http://localhost:3000/", None),
        ] {
            assert_eq!(
                route_for(setting, url, program, ssh),
                LinkRoute::Local,
                "{setting:?} {url} {program:?}"
            );
        }
    }

    #[test]
    fn with_the_setting_off_the_pane_is_not_inspected() {
        let route = route(
            RemoteUrlForwarding::Off,
            "http://localhost:3000/",
            || panic!("the foreground program was read"),
            || panic!("the command line was read"),
        );
        assert_eq!(route, LinkRoute::Local);
    }

    #[test]
    fn an_ssh_pane_without_a_readable_destination_opens_nothing() {
        for cmdline in [None, Some(&["ssh"][..]), Some(&["ssh", "-p", "22"][..])] {
            assert_eq!(
                route_for(
                    RemoteUrlForwarding::On,
                    "http://127.0.0.1:8080/",
                    Some("ssh"),
                    cmdline
                ),
                LinkRoute::NoDestination,
                "{cmdline:?}"
            );
        }
    }

    /// A stand-in for `ssh` run as `sh <script>`: it appends its arguments
    /// and its pid to files in `dir`, then runs `then` with `$port` set to
    /// the local port of its `-L` argument.
    fn fake_ssh(dir: &Path, then: &str) -> (Vec<OsString>, PathBuf, PathBuf) {
        let args = dir.join("args");
        let pids = dir.join("pids");
        let script = dir.join("ssh.sh");
        std::fs::write(
            &script,
            format!(
                r#"printf '%s\n' "$@" >> '{args}'
echo $$ >> '{pids}'
for arg; do case "$arg" in 127.0.0.1:*) spec="$arg" ;; esac; done
port=${{spec#127.0.0.1:}}
port=${{port%%:*}}
{then}
"#,
                args = args.display(),
                pids = pids.display(),
            ),
        )
        .unwrap();
        (vec!["/bin/sh".into(), script.into()], args, pids)
    }

    /// Replace the fake with a listener on `$port` that lives until killed.
    const LISTEN: &str = r#"sleep 0.2
exec python3 -I -c 'import socket, sys, time
s = socket.socket()
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen()
time.sleep(600)' "$port""#;

    fn pids(file: &Path) -> Vec<i32> {
        std::fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    fn reaped(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH)
    }

    fn port_of(url: &str) -> u16 {
        let authority = url.strip_prefix("http://127.0.0.1:").unwrap();
        authority.split('/').next().unwrap().parse().unwrap()
    }

    #[test]
    fn a_forward_is_started_once_reused_and_killed_with_its_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (command, args_file, pids_file) = fake_ssh(dir.path(), LISTEN);
        let forwards = Arc::new(UrlForwards::with_ssh_command(command, READY_TIMEOUT));
        let link = target("http://localhost:3000/app?x=1#y");

        let url = forwarded_url(&Arc::downgrade(&forwards), "me@devbox", &link).unwrap();

        let local_port = port_of(&url);
        assert_eq!(url, format!("http://127.0.0.1:{local_port}/app?x=1#y"));
        let args = std::fs::read_to_string(&args_file).unwrap();
        let expected = forward_args("me@devbox", &link, local_port).join("\n") + "\n";
        assert_eq!(args, expected);
        TcpStream::connect((Ipv4Addr::LOCALHOST, local_port)).unwrap();

        let again = forwarded_url(&Arc::downgrade(&forwards), "me@devbox", &link).unwrap();
        assert_eq!(again, url);
        let started = pids(&pids_file);
        assert_eq!(started.len(), 1, "the second open started another ssh");

        drop(forwards);
        assert!(reaped(started[0]), "the forward still runs or is unreaped");
    }

    #[test]
    fn different_targets_get_different_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let (command, _, pids_file) = fake_ssh(dir.path(), LISTEN);
        let forwards = Arc::new(UrlForwards::with_ssh_command(command, READY_TIMEOUT));
        let weak = Arc::downgrade(&forwards);

        let first = forwarded_url(&weak, "devbox", &target("http://localhost:3000/")).unwrap();
        let second = forwarded_url(&weak, "devbox", &target("http://localhost:3001/")).unwrap();
        let other_host = forwarded_url(&weak, "other", &target("http://localhost:3000/")).unwrap();

        assert_ne!(port_of(&first), port_of(&second));
        assert_ne!(port_of(&first), port_of(&other_host));
        let started = pids(&pids_file);
        assert_eq!(started.len(), 3);
        drop(forwards);
        assert!(started.into_iter().all(reaped));
    }

    #[test]
    fn an_ssh_that_exits_fails_the_open_and_is_started_again_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let (command, _, pids_file) = fake_ssh(dir.path(), "exit 255");
        let forwards = Arc::new(UrlForwards::with_ssh_command(command, READY_TIMEOUT));
        let link = target("http://localhost:3000/");

        let error = forwarded_url(&Arc::downgrade(&forwards), "devbox", &link).unwrap_err();
        assert!(
            matches!(error, ForwardError::Exited(status) if status.code() == Some(255)),
            "{error}"
        );
        forwarded_url(&Arc::downgrade(&forwards), "devbox", &link).unwrap_err();

        let started = pids(&pids_file);
        assert_eq!(started.len(), 2);
        assert!(started.into_iter().all(reaped));
    }

    #[test]
    fn a_forward_that_never_listens_times_out_and_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let (command, _, pids_file) = fake_ssh(dir.path(), "exec sleep 600");
        let timeout = Duration::from_millis(300);
        let forwards = Arc::new(UrlForwards::with_ssh_command(command, timeout));

        let started = Instant::now();
        let error = forwarded_url(
            &Arc::downgrade(&forwards),
            "devbox",
            &target("http://localhost:3000/"),
        )
        .unwrap_err();

        assert!(matches!(error, ForwardError::NotReady(_)), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let started = pids(&pids_file);
        assert_eq!(started.len(), 1);
        assert!(reaped(started[0]), "the timed-out forward still runs");
    }

    #[test]
    fn closing_the_pane_while_a_forward_starts_kills_it() {
        let dir = tempfile::tempdir().unwrap();
        let (command, _, pids_file) = fake_ssh(dir.path(), "exec sleep 600");
        let forwards = Arc::new(UrlForwards::with_ssh_command(command, READY_TIMEOUT));
        let weak = Arc::downgrade(&forwards);
        let opener = std::thread::spawn(move || {
            forwarded_url(&weak, "devbox", &target("http://localhost:3000/"))
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids(&pids_file).is_empty() {
            assert!(Instant::now() < deadline, "the forward never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(forwards);

        let error = opener.join().unwrap().unwrap_err();
        assert!(matches!(error, ForwardError::Closed), "{error}");
        assert!(reaped(pids(&pids_file)[0]), "the forward outlived its pane");
    }

    #[test]
    fn a_missing_ssh_fails_to_spawn() {
        let forwards = Arc::new(UrlForwards::with_ssh_command(
            vec!["/nonexistent/ultty-test-ssh".into()],
            READY_TIMEOUT,
        ));
        let error = forwarded_url(
            &Arc::downgrade(&forwards),
            "devbox",
            &target("http://localhost:3000/"),
        )
        .unwrap_err();
        assert!(matches!(error, ForwardError::Spawn(_)), "{error}");
    }
}
