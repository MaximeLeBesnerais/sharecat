//! Backend process layer for the ShareCat GTK app.
//!
//! `sharecat/sharectl` exposes a JSON-lines process API (see
//! `sharecat/docs/GUI_API.md`). This module starts it with an argument array
//! (never a shell), drains stdout and stderr on dedicated threads, keeps stdin
//! open for offer decisions, and validates the final `finished` event.

use serde_json::Value;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

fn require_sharectl_file(path: PathBuf, source: &str) -> Result<PathBuf, String> {
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("{source} is not a file: {}", path.display()))
    }
}

fn search_ancestors_for_sharectl(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let candidate = dir.join("sharecat").join("sharectl");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locate the `sharectl` launcher.
///
/// Precedence: explicit argument, `SHARECTL`, `MTA_SHARECTL`, `sharecat/sharectl`
/// beside the project under the executable’s
/// directory and its ancestors. Every path
/// must be an existing regular file.
pub fn resolve_sharectl(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return require_sharectl_file(path, "Explicit sharectl path");
    }

    for key in ["SHARECTL", "MTA_SHARECTL"] {
        if let Some(value) = env::var_os(key) {
            if !value.is_empty() {
                return require_sharectl_file(PathBuf::from(value), key);
            }
        }
    }

    if let Ok(exe) = env::current_exe() {
        let exe = exe.canonicalize().unwrap_or_else(|_| exe);
        if let Some(dir) = exe.parent() {
            if let Some(found) = search_ancestors_for_sharectl(dir) {
                return Ok(found);
            }
        }
    }


    Err("Could not find sharecat/sharectl. Set SHARECTL or pass an explicit path.".to_string())
}

/// Messages emitted by a running `sharectl` operation.
#[derive(Debug, Clone)]
pub enum ProcMsg {
    /// Parsed protocol-1 JSON event; all original fields are retained.
    Stdout(Value),
    /// A stdout line that was not a valid protocol-1 JSON event.
    StdoutInvalid(String),
    /// One stderr line (line ending removed).
    Stderr(String),
    /// Terminal message, sent after stdout and stderr have been drained and
    /// the launcher process has exited.
    Exited {
        code: Option<i32>,
        success: bool,
        final_finished_ok: bool,
        error: Option<String>,
    },
}

fn decision_line(accept: bool) -> &'static str {
    if accept {
        "{\"accept\":true}\n"
    } else {
        "{\"accept\":false}\n"
    }
}

/// Handle to one running `sharectl` process.
pub struct OpHandle {
    pid: u32,
    stdin: Mutex<Option<ChildStdin>>,
    cancelled: AtomicBool,
}

impl OpHandle {
    #[allow(dead_code)]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send exactly one decision line to the launcher and flush it.
    ///
    /// This is only meaningful for `receive` offers with `automatic: false`.
    pub fn send_decision(&self, accept: bool) -> Result<(), String> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "sharectl stdin lock is poisoned".to_string())?;
        let result = match guard.as_mut() {
            None => Err("sharectl stdin is closed".to_string()),
            Some(stdin) => {
                let line = decision_line(accept);
                stdin
                    .write_all(line.as_bytes())
                    .and_then(|()| stdin.flush())
                    .map_err(|error| format!("Failed to send decision to sharectl: {error}"))
            }
        };
        if result.is_err() {
            *guard = None;
        }
        result
    }

    /// Send `SIGTERM` to the launcher process only. Idempotent.
    ///
    /// The caller should keep draining messages until `ProcMsg::Exited`.
    pub fn cancel(&self) -> Result<(), String> {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if self.pid == 0 || self.pid > i32::MAX as u32 {
            return Err(format!("Invalid sharectl pid: {}", self.pid));
        }
        let rc = unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(format!(
                "Failed to signal sharectl (pid {}): {error}",
                self.pid
            ))
        }
    }
}

fn parse_event_line(line: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    if object.get("api").and_then(Value::as_u64) == Some(1)
        && object.get("event").and_then(Value::as_str).is_some()
    {
        Some(value)
    } else {
        None
    }
}

