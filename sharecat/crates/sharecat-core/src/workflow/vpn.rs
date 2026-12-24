//! Minimal Mullvad VPN lifecycle management for the sender workflow.
//!
//! The receiver needs the VPN off while advertising/receiving (BLE + Wi-Fi
//! Direct) and wants it back afterwards if it was active before startup.
//! `VpnGuard` remembers the initial state, exposes async `suspend`/`restore`
//! methods, and has a synchronous `Drop` safety net so the VPN is restored even
//! if the process exits through an unexpected error or panic.

use std::path::PathBuf;
use std::time::{Duration, Instant};

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SHORT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VpnState {
    Connected,
    Connecting,
    Disconnected,
}

impl VpnState {
    fn label(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Connecting => "connecting",
            Self::Disconnected => "disconnected",
        }
    }
}

fn vpn_marker_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(home).join(".cache"))
            .join("sharecat")
            .join("vpn-active"),
    )
}

fn write_vpn_marker() {
    if let Some(path) = vpn_marker_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, b"was-connected\n");
    }
}

fn clear_vpn_marker() {
    if let Some(path) = vpn_marker_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Tracks the Mullvad state we are responsible for restoring.
pub struct VpnGuard {
    enabled: bool,
    originally_on: bool,
    /// True while the VPN should be brought back up (we disconnected it for
    /// receive mode and have not yet restored it successfully).
    needs_restore: bool,
    /// True once we have confirmed the VPN is disconnected since the last
    /// restore, so repeated suspend calls while still waiting are no-ops.
    known_off: bool,
}

impl VpnGuard {
    /// Inspect the current Mullvad state once at startup. Does not change the
    /// VPN state yet; the first `suspend()` call does that before advertising.
    pub async fn start(manage_vpn: bool) -> Self {
        if !manage_vpn {
            eprintln!("[vpn] management disabled (--no-vpn)");
            return Self::disabled();
        }

        match query_vpn_state().await {
            Ok(state @ (VpnState::Connected | VpnState::Connecting)) => {
                eprintln!(
                    "[vpn] Mullvad was {} at startup; it will be suspended while receiving",
                    state.label()
                );
                Self {
                    enabled: true,
                    originally_on: true,
                    needs_restore: false,
                    known_off: false,
                }
            }
            Ok(VpnState::Disconnected) => {
                eprintln!(
                    "[vpn] not connected at startup; leaving Mullvad disconnected (nothing to restore on exit)"
                );
                Self {
                    enabled: true,
                    originally_on: false,
                    needs_restore: false,
                    known_off: false,
                }
            }
            Err(e) => {
                eprintln!(
                    "[vpn] could not determine Mullvad state ({e}); skipping VPN management"
                );
                Self::disabled()
            }
        }
    }

    fn disabled() -> Self {
        Self {
            enabled: false,
            originally_on: false,
            needs_restore: false,
            known_off: false,
        }
    }

    /// Make sure the VPN is off before a receive/advertising cycle. Safe to
    /// call on every loop iteration: it only runs `mullvad` when needed.
    pub async fn suspend(&mut self) {
        if !self.enabled || !self.originally_on || self.known_off {
            return;
        }

        // Mark restoration as required before trying, so any failure/exit path
        // still attempts to bring the VPN back if it was on originally.
        // The marker also lets the detached Wi-Fi watchdog restore Mullvad if
        // this process is killed during the P2P GO window.
        self.needs_restore = true;
        write_vpn_marker();

        eprintln!("[vpn] suspending Mullvad (was connected)...");
        let result = match run_mullvad(&["disconnect", "--wait"], DISCONNECT_TIMEOUT).await {
            Ok(_) => Ok(()),
            Err(e) => {
                eprintln!(
                    "[vpn] `mullvad disconnect --wait` failed: {e}; retrying without --wait"
                );
                run_mullvad(&["disconnect"], SHORT_COMMAND_TIMEOUT)
                    .await
                    .map(|_| ())
            }
        };

        match result {
            Ok(()) => {
                self.known_off = true;
                eprintln!("[vpn] suspended (was connected)");
            }
            Err(e) => {
                self.known_off = false;
                eprintln!(
                    "[vpn] failed to suspend Mullvad: {e}; will retry before next cycle and still restore on exit"
                );
            }
        }
    }

    /// Restore the VPN if it was active before startup. Idempotent.
    pub async fn restore(&mut self, reason: &str) {
        if !self.enabled {
            return;
        }
        if !self.originally_on {
            eprintln!("[vpn] not connected; nothing to restore");
            return;
        }
        if !self.needs_restore {
            eprintln!("[vpn] already restored; nothing to do");
            return;
        }

        eprintln!("[vpn] restoring Mullvad ({reason})...");
        let result = match run_mullvad(&["connect", "--wait"], CONNECT_TIMEOUT).await {
            Ok(_) => Ok(()),
            Err(e) => {
                eprintln!("[vpn] `mullvad connect --wait` failed: {e}; requesting connect without --wait");
                run_mullvad(&["connect"], SHORT_COMMAND_TIMEOUT)
                    .await
                    .map(|_| ())
            }
        };

        match result {
            Ok(()) => {
                self.needs_restore = false;
                self.known_off = false;
                clear_vpn_marker();
                eprintln!("[vpn] restored");
            }
            Err(e) => {
                // Keep `needs_restore` set so the Drop safety net retries.
                self.known_off = false;
                eprintln!("[vpn] restore failed: {e}");
            }
        }
    }
}

impl Drop for VpnGuard {
    fn drop(&mut self) {
        if !self.enabled || !self.originally_on || !self.needs_restore {
            return;
        }
        // Last-resort synchronous restore for early error returns, panics, or
        // an async restore that failed. Keep the timeout short; `mullvad
        // connect` hands the request to the daemon without waiting.
        eprintln!("[vpn] restoring Mullvad (exit safety net)...");
        match run_mullvad_sync(&["connect"], EXIT_CONNECT_TIMEOUT) {
            Ok(_) => {
                self.needs_restore = false;
                self.known_off = false;
                clear_vpn_marker();
                eprintln!("[vpn] restored");
            }
            Err(e) => {
                eprintln!("[error] [vpn] failed to restore Mullvad on exit: {e}");
            }
        }
    }
}

async fn query_vpn_state() -> Result<VpnState, String> {
    let json_err = match run_mullvad(&["status", "--json"], STATUS_TIMEOUT).await {
        Ok(out) => match parse_json_state(&out) {
            Some(state) => return parse_state_name(&state),
            None => "JSON status did not contain a `state` field".to_string(),
        },
        Err(e) => e,
    };

    // Fallback for older CLIs or a JSON call that failed for another reason.
    match run_mullvad(&["status"], STATUS_TIMEOUT).await {
        Ok(out) => {
            let first = out.lines().next().unwrap_or("").trim().to_ascii_lowercase();
            if first.starts_with("connected") {
                Ok(VpnState::Connected)
            } else if first.starts_with("connecting") {
                Ok(VpnState::Connecting)
            } else if first.starts_with("disconnected") || first.starts_with("disconnecting") {
                Ok(VpnState::Disconnected)
            } else {
                Err(format!(
                    "{json_err}; unexpected text status `{}`",
                    first
                ))
            }
        }
        Err(text_err) => Err(format!("{json_err}; {text_err}")),
    }
}

fn parse_state_name(state: &str) -> Result<VpnState, String> {
    match state.trim().to_ascii_lowercase().as_str() {
        "connected" => Ok(VpnState::Connected),
        "connecting" => Ok(VpnState::Connecting),
        "disconnected" | "disconnecting" => Ok(VpnState::Disconnected),
        other => Err(format!("unrecognized Mullvad state `{other}`")),
    }
}

/// Extract the top-level `"state"` string from `mullvad status --json` without
/// pulling in a JSON dependency just for this one field.
fn parse_json_state(stdout: &str) -> Option<String> {
    let key = stdout.find("\"state\"")?;
    let after = &stdout[key + "\"state\"".len()..];
    let colon = after.find(':')?;
    let value = after[colon + 1..].trim_start();
    let value = value.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

async fn run_mullvad(args: &[&str], timeout: Duration) -> Result<String, String> {
    use std::process::Stdio;
    use tokio::process::Command;

    let mut cmd = Command::new("mullvad");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| {
        format!(
            "could not run `mullvad {}`: {e}",
            args.join(" ")
        )
    })?;

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        Ok(Ok(output)) => Err(format_command_error(args, &output)),
        Ok(Err(e)) => Err(format!("`mullvad {}` failed: {e}", args.join(" "))),
        Err(_) => Err(format!(
            "`mullvad {}` timed out after {}s",
            args.join(" "),
            timeout.as_secs()
        )),
    }
}

fn run_mullvad_sync(args: &[&str], timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new("mullvad")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run `mullvad {}`: {e}", args.join(" ")))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "`mullvad {}` timed out after {}s",
                        args.join(" "),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "waiting for `mullvad {}` failed: {e}",
                    args.join(" ")
                ));
            }
        }
    };

    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }

    if status.success() {
        Ok(stdout.trim().to_string())
    } else {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Err(format!(
            "`mullvad {}` failed ({status}): {detail}",
            args.join(" ")
        ))
    }
}

fn format_command_error(args: &[&str], output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    format!(
        "`mullvad {}` failed ({}): {detail}",
        args.join(" "),
        output.status
    )
}
