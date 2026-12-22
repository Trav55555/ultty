//! A session host that runs out of file descriptors keeps its programs and
//! serves again once some are free.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ultty::control::paths::ControlEndpoint;
use ultty_protocol::{AppMessage, Encode, CLIENT_DEFAULT_CAPABILITIES, PROTOCOL_VERSION};

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, log: &Path, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn sockets_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(sockets_under(&path));
        } else if path.extension().is_some_and(|ext| ext == "sock") {
            found.push(path);
        }
    }
    found
}

/// Whether the native server at `path` answers a `ClientHello`.
fn native_answers(path: &Path) -> bool {
    use std::io::Write;
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let hello = AppMessage::ClientHello {
        version: PROTOCOL_VERSION,
        requested_capabilities: CLIENT_DEFAULT_CAPABILITIES,
    };
    stream.write_all(&hello.encode_to_bytes()).is_ok() && stream.read_exact(&mut [0; 8]).is_ok()
}

#[test]
fn a_host_out_of_descriptors_survives_and_recovers() {
    let runtime = tempfile::tempdir().unwrap();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log = runtime.path().join("host.log");
    let child = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 48; exec \"$@\"", "sh"])
        .arg(Path::new(env!("CARGO_BIN_EXE_ulttyctl")).with_file_name("ultty-session"))
        .args(["host", "fds", "-e", "/bin/sleep", "120"])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_CONFIG_HOME", runtime.path())
        .env("ULTTY_LOG_FILE", "0")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut host = Host(child);
    let control = ControlEndpoint::for_pid(runtime.path(), pid);
    let panes = || {
        Command::new(env!("CARGO_BIN_EXE_ulttyctl"))
            .args(["--pid", &pid.to_string(), "panes"])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("ULTTY_LOG_FILE", "0")
            .output()
            .unwrap()
            .status
            .success()
    };
    wait_for("the control socket", &log, || panes().then_some(()));
    let sockets = sockets_under(runtime.path());
    let native = sockets
        .iter()
        .find(|path| path.to_string_lossy().contains("-tab"))
        .unwrap_or_else(|| panic!("no native socket in {sockets:?}"));
    assert!(sockets.contains(&control.socket), "{sockets:?}");
    assert!(native_answers(native));

    let held: Vec<UnixStream> = sockets
        .iter()
        .flat_map(|path| (0..60).filter_map(move |_| UnixStream::connect(path).ok()))
        .collect();
    wait_for("the limit to be reached", &log, || {
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("Cannot accept a connection")
            .then_some(())
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        host.0.try_wait().unwrap(),
        None,
        "the host ended: {}",
        std::fs::read_to_string(&log).unwrap()
    );

    drop(held);
    wait_for("control to answer again", &log, || panes().then_some(()));
    wait_for("native apps to connect again", &log, || {
        native_answers(native).then_some(())
    });
}