fn line_from_bytes(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text: &str = &text;
    let line = text.strip_suffix('\n').unwrap_or(text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.to_string()
}

#[derive(Debug, Default)]
struct EventTracker {
    saw_finished: bool,
    last_event: Option<String>,
    last_finished_ok: bool,
    best_error: Option<String>,
}

impl EventTracker {
    fn observe(&mut self, event: &Value) {
        let name = event.get("event").and_then(Value::as_str).unwrap_or("");
        if name == "finished" {
            self.saw_finished = true;
            self.last_finished_ok = event.get("ok") == Some(&Value::Bool(true));
        } else {
            self.last_finished_ok = false;
            if name == "error" {
                if let Some(message) = event.get("message").and_then(Value::as_str) {
                    let message = message.trim();
                    if !message.is_empty() {
                        self.best_error = Some(message.to_string());
                    }
                }
            }
        }
        self.last_event = Some(name.to_string());
    }

    /// True only when the last protocol event is `finished` with `ok: true`.
    fn final_finished_ok(&self) -> bool {
        self.last_event.as_deref() == Some("finished") && self.last_finished_ok
    }

    fn failure_message(
        &self,
        exit_code: Option<i32>,
        wait_error: Option<&str>,
        stderr: &str,
        extra_diagnostic: Option<&str>,
    ) -> String {
        if let Some(message) = &self.best_error {
            return message.clone();
        }
        let stderr = stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        if let Some(extra) = extra_diagnostic.map(str::trim).filter(|s| !s.is_empty()) {
            return format!("Unexpected output from sharectl: {extra}");
        }
        if let Some(error) = wait_error {
            return error.to_string();
        }

        let exit_desc = match exit_code {
            Some(code) => format!("exit status {code}"),
            None => "terminated by signal".to_string(),
        };
        match self.last_event.as_deref() {
            None => format!("sharectl exited without a final finished event ({exit_desc})"),
            Some("finished") if self.last_finished_ok => {
                format!("sharectl reported success but did not exit cleanly: {exit_desc}")
            }
            Some("finished") => {
                format!("sharectl reported failure in its final finished event ({exit_desc})")
            }
            Some(other) if self.saw_finished => {
                format!("sharectl sent a '{other}' event after its final finished event ({exit_desc})")
            }
            Some(other) => format!(
                "sharectl exited without a final finished event (last event: '{other}', {exit_desc})"
            ),
        }
    }
}

fn validate_completed(
    events: &[Value],
    exit_code: Option<i32>,
    stderr: &str,
    extra_diagnostic: Option<&str>,
) -> Result<(), String> {
    let mut tracker = EventTracker::default();
    for event in events {
        tracker.observe(event);
    }
    if exit_code == Some(0) && tracker.final_finished_ok() {
        if let Some(extra) = extra_diagnostic.map(str::trim).filter(|s| !s.is_empty()) {
            return Err(format!("Unexpected non-JSON stdout from sharectl: {extra}"));
        }
        Ok(())
    } else {
        Err(tracker.failure_message(exit_code, None, stderr, extra_diagnostic))
    }
}

/// Start one `sharectl` process and stream its output as [`ProcMsg`].
///
/// Stdout and stderr are drained independently. `ProcMsg::Exited` is sent only
/// after stdout reaches EOF, the process exits, and the stderr thread finishes.
/// The stdin pipe stays open in the returned handle so receive offers can be
/// answered later; dropping the handle closes that pipe.
pub fn spawn_operation(
    sharectl: &Path,
    args: &[String],
    tx: Sender<ProcMsg>,
) -> Result<OpHandle, String> {
    let mut child = Command::new(sharectl)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Failed to start {}: {error}", sharectl.display()))?;

    let pid = child.id();
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Failed to capture sharectl pipes".to_string());
    };

    let stderr_tx = tx.clone();
    let stderr_handle = match thread::Builder::new()
        .name("sharectl-stderr".to_string())
        .spawn(move || -> String {
            let mut reader = BufReader::new(stderr);
            let mut buffer = Vec::new();
            let mut tail = String::new();
            loop {
                buffer.clear();
                match reader.read_until(b'\n', &mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = line_from_bytes(&buffer);
                        if !line.trim().is_empty() {
                            tail = line.trim().to_string();
                        }
                        let _ = stderr_tx.send(ProcMsg::Stderr(line));
                    }
                    Err(error) => {
                        let message = format!("Failed to read sharectl stderr: {error}");
                        let _ = stderr_tx.send(ProcMsg::Stderr(message.clone()));
                        if tail.is_empty() {
                            tail = message;
                        }
                        break;
                    }
                }
            }
            tail
        }) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Failed to start sharectl stderr reader: {error}"));
        }
    };

    // A shared handle lets the stdout thread wait for the child at EOF while
    // still letting this function clean up if spawning the stdout thread fails.
    let child = Arc::new(Mutex::new(child));
    let child_for_stdout = Arc::clone(&child);
    let stdout_tx = tx.clone();
    let stdout_spawn = thread::Builder::new()
        .name("sharectl-stdout".to_string())
        .spawn(move || {
            let mut tracker = EventTracker::default();
            let mut reader = BufReader::new(stdout);
            let mut buffer = Vec::new();
            let mut stdout_error: Option<String> = None;

            loop {
                buffer.clear();
                match reader.read_until(b'\n', &mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = line_from_bytes(&buffer);
                        if line.trim().is_empty() {
                            continue;
                        }
                        match parse_event_line(&line) {
                            Some(event) => {
                                tracker.observe(&event);
                                let _ = stdout_tx.send(ProcMsg::Stdout(event));
                            }
                            None => {
                                let _ = stdout_tx.send(ProcMsg::StdoutInvalid(line));
                            }
                        }
                    }
                    Err(error) => {
                        stdout_error = Some(format!("Failed to read sharectl stdout: {error}"));
                        break;
                    }
                }
            }

            let wait_result = {
                let mut guard = match child_for_stdout.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.wait()
            };
            let stderr_tail = stderr_handle.join().unwrap_or_default();

            let (code, exit_ok, wait_error) = match wait_result {
                Ok(status) => (status.code(), status.success(), None),
                Err(error) => (
                    None,
                    false,
                    Some(format!("Failed to wait for sharectl: {error}")),
                ),
            };
            let final_finished_ok = tracker.final_finished_ok();
            let success = exit_ok && final_finished_ok;
            let error = if success {
                None
            } else {
                Some(tracker.failure_message(
                    code,
                    wait_error.as_deref(),
                    &stderr_tail,
                    stdout_error.as_deref(),
                ))
            };
            let _ = stdout_tx.send(ProcMsg::Exited {
                code,
                success,
                final_finished_ok,
                error,
            });
        });

    if let Err(error) = stdout_spawn {
        {
            let mut guard = match child.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = guard.kill();
            let _ = guard.wait();
        }
        return Err(format!("Failed to start sharectl stdout reader: {error}"));
    }

    Ok(OpHandle {
        pid,
        stdin: Mutex::new(Some(stdin)),
        cancelled: AtomicBool::new(false),
    })
}

