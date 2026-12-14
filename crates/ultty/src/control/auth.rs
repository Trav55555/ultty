//! Shared authentication helpers for local control endpoints.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ultty_protocol::control::{ControlPermission, ControlScope, TokenGrantInfo};

/// Random bytes in one control credential.
pub const AUTH_TOKEN_BYTES: usize = 32;

/// Prefix distinguishing issued scoped capability tokens from master tokens (ADR 0032).
pub const CAPABILITY_TOKEN_PREFIX: &str = "ultty_cap_";

/// Maximum simultaneous live scoped capability grants per control server.
pub const MAX_CAPABILITY_GRANTS: usize = 256;

/// Maximum byte length of a scoped grant's optional label.
pub const MAX_GRANT_LABEL_LEN: usize = 64;

/// Error code returned when a scoped capability token attempts an operation
/// outside its granted scope or permissions (ADR 0032).
pub const SCOPE_DENIED: u16 = 18;

/// Authority level of an authenticated control connection (ADR 0032).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientAuthority {
    /// Connection has not presented a valid token.
    #[default]
    Unauthenticated,
    /// Connection authenticated with the process master token file.
    Master,
    /// Connection authenticated with an in-memory scoped capability grant.
    Scoped(u64),
}

/// One in-memory scoped capability grant (ADR 0032).
#[derive(Debug, Clone)]
pub struct CapabilityGrant {
    pub id: u64,
    pub label: Option<String>,
    pub scope: ControlScope,
    /// Stable internal tab identifier pinned at issuance when `scope` is `ControlScope::Tab`.
    resolved_tab_id: Option<usize>,
    pub permissions: Vec<ControlPermission>,
    token: String,
    expires_at: Option<Instant>,
    revoked: bool,
    auto_pane: Option<u64>,
}

impl CapabilityGrant {
    /// Whether this grant is active (not revoked and not expired at `now`).
    pub fn is_active(&self, now: Instant) -> bool {
        !self.revoked && self.expires_at.is_none_or(|deadline| now < deadline)
    }

    /// Whether this grant includes `permission`.
    pub fn has_permission(&self, permission: ControlPermission) -> bool {
        self.permissions.contains(&permission)
    }

    /// Stable internal tab ID captured when a tab-scoped grant was issued.
    pub fn resolved_tab_id(&self) -> Option<usize> {
        self.resolved_tab_id
    }

    /// Public metadata view of this grant, excluding the secret token.
    pub fn info(&self, now: Instant) -> TokenGrantInfo {
        let active = self.is_active(now);
        let expires_in_ms = self.expires_at.map(|deadline| {
            deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        });
        TokenGrantInfo {
            id: self.id,
            label: self.label.clone(),
            scope: self.scope.clone(),
            permissions: self.permissions.clone(),
            active,
            expires_in_ms,
        }
    }
}

/// In-memory store of revocable, pane/tab-scoped capability grants (ADR 0032).
#[derive(Debug, Default)]
pub struct CapabilityStore {
    next_id: u64,
    grants: BTreeMap<u64, CapabilityGrant>,
}

impl CapabilityStore {
    /// Create an empty capability store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Issue a new scoped capability grant and return `(metadata, secret_token)`.
    pub fn issue(
        &mut self,
        scope: ControlScope,
        resolved_tab_id: Option<usize>,
        permissions: Vec<ControlPermission>,
        label: Option<String>,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<(TokenGrantInfo, String), String> {
        let mut deduped = Vec::new();
        for perm in permissions {
            if !deduped.contains(&perm) {
                deduped.push(perm);
            }
        }
        if deduped.is_empty() {
            return Err("At least one permission (read or input) is required".into());
        }
        if let Some(ref text) = label {
            if text.len() > MAX_GRANT_LABEL_LEN {
                return Err(format!("Grant label exceeds {MAX_GRANT_LABEL_LEN} bytes"));
            }
            if !text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
                return Err("Grant label must be printable ASCII".into());
            }
        }
        if let Some(duration) = ttl {
            if duration.is_zero() {
                return Err("Grant TTL must be greater than zero".into());
            }
        }

        self.prune_inactive(now);
        if self.grants.len() >= MAX_CAPABILITY_GRANTS {
            return Err(format!(
                "Maximum live capability grants ({MAX_CAPABILITY_GRANTS}) reached; revoke unused tokens first"
            ));
        }

        let token = generate_capability_token()
            .map_err(|err| format!("Failed to generate capability token: {err}"))?;
        self.next_id = self.next_id.saturating_add(1).max(1);
        let id = self.next_id;
        let grant = CapabilityGrant {
            id,
            label,
            scope,
            resolved_tab_id,
            permissions: deduped,
            token: token.clone(),
            expires_at: ttl.map(|duration| now + duration),
            revoked: false,
            auto_pane: None,
        };
        let info = grant.info(now);
        self.grants.insert(id, grant);
        Ok((info, token))
    }

