//! Explicit local or SSH viewer connection selection.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use super::Options;
use crate::attach::remote::{
    connect_ssh, request_ssh_grant, ssh_command, DEFAULT_SSH_GRANT_TTL_SECONDS,
};
use crate::attach::transport::{read_admin_token, AttachmentClient};
use crate::attach::wire::{valid_session_name, Capability};

const HELP: &str = "Usage: ultty --attach SESSION [--observe] [--no-images] [--token-file PATH | --grant-via-ssh] [--ttl SECONDS] [--ssh HOST] [--no-auto-reconnect]\n\nClose the window to detach; terminate the host explicitly with ultty-session.\nAlt+1..9 (or Cmd+1..9 on macOS) selects a tab. Cmd+T / Ctrl+Shift+N opens a shell tab.\nCmd+D / Cmd+Shift+D splits right/down. Ctrl+Shift+T / Cmd+Shift+T claims a vacant controller lease.\nCtrl+Shift+R / Cmd+Shift+R reconnects immediately; clean disconnects auto-retry unless --no-auto-reconnect is set.\nUnconfirmed input is never replayed; some failures require reopening to resume control.\nCtrl+Shift+C/V (or Cmd+C/V on macOS) copies/pastes through the viewer clipboard. Shift-drag selects text.\n--no-images omits image overlays to save bandwidth.\nSSH requires either --token-file or --grant-via-ssh and an installed remote ultty-session.\n";

/// Parse attachment options, authenticate once, then run the replica viewer.
pub fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let parsed = parse(args)?;
    let Some(parsed) = parsed else {
        print!("{HELP}");
        return Ok(());
    };
    let token = match parsed.token_file {
        Some(path) => {
            let mut token = String::new();
            std::fs::File::open(&path)
                .with_context(|| format!("reading {}", path.display()))?
                .take(129)
                .read_to_string(&mut token)?;
            if token.len() > 128 || token.trim().is_empty() {
                bail!("invalid attachment credential file");
            }
            token.trim().to_owned()
        }
        None if parsed.grant_via_ssh => {
            let host = parsed
                .ssh
                .as_deref()
                .context("--grant-via-ssh requires --ssh HOST")?;
            let capabilities = if parsed.observe {
                vec![Capability::Read]
            } else {
                vec![
                    Capability::Read,
                    Capability::Input,
                    Capability::Spawn,
                    Capability::Layout,
                ]
            };
            request_ssh_grant(host, &parsed.name, capabilities, parsed.ttl_seconds)?
        }
        None if parsed.ssh.is_none() => read_admin_token(&parsed.name)?.expose_secret().to_owned(),
        None => bail!("--ssh requires --token-file or --grant-via-ssh"),
    };
    let client = if let Some(host) = parsed.ssh {
        connect_ssh(&host, &parsed.name, &token, !parsed.observe)?
    } else {
        AttachmentClient::connect(&parsed.name, &token, !parsed.observe)?
    };
    super::run(
        Options {
            name: parsed.name,
            screenshot: parsed.screenshot,
            exit_after: parsed.exit_after,
            auto_reconnect: parsed.auto_reconnect,
            no_images: parsed.no_images,
        },
        client,
    )
}

struct Parsed {
    name: String,
    observe: bool,
    no_images: bool,
    token_file: Option<PathBuf>,
    grant_via_ssh: bool,
    ttl_seconds: u64,
    auto_reconnect: bool,
    ssh: Option<String>,
    screenshot: Option<PathBuf>,
    exit_after: Option<Duration>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Parsed>> {
    let mut args = args.into_iter();
    let Some(name) = args.next() else { bail!(HELP) };
    if name == "--help" || name == "-h" {
        return Ok(None);
    }
    if !valid_session_name(&name) {
        bail!("invalid attachment session name");
    }
    let mut parsed = Parsed {
        name,
        observe: false,
        no_images: false,
        token_file: None,
        grant_via_ssh: false,
        ttl_seconds: DEFAULT_SSH_GRANT_TTL_SECONDS,
        auto_reconnect: true,
        ssh: None,
        screenshot: None,
        exit_after: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-images" => parsed.no_images = true,
            "--observe" => parsed.observe = true,
            "--grant-via-ssh" => parsed.grant_via_ssh = true,
            "--no-auto-reconnect" => parsed.auto_reconnect = false,
            "--ttl" => {
                let seconds = args.next().context("--ttl needs seconds")?.parse::<u64>()?;
                if !(1..=86400).contains(&seconds) {
                    bail!("--ttl must be 1..86400 seconds");
                }
                parsed.ttl_seconds = seconds;
            }
            "--token-file" => {
                parsed.token_file = Some(args.next().context("--token-file needs a path")?.into())
            }
            "--ssh" => {
                let host = args.next().context("--ssh needs a host or SSH alias")?;
                ssh_command(&host)?;
                parsed.ssh = Some(host);
            }
            "--screenshot" => {
                parsed.screenshot = Some(args.next().context("--screenshot needs a path")?.into())
            }
            "--exit-after-ms" => {
                let ms = args
                    .next()
                    .context("--exit-after-ms needs milliseconds")?
                    .parse::<u64>()?;
                if !(1..=3_600_000).contains(&ms) {
                    bail!("exit duration must be 1..3600000 milliseconds");
                }
                parsed.exit_after = Some(Duration::from_millis(ms));
            }
            "--help" | "-h" => return Ok(None),
            _ => bail!("unknown attachment option {arg}"),
        }
    }
    if parsed.grant_via_ssh && parsed.token_file.is_some() {
        bail!("--grant-via-ssh cannot be combined with --token-file");
    }
    if parsed.grant_via_ssh && parsed.ssh.is_none() {
        bail!("--grant-via-ssh requires --ssh HOST");
    }
    if parsed.ssh.is_some() && parsed.token_file.is_none() && !parsed.grant_via_ssh {
        bail!("--ssh requires --token-file or --grant-via-ssh");
    }
    Ok(Some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_parse_no_images() {
        assert!(
            parse(["work", "--no-images"].map(str::to_owned))
                .unwrap()
                .unwrap()
                .no_images
        );
        assert!(
            !parse(["work"].map(str::to_owned))
                .unwrap()
                .unwrap()
                .no_images
        );
    }

    #[test]
    fn test_remote_viewer_cannot_default_to_local_admin_token() {
        assert!(parse(["work", "--ssh", "host"].map(str::to_owned)).is_err());
        assert!(parse(["work", "--grant-via-ssh"].map(str::to_owned)).is_err());
        assert!(parse(
            [
                "work",
                "--ssh",
                "host",
                "--grant-via-ssh",
                "--token-file",
                "grant",
            ]
            .map(str::to_owned)
        )
        .is_err());
        let parsed = parse(
            [
                "work",
                "--observe",
                "--ssh",
                "host",
                "--token-file",
                "grant",
            ]
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert!(parsed.observe);
        assert!(parsed.auto_reconnect);
        assert_eq!(parsed.token_file, Some(PathBuf::from("grant")));

        let bootstrapped = parse(
            [
                "work",
                "--ssh",
                "aurora",
                "--grant-via-ssh",
                "--ttl",
                "1800",
                "--no-auto-reconnect",
            ]
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert!(bootstrapped.grant_via_ssh);
        assert_eq!(bootstrapped.ttl_seconds, 1800);
        assert!(!bootstrapped.auto_reconnect);
        assert_eq!(bootstrapped.ssh.as_deref(), Some("aurora"));
    }
}