/// Run a quick one-shot command and collect all protocol events in order.
///
/// Success requires exit code 0 and a final `finished` event with `ok: true`.
/// On failure the returned message prefers an `error` event message, then
/// stderr, then a protocol/exit-status diagnostic.
pub fn run_command(sharectl: &Path, args: &[String]) -> Result<Vec<Value>, String> {
    let output = Command::new(sharectl)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Failed to run {}: {error}", sharectl.display()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut events = Vec::new();
    let mut invalid_stdout: Option<String> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        match parse_event_line(line) {
            Some(event) => events.push(event),
            None => invalid_stdout = Some(line.trim().to_string()),
        }
    }

    validate_completed(
        &events,
        output.status.code(),
        &stderr,
        invalid_stdout.as_deref(),
    )?;
    Ok(events)
}

pub fn args_status() -> Vec<String> {
    vec!["status".to_string()]
}

pub fn args_bonds() -> Vec<String> {
    vec!["bonds".to_string()]
}

pub fn args_settings(name: Option<&str>, out: Option<&str>) -> Vec<String> {
    let mut args = vec!["settings".to_string()];
    if let Some(name) = name {
        args.push("--name".to_string());
        args.push(name.to_string());
    }
    if let Some(out) = out {
        args.push("--out".to_string());
        args.push(out.to_string());
    }
    args
}