    /// Issue a pane-scoped grant automatically bound to `pane`'s lifetime
    /// (ADR 0032 Slice 2).
    pub fn issue_auto_pane(
        &mut self,
        pane: u64,
        permissions: Vec<ControlPermission>,
        now: Instant,
    ) -> Result<(TokenGrantInfo, String), String> {
        let (info, token) = self.issue(
            ControlScope::Pane { pane },
            None,
            permissions,
            Some(format!("pane:{pane}")),
            None,
            now,
        )?;
        if let Some(grant) = self.grants.get_mut(&info.id) {
            grant.auto_pane = Some(pane);
        }
        Ok((info, token))
    }

    /// Revoke all auto-issued grants belonging to `pane`, returning their IDs.
    pub fn revoke_auto_pane(&mut self, pane: u64) -> Vec<u64> {
        let ids: Vec<u64> = self
            .grants
            .values()
            .filter(|grant| grant.auto_pane == Some(pane))
            .map(|grant| grant.id)
            .collect();
        for &id in &ids {
            self.revoke(id);
        }
        ids
    }

    /// Immediately revoke grant `id`. Returns `true` if a live grant was revoked.
    pub fn revoke(&mut self, id: u64) -> bool {
        let Some(grant) = self.grants.get_mut(&id) else {
            return false;
        };
        if grant.revoked {
            return false;
        }
        grant.revoked = true;
        self.grants.remove(&id);
        true
    }

    /// Find an active grant whose secret matches `presented` in constant time.
    pub fn match_token(&self, presented: &str, now: Instant) -> Option<u64> {
        let trimmed = presented.trim();
        if !trimmed.starts_with(CAPABILITY_TOKEN_PREFIX) {
            return None;
        }
        let mut matched = None;
        for grant in self.grants.values() {
            if grant.is_active(now) && token_matches(trimmed, &grant.token) {
                matched = Some(grant.id);
            }
        }
        matched
    }

    /// Look up an active grant by ID at `now`.
    pub fn active_grant(&self, id: u64, now: Instant) -> Option<&CapabilityGrant> {
        self.grants.get(&id).filter(|grant| grant.is_active(now))
    }

    /// List all currently active grants (never returning secret tokens).
    pub fn list(&self, now: Instant) -> Vec<TokenGrantInfo> {
        self.grants
            .values()
            .filter(|grant| grant.is_active(now))
            .map(|grant| grant.info(now))
            .collect()
    }

    fn prune_inactive(&mut self, now: Instant) {
        self.grants.retain(|_, grant| grant.is_active(now));
    }
}

/// Thread-safe handle to a [`ControlServer`]'s capability store so pane
/// spawners can issue and revoke per-pane `ULTTY_AUTH_TOKEN` grants (ADR 0032 Slice 2).
#[derive(Debug, Clone, Default)]
pub struct SharedCapabilityStore {
    inner: Arc<Mutex<CapabilityStore>>,
}

impl SharedCapabilityStore {
    /// Create an empty shared capability store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Issue a new scoped capability grant.
    pub fn issue(
        &self,
        scope: ControlScope,
        resolved_tab_id: Option<usize>,
        permissions: Vec<ControlPermission>,
        label: Option<String>,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<(TokenGrantInfo, String), String> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .issue(scope, resolved_tab_id, permissions, label, ttl, now)
    }

