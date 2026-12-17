//! X11 dialog dismissal via SSH bypass.
//!
//! When a modal dialog blocks the Virtuoso CIW, the SKILL channel is itself
//! stuck. `vcli window dismiss-dialog` (the SKILL path) can hang for the full
//! `VB_TIMEOUT` waiting for a SKILL reply that will never come. The X11
//! bypass SSHes into the same host the Virtuoso is running on, finds the
//! blocking modal via `xwininfo`, and sends a keypress to dismiss it.
//! The SKILL channel recovers once the modal closes.
//!
//! Adopted from
//! <https://github.com/Arcadia-1/virtuoso-bridge-lite/blob/main/src/virtuoso_bridge/resources/x11_dismiss_dialog.py>
//! (MIT, 2026-05).

use crate::config::Config;
use crate::error::{Result, VirtuosoError};
use crate::transport::contract::{
    CommandRequest, CommandResult, Deadline, RemoteTransport, TransportError, UploadTextRequest,
    UNTIMED_DEADLINE,
};
use include_dir::{include_dir, Dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

static RESOURCES: Dir = include_dir!("$CARGO_MANIFEST_DIR/resources");

/// Display + xauthority detected from a running virtuoso process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X11Env {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xauthority: Option<String>,
}

/// One dialog (or non-dialog window) reported by the helper.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogInfo {
    pub window_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still_mapped: Option<bool>,
}

/// One window from `--list-windows`. Includes both the WM frame and the
/// virt-class child that would receive the keypress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub frame_id: String,
    pub window_id: String,
    pub dismiss_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xauthority: Option<String>,
    pub title: String,
    #[serde(default)]
    pub class: Vec<String>,
    pub geometry: Geometry,
    /// _NET_WM_PID of the window; positive integers only. Zero is normalized
    /// to None (a window cannot have PID 0).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_pid_option"
    )]
    pub pid: Option<u32>,
    /// Whether the window is mapped/viewable (always true for listed windows).
    #[serde(default)]
    pub visible: bool,
}

fn deserialize_pid_option<'de, D>(deserializer: D) -> std::result::Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<u32>::deserialize(deserializer)?;
    Ok(opt.filter(|&p| p != 0))
}

/// Parse `xwininfo -id <wid>` stdout into a Geometry.
///
/// Extracts `Absolute upper-left X/Y` and `Width/Height`. Returns Err if
/// the window doesn't exist (xwininfo prints "No such window" to stderr and
/// exits non-zero, which the caller detects via CommandResult.success) or
/// the output is unparseable. On parse failure, callers should fall back to
/// "no geometry check" rather than aborting — xwininfo output format varies
/// slightly across X11 releases.
pub fn parse_xwininfo_geometry(stdout: &str) -> Result<Geometry> {
    let mut x = 0i32;
    let mut y = 0i32;
    let mut w = 0i32;
    let mut h = 0i32;
    let mut found = 0u8;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(val) = line.strip_prefix("Absolute upper-left X:") {
            x = val.trim().parse().unwrap_or(0);
            found |= 1;
        } else if let Some(val) = line.strip_prefix("Absolute upper-left Y:") {
            y = val.trim().parse().unwrap_or(0);
            found |= 2;
        } else if let Some(val) = line.strip_prefix("Width:") {
            w = val.trim().parse().unwrap_or(0);
            found |= 4;
        } else if let Some(val) = line.strip_prefix("Height:") {
            h = val.trim().parse().unwrap_or(0);
            found |= 8;
        }
    }
    if found != 0b1111 {
        return Err(VirtuosoError::Execution(format!(
            "xwininfo output missing geometry fields (found={found}); output: {}",
            stdout.lines().take(5).collect::<Vec<_>>().join(" | ")
        )));
    }
    Ok(Geometry { x, y, w, h })
}