pub fn args_scan(seconds: u64) -> Vec<String> {
    let seconds = seconds.clamp(3, 30);
    vec![
        "scan".to_string(),
        "--seconds".to_string(),
        seconds.to_string(),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn args_send(
    address: &str,
    brand: &str,
    iface: Option<&str>,
    name: Option<&str>,
    vpn: &str,
    use_5ghz: bool,
    files: &[PathBuf],
) -> Vec<String> {
    let mut args = vec![
        "send".to_string(),
        "--address".to_string(),
        address.to_string(),
    ];
    if !brand.is_empty() {
        args.push("--brand".to_string());
        args.push(brand.to_string());
    }
    if use_5ghz {
        args.push("--5ghz".to_string());
    }
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        args.push("--name".to_string());
        args.push(name.to_string());
    }
    if let Some(iface) = iface.filter(|value| !value.is_empty()) {
        args.push("--iface".to_string());
        args.push(iface.to_string());
    }
    args.push("--vpn".to_string());
    args.push(vpn.to_string());
    args.push("--".to_string());
    for file in files {
        args.push(file.to_string_lossy().into_owned());
    }
    args
}

pub fn args_receive(
    out: &str,
    iface: Option<&str>,
    name: Option<&str>,
    vpn: &str,
    enroll: bool,
) -> Vec<String> {
    let mut args = vec!["receive".to_string()];
    if !out.trim().is_empty() {
        args.push("--out".to_string());
        args.push(out.to_string());
    }
    if enroll {
        args.push("--enroll".to_string());
    }
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        args.push("--name".to_string());
        args.push(name.to_string());
    }
    if let Some(iface) = iface.filter(|value| !value.is_empty()) {
        args.push("--iface".to_string());
        args.push(iface.to_string());
    }
    args.push("--vpn".to_string());
    args.push(vpn.to_string());
    args
}

pub fn args_remember(address: &str) -> Vec<String> {
    vec!["remember".to_string(), address.to_string()]
}

pub fn args_mode(mode: &str) -> Vec<String> {
    // Never forward an unexpected mode that could accidentally enable
    // unattended reception; fall back to the explicit-decision mode.
    let mode = match mode {
        "owner" => "owner",
        "ask" => "ask",
        _ => "ask",
    };
    vec!["mode".to_string(), mode.to_string()]
}

pub fn args_forget() -> Vec<String> {
    vec!["forget".to_string()]
}