    /// Issue an auto-managed pane-scoped grant bound to `pane`'s lifetime.
    pub fn issue_auto_pane(
        &self,
        pane: u64,
        permissions: Vec<ControlPermission>,
    ) -> Result<(TokenGrantInfo, String), String> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .issue_auto_pane(pane, permissions, Instant::now())
    }

    /// Revoke grant `id`.
    pub fn revoke(&self, id: u64) -> bool {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .revoke(id)
    }

    /// Revoke all auto-managed grants for `pane`.
    pub fn revoke_auto_pane(&self, pane: u64) -> Vec<u64> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .revoke_auto_pane(pane)
    }

    /// Match a presented capability secret in constant time.
    pub fn match_token(&self, presented: &str, now: Instant) -> Option<u64> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .match_token(presented, now)
    }

    /// Return a cloned snapshot of an active grant by ID.
    pub fn active_grant(&self, id: u64, now: Instant) -> Option<CapabilityGrant> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .active_grant(id, now)
            .cloned()
    }

    /// List all currently active grants without secret tokens.
    pub fn list(&self, now: Instant) -> Vec<TokenGrantInfo> {
        self.inner
            .lock()
            .expect("capability store mutex poisoned")
            .list(now)
    }
}

fn generate_capability_token() -> io::Result<String> {
    use std::io::Read;

    let mut random = [0u8; AUTH_TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let mut token = String::with_capacity(CAPABILITY_TOKEN_PREFIX.len() + AUTH_TOKEN_BYTES * 2);
    token.push_str(CAPABILITY_TOKEN_PREFIX);
    for byte in random {
        use std::fmt::Write;
        let _ = write!(&mut token, "{byte:02x}");
    }
    Ok(token)
}

/// Generate a fresh random control auth token and write it to `path`.
///
/// The file is created with mode 0600 (and its parent directory 0700 when
/// it has to be created), so only the owning user can talk to the control
/// socket. Called once per control-server start; a running instance owns
/// the socket, so rotating the token on start never races another instance.
pub fn write_auth_token(path: &Path) -> io::Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let mut random = [0u8; AUTH_TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
    }

    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ultty-auth.token");
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_result = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(token)
}

/// Read the expected control auth token from `path`.
pub fn read_auth_token(path: &Path) -> io::Result<String> {
    let token = std::fs::read_to_string(path)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "auth token file is empty",
        ));
    }
    Ok(token.to_string())
}