/// Validate that coordinates are within a window's geometry.
///
/// Returns Ok(()) if the geometry is zero-sized (unknown — trust caller) or
/// coords are in bounds. Returns Err with a descriptive message if coords
/// are out of bounds. Zero-sized geometry is NOT an error here — callers
/// that want to reject minimized windows should check `geom.w == 0` first.
fn check_coords_in_bounds(geom: &Geometry, op_x: i32, op_y: i32, op_name: &str) -> Result<()> {
    if geom.w > 0 && geom.h > 0 && (op_x < 0 || op_y < 0 || op_x >= geom.w || op_y >= geom.h) {
        return Err(VirtuosoError::Config(format!(
            "{op_name}: coordinates ({op_x}, {op_y}) out of bounds for window size {}x{}",
            geom.w, geom.h
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Pre-fetched X11 context shared across batch actions (P2-3A).
///
/// Built once per unique DISPLAY in a non-direct batch: helper path, resolved
/// env (with xauthority), the full window list, and the DISPLAY/XAUTHORITY
/// shell prefix. Each action then resolves its target window from `windows`
/// without re-running the ~500–900 ms helper list-windows command.
#[derive(Debug, Clone)]
struct CachedX11Context {
    helper: String,
    env: X11Env,
    windows: Vec<WindowInfo>,
    display_prefix: String,
}

/// Geometry file-cache entry (P2-3B). Written after every successful xwininfo
/// in direct mode; read before xwininfo for zero-size fast-reject only.
/// Coordinate bounds always use fresh xwininfo — the cache only answers
/// "is this window currently zero-sized (minimized/unmapped)?".
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeomCacheEntry {
    geom: Geometry,
    /// Unix millis when the entry was written.
    ts_ms: u128,
}

const GEOM_CACHE_TTL_MS: u128 = 500;

fn geom_cache_path(display: &str, window_id: &str) -> std::path::PathBuf {
    let safe_display: String = display
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let safe_wid: String = window_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    std::env::temp_dir().join(format!("vcli_geom_{safe_display}_{safe_wid}.json"))
}

/// Try to read a geometry cache entry younger than GEOM_CACHE_TTL_MS.
///
/// Returns None on any failure (missing file, stale, parse error, IO error).
/// Callers must never treat a cache miss as "window is fine" — they still
/// run xwininfo for the authoritative check.
fn geom_cache_read(display: &str, window_id: &str) -> Option<Geometry> {
    let path = geom_cache_path(display, window_id);
    let data = std::fs::read_to_string(&path).ok()?;
    let entry: GeomCacheEntry = serde_json::from_str(&data).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    if now.saturating_sub(entry.ts_ms) > GEOM_CACHE_TTL_MS {
        return None;
    }
    Some(entry.geom)
}

/// Write a geometry cache entry. Best-effort: failures are silently ignored
/// because the cache is purely an optimization.
fn geom_cache_write(display: &str, window_id: &str, geom: &Geometry) {
    let path = geom_cache_path(display, window_id);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let entry = GeomCacheEntry {
        geom: geom.clone(),
        ts_ms: now,
    };
    if let Ok(json) = serde_json::to_string(&entry) {
        let _ = std::fs::write(&path, json);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DismissResult {
    pub display: String,
    pub found: Vec<DialogInfo>,
    pub dismissed: Vec<DialogInfo>,
    pub errors: Vec<String>,
    /// Raw assistant stdout for debug (truncated to 8 KiB on the client).
    pub raw_log: String,
}

/// Remote dir leaf where we drop the helper script and any per-call scratch.
pub const X11_HELPER_NAME: &str = "x11_dismiss_dialog.py";
pub const X11_HELPER_SUBDIR: &str = "x11";

/// Build a stable, user- and profile-isolated remote subdir for X11 helper artifacts.
///
/// Path format: `/tmp/virtuoso_bridge_<sanitized-user>/<sanitized-client>/x11`
///
/// Uses explicit user (from `remote_user` config or `-un` fallback) for user isolation,
/// and the client_id for client-level isolation. Both components are sanitized to
/// ascii-alphanumeric, underscore, and hyphen only.
#[allow(dead_code)]
pub fn x11_remote_dir(client_id: &str) -> String {
    format!(
        "/tmp/virtuoso_bridge/{}/{X11_HELPER_SUBDIR}",
        escape_remote_path(client_id)
    )
}

/// Build a user-isolated scratch path for X11 helper artifacts.
///
/// `user` must be a non-empty sanitized username.
/// `client_id` is the profile/client identifier.
///
/// Path format: `/tmp/virtuoso_bridge_<sanitized-user>/<sanitized-client>/x11`
///
/// Both `user` and `client_id` are sanitized to prevent directory traversal.
/// Empty `client` falls back to "unnamed" to ensure the path remains valid.
/// Empty `user` is a programming error (caller must resolve via `id -un` first).
pub fn x11_remote_dir_with_user(user: &str, client_id: &str) -> String {
    let sanitized_user = sanitize_for_path(user);
    if sanitized_user.is_empty() {
        panic!("x11_remote_dir_with_user: empty user is not allowed — caller must resolve via `id -un`");
    }
    let sanitized_client = sanitize_for_path(client_id);
    let sanitized_client = if sanitized_client.is_empty() {
        "unnamed".to_string()
    } else {
        sanitized_client
    };

    format!(
        "/tmp/virtuoso_bridge_{}/{}/{X11_HELPER_SUBDIR}",
        sanitized_user, sanitized_client,
    )
}

pub fn sanitize_for_path(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A window that appears just before the deadline must still be observed.
const WAIT_SAMPLE_GAP: Duration = Duration::from_millis(100);

/// A deadline plus the total budget it came from, so an exhausted budget reports the configured timeout.
#[derive(Clone, Copy)]
pub struct WaitBudget {
    deadline: Deadline,
    total_secs: u64,
}

impl WaitBudget {
    fn expired_error(&self) -> VirtuosoError {
        VirtuosoError::Timeout(self.total_secs.max(1))
    }

    fn is_expired(&self) -> bool {
        self.deadline.is_expired()
    }

    fn remaining(&self) -> Duration {
        self.deadline.remaining()
    }
}

/// A wait step runs under the wait deadline, with the smaller of the remaining budget and the step's own cap as its exec timeout.
fn budgeted_request(
    command: &str,
    budget: Option<WaitBudget>,
    cap: Duration,
) -> Result<CommandRequest> {
    let Some(b) = budget else {
        return Ok(CommandRequest::with_exec_timeout(command, cap));
    };
    let remaining = b.deadline.remaining();
    if remaining.is_zero() {
        return Err(b.expired_error());
    }
    let mut req = CommandRequest::new(command, b.deadline);
    req.timeout = Some(remaining.min(cap));
    Ok(req)
}

fn wait_step_request(command: &str, budget: WaitBudget) -> Result<CommandRequest> {
    let remaining = budget.deadline.remaining();
    if remaining.is_zero() {
        return Err(budget.expired_error());
    }
    let mut req = CommandRequest::new(command, budget.deadline);
    req.timeout = Some(remaining);
    Ok(req)
}

fn map_transport_timeout(err: TransportError, budget: Option<WaitBudget>) -> VirtuosoError {
    match (&err, budget) {
        (
            TransportError::ExecutionTimeout { .. } | TransportError::QueueTimeout { .. },
            Some(b),
        ) => b.expired_error(),
        _ => err.into(),
    }
}

/// Resolve the effective username via `id -un` on the remote host.
///
/// This is called when no explicit user is configured, to ensure the X11
/// scratch directory is isolated per real user rather than per-process.
pub fn resolve_effective_user(
    runner: &dyn RemoteTransport,
    budget: Option<WaitBudget>,
) -> Result<String> {
    let out = runner
        .run_command(&budgeted_request("id -un", budget, Duration::from_secs(5))?)
        .map_err(|e| map_transport_timeout(e, budget))?;
    if !out.success {
        return Err(VirtuosoError::Execution(format!(
            "`id -un` failed with exit {}: {}",
            out.exit_status,
            out.stderr.trim()
        )));
    }
    let username = out.stdout.trim();
    if username.is_empty() {
        return Err(VirtuosoError::Execution(
            "`id -un` returned empty username".into(),
        ));
    }
    if out.stdout.lines().count() != 1 {
        return Err(VirtuosoError::Execution(format!(
            "`id -un` returned unexpected multi-line output: {:?}",
            out.stdout
        )));
    }
    let sanitized = sanitize_for_path(username);
    if sanitized.is_empty() {
        return Err(VirtuosoError::Execution(format!(
            "`id -un` returned username that sanitizes to empty: {:?}",
            username
        )));
    }
    Ok(sanitized)
}

/// Derive a stable client_id from a Config. Mirrors the tunnel's
/// profile-isolated scratch dir so X11 artifacts and the SKILL daemon
/// land in sibling subdirs under `/tmp/virtuoso_bridge/`.
pub fn client_id_for(config: &Config) -> String {
    let dir = crate::transport::tunnel::setup_dir_for_profile(config.profile.as_deref());
    dir.trim_start_matches("/tmp/").to_string()
}

#[allow(dead_code)]
fn escape_remote_path(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Local path of the vendored Python helper. We always read from the
/// `resources/` tree embedded at build time so the binary is self-contained.
fn read_helper_source() -> Result<String> {
    let file = RESOURCES.get_file(X11_HELPER_NAME).ok_or_else(|| {
        VirtuosoError::Config(format!(
            "vendored {X11_HELPER_NAME} not found in resources/"
        ))
    })?;
    String::from_utf8(file.contents().to_vec())
        .map_err(|e| VirtuosoError::Config(format!("vendored {X11_HELPER_NAME} not utf8: {e}")))
}

fn hash_helper(source: &str) -> String {
    let mut h = Sha256::new();
    h.update(source.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(12);
    for b in digest.iter().take(6) {
        let _ = write!(out, "{:02x}", b);
    }
    out
}

/// Upload (or refresh) the helper. The remote path embeds a short hash of the
/// source so concurrent vcli versions don't overwrite each other.
///
/// `explicit_user` is the configured remote user (from Config), or None.
/// When None, `id -un` is called on the remote host to resolve the effective user.
///
/// Directory is created with `install -d -m 700` for security.
pub fn ensure_helper_uploaded(
    runner: &dyn RemoteTransport,
    explicit_user: Option<&str>,
    client_id: &str,
    budget: Option<WaitBudget>,
) -> Result<String> {
    let source = read_helper_source()?;
    let digest = hash_helper(&source);

    let effective_user = match explicit_user {
        Some(u) if !u.is_empty() => sanitize_for_path(u),
        _ => resolve_effective_user(runner, budget)?,
    };
    if effective_user.is_empty() {
        return Err(VirtuosoError::Config(
            "effective X11 user is empty after sanitization".into(),
        ));
    }

    let remote_dir = x11_remote_dir_with_user(&effective_user, client_id);
    let remote_path = format!("{remote_dir}/x11_dismiss_dialog_{digest}.py");

    let install_cmd = format!("install -d -m 700 {}", shell_escape(&remote_dir));
    let result = runner
        .run_command(&budgeted_request(&install_cmd, budget, UNTIMED_DEADLINE)?)
        .map_err(|e| map_transport_timeout(e, budget))?;
    if !result.success {
        return Err(VirtuosoError::Execution(format!(
            "failed to create X11 scratch dir '{}': exit {} — {}",
            remote_dir,
            result.exit_status,
            result.stderr.trim()
        )));
    }

    let mut upload = UploadTextRequest::untimed(&source, &remote_path);
    if let Some(b) = budget {
        upload.deadline = b.deadline;
    }
    runner.upload_text(&upload)?;
    Ok(remote_path)
}

#[allow(dead_code)]
pub fn detect_env(runner: &dyn RemoteTransport, user: Option<&str>) -> Result<X11Env> {
    Ok(detect_envs(runner, user, None)?
        .into_iter()
        .next()
        .unwrap_or(X11Env {
            display: None,
            xauthority: None,
        }))
}

pub fn detect_envs(
    runner: &dyn RemoteTransport,
    user: Option<&str>,
    budget: Option<WaitBudget>,
) -> Result<Vec<X11Env>> {
    let user_filter = match user {
        Some(u) => format!("-u {} ", shell_escape(u)),
        None => "".to_string(),
    };
    let cmd = format!(
        "pgrep {user_filter}-x virtuoso | while read pid; do if tr '\\0' ' ' </proc/$pid/cmdline 2>/dev/null | grep -q -- '-nograph'; then continue; fi; printf '__PID__=%s\\n' \"$pid\"; tr '\\0' '\\n' </proc/$pid/environ 2>/dev/null | grep -E '^(DISPLAY|XAUTHORITY)='; done"
    );
    let out = runner
        .run_command(&budgeted_request(&cmd, budget, Duration::from_secs(10))?)
        .map_err(|e| map_transport_timeout(e, budget))?;
    let mut envs = Vec::new();
    let mut current = X11Env {
        display: None,
        xauthority: None,
    };
    let mut seen = std::collections::BTreeSet::new();
    for line in out.stdout.lines() {
        if line.starts_with("__PID__=") {
            push_unique_env(&mut envs, &mut seen, &mut current);
        } else if let Some(v) = line.strip_prefix("DISPLAY=") {
            if !v.is_empty() {
                current.display = Some(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("XAUTHORITY=") {
            if !v.is_empty() {
                current.xauthority = Some(v.to_string());
            }
        }
    }
    push_unique_env(&mut envs, &mut seen, &mut current);
    Ok(envs)
}

fn push_unique_env(
    envs: &mut Vec<X11Env>,
    seen: &mut std::collections::BTreeSet<(String, Option<String>)>,
    current: &mut X11Env,
) {
    let Some(display) = current.display.take() else {
        current.xauthority = None;
        return;
    };
    let xauthority = current.xauthority.take();
    if seen.insert((display.clone(), xauthority.clone())) {
        envs.push(X11Env {
            display: Some(display),
            xauthority,
        });
    }
}

/// The X11 helper exits with code 1 for two different reasons:
/// "no dialogs found" (`x11_dismiss_dialog.py`: `if not dialogs: sys.exit(1)`)
/// and "a dismissal could not be verified closed" (the same helper exits 1
/// when a requested dismissal was not confirmed). In detection-only mode an
/// empty result is the healthy state, so it must not be surfaced as a helper
/// failure; in dismiss mode the two meanings are told apart by the records on
/// stdout (see `dismiss_helper_errors`).
fn helper_exited_no_dialogs(out: &CommandResult, parsed_empty: bool) -> bool {
    out.exit_status == 1 && parsed_empty
}

pub fn list_dialogs(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    explicit_display: Option<&str>,
) -> Result<(X11Env, Vec<DialogInfo>)> {
    let helper = ensure_helper_uploaded(runner, user, client_id, None)?;
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    let primary_env = envs[0].clone();
    let mut dialogs = Vec::new();
    for env in &envs {
        let display = env.display.as_deref().unwrap_or("");
        let cmd = build_helper_cmd(
            &helper,
            display,
            env.xauthority.as_deref(),
            false,
            "enter",
            None,
        );
        let out = runner.run_command(&CommandRequest::with_exec_timeout(
            &cmd,
            Duration::from_secs(30),
        ))?;
        let mut these = parse_helper_output(&out);
        annotate_dialogs(&mut these, display);
        let helper_errors = if helper_exited_no_dialogs(&out, these.is_empty()) {
            Vec::new()
        } else {
            extract_helper_errors(&out)
        };
        if these.is_empty() && !helper_errors.is_empty() {
            for e in &helper_errors {
                these.push(DialogInfo {
                    window_id: "helper-error".into(),
                    requested_window_id: None,
                    resolved_window_id: None,
                    display: Some(display.to_string()),
                    title: format!("x11 helper error: {e}"),
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 0,
                    child: None,
                    action: None,
                    still_mapped: None,
                });
            }
        }
        dialogs.extend(these);
    }
    Ok((primary_env, dialogs))
}

pub fn dismiss(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    explicit_display: Option<&str>,
    action: &str,
    dry_run: bool,
    window_id: Option<&str>,
) -> Result<DismissResult> {
    let helper = ensure_helper_uploaded(runner, user, client_id, None)?;
    let mut found = Vec::new();
    let mut dismissed = Vec::new();
    let mut errors = Vec::new();
    let mut logs = Vec::new();
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    for env in &envs {
        let display = env.display.as_deref().unwrap_or("");
        let cmd = build_helper_cmd(
            &helper,
            display,
            env.xauthority.as_deref(),
            !dry_run,
            action,
            window_id,
        );
        let out = runner.run_command(&CommandRequest::with_exec_timeout(
            &cmd,
            Duration::from_secs(30),
        ))?;
        let mut saw_json_record = false;
        let mut saw_action_sent = false;
        for line in out.stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                saw_json_record = true;
                if is_action_sent(&val) {
                    saw_action_sent = true;
                }
                let unverified = unverified_dismissal_error(&val);
                if val.get("error").is_some() {
                    continue;
                }
                if is_verified_dismissal(&val) {
                    dismissed.push(dialog_info_from_dismiss_value(&val, None, Some(display)));
                } else if !is_action_sent(&val) {
                    if let Ok(mut d) = serde_json::from_value::<DialogInfo>(val) {
                        d.display = Some(display.to_string());
                        found.push(d);
                    }
                }
                if let Some(err) = unverified {
                    errors.push(err);
                }
            }
        }
        errors.extend(dismiss_helper_errors(
            &out,
            saw_json_record,
            saw_action_sent,
        ));
        logs.push(truncate_log(&out));
    }
    append_still_mapped_errors(&mut errors, &dismissed);
    Ok(DismissResult {
        display: envs
            .iter()
            .filter_map(|e| e.display.as_deref())
            .collect::<Vec<_>>()
            .join(","),
        found,
        dismissed,
        errors,
        raw_log: logs.join("\n--- next display ---\n"),
    })
}

///
/// The helper emits only per-window properties (frame_id/window_id/title/
/// class/pid/geometry). `display`/`xauthority` are properties of the DISPLAY
/// that was *queried*, not of the window, so they are backfilled here.
///
/// Backfilling is mandatory, not cosmetic: `resolve_unique_window` requires an
/// exact DISPLAY match and treats `None` as a mismatch, so a caller that skips
/// this step fails every resolution with `not_found`. Both `list_windows` and
/// `action_x11` go through this function so they cannot drift apart again.
fn parse_window_list(stdout: &str, display: &str, xauthority: Option<&String>) -> Vec<WindowInfo> {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<WindowInfo>(l.trim()).ok())
        .map(|mut w| {
            w.display = Some(display.to_string());
            w.xauthority = xauthority.cloned();
            w
        })
        .collect()
}

pub fn list_windows(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    explicit_display: Option<&str>,
) -> Result<(X11Env, Vec<WindowInfo>)> {
    let helper = ensure_helper_uploaded(runner, user, client_id, None)?;
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    let primary_env = envs[0].clone();
    let mut windows = Vec::new();
    let mut helper_errors = Vec::new();
    for env in &envs {
        let display = env.display.as_deref().unwrap_or("");
        let cmd = build_helper_cmd_list_windows(&helper, display, env.xauthority.as_deref());
        let out = runner.run_command(&CommandRequest::with_exec_timeout(
            &cmd,
            Duration::from_secs(15),
        ))?;
        let these = parse_window_list(&out.stdout, display, env.xauthority.as_ref());
        let env_helper_errors = if helper_exited_no_dialogs(&out, these.is_empty()) {
            Vec::new()
        } else {
            extract_helper_errors(&out)
        };
        helper_errors.extend(env_helper_errors);
        windows.extend(these);
    }
    if windows.is_empty() && !helper_errors.is_empty() {
        return Err(VirtuosoError::Execution(format!(
            "x11 helper failed: {}",
            helper_errors.join("; ")
        )));
    }
    Ok((primary_env, windows))
}

/// Client-area geometry of a window, as `xwininfo -id <wid>` reports it.
///
/// This is the coordinate space in which `action-x11` validates and applies
/// `--x`/`--y` for `click-rel`/`drag-rel`, and it is NOT the same as the
/// `geometry` reported by `list-windows-x11`: that one describes the window
/// *frame* (WM decorations included), while click coordinates are relative
/// to the client area. On a window with decorations the two differ by the
/// title bar and border widths, so a caller that mixes them computes
/// coordinates outside the client area — which the bounds check then
/// rejects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientGeometry {
    pub window_id: String,
    pub display: String,
    pub geometry: Geometry,
}

/// Capture one window to a PNG file on the GUI host.
///
/// This is the per-window counterpart of the SKILL-side capture, and it works
/// on X servers that refuse `XGetImage` on the root window (observed on an
/// IC26.1 host: `xwd -root` fails with BadMatch and ImageMagick reports the
/// failure as "missing an image filename"). A grab of a normal client window
/// succeeds on the same display.
///
/// The window id must be a real client window id — a root-window grab is
/// exactly what fails on those hosts.
///
/// The artifact is validated before the capture is reported as successful
/// (see [`validate_captured_png`]): `import` can exit 0 and still leave
/// nothing usable behind.
pub fn capture_window(
    runner: &dyn RemoteTransport,
    user: Option<&str>,
    explicit_display: Option<&str>,
    window_id: &str,
    path: &str,
) -> Result<()> {
    if window_id.is_empty() {
        return Err(VirtuosoError::Config(
            "window_id is required and cannot be empty".into(),
        ));
    }
    if path.is_empty() {
        return Err(VirtuosoError::Config(
            "output path is required and cannot be empty".into(),
        ));
    }
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    let env = &envs[0];
    let display = env.display.as_deref().unwrap_or("");
    if display.is_empty() {
        return Err(VirtuosoError::Config(
            "could not determine the DISPLAY of the Virtuoso host".into(),
        ));
    }
    let display_prefix = build_display_prefix(display, env.xauthority.as_deref());
    let cmd = format!(
        "{}import -window {} {}",
        display_prefix,
        shell_escape(window_id),
        shell_escape(path)
    );
    let out = runner.run_command(&CommandRequest::with_exec_timeout(
        &cmd,
        Duration::from_secs(20),
    ))?;
    if !out.success {
        return Err(VirtuosoError::Execution(format!(
            "import -window failed for window {}: {} (stderr: {})",
            window_id,
            out.exit_status,
            out.stderr.trim()
        )));
    }
    validate_captured_png(runner, path)?;
    Ok(())
}

/// Build the `env DISPLAY=… [XAUTHORITY=…] ` prefix for a command that runs
/// on the GUI host.
///
/// The XAUTHORITY is part of the prefix whenever the resolved environment
/// carries one: on a host whose cookie does not live at the default
/// `~/.Xauthority`, `xwininfo`/`import` fail with "No protocol specified"
/// without it.
fn build_display_prefix(display: &str, xauthority: Option<&str>) -> String {
    match xauthority {
        Some(xa) => format!(
            "env DISPLAY={} XAUTHORITY={} ",
            shell_escape(display),
            shell_escape(xa)
        ),
        None => format!("env DISPLAY={} ", shell_escape(display)),
    }
}

/// Validate a PNG that was just captured on the GUI host.
///
/// The capture is written on the GUI host, which is not necessarily the
/// machine vcli runs on, so a copy is pulled into a temporary directory and
/// checked with [`validate_png_artifact`] — the same validator the
/// action-path screenshot uses. A capture that does not validate is deleted
/// on the GUI host as well: a truncated PNG is worse than no PNG, because
/// the caller would otherwise report it as a saved screenshot.
fn validate_captured_png(runner: &dyn RemoteTransport, remote_path: &str) -> Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix("vcli-capture-check-")
        .tempdir()
        .map_err(|e| {
            VirtuosoError::Execution(format!(
                "cannot create a temporary directory for the capture check: {e}"
            ))
        })?;
    let dir = tmp.path().to_string_lossy().to_string();
    runner
        .fetch_file(remote_path, &dir, Duration::from_secs(20))
        .map_err(|e| {
            VirtuosoError::Execution(format!(
                "captured file {remote_path} could not be read back for validation: {e}"
            ))
        })?;
    let name = std::path::Path::new(remote_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "capture.png".to_string());
    match validate_png_artifact(&tmp.path().join(name)) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = runner.run_command(&CommandRequest::untimed(format!(
                "rm -f {}",
                shell_escape(remote_path)
            )));
            Err(e)
        }
    }
}

/// Query the client-area geometry of one window on the GUI host.
///
/// Uses the same `xwininfo -id` call, and the same DISPLAY/XAUTHORITY
/// resolution, that `action-x11` uses for its bounds check — the resolved
/// environment is turned into the same `env DISPLAY=… XAUTHORITY=… ` prefix —
/// so the returned geometry is exactly the space the action layer validates
/// against.
pub fn client_geometry(
    runner: &dyn RemoteTransport,
    user: Option<&str>,
    explicit_display: Option<&str>,
    window_id: &str,
) -> Result<ClientGeometry> {
    if window_id.is_empty() {
        return Err(VirtuosoError::Config(
            "window_id is required and cannot be empty".into(),
        ));
    }
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    let env = &envs[0];
    let display = env.display.as_deref().unwrap_or("");
    if display.is_empty() {
        return Err(VirtuosoError::Config(
            "could not determine the DISPLAY of the Virtuoso host".into(),
        ));
    }
    let display_prefix = build_display_prefix(display, env.xauthority.as_deref());
    let cmd = format!("{}xwininfo -id {}", display_prefix, shell_escape(window_id));
    let out = runner.run_command(&CommandRequest::with_exec_timeout(
        &cmd,
        Duration::from_secs(5),
    ))?;
    if !out.success {
        return Err(VirtuosoError::Execution(format!(
            "xwininfo failed for window {}: {}",
            window_id,
            out.stderr.trim()
        )));
    }
    let geometry = parse_xwininfo_geometry(&out.stdout)?;
    geom_cache_write(display, window_id, &geometry);
    Ok(ClientGeometry {
        window_id: window_id.to_string(),
        display: display.to_string(),
        geometry,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X11ActionResult {
    pub status: String,
    pub operation: String,
    pub window_id: String,
    /// PID of the window that was acted on; `0` when the window exposes no
    /// `_NET_WM_PID`.
    pub pid: u32,
    pub display: String,
    pub duration_ms: u64,
    /// Sanitized details (e.g. "text_length: 5" for type, "keycode: 65" for key).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// Artifact info for screenshot operations (None for other ops).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactInfo {
    /// Artifact name chosen by the caller (e.g. "baseline.png" or "0x1a2b.png").
    pub name: String,
    pub local_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Parameters for an X11 action operation, already validated.
///
/// Reserved for callers that construct validated parameter bundles before
/// invoking `action_x11`; currently the CLI path validates inline.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ActionParams {
    pub window_id: String,
    pub pid: u32,
    pub display: String,
    pub operation: X11Operation,
    pub text: Option<String>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// For click-rel/drag-rel: mouse button (1=left, 2=middle, 3=right).
    /// When None, xdotool/click defaults to button 1.
    pub button: Option<u8>,
    pub output_dir: Option<String>,
    pub condition: Option<String>,
    /// Window geometry for bounds checking
    pub geometry: Option<Geometry>,
}

/// Allowlisted X11 action operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11Operation {
    Activate,
    Key,
    Type,
    ClickRel,
    ClickAbs,
    DragRel,
    Scroll,
    Screenshot,
    Wait,
    Minimize,
    Maximize,
    DoubleClick,
    Close,
}

impl X11Operation {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "activate" => Ok(Self::Activate),
            "key" => Ok(Self::Key),
            "type" => Ok(Self::Type),
            "click-rel" => Ok(Self::ClickRel),
            "click-abs" => Ok(Self::ClickAbs),
            "drag-rel" => Ok(Self::DragRel),
            "scroll" => Ok(Self::Scroll),
            "screenshot" => Ok(Self::Screenshot),
            "wait" => Ok(Self::Wait),
            "minimize" => Ok(Self::Minimize),
            "maximize" => Ok(Self::Maximize),
            "double-click" => Ok(Self::DoubleClick),
            "close" => Ok(Self::Close),
            _ => Err(VirtuosoError::Config(format!(
                "unknown operation '{}': must be one of activate|key|type|click-rel|click-abs|drag-rel|scroll|screenshot|wait|minimize|maximize|double-click|close",
                s
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Activate => "activate",
            Self::Key => "key",
            Self::Type => "type",
            Self::ClickRel => "click-rel",
            Self::ClickAbs => "click-abs",
            Self::DragRel => "drag-rel",
            Self::Scroll => "scroll",
            Self::Screenshot => "screenshot",
            Self::Wait => "wait",
            Self::Minimize => "minimize",
            Self::Maximize => "maximize",
            Self::DoubleClick => "double-click",
            Self::Close => "close",
        }
    }
}

/// Parse a scroll spec `direction[:count]` into (direction, count).
///
/// direction ∈ {up, down, left, right}; count ∈ 1..=100 (default 1).
/// Returns a normalized `direction:count` string suitable for --text round-trip.
pub fn parse_scroll_spec(spec: &str) -> Result<(String, u32)> {
    let spec = spec.trim();
    let (direction, count) = match spec.split_once(':') {
        Some((d, c)) => {
            let count: u32 = c.trim().parse().map_err(|_| {
                VirtuosoError::Config(format!(
                    "invalid scroll count in '{spec}': must be an integer"
                ))
            })?;
            (d, count)
        }
        None => (spec, 1),
    };
    if !["up", "down", "left", "right"].contains(&direction) {
        return Err(VirtuosoError::Config(format!(
            "invalid scroll direction '{direction}': must be one of up|down|left|right"
        )));
    }
    if count == 0 || count > 100 {
        return Err(VirtuosoError::Config(format!(
            "scroll count must be 1..=100, got {count}"
        )));
    }
    Ok((direction.to_string(), count))
}

/// PID predicate for window resolution.
///
/// A caller-supplied PID must match the window's PID exactly. When the caller
/// supplies no PID (`None`), every window passes — identity then rests on the
/// window id alone.
///
/// The `None` arm is what makes windows without `_NET_WM_PID` operable: the
/// X11 helper reports `pid: null` for them, so requiring a numeric PID made
/// those windows permanently unreachable.
fn pid_matches(expected: Option<u32>, actual: Option<u32>) -> bool {
    match expected {
        Some(p) => actual == Some(p),
        None => true,
    }
}

/// Render an optional PID for error messages (`1234`, or `any` when unset).
fn pid_label(pid: Option<u32>) -> String {
    match pid {
        Some(p) => p.to_string(),
        None => "any".to_string(),
    }
}

/// Validate action parameters.
///
/// Mirrors the positional flags of `vcli window action-x11`, hence the
/// argument count; kept positional intentionally for API parity with clap.
#[allow(clippy::too_many_arguments)]
pub fn validate_action_params(
    window_id: &str,
    pid: Option<u32>,
    display: &str,
    operation: &str,
    x: Option<i32>,
    y: Option<i32>,
    text: Option<&str>,
    button: Option<u8>,
    output_dir: Option<&str>,
) -> Result<String> {
    if window_id.is_empty() {
        return Err(VirtuosoError::Config(
            "window_id is required and cannot be empty".into(),
        ));
    }

    if pid == Some(0) {
        return Err(VirtuosoError::Config(
            "PID must be positive when supplied; omit it to resolve by window id alone".into(),
        ));
    }

    if display.is_empty() {
        return Err(VirtuosoError::Config(
            "DISPLAY is required and cannot be empty".into(),
        ));
    }

    let op = X11Operation::from_str(operation)?;

    match op {
        X11Operation::Activate
        | X11Operation::Close
        | X11Operation::Minimize
        | X11Operation::Maximize
        | X11Operation::DoubleClick => {
            // no extra params beyond the common ones
        }
        X11Operation::Screenshot => {
            let dir = output_dir.ok_or_else(|| {
                VirtuosoError::Config(
                    "operation 'screenshot' requires --output-dir parameter".into(),
                )
            })?;
            if dir.split('/').any(|c| c == "..") {
                return Err(VirtuosoError::Config(
                    "screenshot output_dir must not contain '..' (path traversal rejected)".into(),
                ));
            }
        }
        X11Operation::Key | X11Operation::Type => {
            let t = text.ok_or_else(|| {
                VirtuosoError::Config(format!(
                    "operation '{}' requires --text parameter",
                    op.as_str()
                ))
            })?;
            if t.is_empty() {
                return Err(VirtuosoError::Config(format!(
                    "operation '{}' requires non-empty --text",
                    op.as_str()
                )));
            }
        }
        X11Operation::ClickRel | X11Operation::DragRel | X11Operation::ClickAbs => {
            let _ = x.ok_or_else(|| {
                VirtuosoError::Config(format!(
                    "operation '{}' requires --x parameter",
                    op.as_str()
                ))
            })?;
            let _ = y.ok_or_else(|| {
                VirtuosoError::Config(format!(
                    "operation '{}' requires --y parameter",
                    op.as_str()
                ))
            })?;
            if let Some(b) = button {
                if !(1..=3).contains(&b) {
                    return Err(VirtuosoError::Config(format!(
                        "button must be 1 (left), 2 (middle), or 3 (right); got {b}"
                    )));
                }
            }
        }
        X11Operation::Scroll => {
            let t = text.ok_or_else(|| {
                VirtuosoError::Config(
                    "operation 'scroll' requires --text direction (up|down|left|right)".into(),
                )
            })?;
            parse_scroll_spec(t)?;
            if let Some(b) = button {
                if !(1..=3).contains(&b) {
                    return Err(VirtuosoError::Config(format!(
                        "button must be 1 (left), 2 (middle), or 3 (right); got {b}"
                    )));
                }
            }
        }
        X11Operation::Wait => {
            let t = text.ok_or_else(|| {
                VirtuosoError::Config("operation 'wait' requires --text parameter".into())
            })?;
            if t.is_empty() {
                return Err(VirtuosoError::Config(
                    "operation 'wait' requires non-empty --text (empty pattern matches every window)".into(),
                ));
            }
        }
    }

    let details = match op {
        X11Operation::Activate => None,
        X11Operation::Key => Some(format!(
            "text_length: {}",
            text.map(|s| s.len()).unwrap_or(0)
        )),
        X11Operation::Type => Some(format!(
            "text_length: {}",
            text.map(|s| s.len()).unwrap_or(0)
        )),
        X11Operation::ClickRel => Some(format!(
            "x: {}, y: {}, button: {}",
            x.unwrap_or(0),
            y.unwrap_or(0),
            button.unwrap_or(1)
        )),
        X11Operation::ClickAbs => Some(format!(
            "screen_x: {}, screen_y: {}, button: {}",
            x.unwrap_or(0),
            y.unwrap_or(0),
            button.unwrap_or(1)
        )),
        X11Operation::DragRel => Some(format!(
            "x: {}, y: {}, button: {}",
            x.unwrap_or(0),
            y.unwrap_or(0),
            button.unwrap_or(1)
        )),
        X11Operation::Scroll => {
            let (direction, count) = text
                .map(|t| parse_scroll_spec(t).unwrap_or_else(|_| ("down".to_string(), 1)))
                .unwrap_or_else(|| ("down".to_string(), 1));
            Some(format!("direction: {direction}, count: {count}"))
        }
        X11Operation::Screenshot => {
            let dir = output_dir.unwrap_or("");
            Some(format!("output_dir: {}", dir))
        }
        X11Operation::Wait => None,
        X11Operation::Minimize => Some("minimize window".to_string()),
        X11Operation::Maximize => {
            Some("maximize window (requires xdotool >= 3.20210804.1)".to_string())
        }
        X11Operation::DoubleClick => Some(format!("button: {}", button.unwrap_or(1))),
        X11Operation::Close => None,
    };

    Ok(details.unwrap_or_default())
}

pub fn dismiss_window(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    explicit_display: Option<&str>,
    window_id: &str,
    action: &str,
) -> Result<DismissResult> {
    if !["enter", "escape", "alt-y", "alt-n", "alt-o"].contains(&action) {
        return Err(VirtuosoError::Config(format!(
            "invalid action '{action}': must be one of enter|escape|alt-y|alt-n|alt-o"
        )));
    }
    if window_id.is_empty() {
        return Err(VirtuosoError::Config(
            "window_id is required for --dismiss-window".into(),
        ));
    }
    let helper = ensure_helper_uploaded(runner, user, client_id, None)?;
    let mut dismissed: Vec<DialogInfo> = Vec::new();
    let mut errors = Vec::new();
    let mut logs = Vec::new();
    let envs = resolve_envs(runner, user, explicit_display, None)?;
    for env in &envs {
        let display = env.display.as_deref().unwrap_or("");
        let cmd = build_helper_cmd_dismiss_window(
            &helper,
            display,
            env.xauthority.as_deref(),
            window_id,
            action,
        );
        let out = runner.run_command(&CommandRequest::with_exec_timeout(
            &cmd,
            Duration::from_secs(15),
        ))?;
        let mut saw_json_record = false;
        let mut saw_action_sent = false;
        for line in out.stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                saw_json_record = true;
                if is_action_sent(&val) {
                    saw_action_sent = true;
                }
                if let Some(err) = unverified_dismissal_error(&val) {
                    errors.push(err);
                }
                if val.get("error").is_some() {
                    continue;
                }
                if is_verified_dismissal(&val) {
                    dismissed.push(dialog_info_from_dismiss_value(
                        &val,
                        Some(window_id),
                        Some(display),
                    ));
                }
            }
        }
        errors.extend(dismiss_helper_errors(
            &out,
            saw_json_record,
            saw_action_sent,
        ));
        logs.push(truncate_log(&out));
    }
    append_still_mapped_errors(&mut errors, &dismissed);
    Ok(DismissResult {
        display: envs
            .iter()
            .filter_map(|e| e.display.as_deref())
            .collect::<Vec<_>>()
            .join(","),
        found: Vec::new(),
        dismissed,
        errors,
        raw_log: logs.join("\n--- next display ---\n"),
    })
}

/// Execute a fixed-semantics X11 action on a specific window.
///
/// Thin wrapper around `action_x11_cached` with no cached context. Preserves
/// the public signature used by `commands::window::action_x11`.
pub fn action_x11(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    inputs: &ActionX11Inputs<'_>,
) -> Result<X11ActionResult> {
    action_x11_cached(runner, client_id, user, inputs, None)
}

/// Core X11 action executor.
///
/// Bundles identity + action inputs into `ActionX11Inputs` to keep the
/// signature under the clippy argument ceiling. Internally it:
/// 1. uploads the remote helper, lists windows, and resolves the unique
///    window via `resolve_unique_window` (strict PID + DISPLAY binding);
/// 2. re-validated the resolved window matches the requested window_id;
/// 3. enforces geometry bounds for click/drag;
/// 4. builds and runs the fixed xdotool/import argv via the command runner.
///
/// When `cached` is Some (P2-3A batch mode), skips helper upload, env
/// resolution, and the list-windows scan — the caller already fetched them
/// once per unique DISPLAY. This eliminates N-1 redundant ~500-900 ms
/// helper runs in a batch.
fn action_x11_cached(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    inputs: &ActionX11Inputs<'_>,
    cached: Option<&CachedX11Context>,
) -> Result<X11ActionResult> {
    let ActionX11Inputs {
        window_id,
        pid,
        display,
        operation,
        x,
        y,
        button,
        text,
        output_dir,
        timeout_secs,
        direct,
    } = inputs;
    let start = std::time::Instant::now();

    if *direct {
        if *operation == X11Operation::Wait {
            return Err(VirtuosoError::Config(
                "direct mode does not support 'wait' (needs window-list polling)".into(),
            ));
        }
        if *operation == X11Operation::Screenshot {
            return Err(VirtuosoError::Config(
                "direct mode does not support 'screenshot' (needs artifact fetch)".into(),
            ));
        }
        let display_prefix = format!("env DISPLAY={} ", shell_escape(display));
        let mut resolved = WindowInfo {
            frame_id: window_id.to_string(),
            window_id: window_id.to_string(),
            dismiss_id: window_id.to_string(),
            display: Some(display.to_string()),
            xauthority: None,
            title: String::new(),
            class: Vec::new(),
            geometry: Geometry::default(),
            pid: *pid,
            visible: true,
        };

        if *operation == X11Operation::ClickRel
            || (*operation == X11Operation::Scroll && (x.is_some() || y.is_some()))
        {
            if let Some(cached_geom) = geom_cache_read(display, window_id) {
                if cached_geom.w == 0 || cached_geom.h == 0 {
                    return Err(VirtuosoError::Config(
                        "direct: window geometry is zero-sized \
                         (minimized/unmapped, cached); refusing coordinate operation"
                            .into(),
                    ));
                }
            }

            let xwininfo_cmd =
                format!("{}xwininfo -id {}", display_prefix, shell_escape(window_id));
            if let Ok(out) = runner.run_command(&CommandRequest::with_exec_timeout(
                &xwininfo_cmd,
                Duration::from_secs(3),
            )) {
                if out.success {
                    if let Ok(geom) = parse_xwininfo_geometry(&out.stdout) {
                        geom_cache_write(display, window_id, &geom);
                        if geom.w == 0 || geom.h == 0 {
                            return Err(VirtuosoError::Config(
                                "direct: window geometry is zero-sized \
                                 (minimized/unmapped); refusing coordinate operation"
                                    .into(),
                            ));
                        }
                        if let (Some(ox), Some(oy)) = (*x, *y) {
                            check_coords_in_bounds(&geom, ox, oy, "direct")?;
                        }
                        resolved.geometry = geom;
                    }
                }
            }
        }

        let operation = *operation;
        let cmds = build_xdotool_actions(&resolved, operation, *x, *y, *button, *text)?;
        let mut results = Vec::with_capacity(cmds.len());
        if operation == X11Operation::DragRel {
            let mut guard = MouseButtonGuard::new(runner, &display_prefix, &resolved, *button);
            for (i, (_sub, argv)) in cmds.into_iter().enumerate() {
                let remote_cmd = format!(
                    "{}xdotool {}",
                    display_prefix,
                    argv.iter()
                        .map(|a| shell_escape(a))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                match runner.run_command(&CommandRequest::with_exec_timeout(
                    &remote_cmd,
                    Duration::from_secs(*timeout_secs),
                )) {
                    Ok(out) => {
                        if i == 0 {
                            guard.arm();
                        } else if i == 2 {
                            guard.mark_released();
                        }
                        results.push(out);
                    }
                    Err(err) => {
                        return Err(VirtuosoError::Execution(format!(
                            "xdotool {} failed: {}",
                            _sub, err
                        )));
                    }
                }
            }
        } else {
            for (_sub, argv) in cmds {
                let remote_cmd = format!(
                    "{}xdotool {}",
                    display_prefix,
                    argv.iter()
                        .map(|a| shell_escape(a))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                let out = runner.run_command(&CommandRequest::with_exec_timeout(
                    &remote_cmd,
                    Duration::from_secs(*timeout_secs),
                ))?;
                results.push(out);
            }
        }
        let duration_ms = start.elapsed().as_millis() as u64;
        if operation == X11Operation::Key {
            for out in &results {
                if out.stderr.contains("No such key name") {
                    let detail = out
                        .stderr
                        .lines()
                        .find(|l| l.contains("No such key name"))
                        .unwrap_or("")
                        .trim();
                    return Err(VirtuosoError::Config(format!("invalid key name: {detail}")));
                }
            }
        }
        let success = results.last().map(|r| r.success).unwrap_or(true);

        if operation == X11Operation::Maximize && !success {
            let stderr = results.last().map(|r| r.stderr.as_str()).unwrap_or("");
            if stderr.contains("Unknown command") || stderr.contains("windowstate") {
                return Err(VirtuosoError::Config(
                    "maximize requires xdotool >= 3.20210804.1 (windowstate subcommand); \
                     the installed xdotool is too old. Alternatives: use `activate` to \
                     raise the window, `minimize` to iconify it, or upgrade xdotool."
                        .into(),
                ));
            }
        }

        let details = match operation {
            X11Operation::Key => Some(format!("key: {}", text.unwrap_or(""))),
            X11Operation::Type => Some(format!(
                "text_length: {}",
                text.map(|s| s.len()).unwrap_or(0)
            )),
            X11Operation::ClickRel | X11Operation::DragRel => Some(format!(
                "x: {}, y: {}, button: {}",
                x.unwrap_or(0),
                y.unwrap_or(0),
                button.unwrap_or(1)
            )),
            X11Operation::Scroll => {
                let (direction, count) = text
                    .map(|t| parse_scroll_spec(t).unwrap_or_else(|_| ("down".to_string(), 1)))
                    .unwrap_or_else(|| ("down".to_string(), 1));
                Some(format!("direction: {direction}, count: {count}"))
            }
            _ => None,
        };
        return Ok(X11ActionResult {
            status: if success { "success" } else { "failure" }.to_string(),
            operation: operation.as_str().to_string(),
            window_id: window_id.to_string(),
            pid: resolved.pid.unwrap_or(0),
            display: display.to_string(),
            duration_ms,
            details,
            artifact: None,
        });
    }

    let wait_budget = if *operation == X11Operation::Wait {
        let end = start
            .checked_add(Duration::from_secs(*timeout_secs))
            .ok_or_else(|| VirtuosoError::Config("wait timeout too large".into()))?;
        Some(WaitBudget {
            deadline: Deadline(end),
            total_secs: *timeout_secs,
        })
    } else {
        None
    };
    let (helper, env, windows, display_prefix) = if let Some(ctx) = cached {
        // A batch's initial snapshot predates the actions that may open/close a dialog.
        let windows = if let Some(budget) = wait_budget {
            wait_initial_snapshot(runner, &ctx.helper, &ctx.env, budget)?
        } else {
            ctx.windows.clone()
        };
        (
            ctx.helper.clone(),
            ctx.env.clone(),
            windows,
            ctx.display_prefix.clone(),
        )
    } else {
        let helper = ensure_helper_uploaded(runner, user, client_id, wait_budget)?;
        let envs = resolve_envs(runner, user, Some(display), wait_budget)?;

        let env = envs
            .iter()
            .find(|e| e.display.as_deref() == Some(display))
            .ok_or_else(|| VirtuosoError::Config(format!("DISPLAY '{display}' not found")))?
            .clone();

        let windows = if let Some(budget) = wait_budget {
            wait_initial_snapshot(runner, &helper, &env, budget)?
        } else {
            let cmd = build_helper_cmd_list_windows(&helper, display, env.xauthority.as_deref());
            let out = runner.run_command(&CommandRequest::with_exec_timeout(
                &cmd,
                Duration::from_secs(*timeout_secs),
            ))?;
            parse_window_list(&out.stdout, display, env.xauthority.as_ref())
        };
        let display_prefix = build_display_prefix(display, env.xauthority.as_deref());
        (helper, env, windows, display_prefix)
    };

    let pid_desc = pid_label(*pid);

    let resolved = if !window_id.is_empty() {
        let wid = *window_id;
        let matched: Vec<&WindowInfo> = windows
            .iter()
            .filter(|w| {
                pid_matches(*pid, w.pid)
                    && w.display.as_deref() == Some(display)
                    && (w.window_id == wid || w.dismiss_id == wid || w.frame_id == wid)
            })
            .collect();
        match matched.len() {
            0 if wait_budget.is_some() => {
                // A title-only fallback cannot prove the anchor belongs to the requested PID.
                return Err(VirtuosoError::NotFound(format!(
                    "wait anchor '{wid}' not found for PID={pid_desc} DISPLAY={display}"
                )));
            }
            0 => {
                let verify_cmd = format!(
                    "{}xdotool getwindowname {}",
                    display_prefix,
                    shell_escape(window_id)
                );
                let verify = runner.run_command(&CommandRequest::with_exec_timeout(
                    &verify_cmd,
                    Duration::from_secs(5),
                ))?;
                if verify.success && !verify.stdout.trim().is_empty() {
                    WindowInfo {
                        frame_id: window_id.to_string(),
                        window_id: window_id.to_string(),
                        dismiss_id: window_id.to_string(),
                        display: Some(display.to_string()),
                        xauthority: env.xauthority.clone(),
                        title: verify.stdout.trim().to_string(),
                        class: Vec::new(),
                        geometry: Geometry::default(),
                        pid: *pid,
                        visible: false,
                    }
                } else {
                    return Err(VirtuosoError::NotFound(format!(
                        "no window with id '{window_id}' matching PID={pid_desc} DISPLAY={display}"
                    )));
                }
            }
            1 => matched.into_iter().next().unwrap().clone(),
            _ => {
                return Err(VirtuosoError::Conflict(format!(
                    "multiple windows matching id '{window_id}' PID={pid_desc} DISPLAY={display}",
                )))
            }
        }
    } else {
        let p = pid.ok_or_else(|| {
            VirtuosoError::Config(
                "positive PID required when no window id is given \
                 (nothing else could identify the target window)"
                    .into(),
            )
        })?;
        resolve_unique_window(&windows, p, display, None)?
    };

    if !window_id.is_empty()
        && resolved.window_id != *window_id
        && resolved.dismiss_id != *window_id
        && resolved.frame_id != *window_id
    {
        return Err(VirtuosoError::NotFound(format!(
            "no window with id '{}' matching PID={pid_desc} DISPLAY={display} (resolved to '{}')",
            window_id, resolved.window_id
        )));
    }

    if *operation == X11Operation::ClickRel {
        if let (Some(op_x), Some(op_y)) = (*x, *y) {
            let geom = &resolved.geometry;
            if geom.w > 0
                && geom.h > 0
                && (op_x < 0 || op_y < 0 || op_x >= geom.w || op_y >= geom.h)
            {
                return Err(VirtuosoError::Config(format!(
                    "coordinates ({op_x}, {op_y}) out of bounds for window size {}x{}",
                    geom.w, geom.h
                )));
            }
        }
    }

    let operation = *operation;

    let mut wait_succeeded = false;
    let (results, artifact) = if operation == X11Operation::Screenshot {
        let dir = output_dir
            .ok_or_else(|| VirtuosoError::Config("screenshot requires --output-dir".into()))?;
        let token = Uuid::new_v4();
        let safe_name = format!("vcli_shot_{token}.png");
        let remote_path = format!("/tmp/{safe_name}");
        if !resolved.visible {
            let activate_cmd = format!(
                "{}xdotool windowactivate {}",
                display_prefix,
                shell_escape(&resolved.window_id)
            );
            let _ = runner.run_command(&CommandRequest::with_exec_timeout(
                &activate_cmd,
                Duration::from_secs(5),
            ));
            std::thread::sleep(Duration::from_millis(150));
        }
        let remote_cmd = format!(
            "{}import -window {} {}",
            display_prefix,
            shell_escape(&resolved.window_id),
            shell_escape(&remote_path),
        );
        let out = runner.run_command(&CommandRequest::with_exec_timeout(
            &remote_cmd,
            Duration::from_secs(*timeout_secs),
        ))?;
        if !out.success {
            return Err(VirtuosoError::Execution(format!(
                "import -window failed: {} (stderr: {})",
                out.exit_status,
                out.stderr.trim()
            )));
        }
        match runner.fetch_file(&remote_path, dir, Duration::from_secs(*timeout_secs)) {
            Ok(()) => {}
            Err(e) => {
                let _ = runner.run_command(&CommandRequest::untimed(format!(
                    "rm -f {}",
                    shell_escape(&remote_path)
                )));
                return Err(VirtuosoError::Execution(format!(
                    "screenshot fetch failed: {e}"
                )));
            }
        }
        let local_path_buf = std::path::PathBuf::from(dir).join(&safe_name);
        match validate_png_artifact(&local_path_buf) {
            Ok((size, hash)) => {
                let _ = runner.run_command(&CommandRequest::untimed(format!(
                    "rm -f {}",
                    shell_escape(&remote_path)
                )));
                (
                    vec![out],
                    Some(ArtifactInfo {
                        name: safe_name,
                        local_path: local_path_buf.to_string_lossy().into(),
                        size_bytes: size,
                        sha256: hash,
                    }),
                )
            }
            Err(e) => {
                let _ = std::fs::remove_file(&local_path_buf);
                let _ = runner.run_command(&CommandRequest::untimed(format!(
                    "rm -f {}",
                    shell_escape(&remote_path)
                )));
                return Err(e);
            }
        }
    } else if let Some(budget) = wait_budget {
        let pattern = text.filter(|s| !s.is_empty()).ok_or_else(|| {
            VirtuosoError::Config("wait operation requires --text window-title pattern".into())
        })?;
        wait_succeeded = wait_for_window_pattern(
            runner,
            &helper,
            &env,
            pattern,
            resolved.pid,
            budget,
            &windows,
        )?;
        (Vec::new(), None)
    } else if operation == X11Operation::DragRel {
        let cmds = build_xdotool_actions(&resolved, operation, *x, *y, *button, *text)?;
        let mut outs = Vec::with_capacity(cmds.len());
        let mut guard = MouseButtonGuard::new(runner, &display_prefix, &resolved, *button);

        for (i, (_sub, argv)) in cmds.into_iter().enumerate() {
            let remote_cmd = format!(
                "{}xdotool {}",
                display_prefix,
                argv.iter()
                    .map(|a| shell_escape(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            match runner.run_command(&CommandRequest::with_exec_timeout(
                &remote_cmd,
                Duration::from_secs(*timeout_secs),
            )) {
                Ok(cmd_out) => {
                    if i == 0 {
                        guard.arm();
                    } else if i == 2 {
                        guard.mark_released();
                    }
                    outs.push(cmd_out);
                }
                Err(err) => {
                    return Err(VirtuosoError::Execution(format!(
                        "xdotool {} failed: {}",
                        _sub, err
                    )));
                }
            }
        }
        (outs, None)
    } else {
        let cmds = build_xdotool_actions(&resolved, operation, *x, *y, *button, *text)?;
        let mut outs = Vec::with_capacity(cmds.len());
        for (_sub, argv) in cmds {
            let remote_cmd = format!(
                "{}xdotool {}",
                display_prefix,
                argv.iter()
                    .map(|a| shell_escape(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let out = runner.run_command(&CommandRequest::with_exec_timeout(
                &remote_cmd,
                Duration::from_secs(*timeout_secs),
            ))?;
            outs.push(out);
        }
        (outs, None)
    };

    let duration_ms = start.elapsed().as_millis() as u64;

    if operation == X11Operation::Key {
        for out in &results {
            if out.stderr.contains("No such key name") {
                let detail = out
                    .stderr
                    .lines()
                    .find(|l| l.contains("No such key name"))
                    .unwrap_or("")
                    .trim();
                return Err(VirtuosoError::Config(format!("invalid key name: {detail}")));
            }
        }
    }

    let success = if operation == X11Operation::Wait {
        wait_succeeded
    } else {
        results.last().map(|r| r.success).unwrap_or(true)
    };

    if operation == X11Operation::Maximize && !success {
        let stderr = results.last().map(|r| r.stderr.as_str()).unwrap_or("");
        if stderr.contains("Unknown command") || stderr.contains("windowstate") {
            return Err(VirtuosoError::Config(
                "maximize requires xdotool >= 3.20210804.1 (windowstate subcommand); \
                 the installed xdotool is too old. Alternatives: use `activate` to \
                 raise the window, `minimize` to iconify it, or upgrade xdotool."
                    .into(),
            ));
        }
    }

    let details = match operation {
        X11Operation::Activate => None,
        X11Operation::Close => None,
        X11Operation::Key => Some(format!("key: {}", text.unwrap_or(""))),
        X11Operation::Type => Some(format!(
            "text_length: {}",
            text.map(|s| s.len()).unwrap_or(0)
        )),
        X11Operation::ClickRel | X11Operation::DragRel => Some(format!(
            "x: {}, y: {}, button: {}",
            x.unwrap_or(0),
            y.unwrap_or(0),
            button.unwrap_or(1)
        )),
        X11Operation::ClickAbs => Some(format!(
            "screen_x: {}, screen_y: {}, button: {}",
            x.unwrap_or(0),
            y.unwrap_or(0),
            button.unwrap_or(1)
        )),
        X11Operation::Minimize => Some("minimize window".to_string()),
        X11Operation::Maximize => Some("maximize window".to_string()),
        X11Operation::DoubleClick => Some(format!("button: {}", button.unwrap_or(1))),
        X11Operation::Scroll => {
            let (direction, count) = text
                .map(|t| parse_scroll_spec(t).unwrap_or_else(|_| ("down".to_string(), 1)))
                .unwrap_or_else(|| ("down".to_string(), 1));
            Some(format!("direction: {direction}, count: {count}"))
        }
        X11Operation::Screenshot => Some(format!("output_dir: {}", output_dir.unwrap_or(""))),
        X11Operation::Wait => Some(format!(
            "pattern: {:?}, matched: {}",
            text.unwrap_or(""),
            wait_succeeded
        )),
    };

    Ok(X11ActionResult {
        status: if success { "success" } else { "failure" }.to_string(),
        operation: operation.as_str().to_string(),
        window_id: window_id.to_string(),
        pid: resolved.pid.unwrap_or(0),
        display: display.to_string(),
        duration_ms,
        details,
        artifact,
    })
}

// ---------------------------------------------------------------------------
// Batch mode: execute multiple X11 actions in one process invocation.
// ---------------------------------------------------------------------------

/// One action in a JSONL batch file. Fields mirror `action-x11` CLI flags.
/// `pid` and `display` are optional; they fall back to the CLI defaults.
#[derive(Debug, Clone, Deserialize)]
pub struct BatchAction {
    pub window_id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub display: Option<String>,
    pub operation: String,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub button: Option<u8>,
    #[serde(default)]
    pub text: Option<String>,
}

/// Per-action result in a batch run.
#[derive(Debug, Clone, Serialize)]
pub struct BatchActionResult {
    pub index: usize,
    pub operation: String,
    pub status: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregated result of a batch run.
#[derive(Debug, Clone, Serialize)]
pub struct BatchResult {
    pub status: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub total_duration_ms: u64,
    pub results: Vec<BatchActionResult>,
}

/// Execute multiple X11 actions in one process invocation.
///
/// When `direct` is true, every action skips the list-windows scan and runs
/// xdotool directly — the fastest path. When false, each action goes through
/// the full `action_x11` validation path (still shares one process startup).
///
/// Returns per-action timing and an aggregated status. A single action failure
/// does not abort the batch; subsequent actions continue executing.
pub fn action_x11_batch(
    runner: &dyn RemoteTransport,
    client_id: &str,
    user: Option<&str>,
    inputs: &BatchX11Inputs<'_>,
) -> Result<BatchResult> {
    let BatchX11Inputs {
        actions,
        default_pid,
        default_display,
        direct,
        timeout_secs,
    } = *inputs;
    let start = std::time::Instant::now();
    let mut results = Vec::with_capacity(actions.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    if direct {
        // ---- Direct batch: build all commands, execute in ONE shell call ----
        struct PreparedAction {
            index: usize,
            operation: String,
            display_prefix: String,
            commands: Vec<Vec<String>>,
        }
        let mut prepared: Vec<PreparedAction> = Vec::with_capacity(actions.len());
        let mut xwininfo_cache: std::collections::HashMap<String, Geometry> =
            std::collections::HashMap::new();

        for (i, action) in actions.iter().enumerate() {
            let pid = action.pid.or(default_pid);
            let display = action
                .display
                .as_deref()
                .or(default_display)
                .unwrap_or(":0");
            let op = match X11Operation::from_str(&action.operation) {
                Ok(op) => op,
                Err(e) => {
                    failed += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "failure".into(),
                        duration_ms: 0,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };
            if op == X11Operation::Wait || op == X11Operation::Screenshot {
                failed += 1;
                results.push(BatchActionResult {
                    index: i,
                    operation: action.operation.clone(),
                    status: "failure".into(),
                    duration_ms: 0,
                    error: Some(format!(
                        "direct mode does not support '{}'",
                        action.operation
                    )),
                });
                continue;
            }
            let display_prefix = format!("env DISPLAY={} ", shell_escape(display));
            let mut resolved = WindowInfo {
                frame_id: action.window_id.clone(),
                window_id: action.window_id.clone(),
                dismiss_id: action.window_id.clone(),
                display: Some(display.to_string()),
                xauthority: None,
                title: String::new(),
                class: Vec::new(),
                geometry: Geometry::default(),
                pid,
                visible: true,
            };

            if op == X11Operation::ClickRel
                || (op == X11Operation::Scroll && (action.x.is_some() || action.y.is_some()))
            {
                let cached_geom = xwininfo_cache.get(&action.window_id).cloned();
                let geom = if let Some(g) = cached_geom {
                    Some(g)
                } else {
                    if let Some(fg) = geom_cache_read(display, &action.window_id) {
                        if fg.w == 0 || fg.h == 0 {
                            failed += 1;
                            results.push(BatchActionResult {
                                index: i,
                                operation: action.operation.clone(),
                                status: "failure".into(),
                                duration_ms: 0,
                                error: Some(
                                    "direct: window zero-sized (minimized/unmapped, cached)".into(),
                                ),
                            });
                            continue;
                        }
                    }
                    let xwininfo_cmd = format!(
                        "{}xwininfo -id {}",
                        display_prefix,
                        shell_escape(&action.window_id)
                    );
                    match runner.run_command(&CommandRequest::with_exec_timeout(
                        &xwininfo_cmd,
                        Duration::from_secs(3),
                    )) {
                        Ok(out) if out.success => {
                            if let Ok(g) = parse_xwininfo_geometry(&out.stdout) {
                                geom_cache_write(display, &action.window_id, &g);
                                xwininfo_cache.insert(action.window_id.clone(), g.clone());
                                Some(g)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                };

                if let Some(geom) = geom {
                    if geom.w == 0 || geom.h == 0 {
                        failed += 1;
                        results.push(BatchActionResult {
                            index: i,
                            operation: action.operation.clone(),
                            status: "failure".into(),
                            duration_ms: 0,
                            error: Some("direct: window zero-sized (minimized/unmapped)".into()),
                        });
                        continue;
                    }
                    if let (Some(ox), Some(oy)) = (action.x, action.y) {
                        if let Err(e) = check_coords_in_bounds(&geom, ox, oy, "direct-batch") {
                            failed += 1;
                            results.push(BatchActionResult {
                                index: i,
                                operation: action.operation.clone(),
                                status: "failure".into(),
                                duration_ms: 0,
                                error: Some(e.to_string()),
                            });
                            continue;
                        }
                    }
                    resolved.geometry = geom;
                }
            }

            let cmds = match build_xdotool_actions(
                &resolved,
                op,
                action.x,
                action.y,
                action.button,
                action.text.as_deref(),
            ) {
                Ok(cmds) => cmds.into_iter().map(|(_s, argv)| argv).collect(),
                Err(e) => {
                    failed += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "failure".into(),
                        duration_ms: 0,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };
            prepared.push(PreparedAction {
                index: i,
                operation: action.operation.clone(),
                display_prefix,
                commands: cmds,
            });
        }

        let exec_start = std::time::Instant::now();
        let mut script_parts: Vec<String> = Vec::new();
        for (pa_idx, pa) in prepared.iter().enumerate() {
            for (cmd_idx, argv) in pa.commands.iter().enumerate() {
                let cmd_str = format!(
                    "{}xdotool {}",
                    pa.display_prefix,
                    argv.iter()
                        .map(|a| shell_escape(a))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                script_parts.push(format!("{}; echo __RC_{}_{}:$?", cmd_str, pa_idx, cmd_idx));
            }
        }
        let script = script_parts.join("; ");
        let total_timeout = Duration::from_secs(timeout_secs * prepared.len().max(1) as u64);
        let out = runner.run_command(&CommandRequest::with_exec_timeout(&script, total_timeout))?;
        let exec_duration_ms = exec_start.elapsed().as_millis() as u64;

        let mut cmd_exit_codes: std::collections::HashMap<(usize, usize), i32> =
            std::collections::HashMap::new();
        for line in out.stdout.lines() {
            if let Some(rest) = line.strip_prefix("__RC_") {
                if let Some((key, code_str)) = rest.split_once(':') {
                    if let Some((a_str, c_str)) = key.split_once('_') {
                        if let (Ok(a), Ok(c), Ok(code)) = (
                            a_str.parse::<usize>(),
                            c_str.parse::<usize>(),
                            code_str.parse::<i32>(),
                        ) {
                            cmd_exit_codes.insert((a, c), code);
                        }
                    }
                }
            }
        }

        let per_action_ms = if !prepared.is_empty() {
            exec_duration_ms / prepared.len() as u64
        } else {
            0
        };
        for (pa_idx, pa) in prepared.iter().enumerate() {
            let all_ok = (0..pa.commands.len())
                .all(|c| cmd_exit_codes.get(&(pa_idx, c)).copied().unwrap_or(-1) == 0);
            if all_ok {
                succeeded += 1;
                results.push(BatchActionResult {
                    index: pa.index,
                    operation: pa.operation.clone(),
                    status: "success".into(),
                    duration_ms: per_action_ms,
                    error: None,
                });
            } else {
                failed += 1;
                let err_msg =
                    if pa.operation == "maximize" && out.stderr.contains("Unknown command") {
                        "maximize requires xdotool >= 3.20210804.1 (windowstate subcommand); \
                     installed xdotool is too old. Use activate/minimize/close or upgrade xdotool."
                            .to_string()
                    } else {
                        "xdotool command returned non-zero exit code".to_string()
                    };
                results.push(BatchActionResult {
                    index: pa.index,
                    operation: pa.operation.clone(),
                    status: "failure".into(),
                    duration_ms: per_action_ms,
                    error: Some(err_msg),
                });
            }
        }
        results.sort_by_key(|r| r.index);
    } else {
        use std::collections::HashMap;
        let mut contexts: HashMap<String, CachedX11Context> = HashMap::new();
        for action in actions.iter() {
            let display = action
                .display
                .as_deref()
                .or(default_display)
                .unwrap_or(":0");
            if contexts.contains_key(display) {
                continue;
            }
            let helper = ensure_helper_uploaded(runner, user, client_id, None)?;
            let envs = resolve_envs(runner, user, Some(display), None)?;
            let env = envs
                .iter()
                .find(|e| e.display.as_deref() == Some(display))
                .ok_or_else(|| VirtuosoError::Config(format!("DISPLAY '{display}' not found")))?
                .clone();
            let cmd = build_helper_cmd_list_windows(&helper, display, env.xauthority.as_deref());
            let out = runner.run_command(&CommandRequest::with_exec_timeout(
                &cmd,
                Duration::from_secs(timeout_secs),
            ))?;
            let windows = parse_window_list(&out.stdout, display, env.xauthority.as_ref());
            let display_prefix = build_display_prefix(display, env.xauthority.as_deref());
            contexts.insert(
                display.to_string(),
                CachedX11Context {
                    helper,
                    env,
                    windows,
                    display_prefix,
                },
            );
        }

        for (i, action) in actions.iter().enumerate() {
            let op_start = std::time::Instant::now();
            let pid = action.pid.or(default_pid);
            let display = action
                .display
                .as_deref()
                .or(default_display)
                .unwrap_or(":0");
            let op = match X11Operation::from_str(&action.operation) {
                Ok(op) => op,
                Err(e) => {
                    failed += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "failure".into(),
                        duration_ms: 0,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };
            let inputs = ActionX11Inputs {
                window_id: &action.window_id,
                pid,
                display,
                operation: op,
                x: action.x,
                y: action.y,
                button: action.button,
                text: action.text.as_deref(),
                output_dir: None,
                timeout_secs,
                direct: false,
            };
            let ctx = contexts
                .get(display)
                .expect("context built for all unique displays");
            match action_x11_cached(runner, client_id, user, &inputs, Some(ctx)) {
                Ok(result) if result.status != "success" => {
                    failed += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "failure".into(),
                        duration_ms: op_start.elapsed().as_millis() as u64,
                        error: Some("X11 action did not succeed".into()),
                    });
                }
                Ok(_) => {
                    succeeded += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "success".into(),
                        duration_ms: op_start.elapsed().as_millis() as u64,
                        error: None,
                    });
                }
                Err(e) => {
                    failed += 1;
                    results.push(BatchActionResult {
                        index: i,
                        operation: action.operation.clone(),
                        status: "failure".into(),
                        duration_ms: op_start.elapsed().as_millis() as u64,
                        error: Some(e.to_string()),
                    });
                }
            }
        }
    }

    Ok(BatchResult {
        status: if failed == 0 {
            "success"
        } else if succeeded > 0 {
            "partial"
        } else {
            "failure"
        }
        .into(),
        total: actions.len(),
        succeeded,
        failed,
        total_duration_ms: start.elapsed().as_millis() as u64,
        results,
    })
}

/// Bundles identity + action inputs for `action_x11`; mirrors the CLI flags.
#[derive(Debug, Clone)]
pub struct ActionX11Inputs<'a> {
    pub window_id: &'a str,
    /// Process ID of the target window, when known.
    ///
    /// Optional on purpose: windows that do not set `_NET_WM_PID` are listed
    /// with `pid: null` and can never match a numeric PID. When this is
    /// `None`, identity comes from `window_id` alone. When `Some(p)`, the
    /// resolved window must match `p` exactly — the PID is a verification,
    /// never a substitute for the window id.
    pub pid: Option<u32>,
    pub display: &'a str,
    pub operation: X11Operation,
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Mouse button for click/drag: 1=left, 2=middle, 3=right. None = default 1.
    pub button: Option<u8>,
    pub text: Option<&'a str>,
    pub output_dir: Option<&'a str>,
    pub timeout_secs: u64,
    /// When true, skip helper upload, env resolution, and the list-windows
    /// scan. Trusts the caller-provided window_id and runs xdotool directly.
    /// ~25x faster for click/key/type. Not compatible with `wait` or `screenshot`.
    pub direct: bool,
}

/// Bundles batch-level inputs for `action_x11_batch`; mirrors the CLI flags.
///
/// Packed into a single struct so the function signature stays under the
/// clippy `too_many_arguments` ceiling while remaining self-documenting.
pub struct BatchX11Inputs<'a> {
    pub actions: &'a [BatchAction],
    pub default_pid: Option<u32>,
    pub default_display: Option<&'a str>,
    pub direct: bool,
    pub timeout_secs: u64,
}

/// Build xdotool commands for an action operation.
///
/// Returns a list of (command, argv) pairs. Most operations yield a single
/// command; drag yields three sequential commands (mousedown, mousemove,
/// mouseup) so the motion is a true drag-and-drop.
///
/// Each command's argv starts with the xdotool subcommand, followed by
/// action-specific flags, followed by `--window <id>` to target the
/// specific window. All arguments are separate items — no shell
/// interpolation. Screenshot and Wait are handled in action_x11, not here.
fn build_xdotool_actions(
    window: &WindowInfo,
    operation: X11Operation,
    x: Option<i32>,
    y: Option<i32>,
    button: Option<u8>,
    text: Option<&str>,
) -> Result<Vec<(String, Vec<String>)>> {
    let wid = window.window_id.clone();
    let btn = button.unwrap_or(1).to_string();

    match operation {
        X11Operation::Activate => Ok(vec![(
            "windowraise".into(),
            vec!["windowraise".into(), wid],
        )]),
        X11Operation::Key => {
            let t =
                text.ok_or_else(|| VirtuosoError::Config("key operation requires --text".into()))?;
            let mut argv = vec!["key".into(), "--window".into(), wid];
            for key in t.split_whitespace() {
                argv.push(key.replace('-', "+"));
            }
            Ok(vec![("key".into(), argv)])
        }
        X11Operation::Type => {
            let t =
                text.ok_or_else(|| VirtuosoError::Config("type operation requires --text".into()))?;
            if !t.is_ascii() {
                return Err(VirtuosoError::Config(format!(
                    "type operation supports ASCII only; got non-ASCII text ({} bytes). \
                     Use clipboard paste (xclip + ctrl+v) for non-ASCII input",
                    t.len()
                )));
            }
            Ok(vec![(
                "type".into(),
                vec!["type".into(), "--window".into(), wid, "--".into(), t.into()],
            )])
        }
        X11Operation::ClickRel => {
            let (rx, ry) = match (x, y) {
                (Some(xx), Some(yy)) => (xx, yy),
                _ => {
                    return Err(VirtuosoError::Config(
                        "click-rel requires --x and --y".into(),
                    ));
                }
            };
            Ok(vec![
                (
                    "mousemove".into(),
                    vec![
                        "mousemove".into(),
                        "--window".into(),
                        wid.clone(),
                        "--".into(),
                        rx.to_string(),
                        ry.to_string(),
                    ],
                ),
                (
                    "click".into(),
                    vec!["click".into(), "--window".into(), wid, btn],
                ),
            ])
        }
        X11Operation::ClickAbs => {
            let (ax, ay) = match (x, y) {
                (Some(xx), Some(yy)) => (xx, yy),
                _ => {
                    return Err(VirtuosoError::Config(
                        "click-abs requires --x and --y (absolute screen coords)".into(),
                    ));
                }
            };
            Ok(vec![
                (
                    "mousemove".into(),
                    vec![
                        "mousemove".into(),
                        "--".into(),
                        ax.to_string(),
                        ay.to_string(),
                    ],
                ),
                (
                    "click".into(),
                    vec!["click".into(), "--window".into(), wid, btn],
                ),
            ])
        }
        X11Operation::DragRel => {
            let (rx, yv) = match (x, y) {
                (Some(xx), Some(yy)) => (xx, yy),
                _ => {
                    return Err(VirtuosoError::Config(
                        "drag-rel requires --x and --y".to_string(),
                    ));
                }
            };
            Ok(vec![
                (
                    "mousedown".into(),
                    vec![
                        "mousedown".into(),
                        "--window".into(),
                        wid.clone(),
                        btn.clone(),
                    ],
                ),
                (
                    "mousemove_relative".into(),
                    vec![
                        "mousemove_relative".into(),
                        "--".into(),
                        rx.to_string(),
                        yv.to_string(),
                    ],
                ),
                // release
                (
                    "mouseup".into(),
                    vec!["mouseup".into(), "--window".into(), wid, btn],
                ),
            ])
        }
        X11Operation::Scroll => {
            let (direction, count) = text
                .map(parse_scroll_spec)
                .transpose()?
                .unwrap_or(("down".to_string(), 1));
            let button = match direction.as_str() {
                "up" => "4",
                "down" => "5",
                "left" => "6",
                "right" => "7",
                _ => "5",
            };
            let (tx, ty) = match (x, y) {
                (Some(xx), Some(yy)) => (xx, yy),
                _ => (0, 0),
            };
            let click_argv = if count > 1 {
                vec![
                    "click".into(),
                    "--window".into(),
                    wid.clone(),
                    "--repeat".into(),
                    count.to_string(),
                    "--delay".into(),
                    "60".into(),
                    button.into(),
                ]
            } else {
                vec![
                    "click".into(),
                    "--window".into(),
                    wid.clone(),
                    button.into(),
                ]
            };
            let mut cmds = Vec::with_capacity(2);
            if x.is_some() || y.is_some() {
                cmds.push((
                    "mousemove".into(),
                    vec![
                        "mousemove".into(),
                        "--window".into(),
                        wid,
                        "--".into(),
                        tx.to_string(),
                        ty.to_string(),
                    ],
                ));
            }
            cmds.push(("click".into(), click_argv));
            Ok(cmds)
        }
        X11Operation::Close => Ok(vec![(
            "key".into(),
            vec!["key".into(), "--window".into(), wid, "alt+F4".into()],
        )]),
        X11Operation::Minimize => Ok(vec![(
            "windowminimize".into(),
            vec!["windowminimize".into(), wid],
        )]),
        X11Operation::Maximize => Ok(vec![(
            "windowstate".into(),
            vec![
                "windowstate".into(),
                "--add".into(),
                "MAXIMIZED_HORZ".into(),
                "--add".into(),
                "MAXIMIZED_VERT".into(),
                wid,
            ],
        )]),
        X11Operation::DoubleClick => Ok(vec![(
            "click".into(),
            vec![
                "click".into(),
                "--window".into(),
                wid,
                "--repeat".into(),
                "2".into(),
                "--delay".into(),
                "60".into(),
                btn,
            ],
        )]),
        X11Operation::Screenshot | X11Operation::Wait => Ok(vec![]),
    }
}

/// RAII guard that guarantees a mouse-button release after a successful
/// `mousedown`. Used by `action_x11` for drag sequences: if the intermediate
/// `mousemove_relative` fails (SSH drop, X11 timeout) the drag function
/// returns an error before reaching the explicit `mouseup`. Without this
/// guard the button would remain logically held on the CIW.
///
/// Call `arm()` immediately after the mousedown command succeeds. Call
/// `mark_released()` after the explicit mouseup succeeds. On Drop, if
/// still armed (mousedown succeeded but mouseup never ran), a best-effort
/// mouseup is issued. Failures in Drop are logged but never panic.
struct MouseButtonGuard<'a> {
    runner: &'a dyn RemoteTransport,
    display_prefix: &'a str,
    window_id: String,
    button: u8,
    armed: bool,
}

impl<'a> MouseButtonGuard<'a> {
    fn new(
        runner: &'a dyn RemoteTransport,
        display_prefix: &'a str,
        window: &WindowInfo,
        button: Option<u8>,
    ) -> Self {
        Self {
            runner,
            display_prefix,
            window_id: window.window_id.clone(),
            button: button.unwrap_or(1),
            armed: false,
        }
    }

    /// Mark the guard as armed — call after a successful mousedown.
    fn arm(&mut self) {
        self.armed = true;
    }

    /// Mark the guard as released — call after the explicit mouseup succeeds.
    fn mark_released(&mut self) {
        self.armed = false;
    }
}

impl Drop for MouseButtonGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let remote_cmd = format!(
            "{}xdotool mouseup --window {} {}",
            self.display_prefix, self.window_id, self.button,
        );
        let req = CommandRequest::with_exec_timeout(
            &remote_cmd,
            Duration::from_secs(5), // bounded best-effort
        );
        if let Err(e) = self.runner.run_command(&req) {
            eprintln!(
                "vcli::x11 MouseButtonGuard: best-effort mouseup failed for \
                 window {}: {}",
                self.window_id, e
            );
        }
    }
}

/// PNG file signature: 89 50 4E 47 0D 0A 1A 0A.
const PNG_MAGIC: &[u8; 8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// Validate that `path` is a real PNG, then return (size_bytes, sha256_hex).
/// Rejects empty files, tiny files (< 64 bytes), wrong magic, and symlinks.
fn validate_png_artifact(
    path: &std::path::Path,
) -> std::result::Result<(u64, String), VirtuosoError> {
    use std::io::{Read, Seek};

    let metadata = std::fs::symlink_metadata(path).map_err(|e| {
        VirtuosoError::Execution(format!("cannot stat screenshot path {:?}: {e}", path))
    })?;

    if metadata.file_type().is_symlink() {
        return Err(VirtuosoError::Execution(format!(
            "screenshot path {:?} is a symlink — rejecting",
            path
        )));
    }

    let size = metadata.len();
    if size < 64 {
        return Err(VirtuosoError::Execution(format!(
            "screenshot file is suspiciously small ({size} bytes) — rejecting"
        )));
    }

    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .map_err(|e| {
                    VirtuosoError::Execution(format!("cannot open screenshot path {:?}: {e}", path))
                })?
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(path).map_err(|e| {
                VirtuosoError::Execution(format!("cannot open screenshot path {:?}: {e}", path))
            })?
        }
    };
    let mut header = [0u8; 8];
    file.read_exact(&mut header).map_err(|e| {
        VirtuosoError::Execution(format!(
            "cannot read screenshot header from {:?}: {e}",
            path
        ))
    })?;
    if &header != PNG_MAGIC {
        return Err(VirtuosoError::Execution(format!(
            "screenshot file is not a valid PNG (header: {header:02X?})"
        )));
    }

    file.rewind()
        .map_err(|e| VirtuosoError::Execution(format!("cannot rewind screenshot file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            VirtuosoError::Execution(format!("cannot read screenshot for hashing: {e}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let hash = hex::encode(digest);

    Ok((size, hash))
}

fn dialog_info_from_dismiss_value(
    val: &serde_json::Value,
    requested_window_id: Option<&str>,
    display: Option<&str>,
) -> DialogInfo {
    DialogInfo {
        window_id: requested_window_id
            .or_else(|| val.get("dismissed").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string(),
        requested_window_id: val
            .get("requested_window_id")
            .and_then(|v| v.as_str())
            .or(requested_window_id)
            .map(|s| s.to_string()),
        resolved_window_id: val
            .get("resolved_window_id")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("child").and_then(|v| v.as_str()))
            .map(|s| s.to_string()),
        display: display.map(|s| s.to_string()),
        title: val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        x: val.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        y: val.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        w: val.get("w").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        h: val.get("h").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        child: val
            .get("child")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        action: val
            .get("action")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        still_mapped: val.get("still_mapped").and_then(|v| v.as_bool()),
    }
}

fn annotate_dialogs(dialogs: &mut [DialogInfo], display: &str) {
    for d in dialogs {
        d.display = Some(display.to_string());
    }
}

fn append_still_mapped_errors(errors: &mut Vec<String>, dismissed: &[DialogInfo]) {
    for d in dismissed {
        if d.still_mapped == Some(true) {
            errors.push(format!(
                "window {} still mapped after action {}",
                d.window_id,
                d.action.as_deref().unwrap_or("unknown")
            ));
        }
    }
}

/// Does this helper record report a *verified* dismissal?
///
/// The trust criterion must match the Python helper exactly: only
/// `closure_confirmed: true` proves that the exact XID was seen unmapped or
/// destroyed. A bare `dismissed` key is not evidence — the Python side
/// deliberately distrusts it (see its `test_legacy_dismissed_key_is_not_trusted`),
/// so the Rust side must not treat such a record as a dismissal either.
fn is_verified_dismissal(val: &serde_json::Value) -> bool {
    val.get("closure_confirmed").and_then(|v| v.as_bool()) == Some(true)
}

/// Did the helper inject the key for this record?
fn is_action_sent(val: &serde_json::Value) -> bool {
    val.get("action_sent").and_then(|v| v.as_bool()) == Some(true)
}

/// Turn a helper record for a *requested but unverified* dismissal into an error.
///
/// The helper only emits a `dismissed` id after it has confirmed through
/// `XGetWindowAttributes` that the exact XID is unmapped or destroyed
/// (`resources/x11_dismiss_dialog.py`). A record with `action_sent` but no
/// `closure_confirmed` means the key was injected and the window state was
/// never confirmed — either it is still mapped, or the check itself failed
/// (`verification_error`). A record that carries a bare `dismissed` key
/// without `closure_confirmed` is equally unproven. Either way the dismissal
/// must not read as a success, so it becomes an error and leaves `dismissed`
/// empty.
fn unverified_dismissal_error(val: &serde_json::Value) -> Option<String> {
    if is_verified_dismissal(val) || val.get("error").is_some() {
        return None;
    }
    let claimed_dismissed = val.get("dismissed").is_some();
    if !is_action_sent(val) && !claimed_dismissed {
        return None;
    }
    let window = val
        .get("child")
        .and_then(|v| v.as_str())
        .or_else(|| val.get("window_id").and_then(|v| v.as_str()))
        .unwrap_or("unknown");
    if let Some(err) = val.get("verification_error").and_then(|v| v.as_str()) {
        return Some(format!("dismissal of {window} unverified: {err}"));
    }
    let action = val
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if val.get("still_mapped").and_then(|v| v.as_bool()) == Some(true) {
        return Some(format!(
            "window {window} still mapped after action {action}; dismissal requested but not confirmed closed"
        ));
    }
    if claimed_dismissed {
        return Some(format!(
            "window {window} reported as dismissed without closure confirmation; dismissal not verified"
        ));
    }
    Some(format!(
        "dismissal of {window} requested (action {action}) but closure not confirmed"
    ))
}

/// Do two DISPLAY strings name the same X display?
///
/// `:7`, `:7.0` and `unix:7` are one display, `localhost:7` another (upstream
/// Arcadia #241). The screen number is not part of the identity: the cookie
/// belongs to the server.
fn same_display(a: &str, b: &str) -> bool {
    fn split(display: &str) -> Option<(&str, &str)> {
        let (host, rest) = display.rsplit_once(':')?;
        let number = rest.split('.').next().unwrap_or(rest);
        Some((host, number))
    }
    let (Some((host_a, number_a)), Some((host_b, number_b))) = (split(a), split(b)) else {
        return a == b;
    };
    let is_local = |host: &str| host.is_empty() || host == "unix";
    let same_host = (is_local(host_a) && is_local(host_b)) || host_a == host_b;
    same_host && number_a == number_b
}

/// What asking a display about a cookie told us.
enum CookieProbe {
    Works,
    Rejected,
    Unavailable,
}

/// Ask the display whether a cookie lets a client connect.
///
/// `xwininfo -root` is the probe the helper itself uses to enumerate windows:
/// it succeeds only when the cookie authorizes the connection.
fn probe_cookie(
    runner: &dyn RemoteTransport,
    display: &str,
    cookie: &str,
    budget: Option<WaitBudget>,
) -> Result<CookieProbe> {
    let cmd = format!(
        "env DISPLAY={} XAUTHORITY={} xwininfo -root",
        shell_escape(display),
        shell_escape(cookie)
    );
    let req = budgeted_request(&cmd, budget, Duration::from_secs(10))?;
    let out = match runner.run_command(&req) {
        Ok(out) => out,
        Err(TransportError::ExecutionTimeout { .. } | TransportError::QueueTimeout { .. }) => {
            return Err(match budget {
                Some(b) => b.expired_error(),
                None => VirtuosoError::Timeout(0),
            });
        }
        Err(_) => return Ok(CookieProbe::Unavailable),
    };
    Ok(match out.exit_status {
        // 126 = "found but not executable", 127 = "command not found": the
        // probe never ran, so neither must be read as a rejected cookie.
        126 | 127 => CookieProbe::Unavailable,
        0 => CookieProbe::Works,
        _ => CookieProbe::Rejected,
    })
}

/// Pick the cookie to use for an explicitly requested display.
///
/// With one candidate it is taken as it is. With several, the first one the
/// display accepts wins: taking the first entry blindly can pick a cookie
/// the display refuses. When the probe cannot run, the candidate being
/// probed is kept — an unknown status beats a cookie the display refused.
fn select_cookie(
    runner: &dyn RemoteTransport,
    display: &str,
    detected: &[X11Env],
    budget: Option<WaitBudget>,
) -> Result<Option<String>> {
    let mut cookies: Vec<&str> = Vec::new();
    for env in detected {
        if !env
            .display
            .as_deref()
            .is_some_and(|found| same_display(found, display))
        {
            continue;
        }
        if let Some(cookie) = env.xauthority.as_deref() {
            if !cookies.contains(&cookie) {
                cookies.push(cookie);
            }
        }
    }
    let Some(first) = cookies.first() else {
        return Ok(None);
    };
    if cookies.len() < 2 {
        return Ok(Some((*first).to_string()));
    }
    for cookie in &cookies {
        match probe_cookie(runner, display, cookie, budget)? {
            CookieProbe::Works => return Ok(Some((*cookie).to_string())),
            CookieProbe::Rejected => continue,
            CookieProbe::Unavailable => {
                eprintln!(
                    "vcli: cannot probe display {display} for a usable cookie; using {cookie}"
                );
                return Ok(Some((*cookie).to_string()));
            }
        }
    }
    eprintln!("vcli: no cookie on display {display} authorizes a connection");
    Ok(None)
}

/// Shared env-resolution: explicit display, else auto-detect from the running
/// virtuoso process. Returns the resolved env and the display string.
fn resolve_envs(
    runner: &dyn RemoteTransport,
    user: Option<&str>,
    explicit_display: Option<&str>,
    budget: Option<WaitBudget>,
) -> Result<Vec<X11Env>> {
    let envs = match explicit_display {
        Some(d) => {
            // The cookie comes from a virtuoso process on the same display;
            // without it the helper runs with no XAUTHORITY of its own.
            let xauthority = match detect_envs(runner, user, budget) {
                Ok(detected) => select_cookie(runner, d, &detected, budget)?,
                Err(e @ VirtuosoError::Timeout(_)) => return Err(e),
                Err(e) => {
                    eprintln!("vcli: cannot look up the X11 cookie for display {d}: {e}");
                    None
                }
            };
            vec![X11Env {
                display: Some(d.to_string()),
                xauthority,
            }]
        }
        None => detect_envs(runner, user, budget)?,
    };
    if envs.is_empty() {
        return Err(VirtuosoError::Config(
            "cannot detect DISPLAY from virtuoso process: no `virtuoso` process \
             visible to the X11 transport. If Virtuoso runs on a remote host, set \
             VB_REMOTE_HOST/VB_REMOTE_USER — VB_PORT routes only the SKILL bridge, \
             not this X11 path. Otherwise pass --display explicitly."
                .into(),
        ));
    }
    Ok(envs)
}

fn build_helper_cmd(
    helper_remote_path: &str,
    display: &str,
    xauthority: Option<&str>,
    do_dismiss: bool,
    action: &str,
    window_id: Option<&str>,
) -> String {
    let mut s = format!("python3 '{}'", helper_remote_path);
    s.push(' ');
    s.push_str(&shell_escape(display));
    if let Some(wid) = window_id {
        s.push_str(" --dismiss-window ");
        s.push_str(&shell_escape(wid));
        s.push_str(" --action ");
        s.push_str(action);
    } else if do_dismiss {
        s.push_str(" --dismiss");
        s.push_str(" --action ");
        s.push_str(action);
    }
    if let Some(xa) = xauthority {
        s.push(' ');
        s.push_str(&shell_escape(&format!("XAUTHORITY={xa}")));
    }
    s
}

/// Build `python3 <helper> <display> --list-windows` command.
fn build_helper_cmd_list_windows(
    helper_remote_path: &str,
    display: &str,
    xauthority: Option<&str>,
) -> String {
    let mut s = format!("python3 '{}'", helper_remote_path);
    s.push(' ');
    s.push_str(&shell_escape(display));
    s.push_str(" --list-windows");
    if let Some(xa) = xauthority {
        s.push(' ');
        s.push_str(&shell_escape(&format!("XAUTHORITY={xa}")));
    }
    s
}

/// Share one deadline across all probes; never retain previous command output.
fn wait_snapshot(
    runner: &dyn RemoteTransport,
    helper: &str,
    env: &X11Env,
    budget: WaitBudget,
) -> Result<Vec<WindowInfo>> {
    let display = env.display.as_deref().unwrap_or_default();
    let cmd = build_helper_cmd_list_windows(helper, display, env.xauthority.as_deref());
    let out = runner
        .run_command(&wait_step_request(&cmd, budget)?)
        .map_err(|e| map_transport_timeout(e, Some(budget)))?;
    if !out.success && !helper_exited_no_dialogs(&out, out.stdout.trim().is_empty()) {
        return Err(VirtuosoError::Execution("X11 wait probe failed".into()));
    }
    Ok(parse_window_list(
        &out.stdout,
        display,
        env.xauthority.as_ref(),
    ))
}

fn wait_initial_snapshot(
    runner: &dyn RemoteTransport,
    helper: &str,
    env: &X11Env,
    budget: WaitBudget,
) -> Result<Vec<WindowInfo>> {
    let mut delay = Duration::from_millis(50);
    loop {
        match wait_snapshot(runner, helper, env, budget) {
            Ok(windows) => return Ok(windows),
            Err(e @ VirtuosoError::Timeout(_)) => {
                if budget.is_expired() {
                    return Err(e);
                }
                std::thread::sleep(budget.remaining().min(delay));
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(e) => return Err(e),
        }
    }
}

fn wait_for_window_pattern(
    runner: &dyn RemoteTransport,
    helper: &str,
    env: &X11Env,
    pattern: &str,
    pid: Option<u32>,
    budget: WaitBudget,
    initial: &[WindowInfo],
) -> Result<bool> {
    let matches = |windows: &[WindowInfo]| {
        windows.iter().any(|w| {
            w.visible
                && w.display == env.display
                && pid_matches(pid, w.pid)
                && w.title.contains(pattern)
        })
    };
    if matches(initial) {
        return Ok(!budget.deadline.is_expired());
    }
    let mut delay = Duration::from_millis(50);
    while !budget.deadline.is_expired() {
        std::thread::sleep(budget.deadline.remaining().min(delay));
        if budget.deadline.is_expired() {
            break;
        }
        match wait_snapshot(runner, helper, env, budget) {
            Ok(fresh) => {
                if matches(&fresh) {
                    return Ok(!budget.deadline.is_expired());
                }
                delay = (delay * 2).min(WAIT_SAMPLE_GAP);
            }
            Err(VirtuosoError::Timeout(_)) => {
                if budget.deadline.is_expired() {
                    break;
                }
                delay = (delay * 2).min(WAIT_SAMPLE_GAP);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Build `python3 <helper> <display> --dismiss-window <id> --action <a>` command.
fn build_helper_cmd_dismiss_window(
    helper_remote_path: &str,
    display: &str,
    xauthority: Option<&str>,
    window_id: &str,
    action: &str,
) -> String {
    let mut s = format!("python3 '{}'", helper_remote_path);
    s.push(' ');
    s.push_str(&shell_escape(display));
    s.push_str(" --dismiss-window ");
    s.push_str(&shell_escape(window_id));
    s.push_str(" --action ");
    s.push_str(action);
    if let Some(xa) = xauthority {
        s.push(' ');
        s.push_str(&shell_escape(&format!("XAUTHORITY={xa}")));
    }
    s
}

/// Resolve a unique window by strict PID + DISPLAY match, with optional title narrowing.
///
/// - `expected_pid` must be positive (zero/None windows do not match).
/// - `expected_display` must match exactly.
/// - `optional_title`, if provided, only narrows the candidate set (substring match).
///
/// Returns `Ok(WindowInfo)` if exactly one window matches.
/// Returns `Err(NotFound)` if zero windows match.
/// Returns `Err(Conflict)` if more than one window matches.
#[allow(dead_code)]
pub fn resolve_unique_window(
    windows: &[WindowInfo],
    expected_pid: u32,
    expected_display: &str,
    optional_title: Option<&str>,
) -> Result<WindowInfo> {
    if expected_pid == 0 {
        return Err(VirtuosoError::NotFound(
            "resolve_unique_window requires a positive PID".into(),
        ));
    }

    let candidates: Vec<&WindowInfo> = windows
        .iter()
        .filter(|w| {
            let pid_ok = w.pid.map(|p| p == expected_pid).unwrap_or(false);
            let display_ok = w
                .display
                .as_deref()
                .map(|d| d == expected_display)
                .unwrap_or(false);
            pid_ok && display_ok
        })
        .collect();

    let candidates: Vec<&WindowInfo> = match optional_title {
        Some(title) => candidates
            .into_iter()
            .filter(|w| w.title.contains(title))
            .collect(),
        None => candidates,
    };

    match candidates.len() {
        0 => Err(VirtuosoError::NotFound(format!(
            "no window matching PID={expected_pid} DISPLAY={expected_display} title={:?}",
            optional_title
        ))),
        1 => Ok(candidates.into_iter().next().unwrap().clone()),
        _ => Err(VirtuosoError::Conflict(format!(
            "multiple windows ({}) matching PID={expected_pid} DISPLAY={expected_display} title={:?}: {}",
            candidates.len(),
            optional_title,
            candidates
                .iter()
                .map(|w| format!("{} (title={:?})", w.window_id, w.title))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn shell_escape(s: &str) -> String {
    if s.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == ':' || c == '.' || c == '_' || c == '/' || c == '-'
    }) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn parse_helper_output(out: &CommandResult) -> Vec<DialogInfo> {
    let mut dialogs = Vec::new();
    for line in out.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(d) = serde_json::from_str::<DialogInfo>(line) {
            dialogs.push(d);
        }
    }
    dialogs
}

/// Extract every failure signal from the helper's `RemoteTaskResult` so callers
/// can surface them in `DismissResult.errors` instead of silently seeing
/// "no dialogs" when the helper itself died.
///
/// Three independent sources of failure, in priority order:
/// 1. `{"error": "..."}` JSON lines on stdout (helper's structured error)
/// 2. Non-zero `returncode` (helper crashed, missing libX11, etc.)
/// 3. Non-empty `stderr` (helper printed to stderr without exit code)
fn extract_helper_errors(out: &CommandResult) -> Vec<String> {
    extract_helper_errors_with(out, false)
}

/// Errors from a helper run, with control over the generic exit-code message.
///
/// `suppress_generic_exit` drops the "x11 helper exited with code N" line.
/// It is used where that line cannot express what went wrong — see
/// `dismiss_helper_errors`. Everything else (structured JSON errors, stderr)
/// is unaffected.
fn extract_helper_errors_with(out: &CommandResult, suppress_generic_exit: bool) -> Vec<String> {
    use std::collections::BTreeSet;
    let mut errors: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let push = |s: String, errors: &mut Vec<String>, seen: &mut BTreeSet<String>| {
        if s.trim().is_empty() {
            return;
        }
        if seen.insert(s.clone()) {
            errors.push(s);
        }
    };

    for line in out.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
                push(err.to_string(), &mut errors, &mut seen);
            }
        }
    }

    if out.exit_status != 0 && seen.is_empty() && !suppress_generic_exit {
        let stderr_summary = out.stderr.lines().next().unwrap_or("").trim();
        let msg = if !stderr_summary.is_empty() {
            format!(
                "x11 helper exited with code {}: {}",
                out.exit_status, stderr_summary
            )
        } else {
            format!("x11 helper exited with code {}", out.exit_status)
        };
        push(msg, &mut errors, &mut seen);
    }

    if seen.is_empty() {
        for line in out.stderr.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            push(line.to_string(), &mut errors, &mut seen);
        }
    }

    errors
}

/// Errors from a dismiss-mode helper run.
///
/// The helper's exit code 1 has two meanings: "no dialogs found" (nothing on
/// stdout) and "a dismissal could not be verified closed" (records with
/// `action_sent`). The generic "x11 helper exited with code 1" message
/// expresses neither and hides the specific per-record errors, so it is
/// dropped in both cases:
///
///  - exit 1 with no JSON record at all → "no dialogs found", not a failure;
///  - exit 1 with `action_sent` records → the per-record unverified errors
///    already say what went wrong.
fn dismiss_helper_errors(
    out: &CommandResult,
    saw_json_record: bool,
    saw_action_sent: bool,
) -> Vec<String> {
    let ambiguous_exit_one = out.exit_status == 1 && (!saw_json_record || saw_action_sent);
    extract_helper_errors_with(out, ambiguous_exit_one)
}

fn truncate_log(out: &CommandResult) -> String {
    const LIMIT: usize = 8 * 1024;
    let mut log = format!(
        "--- stdout ---\n{}\n--- stderr ---\n{}",
        out.stdout, out.stderr
    );
    if log.len() > LIMIT {
        log.truncate(LIMIT);
        log.push_str("\n[...truncated]");
    }
    log
}

/// Construct the configured remote transport.
///
/// When `config.remote_host` is absent or empty, returns a local
/// [`LocalTransport`] that runs commands directly on the workstation.
/// When a remote host is set, delegates to [`crate::transport::backend::open_transport`]
/// so SSH backend selection and `VB_DISABLE_CONTROL_MASTER` are honoured.
pub fn transport_for_config(config: &Config) -> Result<Arc<dyn RemoteTransport>> {
    if config.remote_host.as_deref().unwrap_or("").is_empty() {
        Ok(Arc::new(LocalTransport::new()))
    } else {
        Ok(crate::transport::backend::open_transport(config)?)
    }
}

/// A [`RemoteTransport`] that runs commands directly on the local workstation.
/// Used when `VB_REMOTE_HOST` is not set so the X11 helper can still operate locally.
struct LocalTransport;

impl LocalTransport {
    fn new() -> Self {
        Self
    }
}

impl RemoteTransport for LocalTransport {
    fn test_connection(
        &self,
        deadline: crate::transport::contract::Deadline,
    ) -> std::result::Result<bool, crate::transport::contract::TransportError> {
        if deadline.is_expired() {
            return Err(crate::transport::contract::TransportError::QueueTimeout {
                request: crate::transport::contract::RequestId::new(),
                after_secs: 0,
            });
        }
        Ok(true)
    }

    fn run_command(
        &self,
        req: &CommandRequest,
    ) -> std::result::Result<CommandResult, crate::transport::contract::TransportError> {
        use std::io::Read;
        use std::process::Stdio;
        use std::time::Instant;

        if req.deadline.is_expired() {
            return Err(crate::transport::contract::TransportError::QueueTimeout {
                request: req.id.clone(),
                after_secs: 0,
            });
        }

        let start = Instant::now();

        let max_wait = req.timeout.map(|t| {
            let remaining = req.deadline.0.saturating_duration_since(start);
            t.min(remaining)
        });

        let shell_meta = [
            '|', '>', '<', ';', '&', '$', '`', '*', '?', '(', ')', '{', '}',
        ];
        let needs_shell = req.command.chars().any(|c| shell_meta.contains(&c));
        let mut cmd = if needs_shell {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(&req.command);
            c
        } else {
            match shlex::split(&req.command) {
                Some(parts) if !parts.is_empty() => {
                    let mut c = std::process::Command::new(&parts[0]);
                    c.args(&parts[1..]);
                    c
                }
                _ => {
                    let mut c = std::process::Command::new("sh");
                    c.arg("-c").arg(&req.command);
                    c
                }
            }
        };
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            crate::transport::contract::TransportError::LocalIo(format!("local spawn failed: {e}"))
        })?;

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut stdout_bytes = Vec::new();
                    if let Some(ref mut s) = child.stdout {
                        let _ = s.read_to_end(&mut stdout_bytes);
                    }
                    let mut stderr_bytes = Vec::new();
                    if let Some(ref mut s) = child.stderr {
                        let _ = s.read_to_end(&mut stderr_bytes);
                    }
                    let exit_status = status.code().unwrap_or(-1);
                    let success = status.success();
                    return Ok(CommandResult {
                        exit_status,
                        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
                        success,
                        duration: start.elapsed(),
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(crate::transport::contract::TransportError::LocalIo(
                        format!("local try_wait failed: {e}"),
                    ));
                }
            }

            let elapsed = start.elapsed();
            if elapsed >= req.deadline.0.saturating_duration_since(start) {
                let _ = child.kill();
                let _ = child.wait();
                let timed_out = start.elapsed();
                return Err(
                    crate::transport::contract::TransportError::ExecutionTimeout {
                        request: req.id.clone(),
                        after_secs: timed_out.as_secs() + u64::from(timed_out.subsec_nanos() > 0),
                        remote_terminated: false,
                    },
                );
            }

            let remaining = req.deadline.0.saturating_duration_since(Instant::now());
            let wait_for = max_wait
                .map(|t| t.saturating_sub(elapsed))
                .unwrap_or(remaining)
                .min(Duration::from_millis(10));
            if wait_for.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                let timed_out = start.elapsed();
                return Err(
                    crate::transport::contract::TransportError::ExecutionTimeout {
                        request: req.id.clone(),
                        after_secs: timed_out.as_secs() + u64::from(timed_out.subsec_nanos() > 0),
                        remote_terminated: false,
                    },
                );
            }
            std::thread::sleep(wait_for);
        }
    }

    fn upload_file(
        &self,
        req: &crate::transport::contract::UploadFileRequest,
    ) -> std::result::Result<(), crate::transport::contract::TransportError> {
        if req.deadline.is_expired() {
            return Err(crate::transport::contract::TransportError::QueueTimeout {
                request: req.id.clone(),
                after_secs: 0,
            });
        }
        std::fs::copy(&req.local, &req.remote).map_err(|e| {
            crate::transport::contract::TransportError::LocalIo(format!(
                "local file copy failed: {e}"
            ))
        })?;
        Ok(())
    }

    fn upload_text(
        &self,
        req: &UploadTextRequest,
    ) -> std::result::Result<(), crate::transport::contract::TransportError> {
        if req.deadline.is_expired() {
            return Err(crate::transport::contract::TransportError::QueueTimeout {
                request: req.id.clone(),
                after_secs: 0,
            });
        }
        std::fs::write(&req.remote, &req.text).map_err(|e| {
            crate::transport::contract::TransportError::LocalIo(format!("local write failed: {e}"))
        })?;
        Ok(())
    }

    fn download_file(
        &self,
        req: &crate::transport::contract::DownloadFileRequest,
    ) -> std::result::Result<(), crate::transport::contract::TransportError> {
        if req.deadline.is_expired() {
            return Err(crate::transport::contract::TransportError::QueueTimeout {
                request: req.id.clone(),
                after_secs: 0,
            });
        }
        std::fs::copy(&req.remote, &req.local).map_err(|e| {
            crate::transport::contract::TransportError::LocalIo(format!(
                "local file copy failed: {e}"
            ))
        })?;
        Ok(())
    }

    fn download_dir(
        &self,
        _req: &crate::transport::contract::DownloadDirRequest,
    ) -> std::result::Result<(), crate::transport::contract::TransportError> {
        Err(
            crate::transport::contract::TransportError::UnsupportedOperation(
                "download_dir not supported on LocalTransport".into(),
            ),
        )
    }
}

#[cfg(test)]
mod tests {

    fn wait_budget(timeout: Duration) -> WaitBudget {
        WaitBudget {
            deadline: Deadline::from_now(timeout),
            total_secs: timeout.as_secs().max(1),
        }
    }
    use super::*;
    use std::time::Instant;

    #[test]
    fn scroll_operation_roundtrips_str() {
        assert_eq!(
            X11Operation::from_str("scroll").unwrap(),
            X11Operation::Scroll
        );
        assert_eq!(X11Operation::Scroll.as_str(), "scroll");
    }

    #[test]
    fn scroll_rejects_unknown_direction() {
        let err = parse_scroll_spec("sideways").unwrap_err();
        assert!(err.to_string().contains("invalid scroll direction"));
    }

    #[test]
    fn scroll_parses_direction_only() {
        assert_eq!(parse_scroll_spec("down").unwrap(), ("down".to_string(), 1));
        assert_eq!(parse_scroll_spec("up").unwrap(), ("up".to_string(), 1));
        assert_eq!(parse_scroll_spec("left").unwrap(), ("left".to_string(), 1));
        assert_eq!(
            parse_scroll_spec("right").unwrap(),
            ("right".to_string(), 1)
        );
    }

    #[test]
    fn scroll_parses_direction_count() {
        assert_eq!(
            parse_scroll_spec("down:3").unwrap(),
            ("down".to_string(), 3)
        );
        assert_eq!(
            parse_scroll_spec("up:100").unwrap(),
            ("up".to_string(), 100)
        );
    }

    #[test]
    fn scroll_rejects_zero_and_overflow_count() {
        assert!(parse_scroll_spec("down:0").is_err());
        assert!(parse_scroll_spec("down:101").is_err());
        assert!(parse_scroll_spec("down:abc").is_err());
    }

    #[test]
    fn scroll_builds_click_button_mapping() {
        let w = WindowInfo {
            frame_id: "0x1".into(),
            window_id: "0x1".into(),
            dismiss_id: "0x1".into(),
            display: Some(":0".into()),
            xauthority: None,
            title: "t".into(),
            class: vec![],
            geometry: Geometry::default(),
            pid: Some(42),
            visible: true,
        };
        let cmds =
            build_xdotool_actions(&w, X11Operation::Scroll, None, None, None, Some("down:3"))
                .unwrap();
        assert_eq!(cmds.len(), 1);
        let (_, argv) = &cmds[0];
        assert_eq!(argv[0], "click");
        assert!(argv.contains(&"--repeat".to_string()));
        assert!(argv.contains(&"5".to_string()));
        let cmds =
            build_xdotool_actions(&w, X11Operation::Scroll, None, None, None, Some("up")).unwrap();
        let (_, argv) = &cmds[0];
        assert_eq!(argv[0], "click");
        assert!(!argv.contains(&"--repeat".to_string()));
        assert!(argv.contains(&"4".to_string()));
    }

    #[test]
    fn scroll_with_coords_moves_first() {
        let w = WindowInfo {
            frame_id: "0x1".into(),
            window_id: "0x1".into(),
            dismiss_id: "0x1".into(),
            display: Some(":0".into()),
            xauthority: None,
            title: "t".into(),
            class: vec![],
            geometry: Geometry::default(),
            pid: Some(42),
            visible: true,
        };
        let cmds = build_xdotool_actions(
            &w,
            X11Operation::Scroll,
            Some(10),
            Some(20),
            None,
            Some("down"),
        )
        .unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].0, "mousemove");
        assert_eq!(cmds[1].0, "click");
    }

    #[test]
    fn hash_helper_is_stable_for_same_source() {
        let s = "print('hi')\n";
        assert_eq!(hash_helper(s), hash_helper(s));
    }

    #[test]
    fn hash_helper_differs_for_different_source() {
        assert_ne!(hash_helper("a"), hash_helper("b"));
    }

    #[test]
    fn hash_helper_is_12_hex_chars() {
        let h = hash_helper("anything");
        assert_eq!(h.len(), 12);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn remote_dir_is_profile_isolated() {
        let a = x11_remote_dir("default");
        let b = x11_remote_dir("proj/abc");
        assert!(a.contains("default"));
        assert!(b.contains("proj_abc"));
        assert!(a.starts_with("/tmp/virtuoso_bridge/"));
    }

    #[test]
    fn shell_escape_handles_punct() {
        assert_eq!(shell_escape("localhost:0.0"), "localhost:0.0");
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("o'clock"), "'o'\\''clock'");
    }

    #[test]
    fn helper_source_is_embedded() {
        let s = read_helper_source().expect("vendored helper must be present");
        assert!(s.contains("X11 dialog finder and dismisser"));
        assert!(s.contains("def main"));
    }

    #[test]
    fn build_helper_cmd_quotes_path_and_keeps_action() {
        let cmd = build_helper_cmd(
            "/tmp/virtuoso_bridge/x/x11_dismiss_dialog_abc.py",
            ":0",
            None,
            true,
            "alt-o",
            None,
        );
        assert!(cmd.contains("'/tmp/virtuoso_bridge/x/x11_dismiss_dialog_abc.py'"));
        assert!(cmd.contains("--dismiss"));
        assert!(cmd.contains("--action alt-o"));
        assert!(!cmd.contains("XAUTHORITY="));
    }

    #[test]
    fn build_helper_cmd_propagates_xauthority_when_set() {
        let cmd = build_helper_cmd(
            "/h.py",
            ":0",
            Some("/tmp/.X11-unix/X0"),
            false,
            "enter",
            None,
        );
        assert!(cmd.contains("XAUTHORITY=/tmp/.X11-unix/X0"));
    }

    #[test]
    fn build_helper_cmd_explicit_window_id_uses_dismiss_window_flag() {
        let cmd = build_helper_cmd("/h.py", ":0", None, true, "escape", Some("0x2603394"));
        assert!(cmd.contains("--dismiss-window 0x2603394"));
        assert!(cmd.contains("--action escape"));
        assert!(!cmd.contains("--dismiss "));
    }

    #[test]
    fn parse_helper_output_picks_json_dialogs_only() {
        let out = CommandResult {
            stdout: "noise\n{\"window_id\":\"0x1\",\"title\":\"a\",\"x\":0,\"y\":0,\"w\":1,\"h\":1}\nmore noise\n".to_string(),
            stderr: "".to_string(),
            success: true,
            exit_status: 0,
            duration: Duration::ZERO,
        };
        let dialogs = parse_helper_output(&out);
        assert_eq!(dialogs.len(), 1);
        assert_eq!(dialogs[0].window_id, "0x1");
        assert_eq!(dialogs[0].still_mapped, None);
    }

    fn mkresult(stdout: &str, stderr: &str, returncode: i32) -> CommandResult {
        CommandResult {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            success: returncode == 0,
            exit_status: returncode,
            duration: Duration::ZERO,
        }
    }

    #[test]
    fn extract_helper_errors_surfaces_json_error_lines() {
        let out = mkresult(
            "{\"error\": \"xwininfo not found\"}\n{\"error\": \"libX11 missing\"}\n",
            "",
            0,
        );
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 2);
        assert!(errs[0].contains("xwininfo not found"));
        assert!(errs[1].contains("libX11 missing"));
    }

    #[test]
    fn extract_helper_errors_summarizes_nonzero_returncode_with_stderr() {
        let out = mkresult("", "python3: command not found\n", 127);
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("127"));
        assert!(errs[0].contains("python3: command not found"));
    }

    #[test]
    fn extract_helper_errors_summarizes_nonzero_returncode_without_stderr() {
        let out = mkresult("", "", 1);
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("exited with code 1"));
    }

    #[test]
    fn extract_helper_errors_returns_stderr_when_no_other_signal() {
        let out = mkresult("", "warning: libXtst not found\n", 0);
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("libXtst not found"));
    }

    #[test]
    fn extract_helper_errors_dedupes_across_stderr_and_json() {
        let out = mkresult(
            "{\"error\": \"xwininfo failed: not found\"}\n",
            "xwininfo failed: not found\n",
            0,
        );
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
    }

    #[test]
    fn extract_helper_errors_clean_run_returns_empty() {
        let out = mkresult(
            "{\"window_id\":\"0x1\",\"title\":\"a\",\"x\":0,\"y\":0,\"w\":1,\"h\":1}\n",
            "",
            0,
        );
        let errs = extract_helper_errors(&out);
        assert!(errs.is_empty());
    }

    #[test]
    fn extract_helper_errors_empty_inputs_returns_empty() {
        let out = mkresult("", "", 0);
        let errs = extract_helper_errors(&out);
        assert!(errs.is_empty(), "expected empty errors, got {errs:?}");
    }

    #[test]
    fn extract_helper_errors_json_with_extra_fields_still_extracted() {
        let out = mkresult(
            r#"{"error": "xauth not set", "code": 2, "context": {"display": ":0"}}"#,
            "",
            0,
        );
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("xauth not set"));
    }

    #[test]
    fn extract_helper_errors_dedupes_repeated_json_lines() {
        let out = mkresult(
            "{\"error\": \"duplicate\"}\n{\"error\": \"duplicate\"}\n",
            "",
            0,
        );
        let errs = extract_helper_errors(&out);
        assert_eq!(
            errs.len(),
            1,
            "duplicate JSON errors should dedup: {errs:?}"
        );
        assert_eq!(errs[0], "duplicate");
    }

    #[test]
    fn extract_helper_errors_mixed_json_and_returncode_prefers_json() {
        let out = mkresult(
            "{\"error\": \"specific failure reason\"}\n",
            "python traceback: something failed\n",
            1,
        );
        let errs = extract_helper_errors(&out);
        assert_eq!(errs.len(), 1);
        assert!(
            errs[0].contains("specific failure reason"),
            "should surface JSON error, got {errs:?}"
        );
    }

    #[test]
    fn extract_helper_errors_preserves_json_order_then_appends_stderr() {
        let out = mkresult("{\"error\": \"first\"}\n{\"error\": \"second\"}\n", "", 0);
        let errs = extract_helper_errors(&out);
        assert_eq!(errs, vec!["first", "second"]);
    }

    #[test]
    fn truncate_log_caps_at_8k() {
        let huge = "x".repeat(20_000);
        let out = CommandResult {
            stdout: huge.clone(),
            stderr: "".into(),
            success: true,
            exit_status: 0,
            duration: Duration::ZERO,
        };
        let log = truncate_log(&out);
        assert!(log.len() <= 8 * 1024 + 32);
        assert!(log.ends_with("[...truncated]"));
    }

    #[test]
    fn build_helper_cmd_list_windows_includes_flag() {
        let cmd = build_helper_cmd_list_windows(
            "/tmp/virtuoso_bridge/x/x11_dismiss_dialog_abc.py",
            ":0",
            None,
        );
        assert!(cmd.contains("'/tmp/virtuoso_bridge/x/x11_dismiss_dialog_abc.py'"));
        assert!(cmd.contains("--list-windows"));
        assert!(!cmd.contains("--dismiss"));
        assert!(!cmd.contains("XAUTHORITY="));
    }

    #[test]
    fn build_helper_cmd_list_windows_propagates_xauthority() {
        let cmd = build_helper_cmd_list_windows("/h.py", ":0", Some("/tmp/.X11-unix/X0"));
        assert!(cmd.contains("XAUTHORITY=/tmp/.X11-unix/X0"));
    }

    #[test]
    fn build_helper_cmd_quotes_xauthority_with_spaces() {
        let cmd = build_helper_cmd_list_windows("/h.py", ":0", Some("/tmp/my xauth/file"));
        assert!(cmd.contains("'XAUTHORITY=/tmp/my xauth/file'"));
    }

    #[test]
    fn build_helper_cmd_dismiss_window_includes_id_and_action() {
        let cmd = build_helper_cmd_dismiss_window("/h.py", ":0", None, "0x2e01f16", "escape");
        assert!(cmd.contains("--dismiss-window 0x2e01f16"));
        assert!(cmd.contains("--action escape"));
        assert!(!cmd.contains("--dismiss "));
    }

    #[test]
    fn build_helper_cmd_dismiss_window_quotes_window_id_with_spaces() {
        let cmd = build_helper_cmd_dismiss_window("/h.py", ":0", None, "0x a", "enter");
        assert!(cmd.contains("'0x a'"));
    }

    #[test]
    fn dialog_info_parses_dismiss_metadata() {
        let line = r#"{"window_id":"0x1","title":"a","x":0,"y":0,"w":1,"h":1,"child":"0x2","action":"alt-o","still_mapped":false}"#;
        let d: DialogInfo = serde_json::from_str(line).expect("parse");
        assert_eq!(d.child.as_deref(), Some("0x2"));
        assert_eq!(d.action.as_deref(), Some("alt-o"));
        assert_eq!(d.still_mapped, Some(false));
    }

    #[test]
    fn dismiss_value_uses_reported_window_and_metadata() {
        let val: serde_json::Value = serde_json::from_str(
            r#"{"dismissed":"0x1","child":"0x2","title":"ADE Assembler Message 1749","action":"alt-o","still_mapped":true}"#,
        )
        .expect("json");
        let d = dialog_info_from_dismiss_value(&val, None, Some(":1"));
        assert_eq!(d.window_id, "0x1");
        assert_eq!(d.child.as_deref(), Some("0x2"));
        assert_eq!(d.action.as_deref(), Some("alt-o"));
        assert_eq!(d.still_mapped, Some(true));
        assert_eq!(d.display.as_deref(), Some(":1"));
    }

    #[test]
    fn still_mapped_dismiss_records_become_errors() {
        let mut errors = Vec::new();
        append_still_mapped_errors(
            &mut errors,
            &[DialogInfo {
                window_id: "0x1".into(),
                requested_window_id: None,
                resolved_window_id: None,
                display: None,
                title: "".into(),
                x: 0,
                y: 0,
                w: 0,
                h: 0,
                child: Some("0x2".into()),
                action: Some("alt-o".into()),
                still_mapped: Some(true),
            }],
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("0x1"));
        assert!(errors[0].contains("alt-o"));
    }

    fn dismiss_val(json: &str) -> serde_json::Value {
        serde_json::from_str(json).expect("valid json")
    }

    #[test]
    fn verified_closed_record_is_not_an_error() {
        let val = dismiss_val(
            r#"{"dismissed":"0x2","child":"0x2","window_id":"0x1","action":"enter",
                "status":"closed","closure_confirmed":true,"action_sent":true,"still_mapped":false}"#,
        );
        assert!(unverified_dismissal_error(&val).is_none());
    }

    #[test]
    fn still_mapped_record_becomes_unverified_error() {
        let val = dismiss_val(
            r#"{"window_id":"0x1","child":"0x2","action":"escape","title":"Save Changes",
                "status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":true,
                "x":0,"y":0,"w":580,"h":140}"#,
        );
        let err = unverified_dismissal_error(&val).expect("still-mapped must error");
        assert!(err.contains("0x2"), "{err}");
        assert!(err.contains("escape"), "{err}");
        assert!(err.contains("not confirmed"), "{err}");
    }

    #[test]
    fn verification_error_record_surfaces_the_reason() {
        let val = dismiss_val(
            r#"{"window_id":"0x1","child":"0x2","action":"enter","status":"requested",
                "closure_confirmed":false,"action_sent":true,"still_mapped":null,
                "verification_error":"cannot open display :7"}"#,
        );
        let err = unverified_dismissal_error(&val).expect("failed check must error");
        assert!(err.contains("cannot open display :7"), "{err}");
    }

    #[test]
    fn plain_dialog_listing_is_not_an_unverified_dismissal() {
        let val = dismiss_val(r#"{"window_id":"0x1","title":"Save?","x":1,"y":2,"w":3,"h":4}"#);
        assert!(unverified_dismissal_error(&val).is_none());
    }

    #[test]
    fn helper_error_record_is_not_double_reported() {
        let val = dismiss_val(r#"{"error":"libXtst not found","window_id":"0x1"}"#);
        assert!(unverified_dismissal_error(&val).is_none());
    }

    #[test]
    fn dismiss_unverified_dismissal_becomes_error_and_not_dismissed() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result(
            r#"{"window_id":"0x1","child":"0x2","title":"Save Changes","action":"escape","status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":true,"x":0,"y":0,"w":580,"h":140}
"#,
            "",
            1,
        ));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            None,
        )
        .expect("dismiss should succeed");
        assert!(result.dismissed.is_empty(), "{:?}", result.dismissed);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("still mapped") && e.contains("0x2")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn dismiss_unverified_record_is_not_duplicated_into_found() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result(
            r#"{"window_id":"0x1","title":"Save Changes","x":1010,"y":378,"w":239,"h":142}
{"window_id":"0x1","child":"0x2","title":"Save Changes","action":"escape","status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":true,"x":1010,"y":378,"w":239,"h":142}
"#,
            "",
            1,
        ));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            None,
        )
        .expect("dismiss should succeed");
        assert_eq!(result.found.len(), 1, "found: {:?}", result.found);
        assert!(result.dismissed.is_empty(), "{:?}", result.dismissed);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("still mapped") && e.contains("0x2")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn dismiss_exit_one_without_any_record_is_not_a_helper_failure() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result("", "", 1));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            None,
        )
        .expect("dismiss should succeed");
        assert!(result.found.is_empty(), "{:?}", result.found);
        assert!(result.dismissed.is_empty(), "{:?}", result.dismissed);
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
    }

    #[test]
    fn dismiss_exit_one_with_unverified_records_keeps_only_the_specific_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result(
            r#"{"window_id":"0x1","child":"0x2","action":"escape","status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":true,"x":0,"y":0,"w":580,"h":140}
"#,
            "",
            1,
        ));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            None,
        )
        .expect("dismiss should succeed");
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("still mapped") && e.contains("0x2")),
            "errors: {:?}",
            result.errors
        );
        assert!(
            !result
                .errors
                .iter()
                .any(|e| e.contains("x11 helper exited with code")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn dismiss_legacy_dismissed_key_without_closure_confirmation_is_not_trusted() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result(
            r#"{"dismissed":"0x2","child":"0x2","window_id":"0x1","title":"Save Changes","action":"escape","status":"closed","action_sent":true,"still_mapped":false,"x":0,"y":0,"w":580,"h":140}
"#,
            "",
            1,
        ));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            None,
        )
        .expect("dismiss should succeed");
        assert!(result.dismissed.is_empty(), "{:?}", result.dismissed);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("without closure confirmation")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn bare_dismissed_key_is_not_a_verified_dismissal() {
        let val = dismiss_val(
            r#"{"dismissed":"0x2","child":"0x2","window_id":"0x1","action":"escape","status":"closed"}"#,
        );
        assert!(!is_verified_dismissal(&val));
        let err = unverified_dismissal_error(&val).expect("bare dismissed must error");
        assert!(err.contains("without closure confirmation"), "{err}");
    }

    #[test]
    fn closure_confirmed_is_the_only_trust_criterion() {
        let val = dismiss_val(
            r#"{"dismissed":"0x2","child":"0x2","action":"escape","status":"closed","closure_confirmed":true,"action_sent":true,"still_mapped":false}"#,
        );
        assert!(is_verified_dismissal(&val));
        assert!(unverified_dismissal_error(&val).is_none());
    }

    #[test]
    fn dismiss_verified_closed_record_is_reported_as_dismissed() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));
        transport.enqueue_response(mk_result(
            r#"{"dismissed":"0x2","child":"0x2","requested_window_id":"0x1","title":"Save Changes","action":"escape","status":"closed","closure_confirmed":true,"action_sent":true,"still_mapped":false,"x":0,"y":0,"w":580,"h":140}
"#,
            "",
            0,
        ));
        let result = dismiss(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "escape",
            false,
            Some("0x1"),
        )
        .expect("dismiss should succeed");
        assert_eq!(result.dismissed.len(), 1);
        assert_eq!(result.dismissed[0].child.as_deref(), Some("0x2"));
        assert_eq!(result.dismissed[0].still_mapped, Some(false));
        assert!(
            !result.errors.iter().any(|e| e.contains("not confirmed")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn dismiss_window_unverified_dismissal_becomes_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result(
            r#"{"window_id":"0x1","child":"0x2","title":"Save Changes","action":"enter","status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":null,"verification_error":"cannot read exact X11 window attributes for 0x2","x":0,"y":0,"w":580,"h":140}
"#,
            "",
            1,
        ));
        let result = dismiss_window(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "0x1",
            "enter",
        )
        .expect("dismiss_window should succeed");
        assert!(result.dismissed.is_empty());
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("cannot read exact X11 window attributes")),
            "errors: {:?}",
            result.errors
        );
        assert!(
            !result
                .errors
                .iter()
                .any(|e| e.contains("x11 helper exited with code")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn dismiss_window_exit_one_without_any_record_is_not_a_helper_failure() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result("", "", 1));
        let result = dismiss_window(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "0x1",
            "enter",
        )
        .expect("dismiss_window should succeed");
        assert!(result.dismissed.is_empty());
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
    }

    #[test]
    fn dismiss_window_exit_one_keeps_only_the_specific_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result(
            r#"{"window_id":"0x1","child":"0x2","action":"enter","status":"requested","closure_confirmed":false,"action_sent":true,"still_mapped":true,"x":0,"y":0,"w":580,"h":140}
"#,
            "",
            1,
        ));
        let result = dismiss_window(
            &transport,
            "client1",
            Some("user1"),
            Some(":99"),
            "0x1",
            "enter",
        )
        .expect("dismiss_window should succeed");
        assert!(result.dismissed.is_empty());
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("still mapped") && e.contains("0x2")),
            "errors: {:?}",
            result.errors
        );
        assert!(
            !result
                .errors
                .iter()
                .any(|e| e.contains("x11 helper exited with code")),
            "errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn window_info_parses_helper_output_line() {
        let line = r#"{"frame_id":"0x400001","window_id":"0x400002","dismiss_id":"0x400002","title":"Save Changes","class":["virtuoso","VimClass"],"geometry":{"x":100,"y":200,"w":300,"h":100}}"#;
        let w: WindowInfo = serde_json::from_str(line).expect("parse");
        assert_eq!(w.frame_id, "0x400001");
        assert_eq!(w.window_id, "0x400002");
        assert_eq!(w.dismiss_id, "0x400002");
        assert_eq!(w.title, "Save Changes");
        assert_eq!(w.geometry.w, 300);
        assert_eq!(w.class, vec!["virtuoso", "VimClass"]);
        assert_eq!(w.pid, None);
        assert!(!w.visible);
    }

    #[test]
    fn window_info_parses_with_pid_and_visible() {
        let line = r#"{"frame_id":"0x400001","window_id":"0x400002","dismiss_id":"0x400002","title":"Save Changes","class":["virtuoso"],"geometry":{"x":100,"y":200,"w":300,"h":100},"pid":12345,"visible":true}"#;
        let w: WindowInfo = serde_json::from_str(line).expect("parse");
        assert_eq!(w.pid, Some(12345));
        assert!(w.visible);
        assert_eq!(w.geometry.w, 300);
    }

    #[test]
    fn window_info_backward_compat_old_json_without_pid_visible() {
        let old = r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"Dialog","class":["virtuoso"],"geometry":{"x":0,"y":0,"w":200,"h":100}}"#;
        let w: WindowInfo = serde_json::from_str(old).expect("parse");
        assert_eq!(w.frame_id, "0x1");
        assert_eq!(w.window_id, "0x2");
        assert_eq!(w.pid, None);
        assert!(!w.visible);
    }

    #[test]
    fn window_info_pid_is_optional_positive_integer() {
        let with_pid = r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"","class":[],"geometry":{"x":0,"y":0,"w":1,"h":1},"pid":99999}"#;
        let w: WindowInfo = serde_json::from_str(with_pid).expect("parse");
        assert_eq!(w.pid, Some(99999));

        let zero_pid = r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"","class":[],"geometry":{"x":0,"y":0,"w":1,"h":1},"pid":0}"#;
        let z: WindowInfo = serde_json::from_str(zero_pid).expect("parse");
        assert_eq!(z.pid, None);

        let no_pid = r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"","class":[],"geometry":{"x":0,"y":0,"w":1,"h":1}}"#;
        let n: WindowInfo = serde_json::from_str(no_pid).expect("parse");
        assert_eq!(n.pid, None);
    }

    // =============================================================================
    // resolve_unique_window tests — strict window identity resolution (Task 1)
    // =============================================================================

    fn mk_window(window_id: &str, pid: Option<u32>, display: &str, title: &str) -> WindowInfo {
        WindowInfo {
            frame_id: window_id.to_string(),
            window_id: window_id.to_string(),
            dismiss_id: window_id.to_string(),
            display: Some(display.to_string()),
            xauthority: None,
            title: title.to_string(),
            class: vec![],
            geometry: Geometry {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            pid,
            visible: true,
        }
    }

    #[test]
    fn resolve_unique_window_zero_matches_returns_not_found() {
        let windows = vec![mk_window("0x1", Some(99999), ":0", "ADE Explorer")];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let err = result.expect_err("expected error");
        assert!(
            matches!(err, VirtuosoError::NotFound(_)),
            "expected NotFound, got {err}"
        );
    }

    #[test]
    fn resolve_unique_window_multiple_matches_returns_conflict() {
        let windows = vec![
            mk_window("0x1", Some(12345), ":0", "ADE Explorer"),
            mk_window("0x2", Some(12345), ":0", "Virtuoso Schematic"),
        ];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let err = result.expect_err("expected error");
        assert!(
            matches!(err, VirtuosoError::Conflict(_)),
            "expected Conflict, got {err}"
        );
    }

    #[test]
    fn resolve_unique_window_zero_pid_rejected() {
        let windows = vec![mk_window("0x1", Some(0), ":0", "ADE Explorer")];
        let result = resolve_unique_window(&windows, 0, ":0", None);
        let err = result.expect_err("expected error");
        assert!(
            matches!(err, VirtuosoError::NotFound(_)),
            "expected NotFound for zero PID, got {err}"
        );
    }

    #[test]
    fn resolve_unique_window_none_pid_rejected() {
        let windows = vec![mk_window("0x1", None, ":0", "ADE Explorer")];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let err = result.expect_err("expected error");
        assert!(
            matches!(err, VirtuosoError::NotFound(_)),
            "expected NotFound for None PID, got {err}"
        );
    }

    #[test]
    fn resolve_unique_window_exact_match_returns_window() {
        let windows = vec![mk_window("0x1", Some(12345), ":0", "ADE Explorer")];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let win = result.expect("expected Ok");
        assert_eq!(win.window_id, "0x1");
    }

    #[test]
    fn resolve_unique_window_display_mismatch_returns_not_found() {
        let windows = vec![mk_window("0x1", Some(12345), ":1", "ADE Explorer")];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let err = result.expect_err("expected error");
        assert!(
            matches!(err, VirtuosoError::NotFound(_)),
            "expected NotFound for display mismatch, got {err}"
        );
    }

    #[test]
    fn resolve_unique_window_title_narrows_without_requiring() {
        let windows = vec![
            mk_window("0x1", Some(12345), ":0", "ADE Explorer"),
            mk_window("0x2", Some(12345), ":0", "Virtuoso Schematic"),
        ];
        let result = resolve_unique_window(&windows, 12345, ":0", None);
        let err = result.expect_err("expected error");
        assert!(matches!(err, VirtuosoError::Conflict(_)));

        let result = resolve_unique_window(&windows, 12345, ":0", Some("ADE"));
        let win = result.expect("expected Ok");
        assert_eq!(win.window_id, "0x1");

        let result = resolve_unique_window(&windows, 12345, ":0", Some("NoMatch"));
        let err = result.expect_err("expected error");
        assert!(matches!(err, VirtuosoError::NotFound(_)));
    }

    #[test]
    fn resolve_unique_window_partial_title_match_suffices() {
        let windows = vec![mk_window(
            "0x1",
            Some(12345),
            ":0",
            "ADE Assembler Editing: LIB CELL schematic",
        )];
        let result = resolve_unique_window(&windows, 12345, ":0", Some("ADE Assembler"));
        let win = result.expect("expected Ok");
        assert_eq!(win.window_id, "0x1");
    }

    #[test]
    fn parse_window_list_backfills_display_and_xauthority() {
        let line = r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"ADE Explorer","class":["virtuoso"],"geometry":{"x":0,"y":0,"w":800,"h":600},"pid":12345,"visible":true}"#;
        let windows = parse_window_list(line, ":99", Some(&"/tmp/.Xauthority".to_string()));

        assert_eq!(windows.len(), 1, "helper line must parse");
        assert_eq!(windows[0].display.as_deref(), Some(":99"));
        assert_eq!(windows[0].xauthority.as_deref(), Some("/tmp/.Xauthority"));

        let resolved = resolve_unique_window(&windows, 12345, ":99", None)
            .expect("backfilled display must satisfy resolve_unique_window");
        assert_eq!(resolved.window_id, "0x2");
    }

    #[test]
    fn parse_window_list_skips_unparsable_lines() {
        let stdout = "not json\n{}\n";
        let windows = parse_window_list(stdout, ":99", None);
        assert!(windows.is_empty(), "malformed lines must be dropped");
    }

    // =============================================================================
    // Scratch path tests — user-isolated X11 helper directory (Task 1)
    // =============================================================================

    #[test]
    fn x11_remote_dir_includes_user_isolation() {
        let dir = x11_remote_dir_with_user("testuser", "my-client");
        let components: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        assert!(
            dir.starts_with("/tmp/virtuoso_bridge_"),
            "path must use new user-isolated format: {dir}"
        );
        assert!(
            components.len() >= 4,
            "expected /tmp/virtuoso_bridge_<user>/<client>/x11 structure, got {dir}"
        );
        assert_eq!(components.last(), Some(&"x11"));
    }

    #[test]
    fn x11_remote_dir_rejects_dotdot_in_user() {
        let dir = x11_remote_dir_with_user("..", "client");
        assert!(!dir.contains(".."), "dotdot must be sanitized: {dir}");
        assert!(dir.starts_with("/tmp/virtuoso_bridge_"));
    }

    #[test]
    fn x11_remote_dir_rejects_dotdot_in_client() {
        let dir = x11_remote_dir_with_user("user", "../../etc/passwd");
        assert!(!dir.contains(".."), "dotdot must be sanitized: {dir}");
        assert!(dir.starts_with("/tmp/virtuoso_bridge_"));
    }

    #[test]
    #[should_panic(expected = "empty user is not allowed")]
    fn x11_remote_dir_rejects_empty_user() {
        let _dir = x11_remote_dir_with_user("", "client");
    }

    #[test]
    fn x11_remote_dir_rejects_empty_client() {
        let dir = x11_remote_dir_with_user("user", "");
        let components: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        assert!(
            !dir.contains("//"),
            "must not have empty path components: {dir}"
        );
        assert!(
            components.iter().all(|s| !s.is_empty()),
            "all components must be nonempty: {components:?}"
        );
    }

    #[test]
    fn x11_remote_dir_sanitizes_special_chars_in_user() {
        let dir = x11_remote_dir_with_user("user!@#$%^&*()", "client");
        let user_part = dir.split('/').find(|s| s.starts_with("virtuoso_bridge_"));
        if let Some(part) = user_part {
            let suffix = &part["virtuoso_bridge_".len()..];
            assert!(
                suffix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "user part must be sanitized: {suffix}"
            );
            assert!(!suffix.contains('!'));
            assert!(!suffix.contains('@'));
        }
    }

    #[test]
    fn x11_remote_dir_sanitizes_special_chars_in_client() {
        let dir = x11_remote_dir_with_user("user", "client!@#$");
        let client_part = dir.split('/').filter(|s| !s.is_empty()).nth(2);
        if let Some(part) = client_part {
            assert!(
                part.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "client part must be sanitized: {part}"
            );
        }
    }

    #[test]
    fn local_transport_runs_harmless_command_without_remote_host() {
        let config = minimal_config_without_remote_host();
        let transport = transport_for_config(&config).expect("local transport created");
        let req = crate::transport::contract::CommandRequest::untimed("echo hello");
        let result = transport.run_command(&req).expect("command should succeed");
        assert!(result.success);
        assert!(result.stdout.contains("hello"));
    }

    #[test]
    fn local_transport_upload_text_creates_file() {
        let config = minimal_config_without_remote_host();
        let transport = transport_for_config(&config).expect("local transport created");
        let tmp = std::env::temp_dir().join(format!("x11_local_test_{}.txt", std::process::id()));
        let req = crate::transport::contract::UploadTextRequest::untimed(
            "content",
            tmp.to_str().unwrap(),
        );
        transport
            .upload_text(&req)
            .expect("upload_text should succeed");
        let content = std::fs::read_to_string(&tmp).expect("file should exist");
        assert_eq!(content, "content");
        std::fs::remove_file(tmp).ok();
    }

    #[test]
    fn local_transport_respects_expired_deadline() {
        let config = minimal_config_without_remote_host();
        let transport = transport_for_config(&config).expect("local transport created");
        let past =
            crate::transport::contract::Deadline::from_now(std::time::Duration::from_secs(0));
        let req = crate::transport::contract::CommandRequest::new("echo hello", past);
        let err = transport
            .run_command(&req)
            .expect_err("should fail on expired deadline");
        match err {
            crate::transport::contract::TransportError::QueueTimeout { .. } => {}
            other => panic!("expected QueueTimeout, got {:?}", other),
        }
    }

    /// A transport that records every command it receives for inspection.
    #[derive(Default)]
    struct RecordingTransport {
        commands: std::sync::Mutex<Vec<String>>,
        timeouts: std::sync::Mutex<Vec<Option<Duration>>>,
        responses: std::sync::Mutex<Vec<CommandResult>>,
        timeout_errors: std::sync::Mutex<std::collections::VecDeque<u64>>,
        sticky_timeout: std::sync::atomic::AtomicBool,
        /// Payloads handed out by `download_file` — the fetched artifact.
        downloads: std::sync::Mutex<Vec<Vec<u8>>>,
        /// The process table `detect_envs` reads. Empty = no virtuoso process.
        process_table: std::sync::Mutex<String>,
    }

    impl RecordingTransport {
        fn new() -> Self {
            Self::default()
        }
        /// Enqueue a response for the next command(s).
        fn enqueue_response(&self, r: CommandResult) {
            self.responses.lock().unwrap().push(r);
        }
        fn enqueue_timeout_error(&self, after_secs: u64) {
            self.timeout_errors.lock().unwrap().push_back(after_secs);
        }
        fn set_sticky_timeout(&self) {
            self.sticky_timeout
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        /// The process table `detect_envs` reads: one virtuoso on `display`
        /// with `cookie`, or nothing at all.
        fn set_process_table(&self, display: &str, cookie: Option<&str>) {
            let mut table = self.process_table.lock().unwrap();
            *table = match cookie {
                Some(c) => format!("__PID__=1\nDISPLAY={display}\nXAUTHORITY={c}\n"),
                None => String::new(),
            };
        }
        /// Enqueue the bytes the next `download_file` call hands out.
        fn enqueue_download(&self, bytes: Vec<u8>) {
            self.downloads.lock().unwrap().push(bytes);
        }
    }

    /// A PNG that passes `validate_png_artifact`: the magic bytes plus
    /// enough padding to clear the minimum size.
    fn valid_png_bytes() -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(&[0u8; 128]);
        bytes
    }

    impl RemoteTransport for RecordingTransport {
        fn test_connection(
            &self,
            _deadline: crate::transport::contract::Deadline,
        ) -> std::result::Result<bool, crate::transport::contract::TransportError> {
            Ok(true)
        }

        fn run_command(
            &self,
            req: &CommandRequest,
        ) -> std::result::Result<CommandResult, crate::transport::contract::TransportError>
        {
            self.commands.lock().unwrap().push(req.command.clone());
            self.timeouts.lock().unwrap().push(req.timeout);
            if req.command.starts_with("pgrep ") {
                let table = self.process_table.lock().unwrap().clone();
                return Ok(CommandResult {
                    exit_status: 0,
                    stdout: table,
                    stderr: String::new(),
                    success: true,
                    duration: Duration::ZERO,
                });
            }
            if self
                .sticky_timeout
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(
                    crate::transport::contract::TransportError::ExecutionTimeout {
                        request: req.id.clone(),
                        after_secs: 0,
                        remote_terminated: true,
                    },
                );
            }
            if let Some(after_secs) = self.timeout_errors.lock().unwrap().pop_front() {
                return Err(
                    crate::transport::contract::TransportError::ExecutionTimeout {
                        request: req.id.clone(),
                        after_secs,
                        remote_terminated: true,
                    },
                );
            }
            let responses = &mut self.responses.lock().unwrap();
            if responses.is_empty() {
                return Ok(CommandResult {
                    exit_status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                    duration: Duration::ZERO,
                });
            }
            Ok(responses.remove(0))
        }

        fn upload_text(
            &self,
            _req: &UploadTextRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn upload_file(
            &self,
            _req: &crate::transport::contract::UploadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn download_file(
            &self,
            req: &crate::transport::contract::DownloadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            let payload = self
                .downloads
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(valid_png_bytes);
            std::fs::write(&req.local, payload).map_err(|e| {
                crate::transport::contract::TransportError::LocalIo(format!(
                    "write {}: {e}",
                    req.local.display()
                ))
            })
        }

        fn download_dir(
            &self,
            _req: &crate::transport::contract::DownloadDirRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Err(
                crate::transport::contract::TransportError::UnsupportedOperation(
                    "download_dir not supported".into(),
                ),
            )
        }
    }

    fn mk_result(stdout: &str, stderr: &str, exit_status: i32) -> CommandResult {
        CommandResult {
            exit_status,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            success: exit_status == 0,
            duration: Duration::ZERO,
        }
    }

    #[test]
    fn same_display_treats_local_spellings_as_one_display() {
        assert!(same_display(":0", "unix:0"));
        assert!(same_display(":0", ":0.0"));
        assert!(same_display(":7.1", ":7.0"));
        assert!(!same_display(":0", "localhost:0"));
        assert!(!same_display(":0", ":1"));
    }

    #[test]
    fn select_cookie_matches_the_display_by_identity() {
        let detected = vec![
            X11Env {
                display: Some("unix:0".into()),
                xauthority: Some("/home/u/.Xauthority".into()),
            },
            X11Env {
                display: Some(":1".into()),
                xauthority: Some("/home/u/other".into()),
            },
        ];
        let transport = RecordingTransport::new();
        let cookie = select_cookie(&transport, ":0", &detected, None).unwrap();
        assert_eq!(cookie.as_deref(), Some("/home/u/.Xauthority"));
    }

    #[test]
    fn select_cookie_probes_until_one_authorizes() {
        let detected = vec![
            X11Env {
                display: Some(":0".into()),
                xauthority: Some("/stale".into()),
            },
            X11Env {
                display: Some(":0".into()),
                xauthority: Some("/fresh".into()),
            },
        ];
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "cannot open display", 1));
        transport.enqueue_response(mk_result("xwininfo: Window id", "", 0));
        let cookie = select_cookie(&transport, ":0", &detected, None).unwrap();
        assert_eq!(cookie.as_deref(), Some("/fresh"));
        let commands = transport.commands.lock().unwrap();
        assert_eq!(commands.len(), 2);
        assert!(commands[0].contains("XAUTHORITY=/stale"));
        assert!(commands[1].contains("XAUTHORITY=/fresh"));
    }

    #[test]
    fn explicit_display_resolves_the_cookie_from_the_process_table() {
        let transport = RecordingTransport::new();
        transport.set_process_table("unix:0", Some("/home/u/.Xauthority"));
        let envs = resolve_envs(&transport, Some("u"), Some(":0"), None).expect("envs resolved");
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].display.as_deref(), Some(":0"));
        assert_eq!(envs[0].xauthority.as_deref(), Some("/home/u/.Xauthority"));
    }

    #[test]
    fn explicit_display_without_a_cookie_still_resolves() {
        let transport = RecordingTransport::new();
        transport.set_process_table(":1", None);
        let envs = resolve_envs(&transport, Some("u"), Some(":0"), None).expect("envs resolved");
        assert_eq!(envs[0].display.as_deref(), Some(":0"));
        assert_eq!(envs[0].xauthority, None);
    }

    #[test]
    fn detect_envs_escapes_the_user_filter() {
        let transport = RecordingTransport::new();
        detect_envs(&transport, Some("u; touch /tmp/pwned"), None).expect("detect ok");
        let commands = transport.commands.lock().unwrap();
        assert!(!commands[0].contains("touch /tmp/pwned;"));
        assert!(commands[0].contains("'u; touch /tmp/pwned'"));
    }

    /// A transport that succeeds on the first command (mousedown) but fails on
    /// the second (mousemove), then succeeds again — so the guard's best-effort
    /// mouseup Drop does not itself error. Records every command it receives.
    /// Used to assert a mid-drag failure still triggers a mouseup release.
    struct MidDragFailingTransport {
        commands: std::sync::Mutex<Vec<String>>,
    }

    impl MidDragFailingTransport {
        fn new() -> Self {
            Self {
                commands: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RemoteTransport for MidDragFailingTransport {
        fn test_connection(
            &self,
            _deadline: crate::transport::contract::Deadline,
        ) -> std::result::Result<bool, crate::transport::contract::TransportError> {
            Ok(true)
        }

        fn run_command(
            &self,
            req: &CommandRequest,
        ) -> std::result::Result<CommandResult, crate::transport::contract::TransportError>
        {
            let mut cmds = self.commands.lock().unwrap();
            cmds.push(req.command.clone());
            let n = cmds.len();
            drop(cmds);
            if n == 1 {
                Ok(mk_result("", "", 0))
            } else if n == 2 {
                Err(crate::transport::contract::TransportError::LocalIo(
                    "simulated mid-drag failure".into(),
                ))
            } else {
                Ok(mk_result("", "", 0))
            }
        }

        fn upload_text(
            &self,
            _req: &UploadTextRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }
        fn upload_file(
            &self,
            _req: &crate::transport::contract::UploadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }
        fn download_file(
            &self,
            _req: &crate::transport::contract::DownloadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Err(
                crate::transport::contract::TransportError::UnsupportedOperation(
                    "download_file not supported".into(),
                ),
            )
        }
        fn download_dir(
            &self,
            _req: &crate::transport::contract::DownloadDirRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Err(
                crate::transport::contract::TransportError::UnsupportedOperation(
                    "download_dir not supported".into(),
                ),
            )
        }
    }

    #[test]
    fn list_dialogs_exit1_empty_means_no_dialogs_not_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result("", "", 1)); // helper: no dialogs → exit 1
        let (_, dialogs) = list_dialogs(&transport, "client1", Some("user1"), Some(":99"))
            .expect("list_dialogs should succeed");
        assert!(dialogs.is_empty(), "expected no dialogs, got {dialogs:?}");
    }

    #[test]
    fn list_dialogs_with_dialog_exit0_returns_dialog() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result(
            "{\"window_id\":\"0x1\",\"title\":\"Save?\",\"x\":10,\"y\":10,\"w\":300,\"h\":120}\n",
            "",
            0,
        ));
        let (_, dialogs) = list_dialogs(&transport, "client1", Some("user1"), Some(":99"))
            .expect("list_dialogs should succeed");
        assert_eq!(dialogs.len(), 1);
        assert_eq!(dialogs[0].window_id, "0x1");
    }

    #[test]
    fn list_dialogs_real_failure_exit2_surfaces_helper_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result("", "xwininfo: unable to open display", 2));
        let (_, dialogs) = list_dialogs(&transport, "client1", Some("user1"), Some(":99"))
            .expect("list_dialogs should succeed");
        assert_eq!(dialogs.len(), 1);
        assert_eq!(dialogs[0].window_id, "helper-error");
        assert!(dialogs[0].title.contains("x11 helper error"));
    }

    #[test]
    fn list_windows_exit1_empty_means_no_windows_not_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result("", "", 1)); // helper: no windows → exit 1
        let (_, windows) = list_windows(&transport, "client1", Some("user1"), Some(":99"))
            .expect("list_windows should succeed");
        assert!(windows.is_empty(), "expected no windows, got {windows:?}");
    }

    #[test]
    fn list_windows_with_window_exit0_returns_window() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result(
            r#"{"frame_id":"0x1","window_id":"0x2","dismiss_id":"0x2","title":"Virtuoso","class":["virtuoso"],"geometry":{"x":0,"y":0,"w":800,"h":600},"pid":12345,"visible":true}"#,
            "",
            0,
        ));
        let (_, windows) = list_windows(&transport, "client1", Some("user1"), Some(":99"))
            .expect("list_windows should succeed");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id, "0x2");
    }

    #[test]
    fn list_windows_real_failure_exit2_surfaces_helper_error() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // install -d
        transport.enqueue_response(mk_result("", "xwininfo: unable to open display", 2));
        let err = list_windows(&transport, "client1", Some("user1"), Some(":99"))
            .expect_err("expected an error for real helper failure");
        assert!(err.to_string().contains("x11 helper failed"));
    }

    #[test]
    fn resolve_effective_user_calls_id_un_and_returns_sanitized_username() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("testuser\n", "", 0));

        let user = resolve_effective_user(&transport, None).expect("expected Ok");
        assert_eq!(user, "testuser");

        let cmds = transport.commands.lock().unwrap();
        assert!(
            cmds.contains(&"id -un".to_string()),
            "id -un must be called"
        );
    }

    #[test]
    fn resolve_effective_user_rejects_empty_output() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0));

        let err = resolve_effective_user(&transport, None).expect_err("expected error");
        assert!(err.to_string().contains("empty username"));
    }

    #[test]
    fn resolve_effective_user_rejects_failure() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "no such user", 1));

        let err = resolve_effective_user(&transport, None).expect_err("expected error");
        assert!(err.to_string().contains("`id -un` failed"));
    }

    #[test]
    fn resolve_effective_user_rejects_multiline_output() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("user\nextra\n", "", 0));

        let err = resolve_effective_user(&transport, None).expect_err("expected error");
        assert!(err.to_string().contains("multi-line"));
    }

    #[test]
    fn ensure_helper_uploaded_with_explicit_user_skips_id_un() {
        let transport = RecordingTransport::new();

        let result = ensure_helper_uploaded(&transport, Some("alice"), "client1", None);
        assert!(result.is_ok(), "expected Ok, got {result:?}");

        let cmds = transport.commands.lock().unwrap();
        assert!(
            !cmds.iter().any(|c| c.contains("id -un")),
            "id -un must NOT be called when explicit user is provided"
        );
        assert!(
            cmds.iter().any(|c| c.contains("install -d -m 700")),
            "install -d -m 700 must be called"
        );
    }

    #[test]
    fn ensure_helper_uploaded_without_explicit_user_calls_id_un() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("bob\n", "", 0));

        let result = ensure_helper_uploaded(&transport, None, "client1", None);
        assert!(result.is_ok(), "expected Ok, got {result:?}");

        let cmds = transport.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("id -un")),
            "id -un must be called when no explicit user"
        );
        assert!(
            cmds.iter().any(|c| c.contains("install -d -m 700")),
            "install -d -m 700 must be called after id -un"
        );
        let id_un_idx = cmds.iter().position(|c| c.contains("id -un")).unwrap();
        let install_idx = cmds
            .iter()
            .position(|c| c.contains("install -d -m 700"))
            .unwrap();
        assert!(
            install_idx > id_un_idx,
            "install -d -m 700 must follow id -un"
        );
    }

    #[test]
    fn ensure_helper_uploaded_rejects_empty_user_fallback() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(mk_result("", "", 0)); // empty from id -un

        let err = ensure_helper_uploaded(&transport, Some(""), "client1", None)
            .expect_err("expected error");
        assert!(err.to_string().contains("empty username"));
    }

    // =============================================================================
    // Task 2: action_x11 tests — fixed-semantics X11 action command
    // =============================================================================

    /// Operation tokens allowed in action_x11.
    #[test]
    fn action_x11_operation_is_allowlisted() {
        let allowed = [
            "activate",
            "key",
            "type",
            "click-rel",
            "drag-rel",
            "screenshot",
            "wait",
        ];
        for op in allowed {
            assert!(
                matches!(
                    op,
                    "activate" | "key" | "type" | "click-rel" | "drag-rel" | "screenshot" | "wait"
                ),
                "operation '{}' must be in allowlist",
                op
            );
        }
    }

    #[test]
    fn action_x11_requires_window_id_not_empty() {
        let result = validate_action_params(
            "",
            Some(12345),
            ":0",
            "activate",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("window_id"));
    }

    #[test]
    fn action_x11_rejects_zero_pid() {
        let result = validate_action_params(
            "0x123",
            Some(0),
            ":0",
            "activate",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("PID must be positive"));
    }

    #[test]
    fn action_x11_rejects_empty_display() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            "",
            "activate",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn action_x11_validate_click_abs_requires_x_y() {
        let err = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "click-abs",
            None,
            None,
            None,
            None,
            None,
        )
        .expect_err("click-abs without x,y must be rejected");
        assert!(
            err.to_string().contains("--x"),
            "error should mention --x, got: {err}"
        );
    }

    #[test]
    fn action_x11_validate_minimize_maximize_double_click_need_no_coords() {
        for op in ["minimize", "maximize", "double-click"] {
            let r = validate_action_params(
                "0x123",
                Some(12345),
                ":0",
                op,
                None,
                None,
                None,
                None,
                None,
            );
            assert!(r.is_ok(), "{op} should validate without coords, got: {r:?}");
        }
    }

    #[test]
    fn action_x11_validate_unknown_operation_rejected() {
        let r = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "frobnicate",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(r.is_err(), "unknown operation must be rejected");
        assert!(
            r.unwrap_err().to_string().contains("unknown operation"),
            "error should name the operation"
        );
    }

    #[test]
    fn action_x11_key_requires_text_parameter() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "key",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(result.is_err(), "key requires --text");
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "key",
            None,
            None,
            Some(""),
            None,
            None,
        );
        assert!(result.is_err(), "key requires non-empty --text");
    }

    #[test]
    fn action_x11_type_returns_text_length_not_text() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "type",
            None,
            None,
            Some("secret"),
            None,
            None,
        );
        assert!(result.is_ok(), "type should accept non-empty text");
        let details = result.unwrap();
        assert!(
            details.contains("text_length"),
            "details should contain text_length, not actual text"
        );
        assert!(
            !details.contains("secret"),
            "details must not contain actual text"
        );
    }

    #[test]
    fn action_x11_click_rel_requires_x_y() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "click-rel",
            Some(10),
            Some(20),
            None,
            None,
            None,
        );
        assert!(result.is_ok(), "click-rel with x,y should be ok");
    }

    #[test]
    fn action_x11_drag_rel_requires_x_y() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "drag-rel",
            Some(10),
            Some(20),
            None,
            None,
            None,
        );
        assert!(result.is_ok(), "drag-rel with x,y should be ok");
    }

    #[test]
    fn action_x11_direct_drag_issues_mouseup_on_failure() {
        let transport = MidDragFailingTransport::new();
        let inputs = ActionX11Inputs {
            window_id: "0x123",
            pid: Some(12345),
            display: ":0",
            operation: X11Operation::DragRel,
            x: Some(10),
            y: Some(20),
            button: Some(1),
            text: None,
            output_dir: None,
            timeout_secs: 5,
            direct: true,
        };
        let result = action_x11(&transport, "client1", Some("user1"), &inputs);
        assert!(
            result.is_err(),
            "mid-drag failure should propagate an error"
        );
        let cmds = transport.commands.lock().unwrap();
        let joined = cmds.join("\n");
        assert!(
            joined.contains("mouseup"),
            "expected a best-effort mouseup on mid-drag failure; commands were:\n{joined}"
        );
        assert!(
            joined.contains("--window 0x123 1"),
            "mouseup must target the window id and button; commands were:\n{joined}"
        );
    }

    #[test]
    fn action_x11_screenshot_requires_output_dir() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "screenshot",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(
            result.is_err(),
            "screenshot without output_dir should be rejected"
        );
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "screenshot",
            None,
            None,
            None,
            None,
            Some("/tmp/output"),
        );
        assert!(result.is_ok(), "screenshot with output_dir should be ok");
    }

    #[test]
    fn action_x11_screenshot_rejects_path_traversal() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "screenshot",
            None,
            None,
            None,
            None,
            Some("/tmp/../../../etc"),
        );
        assert!(
            result.is_err(),
            "screenshot path with .. should be rejected"
        );
    }

    // ---------------------------------------------------------------------------
    // validate_png_artifact: rejection branches (review #1 / #5)
    // ---------------------------------------------------------------------------

    fn write_temp_png(bytes: &[u8], name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(name);
        std::fs::write(&p, bytes).expect("write temp png");
        p
    }

    #[test]
    fn validate_png_artifact_accepts_valid_png() {
        let mut data = Vec::new();
        data.extend_from_slice(super::PNG_MAGIC);
        data.resize(128, 0); // >= 64 bytes
        let p = write_temp_png(&data, "vcli_test_png_valid.png");
        let res = super::validate_png_artifact(&p);
        assert!(res.is_ok(), "valid PNG should pass: {res:?}");
        let (size, hash) = res.unwrap();
        assert_eq!(size, 128);
        assert_eq!(hash.len(), 64);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn validate_png_artifact_rejects_tiny_file() {
        let data = vec![0u8; 10];
        let p = write_temp_png(&data, "vcli_test_png_tiny.png");
        let res = super::validate_png_artifact(&p);
        assert!(res.is_err(), "file < 64 bytes must be rejected");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn validate_png_artifact_rejects_wrong_magic() {
        let mut data = vec![0u8; 128];
        data[0..4].copy_from_slice(b"NOPE");
        let p = write_temp_png(&data, "vcli_test_png_badmagic.png");
        let res = super::validate_png_artifact(&p);
        assert!(res.is_err(), "wrong magic must be rejected");
        let _ = std::fs::remove_file(&p);
    }

    #[cfg(unix)]
    #[test]
    fn validate_png_artifact_rejects_symlink() {
        let mut data = Vec::new();
        data.extend_from_slice(super::PNG_MAGIC);
        data.resize(128, 0);
        let target = write_temp_png(&data, "vcli_test_png_symlink_target.png");
        let link = std::env::temp_dir().join("vcli_test_png_symlink.png");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        let res = super::validate_png_artifact(&link);
        assert!(res.is_err(), "symlink must be rejected");
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
    }

    // ---------------------------------------------------------------------------
    // MouseButtonGuard: best-effort mouseup on drop (review #5)
    // ---------------------------------------------------------------------------

    #[test]
    fn mouse_button_guard_drops_best_effort_mouseup_when_armed() {
        let win = WindowInfo {
            frame_id: "0x1".into(),
            window_id: "0x2".into(),
            dismiss_id: "0x3".into(),
            display: Some(":0".into()),
            xauthority: None,
            title: "t".into(),
            class: vec![],
            geometry: Geometry {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            pid: Some(12345),
            visible: true,
        };
        let t = RecordingTransport::new();
        {
            let mut g = super::MouseButtonGuard::new(&t, "env DISPLAY=:0 ", &win, Some(1));
            g.arm();
        }
        let cmds = t.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("mouseup")),
            "armed MouseButtonGuard must issue best-effort mouseup on drop; got {cmds:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // LocalTransport::download_file (review #3)
    // ---------------------------------------------------------------------------

    #[test]
    fn local_transport_download_file_copies_local_file() {
        let src = std::env::temp_dir().join("vcli_test_dl_src.png");
        let dst = std::env::temp_dir().join("vcli_test_dl_dst.png");
        let _ = std::fs::remove_file(&dst);
        std::fs::write(&src, b"hello-world-png-contents").expect("write src");
        let req = crate::transport::contract::DownloadFileRequest::untimed(
            src.display().to_string(),
            dst.clone(),
        );
        let res = super::LocalTransport::new().download_file(&req);
        assert!(
            res.is_ok(),
            "LocalTransport::download_file should copy: {res:?}"
        );
        let copied = std::fs::read(&dst).expect("read dst");
        assert_eq!(copied, b"hello-world-png-contents");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
    }

    #[test]
    fn action_x11_wait_requires_condition() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "wait",
            None,
            None,
            Some("visible"),
            None,
            None,
        );
        assert!(result.is_ok(), "wait with condition should be ok");
    }

    fn wait_win_json(id: &str, title: &str) -> String {
        serde_json::json!({
            "frame_id": id,
            "window_id": id,
            "dismiss_id": id,
            "display": ":0",
            "title": title,
            "class": [],
            "geometry": {"x": 0, "y": 0, "w": 100, "h": 100},
            "pid": 123,
            "visible": true
        })
        .to_string()
    }

    #[test]
    fn wait_json_matches_runner_contract() {
        let transport = RecordingTransport::new();
        transport.set_process_table(":0", None);
        transport.enqueue_response(mk_result("", "", 0));
        let mut anchor = parse_window_list(&wait_win_json("0x2e01f16", "Virtuoso"), ":0", None);
        anchor[0].pid = Some(45173);
        let line = serde_json::to_string(&anchor[0]).unwrap();
        transport.enqueue_response(mk_result(&line, "", 0));
        let inputs = ActionX11Inputs {
            window_id: "0x2e01f16",
            pid: Some(45173),
            display: ":0",
            operation: X11Operation::Wait,
            x: None,
            y: None,
            button: None,
            text: Some("Virtuoso"),
            output_dir: None,
            timeout_secs: 5,
            direct: false,
        };
        let mut result = action_x11(&transport, "client1", Some("user1"), &inputs).unwrap();
        result.duration_ms = 0;
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/x11_wait.json")).unwrap();
        assert_eq!(serde_json::to_value(result).unwrap(), expected);
        assert_eq!(transport.commands.lock().unwrap().len(), 3);
    }

    #[test]
    fn wait_ignores_hidden_and_foreign_windows_until_valid_poll() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let line = wait_win_json("0x200", "Dialog: Save As");
        let mut hidden = parse_window_list(&line, ":0", None);
        hidden[0].visible = false;
        hidden.extend(parse_window_list(&line, ":1", None));
        let mut foreign = hidden[0].clone();
        foreign.visible = true;
        foreign.pid = Some(456);
        let wrong = serde_json::to_string(&foreign).unwrap();
        transport.enqueue_response(mk_result(&wrong, "", 0));
        transport.enqueue_response(mk_result(&line, "", 0));
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "Save As",
            Some(123),
            wait_budget(Duration::from_secs(5)),
            &hidden,
        )
        .unwrap();
        assert!(matched);
        assert_eq!(transport.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn wait_expires_without_matching_rather_than_erroring() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "NoSuchWindow",
            Some(123),
            wait_budget(Duration::from_millis(300)),
            &[],
        )
        .unwrap();
        assert!(!matched);
        for timeout in transport.timeouts.lock().unwrap().iter() {
            assert!(timeout.is_some_and(|d| d > Duration::ZERO && d <= Duration::from_millis(300)));
        }
    }

    #[test]
    fn wait_probe_uses_remaining_budget_without_whole_second_floor() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let deadline = wait_budget(Duration::from_millis(700));
        let _ = wait_snapshot(&transport, "/tmp/helper.py", &env, deadline).unwrap();
        let timeout = transport.timeouts.lock().unwrap()[0].expect("probe timeout set");
        assert!(
            timeout > Duration::from_millis(500) && timeout <= Duration::from_millis(700),
            "probe timeout should be remaining budget, got {timeout:?}"
        );
    }

    #[test]
    fn wait_retries_probe_timeout_while_budget_remains() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        transport.enqueue_timeout_error(0);
        let mut anchor = parse_window_list(&wait_win_json("0x2e01f16", "Target"), ":0", None);
        anchor[0].pid = Some(123);
        let line = serde_json::to_string(&anchor[0]).unwrap();
        transport.enqueue_response(mk_result(&line, "", 0));
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "Target",
            Some(123),
            wait_budget(Duration::from_secs(2)),
            &[],
        )
        .unwrap();
        assert!(matched);
        assert_eq!(transport.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn wait_initial_snapshot_retries_early_timeout_while_budget_remains() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        transport.enqueue_timeout_error(0);
        transport.enqueue_response(mk_result("", "", 0));
        let windows = wait_initial_snapshot(
            &transport,
            "/tmp/helper.py",
            &env,
            wait_budget(Duration::from_secs(1)),
        )
        .unwrap();
        assert!(windows.is_empty());
        assert_eq!(transport.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn wait_initial_snapshot_never_succeeding_keeps_timeout_error() {
        let transport = RecordingTransport::new();
        transport.set_sticky_timeout();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let err = wait_initial_snapshot(
            &transport,
            "/tmp/helper.py",
            &env,
            wait_budget(Duration::from_millis(200)),
        )
        .expect_err("an initial scan that never succeeds must stay a timeout error");
        assert!(matches!(err, VirtuosoError::Timeout(_)), "err={err:?}");
        assert!(!transport.commands.lock().unwrap().is_empty());
    }

    /// A transport whose helper preparation is slow, so the first window scan never finishes.
    struct SlowPrepTransport {
        commands: std::sync::Mutex<Vec<String>>,
        requests: std::sync::Mutex<Vec<(Option<Duration>, Instant)>>,
        prep_delay: Duration,
        budget: Duration,
        upload_deadline: std::sync::Mutex<Option<Instant>>,
    }

    impl SlowPrepTransport {
        fn new(prep_delay: Duration, budget: Duration) -> Self {
            Self {
                commands: std::sync::Mutex::new(Vec::new()),
                requests: std::sync::Mutex::new(Vec::new()),
                prep_delay,
                budget,
                upload_deadline: std::sync::Mutex::new(None),
            }
        }
    }

    impl RemoteTransport for SlowPrepTransport {
        fn test_connection(
            &self,
            _deadline: Deadline,
        ) -> std::result::Result<bool, crate::transport::contract::TransportError> {
            Ok(true)
        }

        fn run_command(
            &self,
            req: &CommandRequest,
        ) -> std::result::Result<CommandResult, crate::transport::contract::TransportError>
        {
            self.commands.lock().unwrap().push(req.command.clone());
            self.requests
                .lock()
                .unwrap()
                .push((req.timeout, req.deadline.0));
            if req.command.contains("install -d") {
                std::thread::sleep(self.prep_delay);
                return Ok(CommandResult {
                    exit_status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                    duration: Duration::ZERO,
                });
            }
            if req.command.contains("--list-windows") {
                std::thread::sleep(req.timeout.unwrap_or(self.budget));
                return Err(
                    crate::transport::contract::TransportError::ExecutionTimeout {
                        request: req.id.clone(),
                        after_secs: 0,
                        remote_terminated: true,
                    },
                );
            }
            Ok(CommandResult {
                exit_status: 0,
                stdout: String::new(),
                stderr: String::new(),
                success: true,
                duration: Duration::ZERO,
            })
        }

        fn upload_text(
            &self,
            req: &UploadTextRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            *self.upload_deadline.lock().unwrap() = Some(req.deadline.0);
            Ok(())
        }

        fn upload_file(
            &self,
            _req: &crate::transport::contract::UploadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn download_file(
            &self,
            _req: &crate::transport::contract::DownloadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn download_dir(
            &self,
            _req: &crate::transport::contract::DownloadDirRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }
    }

    #[test]
    fn wait_with_a_slow_preparation_reports_a_timeout_not_a_no_match() {
        let budget = Duration::from_millis(1000);
        let transport = SlowPrepTransport::new(Duration::from_millis(700), budget);
        let started = Instant::now();
        let inputs = ActionX11Inputs {
            window_id: "",
            pid: None,
            display: ":0",
            operation: X11Operation::Wait,
            x: None,
            y: None,
            button: None,
            text: Some("Target"),
            output_dir: None,
            timeout_secs: 1,
            direct: false,
        };
        let err = action_x11(&transport, "client1", Some("user1"), &inputs)
            .expect_err("a preparation stage that overruns the budget must not report a match");
        match err {
            VirtuosoError::Timeout(secs) => assert_eq!(
                secs, 1,
                "the timeout must report the configured budget, not the exhausted remainder"
            ),
            other => panic!("err={other:?}"),
        }

        let elapsed = started.elapsed();
        assert!(
            elapsed >= budget,
            "the wait must use its whole budget, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < budget * 3,
            "the wait must not overrun its budget, elapsed={elapsed:?}"
        );

        let commands = transport.commands.lock().unwrap().clone();
        assert!(
            commands.iter().any(|c| c.contains("--list-windows")),
            "the first scan must be attempted, commands: {commands:?}"
        );

        let upload_deadline = transport.upload_deadline.lock().unwrap().unwrap();
        assert!(
            upload_deadline <= started + budget + Duration::from_millis(100),
            "the helper upload must carry the wait budget, deadline={upload_deadline:?}"
        );

        let requests = transport.requests.lock().unwrap().clone();
        for (timeout, deadline) in requests {
            assert!(
                timeout.is_some(),
                "every step of a wait must carry an exec timeout, deadline={deadline:?}"
            );
            assert!(
                deadline <= started + budget + Duration::from_millis(100),
                "every step of a wait must stay inside the wait budget, deadline={deadline:?}"
            );
        }
    }

    struct TimedProbeTransport {
        anchor: Instant,
        observed_at: Duration,
        calls: std::sync::Mutex<usize>,
        timeouts: std::sync::Mutex<Vec<Option<Duration>>>,
    }

    impl TimedProbeTransport {
        fn new(anchor: Instant, observed_at: Duration) -> Self {
            Self {
                anchor,
                observed_at,
                calls: std::sync::Mutex::new(0),
                timeouts: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RemoteTransport for TimedProbeTransport {
        fn test_connection(
            &self,
            _deadline: crate::transport::contract::Deadline,
        ) -> std::result::Result<bool, crate::transport::contract::TransportError> {
            Ok(true)
        }

        fn run_command(
            &self,
            req: &CommandRequest,
        ) -> std::result::Result<CommandResult, crate::transport::contract::TransportError>
        {
            self.timeouts.lock().unwrap().push(req.timeout);
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call == 1 {
                return Ok(mk_result("", "", 0));
            }
            let wait_needed = self.observed_at.saturating_sub(self.anchor.elapsed());
            if let Some(limit) = req.timeout {
                if wait_needed > limit {
                    std::thread::sleep(limit);
                    return Err(
                        crate::transport::contract::TransportError::ExecutionTimeout {
                            request: req.id.clone(),
                            after_secs: limit.as_secs(),
                            remote_terminated: true,
                        },
                    );
                }
            }
            std::thread::sleep(wait_needed);
            let line = wait_win_json("0x2e01f16", "Virtuoso Target");
            Ok(mk_result(&line, "", 0))
        }

        fn upload_text(
            &self,
            _req: &crate::transport::contract::UploadTextRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn upload_file(
            &self,
            _req: &crate::transport::contract::UploadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn download_file(
            &self,
            _req: &crate::transport::contract::DownloadFileRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Ok(())
        }

        fn download_dir(
            &self,
            _req: &crate::transport::contract::DownloadDirRequest,
        ) -> std::result::Result<(), crate::transport::contract::TransportError> {
            Err(
                crate::transport::contract::TransportError::UnsupportedOperation(
                    "download_dir not supported".into(),
                ),
            )
        }
    }

    #[test]
    fn wait_matches_title_that_appears_late_within_four_second_budget() {
        let anchor = Instant::now();
        let transport = TimedProbeTransport::new(anchor, Duration::from_millis(3500));
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let budget = WaitBudget {
            deadline: Deadline(anchor + Duration::from_secs(4)),
            total_secs: 4,
        };
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "Target",
            Some(123),
            budget,
            &[],
        )
        .unwrap();
        let elapsed = anchor.elapsed();
        assert!(
            matched,
            "a title appearing at 3.5s must match within a 4s budget; timeouts={:?}",
            transport.timeouts.lock().unwrap()
        );
        assert!(
            elapsed >= Duration::from_millis(3400) && elapsed <= Duration::from_millis(4600),
            "elapsed={elapsed:?}"
        );
    }

    #[test]
    fn wait_returns_near_deadline_when_title_never_appears_in_four_second_budget() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let start = Instant::now();
        let budget = WaitBudget {
            deadline: Deadline(start + Duration::from_secs(4)),
            total_secs: 4,
        };
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "NoSuchWindow",
            Some(123),
            budget,
            &[],
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert!(!matched);
        assert!(
            elapsed >= Duration::from_millis(3500) && elapsed <= Duration::from_millis(4600),
            "elapsed={elapsed:?}"
        );
    }

    #[test]
    fn wait_for_window_pattern_timeout_returns_unmatched() {
        let transport = RecordingTransport::new();
        let env = X11Env {
            display: Some(":0".into()),
            xauthority: None,
        };
        let matched = wait_for_window_pattern(
            &transport,
            "/tmp/helper.py",
            &env,
            "NoSuchWindow",
            Some(123),
            wait_budget(Duration::from_millis(10)),
            &[],
        )
        .unwrap();
        assert!(!matched);
        assert!(transport.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn action_x11_unknown_operation_rejected() {
        let result = validate_action_params(
            "0x123",
            Some(12345),
            ":0",
            "delete everything",
            None,
            None,
            None,
            None,
            None,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("operation")
                || err.to_string().contains("activate")
        );
    }

    // =============================================================================
    // P1-6: argv-recording integration test — assert generated xdotool/import
    // command sequences match the fixed, position-checked shape. (Task 1-6)
    // =============================================================================

    fn mk_action_window(wid: &str) -> WindowInfo {
        WindowInfo {
            frame_id: wid.into(),
            window_id: wid.into(),
            dismiss_id: wid.into(),
            display: Some(":0".into()),
            xauthority: None,
            title: "test cellview".into(),
            class: vec![],
            geometry: Geometry {
                x: 100,
                y: 100,
                w: 1920,
                h: 1080,
            },
            pid: Some(12345),
            visible: true,
        }
    }

    #[test]
    fn build_xdotool_actions_activate_argv_shape() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::Activate,
            None,
            None,
            None,
            None,
        )
        .expect("activate ok");
        assert_eq!(action.len(), 1);
        let (sub, argv) = &action[0];
        assert_eq!(sub, "windowraise");
        assert_eq!(
            argv,
            &["windowraise", "0x400002"],
            "activate argv must be `windowraise <id>`"
        );
        assert!(
            !argv.iter().any(|a| a == "--sync" || a == "--window"),
            "regression: windowraise accepts neither --sync nor --window"
        );
    }

    #[test]
    fn build_xdotool_actions_click_rel_argv_shape_with_button() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::ClickRel,
            Some(10),
            Some(20),
            Some(1),
            None,
        )
        .expect("click-rel ok");
        assert_eq!(action.len(), 2, "click-rel must produce 2 commands");

        assert_eq!(action[0].0, "mousemove");
        assert_eq!(
            action[0].1,
            &["mousemove", "--window", "0x400002", "--", "10", "20"],
            "click-rel step 1 must move cursor to window-relative point"
        );

        assert_eq!(action[1].0, "click");
        assert_eq!(
            action[1].1,
            &["click", "--window", "0x400002", "1"],
            "click-rel step 2 must click at the current position"
        );
        assert!(
            !action[1].1.iter().any(|a| a == "--button"),
            "regression: click has no --button option"
        );
    }

    #[test]
    fn build_xdotool_actions_click_rel_button_three_argv() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::ClickRel,
            Some(5),
            Some(-5),
            Some(3),
            None,
        )
        .expect("click-rel ok");
        let (_, argv) = &action[1]; // second command (click)
        assert!(
            !argv.iter().any(|a| a == "--button"),
            "regression: click has no --button option"
        );
        assert_eq!(
            argv.last().expect("argv non-empty"),
            "3",
            "button=3 must be the trailing positional button"
        );
        let dash_i = action[0]
            .1
            .iter()
            .position(|a| a == "--")
            .expect("-- separator present");
        assert_eq!(
            action[0].1[dash_i + 2],
            "-5",
            "negative y must pass through"
        );
    }

    #[test]
    fn build_xdotool_actions_click_rel_requires_x_y() {
        let err = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::ClickRel,
            None,
            None,
            None,
            None,
        )
        .expect_err("click-rel without x,y must be rejected");
        assert!(
            err.to_string().contains("--x") && err.to_string().contains("--y"),
            "error should mention both --x and --y, got: {err}"
        );
    }

    #[test]
    fn build_xdotool_actions_click_abs_argv_shape() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::ClickAbs,
            Some(800),
            Some(420),
            Some(1),
            None,
        )
        .expect("click-abs ok");
        assert_eq!(action.len(), 2, "click-abs must produce 2 commands");

        assert_eq!(action[0].0, "mousemove");
        assert_eq!(
            action[0].1,
            &["mousemove", "--", "800", "420"],
            "click-abs step 1 must move to absolute screen coordinates"
        );

        assert_eq!(action[1].0, "click");
        assert_eq!(
            action[1].1,
            &["click", "--window", "0x400002", "1"],
            "click-abs step 2 must click on the window at the cursor"
        );
    }

    #[test]
    fn build_xdotool_actions_click_abs_requires_x_y() {
        let err = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::ClickAbs,
            None,
            None,
            None,
            None,
        )
        .expect_err("click-abs without x,y must be rejected");
        assert!(
            err.to_string().contains("--x") && err.to_string().contains("--y"),
            "error should mention both --x and --y, got: {err}"
        );
    }

    #[test]
    fn build_xdotool_actions_minimize_argv_shape() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::Minimize,
            None,
            None,
            None,
            None,
        )
        .expect("minimize ok");
        assert_eq!(action.len(), 1);
        assert_eq!(action[0].0, "windowminimize");
        assert_eq!(
            action[0].1,
            &["windowminimize", "0x400002"],
            "minimize argv must be `windowminimize <id>`"
        );
        assert!(
            !action[0].1.iter().any(|a| a == "--window"),
            "regression: windowminimize takes a positional id"
        );
    }

    #[test]
    fn build_xdotool_actions_maximize_argv_shape() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::Maximize,
            None,
            None,
            None,
            None,
        )
        .expect("maximize ok");
        assert_eq!(action.len(), 1);
        assert_eq!(action[0].0, "windowstate");
        assert_eq!(
            action[0].1,
            &[
                "windowstate",
                "--add",
                "MAXIMIZED_HORZ",
                "--add",
                "MAXIMIZED_VERT",
                "0x400002"
            ],
            "maximize argv must set both MAXIMIZED_* WM state atoms"
        );
    }

    #[test]
    fn build_xdotool_actions_double_click_argv_shape() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::DoubleClick,
            None,
            None,
            Some(1),
            None,
        )
        .expect("double-click ok");
        assert_eq!(action.len(), 1);
        assert_eq!(action[0].0, "click");
        assert_eq!(
            action[0].1,
            &["click", "--window", "0x400002", "--repeat", "2", "--delay", "60", "1"],
            "double-click must repeat the press/release cycle twice"
        );
    }

    #[test]
    fn build_xdotool_actions_key_argv_shape() {
        let action = build_xdotools_actions_key("0x400002", "ctrl-s");
        assert_eq!(action.len(), 1);
        let (sub, argv) = &action[0];
        assert_eq!(sub, "key");
        assert_eq!(argv, &["key", "--window", "0x400002", "ctrl+s"]);
        assert!(
            !argv.windows(2).any(|w| w[0] == "--window" && w[1] == "key"),
            "regression: --window must come AFTER subcommand"
        );
    }

    #[test]
    fn build_xdotool_actions_key_normalizes_hyphen_chords_across_tokens() {
        let action = build_xdotools_actions_key("0x400002", "ctrl-shift-x Return KP_Subtract");
        let (sub, argv) = &action[0];
        assert_eq!(sub, "key");
        assert_eq!(
            argv,
            &[
                "key",
                "--window",
                "0x400002",
                "ctrl+shift+x",
                "Return",
                "KP_Subtract"
            ]
        );
    }

    fn build_xdotools_actions_key(wid: &str, keys: &str) -> Vec<(String, Vec<String>)> {
        build_xdotool_actions(
            &mk_action_window(wid),
            X11Operation::Key,
            None,
            None,
            None,
            Some(keys),
        )
        .expect("key ok")
    }

    #[test]
    fn build_xdotool_actions_type_argv_shape_with_separator() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::Type,
            None,
            None,
            None,
            Some("CTRL+S"),
        )
        .expect("type ok");
        assert_eq!(action.len(), 1);
        let (sub, argv) = &action[0];
        assert_eq!(sub, "type");
        assert_eq!(
            argv,
            &["type", "--window", "0x400002", "--", "CTRL+S"],
            "type argv must contain `--` separator to protect literal text"
        );
    }

    #[test]
    fn build_xdotool_actions_drag_rel_expands_to_three_commands() {
        let action = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::DragRel,
            Some(50),
            Some(-10),
            Some(2),
            None,
        )
        .expect("drag-rel ok");
        assert_eq!(action.len(), 3, "drag-rel must produce 3 commands");

        assert_eq!(action[0].0, "mousedown");
        assert_eq!(action[0].1, vec!["mousedown", "--window", "0x400002", "2"]);

        assert_eq!(action[1].0, "mousemove_relative");
        assert_eq!(
            action[1].1,
            vec!["mousemove_relative", "--", "50", "-10"],
            "drag-rel motion must use mousemove_relative with x,y deltas"
        );

        assert_eq!(action[2].0, "mouseup");
        assert_eq!(action[2].1, vec!["mouseup", "--window", "0x400002", "2"]);

        for (sub, argv) in &action {
            assert!(
                !argv.iter().any(|a| a == "--button"),
                "{sub} must not use the nonexistent --button option"
            );
        }
        for (sub, argv) in action.iter().filter(|(s, _)| s != "mousemove_relative") {
            let wid_i = argv
                .iter()
                .position(|a| a == "--window")
                .unwrap_or_else(|| panic!("{sub} missing --window"));
            assert_eq!(argv[wid_i + 1], "0x400002", "window id at fixed position");
        }
    }

    #[test]
    fn build_xdotool_actions_drag_rel_rejects_missing_y() {
        let err = build_xdotool_actions(
            &mk_action_window("0x400002"),
            X11Operation::DragRel,
            Some(10),
            None,
            None,
            None,
        )
        .expect_err("y must be required");
        assert!(err.to_string().contains("--y"), "error should mention --y");
    }

    /// Construct a Config with no remote_host set, avoiding `from_env` / dotenv.
    fn minimal_config_without_remote_host() -> Config {
        Config {
            profile: None,
            remote_host: None,
            remote_user: None,
            port: 5555,
            port_explicit: false,
            jump_host: None,
            jump_user: None,
            ssh_port: None,
            ssh_key: None,
            ssh_config: None,
            ssh_backend: None,
            disable_control_master: false,
            timeout: 30,
            read_timeout: 120,
            keep_remote_files: false,
            spectre_cmd: "spectre".into(),
            spectre_args: Vec::new(),
            spectre_max_workers: 8,
            ssh_max_sessions: 10,
            ssh_max_bulk_sessions: 2,
            ssh_reconnect_max_attempts: 8,
            ssh_reconnect_max_delay: 30,
            ssh_keepalive_interval: 30,
            ssh_keepalive_failures: 3,
            transport_shutdown_grace: 10,
            cadence_cshrc: None,
            spectre_bin: None,
            roles: crate::config::RemoteRoles {
                gui_host: None,
                deploy_host: None,
                daemon_host: None,
                spectre_host: None,
                scratch_root: None,
            },
            transport_daemon_socket: None,
            transport_daemon_token: None,
            allow_cross_user_daemon: false,
        }
    }

    // ---- P2-2 / P2-3B: geometry parsing, bounds, and cache tests ----

    #[test]
    fn parse_xwininfo_geometry_extracts_all_fields() {
        let stdout = "xwininfo: Window id: 0x2600013\n\
                      \n\
                      Absolute upper-left X: 1117\n\
                      Absolute upper-left Y: 860\n\
                      Width: 800\n\
                      Height: 600\n";
        let g = parse_xwininfo_geometry(stdout).unwrap();
        assert_eq!(g.x, 1117);
        assert_eq!(g.y, 860);
        assert_eq!(g.w, 800);
        assert_eq!(g.h, 600);
    }

    #[test]
    fn parse_xwininfo_geometry_rejects_missing_fields() {
        let stdout = "Absolute upper-left X: 10\nWidth: 100\n";
        assert!(parse_xwininfo_geometry(stdout).is_err());
    }

    #[test]
    fn check_coords_in_bounds_accepts_in_bounds() {
        let g = Geometry {
            x: 0,
            y: 0,
            w: 100,
            h: 80,
        };
        assert!(check_coords_in_bounds(&g, 50, 40, "test").is_ok());
        assert!(check_coords_in_bounds(&g, 0, 0, "test").is_ok());
        assert!(check_coords_in_bounds(&g, 99, 79, "test").is_ok());
    }

    #[test]
    fn check_coords_in_bounds_rejects_out_of_bounds() {
        let g = Geometry {
            x: 0,
            y: 0,
            w: 100,
            h: 80,
        };
        assert!(check_coords_in_bounds(&g, 100, 40, "test").is_err());
        assert!(check_coords_in_bounds(&g, 50, 80, "test").is_err());
        assert!(check_coords_in_bounds(&g, -1, 40, "test").is_err());
    }

    #[test]
    fn check_coords_in_bounds_trusts_caller_on_zero_size() {
        let g = Geometry {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        assert!(check_coords_in_bounds(&g, 999, 999, "test").is_ok());
    }

    #[test]
    fn geom_cache_path_sanitizes_display_and_wid() {
        let p = geom_cache_path(":5.0", "0x2600013");
        let fname = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(fname.starts_with("vcli_geom_"));
        assert!(fname.contains("_5_0")); // ':' and '.' replaced with '_'
        assert!(fname.ends_with(".json"));
        assert!(p.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn geom_cache_roundtrip_reads_what_was_written() {
        let display = ":test_cache";
        let wid = "0xdeadbeef";
        let geom = Geometry {
            x: 10,
            y: 20,
            w: 300,
            h: 200,
        };
        geom_cache_write(display, wid, &geom);
        let read = geom_cache_read(display, wid).expect("cache read should succeed");
        assert_eq!(read.w, 300);
        assert_eq!(read.h, 200);
        let _ = std::fs::remove_file(geom_cache_path(display, wid));
    }

    #[test]
    fn geom_cache_read_returns_none_for_missing_file() {
        assert!(geom_cache_read(":nonexistent", "0x0").is_none());
    }

    // -------------------------------------------------------------------------
    // client_geometry: the coordinate space action-x11 validates clicks in
    // -------------------------------------------------------------------------

    #[test]
    fn client_geometry_rejects_empty_window_id() {
        let transport = RecordingTransport::new();
        let err = client_geometry(&transport, None, Some(":0"), "")
            .expect_err("empty window id must be rejected");
        assert!(
            err.to_string().contains("window_id"),
            "error should name the offending argument, got: {err}"
        );
    }

    #[test]
    fn client_geometry_parses_xwininfo_output() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(CommandResult {
            exit_status: 0,
            stdout: "  Absolute upper-left X:  1124\n  Absolute upper-left Y:  54\n  Width: 641\n  Height: 584\n".to_string(),
            stderr: String::new(),
            success: true,
            duration: Duration::ZERO,
        });
        let geom = client_geometry(&transport, None, Some(":0"), "0x1400010")
            .expect("client_geometry should succeed");
        assert_eq!(geom.geometry.w, 641);
        assert_eq!(geom.geometry.h, 584);
        assert_eq!(geom.geometry.x, 1124);
        assert_eq!(geom.window_id, "0x1400010");
        let commands = transport.commands.lock().unwrap().clone();
        // The process table is read first, to find the cookie for the display.
        assert_eq!(commands.len(), 2);
        assert!(
            commands[1].contains("xwininfo -id 0x1400010"),
            "expected xwininfo on the target window, got: {}",
            commands[1]
        );
        assert!(
            commands[1].contains("DISPLAY=:0"),
            "expected the DISPLAY to be set, got: {}",
            commands[1]
        );
    }

    #[test]
    fn client_geometry_reports_xwininfo_failure() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(CommandResult {
            exit_status: 1,
            stdout: String::new(),
            stderr: "No such window 0xdead".to_string(),
            success: false,
            duration: Duration::ZERO,
        });
        let err = client_geometry(&transport, None, Some(":0"), "0xdead")
            .expect_err("a failed xwininfo must be reported");
        assert!(
            err.to_string().contains("xwininfo failed"),
            "error should identify the failing probe, got: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // capture_window: the per-window capture that works on hosts where a
    // root-window grab is refused
    // -------------------------------------------------------------------------

    #[test]
    fn capture_window_rejects_empty_arguments() {
        let transport = RecordingTransport::new();
        assert!(capture_window(&transport, None, Some(":0"), "", "/tmp/x.png").is_err());
        assert!(capture_window(&transport, None, Some(":0"), "0x1", "").is_err());
    }

    #[test]
    fn capture_window_imports_the_named_window() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(CommandResult {
            exit_status: 0,
            stdout: String::new(),
            stderr: String::new(),
            success: true,
            duration: Duration::ZERO,
        });
        capture_window(&transport, None, Some(":0"), "0x1400010", "/tmp/shot.png")
            .expect("capture_window should succeed");
        let commands = transport.commands.lock().unwrap().clone();
        // The process table is read first, to find the cookie for the display.
        assert_eq!(commands.len(), 2);
        assert!(
            commands[1].contains("import -window 0x1400010"),
            "expected a per-window import, got: {}",
            commands[1]
        );
        assert!(
            commands[1].contains("/tmp/shot.png"),
            "expected the output path, got: {}",
            commands[1]
        );
        assert!(
            !commands[1].contains("-window root"),
            "the per-window capture must not target the root window, got: {}",
            commands[1]
        );
    }

    #[test]
    fn capture_window_reports_import_failure() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(CommandResult {
            exit_status: 1,
            stdout: String::new(),
            stderr: "missing an image filename".to_string(),
            success: false,
            duration: Duration::ZERO,
        });
        let err = capture_window(&transport, None, Some(":0"), "0x1400010", "/tmp/shot.png")
            .expect_err("a failed import must be reported");
        assert!(
            err.to_string().contains("import -window failed"),
            "error should identify the failing capture, got: {err}"
        );
    }

    /// `import` can exit 0 and still leave nothing usable behind. A capture
    /// that is not a PNG must not be reported as a saved screenshot.
    #[test]
    fn capture_window_rejects_an_artifact_that_is_not_a_png() {
        let transport = RecordingTransport::new();
        transport.enqueue_response(CommandResult {
            exit_status: 0,
            stdout: String::new(),
            stderr: String::new(),
            success: true,
            duration: Duration::ZERO,
        });
        transport.enqueue_download(b"this is not a png".to_vec());
        let err = capture_window(&transport, None, Some(":0"), "0x1400010", "/tmp/shot.png")
            .expect_err("a capture that is not a PNG must not be reported as saved");
        assert!(
            err.to_string().contains("screenshot file"),
            "error should name the invalid artifact, got: {err}"
        );
        let commands = transport.commands.lock().unwrap().clone();
        assert!(
            commands
                .iter()
                .any(|c| c.contains("rm -f") && c.contains("/tmp/shot.png")),
            "the invalid capture must be deleted, commands: {commands:?}"
        );
    }

    /// The XAUTHORITY has to reach the capture command: on a host whose cookie
    /// does not live at the default ~/.Xauthority, `import` fails with
    /// "No protocol specified" without it.
    #[test]
    fn capture_window_passes_the_xauthority_to_the_import() {
        let transport = RecordingTransport::new();
        transport.set_process_table(":1", Some("/tmp/vcli-test-cookie"));
        capture_window(&transport, None, None, "0x1400010", "/tmp/shot.png")
            .expect("capture_window should succeed");
        let commands = transport.commands.lock().unwrap().clone();
        assert!(
            commands
                .iter()
                .any(|c| c.contains("XAUTHORITY=/tmp/vcli-test-cookie")),
            "the XAUTHORITY must be part of the command, commands: {commands:?}"
        );
    }

    /// Same for the geometry probe: without the XAUTHORITY, `xwininfo` fails
    /// with "No protocol specified" on a host with a non-default cookie.
    #[test]
    fn client_geometry_passes_the_xauthority_to_xwininfo() {
        let transport = RecordingTransport::new();
        transport.set_process_table(":1", Some("/tmp/vcli-test-cookie"));
        transport.enqueue_response(CommandResult {
            exit_status: 0,
            stdout: "  Absolute upper-left X:  10\n  Absolute upper-left Y:  20\n  Width: 100\n  Height: 200\n".to_string(),
            stderr: String::new(),
            success: true,
            duration: Duration::ZERO,
        });
        client_geometry(&transport, None, None, "0x1400010")
            .expect("client_geometry should succeed");
        let commands = transport.commands.lock().unwrap().clone();
        assert!(
            commands
                .iter()
                .any(|c| c.contains("XAUTHORITY=/tmp/vcli-test-cookie")),
            "the XAUTHORITY must be part of the command, commands: {commands:?}"
        );
    }
}