pub fn args_recover() -> Vec<String> {
    vec!["recover".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn basic_args_builders() {
        assert_eq!(args_status(), strings(&["status"]));
        assert_eq!(args_bonds(), strings(&["bonds"]));
        assert_eq!(
            args_remember("AA:BB:CC:DD:EE:FF"),
            strings(&["remember", "AA:BB:CC:DD:EE:FF"])
        );
        assert_eq!(args_forget(), strings(&["forget"]));
        assert_eq!(args_recover(), strings(&["recover"]));
    }

    #[test]
    fn settings_args_builders() {
        assert_eq!(args_settings(None, None), strings(&["settings"]));
        assert_eq!(
            args_settings(Some("ShareCat"), None),
            strings(&["settings", "--name", "ShareCat"])
        );
        assert_eq!(
            args_settings(None, Some("/home/me/Downloads/ShareCat")),
            strings(&["settings", "--out", "/home/me/Downloads/ShareCat"])
        );
        assert_eq!(
            args_settings(Some("ShareCat"), Some("/out")),
            strings(&["settings", "--name", "ShareCat", "--out", "/out"])
        );
    }

    #[test]
    fn scan_args_clamp_seconds() {
        assert_eq!(args_scan(0), strings(&["scan", "--seconds", "3"]));
        assert_eq!(args_scan(6), strings(&["scan", "--seconds", "6"]));
        assert_eq!(args_scan(30), strings(&["scan", "--seconds", "30"]));
        assert_eq!(args_scan(300), strings(&["scan", "--seconds", "30"]));
    }

    #[test]
    fn send_args_shape_and_file_separator() {
        let files = vec![
            PathBuf::from("/home/me/photo one.jpg"),
            PathBuf::from("/home/me/b.txt"),
        ];
        assert_eq!(
            args_send(
                "AA:BB:CC:DD:EE:FF",
                "Xiaomi",
                Some("wlan0"),
                Some("ShareCat"),
                "keep",
                true,
                &files
            ),
            strings(&[
                "send",
                "--address",
                "AA:BB:CC:DD:EE:FF",
                "--brand",
                "Xiaomi",
                "--5ghz",
                "--name",
                "ShareCat",
                "--iface",
                "wlan0",
                "--vpn",
                "keep",
                "--",
                "/home/me/photo one.jpg",
                "/home/me/b.txt",
            ])
        );

        assert_eq!(
            args_send(
                "AA:BB",
                "",
                None,
                None,
                "auto",
                false,
                &[PathBuf::from("/home/me/a")]
            ),
            strings(&[
                "send",
                "--address",
                "AA:BB",
                "--vpn",
                "auto",
                "--",
                "/home/me/a"
            ])
        );
    }

    #[test]
    fn receive_args_shape() {
        assert_eq!(
            args_receive(
                "/home/me/Downloads/ShareCat",
                Some("wlan0"),
                Some("ShareCat"),
                "keep",
                false
            ),
            strings(&[
                "receive",
                "--out",
                "/home/me/Downloads/ShareCat",
                "--name",
                "ShareCat",
                "--iface",
                "wlan0",
                "--vpn",
                "keep",
            ])
        );
        assert_eq!(
            args_receive("", None, None, "auto", true),
            strings(&["receive", "--enroll", "--vpn", "auto"])
        );
    }

    #[test]
    fn mode_args_only_allow_ask_or_owner() {
        assert_eq!(args_mode("ask"), strings(&["mode", "ask"]));
        assert_eq!(args_mode("owner"), strings(&["mode", "owner"]));
        assert_eq!(args_mode("automatic"), strings(&["mode", "ask"]));
    }

    #[test]
    fn decision_json_is_exact() {
        assert_eq!(decision_line(true), "{\"accept\":true}\n");
        assert_eq!(decision_line(false), "{\"accept\":false}\n");
        assert_eq!(
            serde_json::from_str::<Value>(decision_line(true)).unwrap(),
            json!({"accept": true})
        );
        assert_eq!(
            serde_json::from_str::<Value>(decision_line(false)).unwrap(),
            json!({"accept": false})
        );
    }

    #[test]
    fn event_line_parser_keeps_fields_and_rejects_non_protocol_lines() {
        let event = parse_event_line(
            r#"{"api":1,"event":"device","address":"AA","rssi":null,"supports_5ghz":true}"#,
        )
        .expect("valid event");
        assert_eq!(event["event"], json!("device"));
        assert_eq!(event["rssi"], Value::Null);
        assert_eq!(event["supports_5ghz"], json!(true));

        assert!(parse_event_line("plain diagnostic text").is_none());
        assert!(parse_event_line(r#"{"api":2,"event":"status"}"#).is_none());
        assert!(parse_event_line(r#"{"api":1,"no_event":true}"#).is_none());
        assert!(parse_event_line(r#"["not","an","object"]"#).is_none());
    }

    #[test]
    fn final_finished_validation_requires_ok_last_and_zero_exit() {
        let good = vec![
            json!({"api": 1, "event": "status"}),
            json!({"api": 1, "event": "finished", "ok": true}),
        ];
        assert!(validate_completed(&good, Some(0), "", None).is_ok());

        let error = validate_completed(&good, Some(1), "", None).unwrap_err();
        assert!(error.contains("did not exit cleanly"));
        assert!(validate_completed(&good, None, "", None).is_err());

        let missing_finished = vec![json!({"api": 1, "event": "status"})];
        let error = validate_completed(&missing_finished, Some(0), "", None).unwrap_err();
        assert!(error.contains("finished"));

        let failed = vec![
            json!({"api": 1, "event": "error", "message": "Pair the phone first"}),
            json!({"api": 1, "event": "finished", "ok": false}),
        ];
        let error = validate_completed(&failed, Some(1), "stderr noise", None).unwrap_err();
        assert_eq!(error, "Pair the phone first");

        let trailing_event = vec![
            json!({"api": 1, "event": "finished", "ok": true}),
            json!({"api": 1, "event": "config", "mode": "ask"}),
        ];
        let error = validate_completed(&trailing_event, Some(0), "", None).unwrap_err();
        assert!(error.contains("after its final finished event"));

        let trailing_error = vec![
            json!({"api": 1, "event": "finished", "ok": true}),
            json!({"api": 1, "event": "error", "message": "cleanup failed"}),
        ];
        let error = validate_completed(&trailing_error, Some(0), "", None).unwrap_err();
        assert_eq!(error, "cleanup failed");
    }

    #[test]
    fn failure_message_fallbacks() {
        let error = validate_completed(&[], Some(0), "   ", None).unwrap_err();
        assert!(error.contains("without a final finished event"));

        let error = validate_completed(&[], Some(2), "last stderr line\n", None).unwrap_err();
        assert_eq!(error, "last stderr line");

        let error = validate_completed(&[], Some(0), "", Some("{\"weird\":true}")).unwrap_err();
        assert!(error.contains("Unexpected output from sharectl"));
    }
}