/// Compare a presented token with the expected one without early exit on
/// the first differing byte.
pub fn token_matches(presented: &str, expected: &str) -> bool {
    let presented = presented.trim().as_bytes();
    let expected = expected.as_bytes();
    if presented.len() != expected.len() {
        return false;
    }
    presented
        .iter()
        .zip(expected)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Shared control-plane helper.
pub fn control_request_requires_auth(request: &ultty_protocol::control::ControlRequest) -> bool {
    use ultty_protocol::control::ControlRequest;

    match request {
        // Harmless liveness/version probes and the auth handshake itself.
        ControlRequest::Ping
        | ControlRequest::Version
        | ControlRequest::Authenticate { .. }
        | ControlRequest::WithToken { .. }
        | ControlRequest::WithOwner { .. } => false,
        // Batch members are checked individually when they run.
        ControlRequest::Batch { .. } => false,
        // Everything that reads screen content or drives the terminal.
        ControlRequest::GetInfo
        | ControlRequest::Describe
        | ControlRequest::SubscribeV2 { .. }
        | ControlRequest::ListWindows
        | ControlRequest::NewWindow { .. }
        | ControlRequest::CloseWindow { .. }
        | ControlRequest::MoveTab { .. }
        | ControlRequest::ToggleQuick { .. }
        | ControlRequest::ShowQuick { .. }
        | ControlRequest::HideQuick
        | ControlRequest::ListTabs
        | ControlRequest::ListPanes
        | ControlRequest::WorkspaceList
        | ControlRequest::WorkspaceSave { .. }
        | ControlRequest::GetText { .. }
        | ControlRequest::GetSelection { .. }
        | ControlRequest::LastCommand { .. }
        | ControlRequest::Regions { .. }
        | ControlRequest::Images { .. }
        | ControlRequest::InvokeAction { .. }
        | ControlRequest::Search { .. }
        | ControlRequest::WaitFor { .. }
        | ControlRequest::Subscribe { .. }
        | ControlRequest::PushOverride { .. }
        | ControlRequest::ClearOverride { .. }
        | ControlRequest::SendText { .. }
        | ControlRequest::SendKey { .. }
        | ControlRequest::SendRaw { .. }
        | ControlRequest::NewTab { .. }
        | ControlRequest::SplitPane { .. }
        | ControlRequest::SwitchTab { .. }
        | ControlRequest::CloseTab { .. }
        | ControlRequest::RunCommand { .. }
        | ControlRequest::RunCommandAndWait { .. }
        | ControlRequest::JobStatus { .. }
        | ControlRequest::WaitJob { .. }
        | ControlRequest::ProgramStatus { .. }
        | ControlRequest::FocusPane { .. }
        | ControlRequest::ZoomPane { .. }
        | ControlRequest::SwapPanes { .. }
        | ControlRequest::FocusWindow { .. }
        | ControlRequest::ToggleFullscreen { .. }
        | ControlRequest::Resize { .. }
        | ControlRequest::SetOpacity { .. }
        | ControlRequest::SetPaneStatus { .. }
        | ControlRequest::Screenshot { .. }
        | ControlRequest::IssueToken { .. }
        | ControlRequest::RevokeToken { .. }
        | ControlRequest::ListTokens => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capability_store_issue_match_revoke_and_ttl() {
        let mut store = CapabilityStore::new();
        let now = Instant::now();

        assert!(store
            .issue(
                ControlScope::Pane { pane: 1 },
                None,
                vec![],
                None,
                None,
                now
            )
            .is_err());
        assert!(store
            .issue(
                ControlScope::Pane { pane: 1 },
                None,
                vec![ControlPermission::Read],
                Some("x".repeat(MAX_GRANT_LABEL_LEN + 1)),
                None,
                now,
            )
            .is_err());
        assert!(store
            .issue(
                ControlScope::Pane { pane: 1 },
                None,
                vec![ControlPermission::Read],
                Some("bad\nlabel".into()),
                None,
                now,
            )
            .is_err());
        assert!(store
            .issue(
                ControlScope::Pane { pane: 1 },
                None,
                vec![ControlPermission::Read],
                None,
                Some(Duration::ZERO),
                now,
            )
            .is_err());

        let (grant, token) = store
            .issue(
                ControlScope::Pane { pane: 7 },
                None,
                vec![ControlPermission::Read, ControlPermission::Read],
                Some("observer".into()),
                Some(Duration::from_secs(30)),
                now,
            )
            .unwrap();
        assert!(token.starts_with(CAPABILITY_TOKEN_PREFIX));
        assert_eq!(
            token.len(),
            CAPABILITY_TOKEN_PREFIX.len() + AUTH_TOKEN_BYTES * 2
        );
        assert_eq!(grant.permissions, vec![ControlPermission::Read]);
        assert_eq!(grant.label.as_deref(), Some("observer"));
        assert_eq!(store.match_token(&token, now), Some(grant.id));
        assert_eq!(store.match_token("ultty_cap_0000", now), None);
        assert_eq!(store.list(now).len(), 1);

        let after_expiry = now + Duration::from_secs(31);
        assert_eq!(store.match_token(&token, after_expiry), None);
        assert!(store.active_grant(grant.id, after_expiry).is_none());
        assert!(store.list(after_expiry).is_empty());

        let (grant2, token2) = store
            .issue(
                ControlScope::Tab { tab: 0 },
                Some(42),
                vec![ControlPermission::Read, ControlPermission::Input],
                None,
                None,
                after_expiry,
            )
            .unwrap();
        assert_eq!(store.match_token(&token2, after_expiry), Some(grant2.id));
        assert!(store.revoke(grant2.id));
        assert!(!store.revoke(grant2.id));
        assert_eq!(store.match_token(&token2, after_expiry), None);
    }

    #[test]
    fn test_capability_store_enforces_max_grants_cap() {
        let mut store = CapabilityStore::new();
        let now = Instant::now();
        for i in 0..MAX_CAPABILITY_GRANTS {
            store
                .issue(
                    ControlScope::Pane { pane: i as u64 },
                    None,
                    vec![ControlPermission::Read],
                    None,
                    None,
                    now,
                )
                .unwrap();
        }
        assert!(store
            .issue(
                ControlScope::Pane { pane: 999 },
                None,
                vec![ControlPermission::Read],
                None,
                None,
                now,
            )
            .is_err());
    }
}
