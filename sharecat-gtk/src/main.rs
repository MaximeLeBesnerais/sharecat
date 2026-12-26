mod backend;

use backend::{OpHandle, ProcMsg};
use gtk::accessible;
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::pango;
use gtk::prelude::*;
use gtk::{
    AlertDialog, Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton,
    CssProvider, DropDown, Entry, EventControllerFocus, EventControllerKey, Expander, FileDialog,
    FlowBox, Grid, HeaderBar, Image, Label, ListBox, ListBoxRow, Orientation, ProgressBar,
    ScrolledWindow, Spinner, Stack, StringList, Window,
};
use gtk4 as gtk;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

const APP_ID: &str = "com.maxime.ShareCat";
const APP_TITLE: &str = "ShareCat";

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Config {
    name: String,
    out: String,
    mode: String,
    owner: Option<String>,
}

impl Config {
    fn apply(&mut self, v: &Value) {
        if let Some(name) = v.get("name").and_then(Value::as_str) {
            self.name = name.to_string();
        }
        if let Some(out) = v.get("out").and_then(Value::as_str) {
            self.out = out.to_string();
        }
        if let Some(mode) = v.get("mode").and_then(Value::as_str) {
            self.mode = mode.to_string();
        }
        if let Some(owner) = v.get("owner") {
            if owner.is_null() {
                self.owner = None;
            } else if let Some(s) = owner.as_str() {
                self.owner = Some(s.to_string());
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Bond {
    address: String,
    name: String,
}

#[derive(Clone, Debug)]
struct Device {
    name: String,
    address: String,
    brand: String,
    sender_id: String,
    rssi: Option<i64>,
    supports_5ghz: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpKind {
    Scan,
    Send,
    Receive,
}

struct ActiveOp {
    id: u64,
    kind: OpKind,
    handle: OpHandle,
    enroll: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    Send,
    Receive(bool),
    Confirm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmdKind {
    Status,
    VpnCheck,
    Check(Launch),
    Settings,
    Bonds,
    SaveSettings,
    Remember,
    ModeOwner,
    ModeAsk,
    Forget,
    Recover,
}

enum UiMsg {
    Proc {
        op_id: u64,
        msg: ProcMsg,
    },
    Cmd {
        kind: CmdKind,
        result: Result<Vec<Value>, String>,
    },
    UpdateAvailable(String),
    UpdateDownload {
        version: String,
        result: Result<(), String>,
    },
}

struct State {
    config: Config,
    interfaces: Vec<String>,
    selected_iface: String,
    vpn_active: Vec<String>,
    unmanaged: Vec<String>,
    recovery_pending: bool,
    op: Option<ActiveOp>,
    scan_running: bool,
    send_has_scanned: bool,
    devices: Vec<Device>,
    selected_device: Option<usize>,
    send_confirming: bool,
    files: Vec<PathBuf>,
    bonds: Vec<Bond>,
    selected_bond: Option<usize>,
    receive_enroll: bool,
    receive_files: Vec<String>,
    receive_offer_active: bool,
    receive_offer_decided: bool,
    receive_decision: Option<bool>,
    offer_dialog: Option<Window>,
    checking: bool,
    vpn_checking: bool,
    status_loaded: bool,
    status_is_error: bool,
    user_cancelled: bool,
    log_send: Vec<String>,
    log_recv: Vec<String>,
    closing: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            config: Config {
                name: "ShareCat".to_string(),
                out: String::new(),
                mode: "ask".to_string(),
                owner: None,
            },
            interfaces: Vec::new(),
            selected_iface: String::new(),
            vpn_active: Vec::new(),
            unmanaged: Vec::new(),
            recovery_pending: false,
            op: None,
            scan_running: false,
            send_has_scanned: false,
            devices: Vec::new(),
            selected_device: None,
            send_confirming: false,
            files: Vec::new(),
            bonds: Vec::new(),
            selected_bond: None,
            receive_enroll: false,
            receive_files: Vec::new(),
            receive_offer_active: false,
            receive_offer_decided: false,
            receive_decision: None,
            offer_dialog: None,
            checking: false,
            vpn_checking: false,
            status_loaded: false,
            status_is_error: false,
            user_cancelled: false,
            log_send: Vec::new(),
            log_recv: Vec::new(),
            closing: false,
        }
    }
}

impl State {
    fn network_blocked(&self) -> bool {
        !self.unmanaged.is_empty() || !self.vpn_active.is_empty() || self.recovery_pending
    }
}

// ---------------------------------------------------------------------------
// In-app updates
// ---------------------------------------------------------------------------

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/MaximeLeBesnerais/sharecat/releases/latest";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let s = raw.trim();
    let s = s
        .strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s);
    let core = s.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    Some(parse_version(a)?.cmp(&parse_version(b)?))
}

fn version_display(raw: &str) -> Option<String> {
    let (major, minor, patch) = parse_version(raw)?;
    Some(format!("v{major}.{minor}.{patch}"))
}

fn update_is_newer(current: &str, latest: &str) -> bool {
    matches!(compare_versions(latest, current), Some(Ordering::Greater))
}

fn ignored_suppresses(latest: &str, ignored: Option<&str>) -> bool {
    let Some(ignored) = ignored else {
        return false;
    };
    matches!(
        compare_versions(latest, ignored),
        Some(Ordering::Less | Ordering::Equal)
    )
}

fn should_notify_update(current: &str, latest: &str, ignored: Option<&str>) -> bool {
    update_is_newer(current, latest) && !ignored_suppresses(latest, ignored)
}

fn parse_latest_tag(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let tag = value.get("tag_name")?.as_str()?.trim();
    (!tag.is_empty()).then(|| tag.to_string())
}

fn parse_ignored_update(data: &str) -> Option<String> {
    let value: Value = serde_json::from_str(data).ok()?;
    let version = value.get("ignored_version")?.as_str()?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

fn config_base_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

fn ignored_update_path() -> Option<PathBuf> {
    Some(
        config_base_dir()?
            .join("mta-share")
            .join("ignored-update.json"),
    )
}

fn load_ignored_version_from(path: &Path) -> Option<String> {
    let data = std::fs::read_to_string(path).ok()?;
    parse_ignored_update(&data)
}

fn save_ignored_version_to(path: &Path, version: &str) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("Invalid config path".to_string());
    };
    std::fs::create_dir_all(parent).map_err(|e| format!("Couldn't create config folder: {e}"))?;
    let payload = serde_json::json!({ "ignored_version": version }).to_string();
    let tmp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("Couldn't save ignored update: {e}"))?;
    file.write_all(payload.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Couldn't save ignored update: {e}"))?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| format!("Couldn't save ignored update: {e}"))
}

fn fetch_latest_release_tag() -> Option<String> {
    let curl = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "10",
            "--connect-timeout",
            "5",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: sharecat-gtk",
            LATEST_RELEASE_URL,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = curl {
        if out.status.success() {
            if let Some(tag) = parse_latest_tag(&out.stdout) {
                return Some(tag);
            }
        }
    }
    let wget = Command::new("wget")
        .args([
            "-qO-",
            "--timeout=10",
            "--header=Accept: application/vnd.github+json",
            "--header=User-Agent: sharecat-gtk",
            LATEST_RELEASE_URL,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !wget.status.success() {
        return None;
    }
    parse_latest_tag(&wget.stdout)
}

fn updater_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".local")
                .join("bin")
                .join("sharecat-auto-update")
        })
}

fn installed_runtime_version() -> Option<String> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    std::fs::read_to_string(
        PathBuf::from(home)
            .join(".local/lib/sharecat/current/VERSION"),
    )
    .ok()
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty())
}

fn run_updater(target_version: &str) -> Result<(), String> {
    let Some(path) = updater_path().filter(|p| p.is_file()) else {
        return Err(
            "The ShareCat updater isn't installed at ~/.local/bin/sharecat-auto-update.".into(),
        );
    };
    let output = Command::new(&path)
        .stdin(Stdio::null())
        .env("SHARECAT_UPDATER_GUI", "1")
        .output()
        .map_err(|e| format!("Couldn't start the updater: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .unwrap_or("");
        if !detail.is_empty() {
            let detail: String = sanitize_detail(detail).chars().take(240).collect();
            return Err(format!("The updater failed: {detail}"));
        }
        return Err("The updater exited with an error.".to_string());
    }
    match installed_runtime_version() {
        Some(installed) if !update_is_newer(target_version, &installed) => Ok(()),
        _ => Err("The update wasn't installed. Please try again.".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Widgets
// ---------------------------------------------------------------------------

struct Widgets {
    compact: bool,
    home_receive_note: Label,
    window: ApplicationWindow,
    stack: Stack,
    back_btn: Button,
    settings_btn: Button,
    status_bar: GtkBox,
    status_spinner: Spinner,
    status_label: Label,

    // update banner
    update_banner: GtkBox,
    update_label: Label,
    update_status: Label,
    update_download_btn: Button,
    update_ignore_btn: Button,
    update_restart_btn: Button,

    // home
    home_name: Label,
    home_mode: Label,
    home_folder: Label,
    home_mode_btn: Button,
    home_folder_btn: Button,
    home_unmanaged: GtkBox,
    home_unmanaged_label: Label,
    home_check_btn: Button,
    home_receive_btn: Button,
    home_send_btn: Button,

    // send form
    send_stack: Stack,
    notice_title: Label,
    notice_detail: Label,
    notice_retry: Button,
    send_scan_btn: Button,
    send_scan_spinner: Spinner,
    send_devices_list: ListBox,
    send_devices_hint: Label,
    send_selected_label: Label,
    send_files_list: ListBox,
    send_files_total: Label,
    send_files_hint: Label,
    send_add_btn: Button,
    send_clear_btn: Button,
    send_vpn_warning: Label,
    send_5ghz_check: CheckButton,
    send_as_label: Label,
    send_iface_label: Label,
    send_btn: Button,
    send_confirm_cancel: Button,
    send_form_status: Label,

    // send run
    send_run_pill: Label,
    send_run_title: Label,
    send_run_sub: Label,
    send_rate: Label,
    send_run_progress: ProgressBar,
    send_run_status: Label,
    send_cancel_btn: Button,
    send_again_btn: Button,
    send_home_btn: Button,

    // receive
    recv_title: Label,
    recv_sub: Label,
    recv_context: Label,
    recv_state_pill: Label,
    recv_status: Label,
    recv_detail: Label,
    recv_progress_card: GtkBox,
    recv_progress_bar: ProgressBar,
    recv_progress_label: Label,
    recv_cancel_btn: Button,
    recv_again_btn: Button,
    recv_home_btn: Button,
    recv_open_btn: Button,

    // settings
    set_scroll: ScrolledWindow,
    set_name_entry: Entry,
    set_out_entry: Entry,
    set_out_btn: Button,
    set_iface_model: StringList,
    set_iface_dd: DropDown,

    set_session_vpn_label: Label,
    set_mode_pill: Label,
    set_owner_label: Label,
    set_bonds_list: ListBox,
    set_bonds_hint: Label,
    set_remember_btn: Button,
    set_owner_btn: Button,
    set_ask_btn: Button,
    set_forget_btn: Button,
    set_trust_status: Label,
    set_enroll_btn: Button,
    set_recovery_box: GtkBox,
    set_recover_btn: Button,
    set_status: Label,
}

struct App {
    sharectl: PathBuf,
    w: Widgets,
    state: RefCell<State>,
    ui_tx: Sender<UiMsg>,
    me: RefCell<Weak<App>>,
    next_op_id: Cell<u64>,
    updating_iface: Cell<bool>,
    updating_lists: Cell<bool>,
    update_version: RefCell<Option<String>>,
    update_busy: Cell<bool>,
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn styled<T: WidgetExt>(widget: T, classes: &[&str]) -> T {
    for c in classes {
        widget.add_css_class(c);
    }
    widget
}

fn label(text: &str, classes: &[&str]) -> Label {
    let l = Label::new(Some(text));
    l.set_xalign(0.0);
    styled(l, classes)
}

fn wrap_label(text: &str, classes: &[&str]) -> Label {
    let l = label(text, classes);
    l.set_wrap(true);
    l.set_wrap_mode(pango::WrapMode::WordChar);
    l
}

fn button_with_label(text: &str, classes: &[&str]) -> Button {
    let b = Button::with_label(text);
    styled(b.clone(), classes);
    b
}

fn icon_button(icon_name: &str, text: &str, classes: &[&str]) -> Button {
    let inner = GtkBox::new(Orientation::Horizontal, 6);
    inner.set_halign(Align::Center);
    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(16);
    inner.append(&icon);
    inner.append(&Label::new(Some(text)));
    let b = Button::new();
    b.set_child(Some(&inner));
    b.update_property(&[accessible::Property::Label(text)]);
    styled(b.clone(), classes);
    b
}

fn set_icon_button_label(btn: &Button, text: &str) {
    if let Some(child) = btn.child().and_then(|c| c.downcast::<GtkBox>().ok()) {
        if let Some(lbl) = child.last_child().and_then(|c| c.downcast::<Label>().ok()) {
            lbl.set_text(text);
        }
    } else {
        btn.set_label(text);
    }
    set_a11y_label(btn, text);
}

fn set_a11y_label<W: IsA<gtk::Accessible>>(widget: &W, text: &str) {
    widget.update_property(&[accessible::Property::Label(text)]);
}

fn set_a11y_desc<W: IsA<gtk::Accessible>>(widget: &W, text: &str) {
    widget.update_property(&[accessible::Property::Description(text)]);
}

fn bind_label<W: IsA<gtk::Widget> + IsA<gtk::Accessible>>(lbl: &Label, target: &W) {
    lbl.set_mnemonic_widget(Some(target));
    target.update_relation(&[accessible::Relation::LabelledBy(&[lbl.upcast_ref()])]);
}

fn set_pill(pill: &Label, text: &str, class: &str) {
    pill.set_text(text);
    for c in ["pill-ok", "pill-warn", "pill-error", "pill-muted"] {
        pill.remove_css_class(c);
    }
    pill.add_css_class(class);
}

fn set_feedback(lbl: &Label, text: &str, tone: &str) {
    lbl.set_text(text);
    lbl.set_visible(!text.is_empty());
    for c in ["label-ok", "label-warn", "label-error", "muted"] {
        lbl.remove_css_class(c);
    }
    if !tone.is_empty() {
        lbl.add_css_class(tone);
    }
}

fn jstr(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn jstr_opt(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(|s| s.to_string())
}

fn ju64(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn jbool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(Value::as_bool)
}

fn jvec_strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn plural(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut idx = 0;
    while value >= 1024.0 && idx + 1 < UNITS.len() {
        value /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[idx])
    }
}

fn shorten_path(path: &str) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if let Ok(rest) = Path::new(path).strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.to_string()
}

fn folder_display_name(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "not set".to_string();
    }
    Path::new(trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| shorten_path(trimmed))
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn signal_label(rssi: Option<i64>) -> Option<&'static str> {
    rssi.map(|r| {
        if r >= -55 {
            "Excellent signal"
        } else if r >= -68 {
            "Good signal"
        } else if r >= -80 {
            "Fair signal"
        } else {
            "Weak signal"
        }
    })
}

fn sanitize_detail(s: &str) -> String {
    s.trim().to_string()
}

// Measure only the streaming interval. GTK may batch several events in one frame.
fn send_rate(v: &Value) -> Option<String> {
    let sent = v.get("bytes_sent")?.as_u64()?;
    let ms = v.get("elapsed_ms")?.as_u64()?;
    if ms == 0 || sent == 0 {
        return None;
    }
    let per_sec = (sent as f64 * 1000.0 / ms as f64).round() as u64;
    Some(format!("Avg  {}/s", human_bytes(per_sec)))
}

// Map raw engine progress messages to short, friendly stages for the UI.
fn send_stage(message: &str) -> &str {
    for (prefix, stage) in [
        ("准备发送", "Preparing…"),
        ("打包文件", "Packing files…"),
        ("服务器启动于端口", "Ready to connect"),
        (
            "连接手机蓝牙",
            "Connecting over Bluetooth — accept pairing on your phone if asked…",
        ),
        ("创建 Wi-Fi Direct", "Starting Wi-Fi Direct…"),
        ("热点已创建", "Wi-Fi Direct ready"),
        ("小米设备预热", "Preparing the phone connection…"),
        ("已获取热点信息", "Sharing connection details…"),
        ("等待手机连接", "Waiting for the phone to connect…"),
        ("已发送文件请求", "Tap Accept on your phone"),
        ("传输完成", "Transfer complete"),
        ("已恢复 Wi-Fi", "Wi-Fi restored"),
    ] {
        if message.starts_with(prefix) {
            return stage;
        }
    }
    message
}

fn parse_send_progress(v: &Value) -> (Option<f64>, String) {
    let total = v
        .get("bytes_total")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| ju64(v, "total"));
    let explicit_sent = v
        .get("bytes_sent")
        .or_else(|| v.get("sent"))
        .or_else(|| v.get("bytes"))
        .and_then(Value::as_u64);
    if let Some(sent) = explicit_sent {
        if total > 0 {
            let frac = (sent as f64 / total as f64).clamp(0.0, 1.0);
            return (
                Some(frac),
                format!(
                    "Sending… {} of {} ({:.0}%)",
                    human_bytes(sent),
                    human_bytes(total),
                    frac * 100.0
                ),
            );
        }
        return (None, format!("Sending… {}", human_bytes(sent)));
    }
    if let Some(pct) = v.get("percent").and_then(Value::as_f64) {
        if (0.0..=100.0).contains(&pct) {
            let frac = (pct / 100.0).clamp(0.0, 1.0);
            let text = if total > 100 {
                format!("Sending… {:.0}% of {}", pct, human_bytes(total))
            } else {
                format!("Sending… {:.0}%", pct)
            };
            return (Some(frac), text);
        }
        if pct > 100.0 && total > 0 {
            let sent = pct as u64;
            let frac = (sent as f64 / total as f64).clamp(0.0, 1.0);
            return (
                Some(frac),
                format!(
                    "Sending… {} of {} ({:.0}%)",
                    human_bytes(sent),
                    human_bytes(total),
                    frac * 100.0
                ),
            );
        }
    }
    (None, "Sending…".to_string())
}

fn build_action_card(icon_name: &str, title: &str, subtitle: &str) -> (Button, Label) {
    let inner = GtkBox::new(Orientation::Horizontal, 16);
    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(22);
    inner.append(&icon);
    let text_box = GtkBox::new(Orientation::Vertical, 5);
    text_box.set_hexpand(true);
    let title_lbl = label(title, &["big-action-title"]);
    title_lbl.set_hexpand(true);
    let sub_lbl = wrap_label(subtitle, &["big-action-subtitle"]);
    sub_lbl.set_hexpand(true);
    text_box.append(&title_lbl);
    text_box.append(&sub_lbl);
    inner.append(&text_box);

    inner.append(&styled(
        Image::from_icon_name("go-next-symbolic"),
        &["muted"],
    ));
    let btn = Button::new();
    btn.set_child(Some(&inner));
    set_a11y_label(&btn, title);
    set_a11y_desc(&btn, subtitle);
    styled(btn.clone(), &["flat", "big-action"]);
    (btn, sub_lbl)
}

fn build_home(w: &mut Widgets) -> GtkBox {
    let page = styled(GtkBox::new(Orientation::Vertical, 12), &["home-page"]);
    page.set_valign(Align::Center);
    page.set_vexpand(true);

    // VPN / network notice (shown only while sharing is blocked)
    let unm = styled(GtkBox::new(Orientation::Horizontal, 10), &["warning-card"]);
    let unm_icon = Image::from_icon_name("dialog-warning-symbolic");
    unm_icon.set_pixel_size(18);
    unm_icon.set_valign(Align::Center);
    styled(unm_icon.clone(), &["warning-icon"]);
    unm.append(&unm_icon);
    w.home_unmanaged_label = wrap_label("", &["small"]);
    w.home_unmanaged_label.set_hexpand(true);
    w.home_unmanaged_label.set_valign(Align::Center);
    unm.append(&w.home_unmanaged_label);
    w.home_check_btn = button_with_label("Check", &["small-button"]);
    w.home_check_btn.set_valign(Align::Center);
    w.home_check_btn
        .set_tooltip_text(Some("Check VPN status again"));
    set_a11y_desc(
        &w.home_check_btn,
        "Checks whether the VPN is off so sharing can start",
    );
    unm.append(&w.home_check_btn);
    unm.set_visible(false);
    w.home_unmanaged = unm.clone();
    page.append(&unm);

    page.append(&label("Share files", &["section-title"]));
    let actions = styled(GtkBox::new(Orientation::Vertical, 0), &["group"]);

    let (receive_btn, note) = build_action_card(
        "go-down-symbolic",
        "Receive from phone",
        "Listen for one incoming transfer.",
    );
    w.home_receive_note = note;
    w.home_receive_btn = receive_btn.clone();
    actions.append(&receive_btn);
    actions.append(&gtk::Separator::new(Orientation::Horizontal));

    let (send_btn, _) = build_action_card(
        "go-up-symbolic",
        "Send to phone",
        "Choose files and a nearby phone.",
    );
    w.home_send_btn = send_btn.clone();
    actions.append(&send_btn);
    page.append(&actions);

    let heading = label("This computer", &["section-title"]);
    heading.set_margin_top(12);
    page.append(&heading);
    let details = styled(GtkBox::new(Orientation::Vertical, 0), &["group"]);
    w.home_name = label("", &["muted"]);
    w.home_mode_btn = button_with_label("", &["flat"]);
    w.home_folder_btn = button_with_label("", &["flat"]);
    w.home_mode_btn
        .set_tooltip_text(Some("Change approval in Settings"));
    set_a11y_label(&w.home_mode_btn, "Change receiving approval");
    set_a11y_label(&w.home_folder_btn, "Open download folder");
    for (title, value, action) in [
        ("Visible name", &w.home_name, None),
        (
            "File approval",
            &w.home_mode,
            Some((&w.home_mode_btn, "preferences-system-symbolic")),
        ),
        (
            "Save folder",
            &w.home_folder,
            Some((&w.home_folder_btn, "folder-open-symbolic")),
        ),
    ] {
        if details.first_child().is_some() {
            details.append(&gtk::Separator::new(Orientation::Horizontal));
        }
        let row = styled(GtkBox::new(Orientation::Horizontal, 14), &["detail"]);
        let caption = label(title, &[]);
        caption.set_hexpand(true);
        row.append(&caption);
        value.set_max_width_chars(28);
        value.set_ellipsize(pango::EllipsizeMode::End);
        row.append(value);
        if let Some((button, icon)) = action {
            row.append(&styled(Image::from_icon_name(icon), &["muted"]));
            button.add_css_class("detail-action");
            button.set_child(Some(&row));
            details.append(button);
        } else {
            details.append(&row);
        }
    }
    page.append(&details);

    page
}

fn build_send(w: &mut Widgets) -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 0);
    styled(page.clone(), &["page"]);

    let stack = Stack::new();
    stack.set_vexpand(true);
    stack.set_hexpand(true);

    // --- form page ---
    let form_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .build();
    let form = GtkBox::new(Orientation::Vertical, 14);
    form.set_margin_bottom(8);
    if w.compact {
        let summary = GtkBox::new(Orientation::Horizontal, 12);
        let icon = Image::from_icon_name("document-send-symbolic");
        icon.set_pixel_size(24);
        styled(icon.clone(), &["picker-icon"]);
        summary.append(&icon);
        let text = GtkBox::new(Orientation::Vertical, 3);
        text.append(&label("Choose a phone", &["hero-title"]));
        w.send_files_total = label("", &["small", "muted"]);
        text.append(&w.send_files_total);
        summary.append(&text);
        form.append(&summary);
    } else {
        form.append(&label("Send to phone", &["hero-title"]));
    }
    form.append(&wrap_label(
        "Turn on Xiaomi Share and keep your phone awake.",
        &["hero-subtitle"],
    ));

    // Moment-of-action Wi-Fi heads-up (moved from Home)
    let wifi_note = styled(GtkBox::new(Orientation::Horizontal, 10), &["info-card"]);
    let wifi_icon = Image::from_icon_name("network-wireless-symbolic");
    wifi_icon.set_pixel_size(18);
    wifi_icon.set_valign(Align::Center);
    styled(wifi_icon.clone(), &["info-icon"]);
    wifi_note.append(&wifi_icon);
    let wifi_text = wrap_label(
        "Sending temporarily disconnects Wi-Fi. We’ll try to reconnect when it finishes.",
        &["small"],
    );
    wifi_text.set_hexpand(true);
    wifi_note.append(&wifi_text);
    if !w.compact {
        form.append(&wifi_note);
    }

    // Devices card
    let dev_card = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);
    let dev_head = GtkBox::new(Orientation::Horizontal, 8);
    dev_head.append(&label("Nearby phones", &["section-title"]));
    let sp = GtkBox::new(Orientation::Horizontal, 0);
    sp.set_hexpand(true);
    dev_head.append(&sp);
    w.send_scan_spinner = Spinner::new();
    w.send_scan_spinner.set_visible(false);
    dev_head.append(&w.send_scan_spinner);
    w.send_scan_btn = icon_button("view-refresh-symbolic", "Scan", &["small-button"]);
    w.send_scan_btn
        .set_tooltip_text(Some("Scan for nearby phones (F5)"));
    dev_head.append(&w.send_scan_btn);
    dev_card.append(&dev_head);

    w.send_devices_hint = wrap_label(
        "Turn on Xiaomi Share, then choose Scan.",
        &["small", "muted"],
    );
    dev_card.append(&w.send_devices_hint);

    w.send_devices_list = ListBox::new();
    w.send_devices_list
        .set_selection_mode(gtk::SelectionMode::Single);
    set_a11y_label(&w.send_devices_list, "Nearby phones");
    styled(w.send_devices_list.clone(), &["device-list"]);
    w.send_devices_list.set_visible(false);
    let dev_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(if w.compact { 148 } else { 40 })
        .max_content_height(170)
        .propagate_natural_height(true)
        .child(&w.send_devices_list)
        .build();
    dev_card.append(&dev_scroll);
    w.send_selected_label = wrap_label("No phone selected.", &["small", "muted"]);
    dev_card.append(&w.send_selected_label);
    form.append(&dev_card);

    // Files card
    let files_card = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);
    let files_head = GtkBox::new(Orientation::Horizontal, 8);
    files_head.append(&label("Files to send", &["section-title"]));
    let sp = GtkBox::new(Orientation::Horizontal, 0);
    sp.set_hexpand(true);
    files_head.append(&sp);
    w.send_add_btn = icon_button("list-add-symbolic", "Add files…", &["small-button"]);
    files_head.append(&w.send_add_btn);
    w.send_clear_btn = button_with_label("Clear", &["small-button"]);
    files_head.append(&w.send_clear_btn);
    files_card.append(&files_head);

    w.send_files_hint = wrap_label(
        "Add photos, videos, or any files you want to share.",
        &["small", "muted"],
    );
    files_card.append(&w.send_files_hint);

    w.send_files_list = ListBox::new();
    w.send_files_list
        .set_selection_mode(gtk::SelectionMode::None);
    set_a11y_label(&w.send_files_list, "Files selected to send");
    styled(w.send_files_list.clone(), &["file-list"]);
    w.send_files_list.set_visible(false);
    let files_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(36)
        .max_content_height(160)
        .propagate_natural_height(true)
        .child(&w.send_files_list)
        .build();
    files_card.append(&files_scroll);
    if !w.compact {
        w.send_files_total = label("", &["small", "muted"]);
        files_card.append(&w.send_files_total);
        form.append(&files_card);
    }

    // Options card
    let opts = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);
    opts.append(&label("Options", &["section-title"]));
    let grid = Grid::builder().column_spacing(14).row_spacing(10).build();
    let mut row = 0;
    let add_label = |grid: &Grid, row: i32, text: &str| -> Label {
        let l = label(text, &[]);
        l.set_width_chars(14);
        grid.attach(&l, 0, row, 1, 1);
        l
    };
    let as_lbl = add_label(&grid, row, "Sending as");
    w.send_as_label = label("ShareCat", &["small"]);
    bind_label(&as_lbl, &w.send_as_label);
    grid.attach(&w.send_as_label, 1, row, 1, 1);
    row += 1;
    let iface_lbl = add_label(&grid, row, "Wi-Fi adapter");
    w.send_iface_label = label("—", &["small"]);
    bind_label(&iface_lbl, &w.send_iface_label);
    grid.attach(&w.send_iface_label, 1, row, 1, 1);
    row += 1;
    let band_lbl = add_label(&grid, row, "Speed");
    w.send_5ghz_check = CheckButton::with_label("Use faster 5 GHz Wi-Fi when supported");
    w.send_5ghz_check.set_active(false);
    bind_label(&band_lbl, &w.send_5ghz_check);
    grid.attach(&w.send_5ghz_check, 1, row, 1, 1);
    opts.append(&grid);
    w.send_vpn_warning = wrap_label(
        "Keep your VPN off until sharing finishes.",
        &["small", "muted"],
    );
    opts.append(&w.send_vpn_warning);
    if !w.compact {
        form.append(&opts);
    }

    let footer = GtkBox::new(Orientation::Horizontal, 12);
    footer.set_margin_top(2);
    let hint_box = GtkBox::new(Orientation::Vertical, 2);
    hint_box.set_hexpand(true);
    hint_box.set_valign(Align::Center);
    w.send_form_status = wrap_label("", &["small", "muted"]);
    hint_box.append(&w.send_form_status);
    footer.append(&hint_box);
    w.send_btn = button_with_label("Send files", &["suggested-action"]);
    w.send_btn.set_valign(Align::Center);
    footer.append(&w.send_btn);
    w.send_confirm_cancel = button_with_label("Cancel", &["small-button"]);
    w.send_confirm_cancel.set_visible(false);
    footer.append(&w.send_confirm_cancel);
    if w.compact {
        w.send_btn.set_label("Send file");
    } else {
        form.append(&footer);
    }

    form_scroll.set_child(Some(&form));
    let form_frame = GtkBox::new(Orientation::Vertical, 10);
    form_frame.append(&form_scroll);
    if w.compact {
        let warning = wrap_label(
            "Wi-Fi disconnects while sending. Keep your VPN off.",
            &["small", "muted"],
        );
        form_frame.append(&warning);
        form_frame.append(&footer);
    }
    stack.add_named(&form_frame, Some("form"));

    // --- run page ---
    let run_wrap = GtkBox::new(Orientation::Vertical, 14);
    run_wrap.set_valign(Align::Start);
    run_wrap.set_margin_top(8);

    let run_head = GtkBox::new(Orientation::Horizontal, 10);
    w.send_run_pill = label("Sending", &["status-pill", "pill-warn"]);
    run_head.append(&w.send_run_pill);
    w.send_rate = label("", &["send-rate"]);
    w.send_rate.set_hexpand(true);
    w.send_rate.set_xalign(1.0);
    run_head.append(&w.send_rate);
    run_wrap.append(&run_head);

    w.send_run_title = wrap_label("Sending…", &["hero-title"]);
    run_wrap.append(&w.send_run_title);
    w.send_run_sub = wrap_label(
        "Keep your phone awake and accept the file on your phone.",
        &["hero-subtitle"],
    );
    run_wrap.append(&w.send_run_sub);

    let run_card = styled(GtkBox::new(Orientation::Vertical, 10), &["progress-card"]);
    w.send_run_progress = ProgressBar::new();
    w.send_run_progress.set_show_text(false);
    styled(w.send_run_progress.clone(), &["progress-bar"]);
    run_card.append(&w.send_run_progress);
    w.send_run_status = wrap_label("Starting…", &["small"]);
    run_card.append(&w.send_run_status);
    run_wrap.append(&run_card);

    let run_buttons = GtkBox::new(Orientation::Horizontal, 10);
    w.send_cancel_btn = button_with_label("Cancel send", &["destructive-action"]);
    run_buttons.append(&w.send_cancel_btn);
    let sp = GtkBox::new(Orientation::Horizontal, 0);
    sp.set_hexpand(true);
    run_buttons.append(&sp);
    w.send_again_btn = button_with_label("Send more", &["suggested-action"]);
    run_buttons.append(&w.send_again_btn);
    w.send_home_btn = button_with_label("Done", &["small-button"]);
    run_buttons.append(&w.send_home_btn);
    run_wrap.append(&run_buttons);

    let run_holder = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&run_wrap)
        .build();
    stack.add_named(&run_holder, Some("run"));
    stack.set_visible_child_name("form");
    if w.compact {
        let notice = GtkBox::new(Orientation::Vertical, 14);
        notice.set_valign(Align::Center);
        notice.append(&w.notice_title);
        notice.append(&w.notice_detail);
        w.notice_retry.set_halign(Align::Start);
        notice.append(&w.notice_retry);
        stack.add_named(&notice, Some("notice"));
    }
    w.send_stack = stack;

    page.append(&w.send_stack);
    page
}

fn build_receive(w: &mut Widgets) -> ScrolledWindow {
    let page = GtkBox::new(Orientation::Vertical, 12);
    styled(page.clone(), &["page"]);

    w.recv_title = label("Receive from phone", &["hero-title"]);
    page.append(&w.recv_title);
    w.recv_sub = wrap_label(
        "Turn on Xiaomi Share on your phone, then pick this PC.",
        &["hero-subtitle"],
    );
    page.append(&w.recv_sub);
    w.recv_context = wrap_label("", &["small", "muted"]);
    page.append(&w.recv_context);

    // One stable status card: state, summary and progress stay in place.
    let status_card = styled(GtkBox::new(Orientation::Vertical, 8), &["card"]);
    let head = GtkBox::new(Orientation::Horizontal, 8);
    w.recv_state_pill = label("Waiting", &["status-pill", "pill-warn"]);
    head.append(&w.recv_state_pill);
    status_card.append(&head);
    w.recv_status = wrap_label("Ready to receive", &["section-title"]);
    status_card.append(&w.recv_status);
    w.recv_detail = wrap_label(
        "Files you accept are saved to this PC.",
        &["small", "muted"],
    );
    status_card.append(&w.recv_detail);

    let prog = GtkBox::new(Orientation::Vertical, 6);
    prog.set_margin_top(4);
    w.recv_progress_label = wrap_label("No file yet.", &["small", "muted"]);
    prog.append(&w.recv_progress_label);
    w.recv_progress_bar = ProgressBar::new();
    w.recv_progress_bar.set_show_text(false);
    styled(w.recv_progress_bar.clone(), &["progress-bar"]);
    prog.append(&w.recv_progress_bar);
    status_card.append(&prog);
    w.recv_progress_card = prog.clone();
    page.append(&status_card);

    let buttons = GtkBox::new(Orientation::Horizontal, 10);
    w.recv_cancel_btn = button_with_label("Stop listening", &["destructive-action"]);
    buttons.append(&w.recv_cancel_btn);
    let sp = GtkBox::new(Orientation::Horizontal, 0);
    sp.set_hexpand(true);
    buttons.append(&sp);
    w.recv_open_btn = icon_button("folder-open-symbolic", "Open folder", &["small-button"]);
    buttons.append(&w.recv_open_btn);
    w.recv_again_btn = button_with_label("Listen again", &["suggested-action"]);
    buttons.append(&w.recv_again_btn);
    w.recv_home_btn = button_with_label("Done", &["small-button"]);
    buttons.append(&w.recv_home_btn);
    page.append(&buttons);

    ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .child(&page)
        .build()
}

fn build_settings(w: &mut Widgets) -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 12);
    styled(page.clone(), &["page"]);
    page.append(&label("Settings", &["hero-title"]));
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .build();
    let body = GtkBox::new(Orientation::Vertical, 14);
    body.set_margin_bottom(8);

    // Recovery alert (only shown when pending)
    let rec_box = styled(GtkBox::new(Orientation::Horizontal, 12), &["warning-card"]);
    let rec_icon = Image::from_icon_name("dialog-warning-symbolic");
    rec_icon.set_pixel_size(20);
    rec_icon.set_valign(Align::Center);
    styled(rec_icon.clone(), &["warning-icon"]);
    rec_box.append(&rec_icon);
    let rec_copy = GtkBox::new(Orientation::Vertical, 2);
    rec_copy.set_hexpand(true);
    rec_copy.append(&label("Your VPN wasn't restored", &["warning-title"]));
    rec_copy.append(&wrap_label(
        "A previous transfer ended before your VPN was restored.",
        &["small"],
    ));
    rec_box.append(&rec_copy);
    w.set_recover_btn = button_with_label("Restore VPN", &["warn-button"]);
    w.set_recover_btn.set_valign(Align::Center);
    rec_box.append(&w.set_recover_btn);
    rec_box.set_visible(false);
    w.set_recovery_box = rec_box.clone();
    body.append(&rec_box);

    // Card 1: Saved preferences (persisted)
    let prefs = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);
    prefs.append(&label("This computer", &["section-title"]));
    let grid = Grid::builder().column_spacing(14).row_spacing(10).build();
    let add_label = |grid: &Grid, row: i32, text: &str| -> Label {
        let l = label(text, &[]);
        l.set_width_chars(14);
        grid.attach(&l, 0, row, 1, 1);
        l
    };
    let name_lbl = add_label(&grid, 0, "Visible name");
    w.set_name_entry = Entry::new();
    w.set_name_entry.set_placeholder_text(Some("ShareCat"));
    w.set_name_entry.set_hexpand(true);
    w.set_name_entry
        .set_tooltip_text(Some("Name shown on your phone (saves automatically)"));
    bind_label(&name_lbl, &w.set_name_entry);
    grid.attach(&w.set_name_entry, 1, 0, 1, 1);

    let out_lbl = add_label(&grid, 1, "Save folder");
    let out_row = GtkBox::new(Orientation::Horizontal, 6);
    w.set_out_entry = Entry::new();
    w.set_out_entry.set_hexpand(true);
    w.set_out_entry
        .set_tooltip_text(Some("Where received files are saved (saves automatically)"));
    bind_label(&out_lbl, &w.set_out_entry);
    out_row.append(&w.set_out_entry);
    w.set_out_btn = button_with_label("Choose…", &["small-button"]);
    out_row.append(&w.set_out_btn);
    grid.attach(&out_row, 1, 1, 1, 1);
    prefs.append(&grid);

    w.set_status = wrap_label("", &["small", "muted"]);
    w.set_status.set_hexpand(true);
    w.set_status.set_visible(false);
    prefs.append(&w.set_status);
    body.append(&prefs);

    // Card 2: Session-only controls (clearly separated!)
    let session = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);

    session.append(&label("Connection options", &["section-title"]));
    session.append(&wrap_label(
        "The adapter choice applies only to this session.",
        &["small", "muted"],
    ));
    let sgrid = Grid::builder().column_spacing(14).row_spacing(10).build();
    let iface_lbl = add_label(&sgrid, 0, "Wi-Fi adapter");
    w.set_iface_model = StringList::new(&[]);
    w.set_iface_dd = DropDown::builder().model(&w.set_iface_model).build();
    bind_label(&iface_lbl, &w.set_iface_dd);
    sgrid.attach(&w.set_iface_dd, 1, 0, 1, 1);

    session.append(&sgrid);

    w.set_session_vpn_label = wrap_label("", &["small", "muted"]);
    session.append(&w.set_session_vpn_label);
    // Card 3: Trusted phones
    let trust = styled(GtkBox::new(Orientation::Vertical, 10), &["card"]);
    let trust_head = GtkBox::new(Orientation::Horizontal, 8);
    trust_head.append(&label("Trusted phones", &["section-title"]));
    let sp = GtkBox::new(Orientation::Horizontal, 0);
    sp.set_hexpand(true);
    trust_head.append(&sp);
    w.set_mode_pill = label("Asks first", &["status-pill", "pill-muted"]);
    trust_head.append(&w.set_mode_pill);
    trust.append(&trust_head);
    w.set_owner_label = wrap_label("No trusted phone saved yet.", &["small"]);
    trust.append(&w.set_owner_label);

    let enroll_row = GtkBox::new(Orientation::Vertical, 6);
    enroll_row.set_margin_top(4);
    enroll_row.append(&label("Trust a phone", &["small", "device-name"]));
    enroll_row.append(&wrap_label(
        "Pair your phone in Bluetooth settings, then accept one file to automatically save future transfers from that phone.",
        &["small", "muted"],
    ));
    w.set_enroll_btn = button_with_label("Trust phone from next incoming file…", &["small-button"]);
    w.set_enroll_btn.set_halign(Align::Start);
    enroll_row.append(&w.set_enroll_btn);
    trust.append(&enroll_row);
    trust.append(&gtk::Separator::new(Orientation::Horizontal));
    trust.append(&label("Paired Bluetooth phones", &["small", "device-name"]));
    w.set_bonds_hint = wrap_label(
        "Pair your phone in system Bluetooth settings first, then select it below.",
        &["small", "muted"],
    );
    trust.append(&w.set_bonds_hint);
    w.set_bonds_list = ListBox::new();
    w.set_bonds_list
        .set_selection_mode(gtk::SelectionMode::Single);
    set_a11y_label(&w.set_bonds_list, "Paired Bluetooth phones");
    styled(w.set_bonds_list.clone(), &["device-list"]);
    let bonds_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(160)
        .max_content_height(260)
        .propagate_natural_height(true)
        .child(&w.set_bonds_list)
        .build();
    trust.append(&bonds_scroll);

    // Wrapping responsive button bar
    let flow = FlowBox::new();
    flow.set_selection_mode(gtk::SelectionMode::None);
    flow.set_row_spacing(8);
    flow.set_column_spacing(8);
    flow.set_min_children_per_line(1);
    flow.set_max_children_per_line(4);
    flow.set_homogeneous(false);
    styled(flow.clone(), &["flow-actions"]);

    w.set_remember_btn = button_with_label("Remember selected", &["small-button"]);
    w.set_owner_btn = button_with_label("Auto-accept from trusted", &["small-button"]);
    w.set_ask_btn = button_with_label("Ask every time", &["small-button"]);
    w.set_forget_btn = button_with_label("Forget phone", &["destructive-action", "small-button"]);
    for b in [
        &w.set_remember_btn,
        &w.set_owner_btn,
        &w.set_ask_btn,
        &w.set_forget_btn,
    ] {
        flow.insert(b, -1);
        if let Some(child) = b.parent() {
            child.set_focusable(false);
        }
    }
    trust.append(&flow);

    w.set_trust_status = wrap_label("", &["small", "muted"]);
    w.set_trust_status.set_visible(false);
    trust.append(&w.set_trust_status);

    trust.append(&wrap_label(
        "Auto-accept recognizes your phone by its Bluetooth pairing address before Wi-Fi setup. If you ever re-pair or replace that phone, forget it here first. Test with another phone before leaving auto-accept on.",
        &["small", "muted"],
    ));

    body.append(&trust);
    body.append(&session);

    // Friendly About section (no technical paths or logs)
    let about_exp = Expander::new(Some("About ShareCat"));
    let about = styled(GtkBox::new(Orientation::Vertical, 6), &["card"]);
    about.set_margin_top(6);
    about.append(&wrap_label(
        "Share files directly with your phone over Wi-Fi. No account or cloud needed.",
        &["small", "muted"],
    ));
    about_exp.set_child(Some(&about));
    body.append(&about_exp);

    scroll.set_child(Some(&body));
    page.append(&scroll);
    w.set_scroll = scroll;
    page
}

fn build_ui(app: &Application, compact: bool) -> (Widgets, Stack) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title(APP_TITLE)
        .default_width(if compact { 500 } else { 760 })
        .default_height(if compact { 560 } else { 680 })
        .build();

    let stack = Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(160)
        .vexpand(true)
        .hexpand(true)
        .build();

    let mut w = Widgets {
        compact,
        home_receive_note: Label::new(None),
        window: window.clone(),
        stack: stack.clone(),
        back_btn: Button::from_icon_name("go-previous-symbolic"),
        settings_btn: Button::from_icon_name("preferences-system-symbolic"),
        status_bar: GtkBox::new(Orientation::Horizontal, 8),
        status_spinner: Spinner::new(),
        status_label: Label::new(Some("Ready")),
        update_banner: GtkBox::new(Orientation::Vertical, 8),
        update_label: Label::new(None),
        update_status: Label::new(None),
        update_download_btn: Button::new(),
        update_ignore_btn: Button::new(),
        update_restart_btn: Button::new(),
        home_name: Label::new(None),
        home_mode: Label::new(None),
        home_folder: Label::new(None),
        home_mode_btn: Button::new(),
        home_folder_btn: Button::new(),
        home_unmanaged: GtkBox::new(Orientation::Horizontal, 0),
        home_unmanaged_label: Label::new(None),
        home_check_btn: Button::new(),
        home_receive_btn: Button::new(),
        home_send_btn: Button::new(),
        send_stack: Stack::new(),
        notice_title: wrap_label("", &["hero-title"]),
        notice_detail: wrap_label("", &["hero-subtitle"]),
        notice_retry: button_with_label("Check again", &["suggested-action"]),
        send_scan_btn: Button::new(),
        send_scan_spinner: Spinner::new(),
        send_devices_list: ListBox::new(),
        send_devices_hint: Label::new(None),
        send_selected_label: Label::new(None),
        send_files_list: ListBox::new(),
        send_files_total: Label::new(None),
        send_files_hint: Label::new(None),
        send_add_btn: Button::new(),
        send_clear_btn: Button::new(),
        send_vpn_warning: Label::new(None),
        send_5ghz_check: CheckButton::new(),
        send_as_label: Label::new(None),
        send_iface_label: Label::new(None),
        send_btn: Button::new(),
        send_confirm_cancel: Button::new(),
        send_form_status: Label::new(None),
        send_run_pill: Label::new(None),
        send_run_title: Label::new(None),
        send_run_sub: Label::new(None),
        send_rate: Label::new(None),
        send_run_progress: ProgressBar::new(),
        send_run_status: Label::new(None),
        send_cancel_btn: Button::new(),
        send_again_btn: Button::new(),
        send_home_btn: Button::new(),
        recv_title: Label::new(None),
        recv_sub: Label::new(None),
        recv_context: Label::new(None),
        recv_state_pill: Label::new(None),
        recv_status: Label::new(None),
        recv_detail: Label::new(None),
        recv_progress_card: GtkBox::new(Orientation::Vertical, 0),
        recv_progress_bar: ProgressBar::new(),
        recv_progress_label: Label::new(None),
        recv_cancel_btn: Button::new(),
        recv_again_btn: Button::new(),
        recv_home_btn: Button::new(),
        recv_open_btn: Button::new(),
        set_scroll: ScrolledWindow::new(),
        set_name_entry: Entry::new(),
        set_out_entry: Entry::new(),
        set_out_btn: Button::new(),
        set_iface_model: StringList::new(&[]),
        set_iface_dd: DropDown::from_strings(&[]),

        set_session_vpn_label: Label::new(None),
        set_mode_pill: Label::new(None),
        set_owner_label: Label::new(None),
        set_bonds_list: ListBox::new(),
        set_bonds_hint: Label::new(None),
        set_remember_btn: Button::new(),
        set_owner_btn: Button::new(),
        set_ask_btn: Button::new(),
        set_forget_btn: Button::new(),
        set_trust_status: Label::new(None),
        set_enroll_btn: Button::new(),
        set_recovery_box: GtkBox::new(Orientation::Horizontal, 0),
        set_recover_btn: Button::new(),
        set_status: Label::new(None),
    };

    let home = build_home(&mut w);
    let send = build_send(&mut w);
    let receive = build_receive(&mut w);
    let settings = build_settings(&mut w);
    if compact {
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        w.send_stack.set_hhomogeneous(false);
        w.send_stack.set_vhomogeneous(false);
        window.add_css_class("picker");
    }
    stack.add_named(&home, Some("home"));
    stack.add_named(&send, Some("send"));
    stack.add_named(&receive, Some("receive"));
    stack.add_named(&settings, Some("settings"));
    stack.set_visible_child_name(if compact { "send" } else { "home" });

    // Header bar
    let header = HeaderBar::new();
    styled(header.clone(), &["app-header"]);
    header.set_title_widget(Some(&label(APP_TITLE, &["app-title"])));
    w.back_btn.set_tooltip_text(Some("Back to Home (Esc)"));
    set_a11y_label(&w.back_btn, "Back to Home");
    w.back_btn.set_visible(false);
    w.settings_btn
        .set_tooltip_text(Some("Settings & trusted phones (Ctrl+,)"));
    set_a11y_label(&w.settings_btn, "Settings");
    w.settings_btn.set_margin_end(6);
    if !compact {
        header.pack_start(&w.back_btn);
        header.pack_end(&w.settings_btn);
    }
    window.set_titlebar(Some(&header));

    // Global status bar — hidden on idle Home so the screen feels calm and clean
    let status_bar = styled(GtkBox::new(Orientation::Horizontal, 8), &["status-bar"]);
    w.status_spinner.set_visible(false);
    status_bar.append(&w.status_spinner);
    w.status_label.set_xalign(0.0);
    w.status_label.set_hexpand(true);
    w.status_label.set_ellipsize(pango::EllipsizeMode::End);
    styled(w.status_label.clone(), &["small"]);
    status_bar.append(&w.status_label);
    status_bar.set_visible(false);
    w.status_bar = status_bar.clone();

    // Update banner — hidden unless a newer GitHub release is available
    let update_banner = styled(GtkBox::new(Orientation::Vertical, 8), &["update-banner"]);
    update_banner.set_margin_top(10);
    update_banner.set_margin_start(16);
    update_banner.set_margin_end(16);
    let update_top = GtkBox::new(Orientation::Horizontal, 10);
    let update_icon = Image::from_icon_name("software-update-available-symbolic");
    update_icon.set_pixel_size(18);
    update_icon.set_valign(Align::Center);
    styled(update_icon.clone(), &["update-icon"]);
    update_top.append(&update_icon);
    w.update_label = wrap_label("", &["small"]);
    w.update_label.set_hexpand(true);
    w.update_label.set_valign(Align::Center);
    update_top.append(&w.update_label);
    update_banner.append(&update_top);
    let update_actions = GtkBox::new(Orientation::Horizontal, 8);
    w.update_status = wrap_label("", &["small", "muted"]);
    w.update_status.set_hexpand(true);
    w.update_status.set_valign(Align::Center);
    w.update_status.set_visible(false);
    update_actions.append(&w.update_status);
    w.update_restart_btn = button_with_label("Restart", &["small-button", "suggested-action"]);
    w.update_restart_btn.set_visible(false);
    update_actions.append(&w.update_restart_btn);
    w.update_download_btn = button_with_label("Download", &["small-button"]);
    w.update_download_btn.set_valign(Align::Center);
    w.update_download_btn
        .set_tooltip_text(Some("Download and install the new release"));
    update_actions.append(&w.update_download_btn);
    w.update_ignore_btn = button_with_label("Ignore until next", &["small-button", "flat"]);
    w.update_ignore_btn.set_valign(Align::Center);
    w.update_ignore_btn
        .set_tooltip_text(Some("Hide this version until a newer release exists"));
    update_actions.append(&w.update_ignore_btn);
    update_banner.append(&update_actions);
    update_banner.set_visible(false);
    w.update_banner = update_banner.clone();

    let outer = GtkBox::new(Orientation::Vertical, 0);
    outer.append(&w.update_banner);
    outer.append(&stack);
    outer.append(&status_bar);
    window.set_child(Some(&outer));
    (w, stack)
}

// ---------------------------------------------------------------------------
// App logic
// ---------------------------------------------------------------------------

impl App {
    fn new(sharectl: PathBuf, w: Widgets, stack: Stack) -> Rc<Self> {
        let _ = stack;
        let (tx, rx) = mpsc::channel::<UiMsg>();
        let app = Rc::new(Self {
            sharectl,
            w,
            state: RefCell::new(State::default()),
            ui_tx: tx,
            me: RefCell::new(Weak::new()),
            next_op_id: Cell::new(1),
            updating_iface: Cell::new(false),
            updating_lists: Cell::new(false),
            update_version: RefCell::new(None),
            update_busy: Cell::new(false),
        });
        *app.me.borrow_mut() = Rc::downgrade(&app);
        app.wire();
        let app_loop = app.clone();
        glib::timeout_add_local(Duration::from_millis(40), move || {
            while let Ok(msg) = rx.try_recv() {
                app_loop.handle_ui_msg(msg);
            }
            glib::ControlFlow::Continue
        });
        // Initial loading: read-only status/settings/bonds; never start a listener.
        app.refresh_all();
        // Check the latest GitHub release in the background; failures stay silent.
        let update_tx = app.ui_tx.clone();
        std::thread::spawn(move || {
            let Some(tag) = fetch_latest_release_tag() else {
                return;
            };
            if !update_is_newer(CURRENT_VERSION, &tag) {
                return;
            }
            let ignored = ignored_update_path().and_then(|p| load_ignored_version_from(&p));
            if !should_notify_update(CURRENT_VERSION, &tag, ignored.as_deref()) {
                return;
            }
            let Some(version) = version_display(&tag) else {
                return;
            };
            let _ = update_tx.send(UiMsg::UpdateAvailable(version));
        });
        app
    }

    fn wire(self: &Rc<Self>) {
        let app = self.clone();
        self.w
            .notice_retry
            .connect_clicked(move |_| app.show_send());
        let app = self.clone();
        self.w.back_btn.connect_clicked(move |_| app.go_home());

        let app = self.clone();
        self.w.settings_btn.connect_clicked(move |_| {
            if app.state.borrow().op.is_none() {
                app.show_page("settings");
            }
        });

        let app = self.clone();
        self.w.home_mode_btn.connect_clicked(move |_| {
            if app.state.borrow().op.is_none() {
                app.show_page("settings");
                app.w.set_enroll_btn.grab_focus();
            }
        });

        let app = self.clone();
        self.w.home_folder_btn.connect_clicked(move |_| {
            app.open_receive_folder();
        });

        let app = self.clone();
        self.w.home_receive_btn.connect_clicked(move |_| {
            app.request_receive(false);
        });
        let app = self.clone();
        self.w.home_send_btn.connect_clicked(move |_| {
            app.show_send();
        });
        let app = self.clone();
        self.w.home_check_btn.connect_clicked(move |_| {
            app.check_vpn();
        });

        let app = self.clone();
        self.w.update_download_btn.connect_clicked(move |_| {
            app.start_update_download();
        });
        let app = self.clone();
        self.w.update_ignore_btn.connect_clicked(move |_| {
            app.ignore_update();
        });
        let app = self.clone();
        self.w.update_restart_btn.connect_clicked(move |_| {
            app.restart_for_update();
        });

        self.wire_send();
        self.wire_receive();
        self.wire_settings();
        self.wire_shortcuts();

        let app = self.clone();
        self.w.window.connect_close_request(move |_| {
            let offer_active = {
                let st = app.state.borrow();
                st.receive_offer_active && !st.receive_offer_decided
            };
            if offer_active {
                app.send_decision_with_close(false, true);
            }
            let mut st = app.state.borrow_mut();
            let dialog = st.offer_dialog.take();
            drop(st);
            if let Some(dialog) = dialog {
                dialog.close();
            }
            let mut st = app.state.borrow_mut();
            st.closing = true;
            if st.op.is_some() {
                if let Some(op) = &st.op {
                    let _ = op.handle.cancel();
                }
                drop(st);
                app.set_status("Stopping operation before exit…", true);
                // Keep draining the child until Wi-Fi cleanup reports its result.
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    fn wire_shortcuts(self: &Rc<Self>) {
        let ctrl = EventControllerKey::new();
        let app = self.clone();
        ctrl.connect_key_pressed(move |_, key, _, mods| {
            let has_ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            if has_ctrl && matches!(key, gdk::Key::q | gdk::Key::Q) {
                app.w.window.close();
                return glib::Propagation::Stop;
            }
            if !app.w.compact && has_ctrl && key == gdk::Key::comma {
                if app.state.borrow().op.is_none() {
                    app.show_page("settings");
                }
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::F5 || (has_ctrl && matches!(key, gdk::Key::r | gdk::Key::R)) {
                if app.state.borrow().op.is_none() {
                    let page = app.current_page();
                    if page == "send"
                        && app.w.send_stack.visible_child_name().as_deref() == Some("form")
                    {
                        app.show_send();
                    } else {
                        app.refresh_all();
                    }
                }
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape {
                if app.state.borrow().op.is_none() && app.current_page() != "home" {
                    app.go_home();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        self.w.window.add_controller(ctrl);
    }

    fn current_page(&self) -> String {
        self.w
            .stack
            .visible_child_name()
            .map(|s| s.to_string())
            .unwrap_or_default()
    }

    fn open_receive_folder(&self) {
        let out = self.state.borrow().config.out.clone();
        if out.trim().is_empty() {
            return;
        }
        if let Err(e) = Command::new("xdg-open").arg(&out).spawn() {
            self.set_status_error(&format!("Could not open folder: {e}"));
        }
    }

    fn handle_ui_msg(&self, msg: UiMsg) {
        match msg {
            UiMsg::Proc { op_id, msg } => {
                let kind = self
                    .state
                    .borrow()
                    .op
                    .as_ref()
                    .filter(|o| o.id == op_id)
                    .map(|o| o.kind);
                let Some(kind) = kind else {
                    return;
                };
                match msg {
                    ProcMsg::Stdout(v) => self.handle_event(kind, v),
                    ProcMsg::StdoutInvalid(line) => {
                        self.log(kind, format!("[stdout] {line}"));
                    }
                    ProcMsg::Stderr(line) => {
                        self.log(kind, format!("[stderr] {line}"));
                    }
                    ProcMsg::Exited {
                        code,
                        success,
                        final_finished_ok,
                        error,
                    } => {
                        self.handle_exit(kind, op_id, code, success, final_finished_ok, error);
                    }
                }
            }
            UiMsg::Cmd { kind, result } => self.handle_cmd(kind, result),
            UiMsg::UpdateAvailable(version) => self.show_update_banner(version),
            UiMsg::UpdateDownload { version, result } => {
                self.finish_update_download(version, result)
            }
        }
    }

    fn set_update_status(&self, text: &str, tone: &str) {
        for c in ["muted", "label-ok", "label-error"] {
            self.w.update_status.remove_css_class(c);
        }
        if !tone.is_empty() {
            self.w.update_status.add_css_class(tone);
        }
        self.w.update_status.set_text(text);
        self.w.update_status.set_visible(!text.is_empty());
    }

    fn show_update_banner(&self, version: String) {
        let ignored = ignored_update_path().and_then(|p| load_ignored_version_from(&p));
        if ignored_suppresses(&version, ignored.as_deref()) {
            return;
        }
        *self.update_version.borrow_mut() = Some(version.clone());
        self.w
            .update_label
            .set_text(&format!("Update available — ShareCat {version} is available."));
        self.w.update_download_btn.set_label("Download");
        self.w.update_download_btn.set_sensitive(true);
        self.w.update_download_btn.set_visible(true);
        self.w.update_ignore_btn.set_sensitive(true);
        self.w.update_ignore_btn.set_visible(true);
        self.w.update_restart_btn.set_visible(false);
        self.set_update_status("", "");
        self.w.update_banner.set_visible(true);
    }

    fn ignore_update(&self) {
        let Some(version) = self.update_version.borrow().clone() else {
            self.w.update_banner.set_visible(false);
            return;
        };
        let Some(path) = ignored_update_path() else {
            self.set_update_status("Couldn't save your choice: no config folder.", "label-error");
            return;
        };
        match save_ignored_version_to(&path, &version) {
            Ok(()) => {
                self.w.update_banner.set_visible(false);
            }
            Err(e) => {
                self.set_update_status(&format!("Couldn't save your choice: {e}"), "label-error");
            }
        }
    }

    fn start_update_download(&self) {
        if self.update_busy.get() {
            return;
        }
        let Some(version) = self.update_version.borrow().clone() else {
            return;
        };
        self.update_busy.set(true);
        self.w.update_download_btn.set_sensitive(false);
        self.w.update_ignore_btn.set_sensitive(false);
        self.w.update_download_btn.set_label("Downloading…");
        self.set_update_status("Downloading update in the background…", "muted");
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let result = run_updater(&version);
            let _ = tx.send(UiMsg::UpdateDownload { version, result });
        });
    }

    fn finish_update_download(&self, version: String, result: Result<(), String>) {
        self.update_busy.set(false);
        match result {
            Ok(()) => {
                self.w.update_label.set_text(&format!(
                    "Update installed — restart ShareCat to use {version}."
                ));
                self.w.update_ignore_btn.set_visible(false);
                self.w.update_download_btn.set_visible(false);
                self.set_update_status("", "");
                if self.w.compact {
                    self.w.update_restart_btn.set_visible(false);
                    self.set_update_status("Restart ShareCat to use the update.", "label-ok");
                } else {
                    self.w.update_restart_btn.set_visible(true);
                }
            }
            Err(e) => {
                self.w.update_download_btn.set_label("Download");
                self.w.update_download_btn.set_sensitive(true);
                self.w.update_ignore_btn.set_sensitive(true);
                self.set_update_status(&e, "label-error");
            }
        }
    }

    fn restart_for_update(&self) {
        if self.state.borrow().op.is_some() {
            self.set_update_status(
                "Finish the current transfer before restarting.",
                "label-error",
            );
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                self.set_update_status(
                    &format!("Couldn't restart automatically: {e}"),
                    "label-error",
                );
                return;
            }
        };
        // Start the replacement after this single-instance window has exited.
        let spawn = Command::new("sh")
            .arg("-c")
            .arg("sleep 0.4; exec \"$1\"")
            .arg("sh")
            .arg(&exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawn {
            Ok(_) => {
                self.w.window.close();
            }
            Err(e) => {
                self.set_update_status(
                    &format!("Couldn't restart automatically: {e}"),
                    "label-error",
                );
            }
        }
    }

    fn log(&self, kind: OpKind, line: String) {
        let clipped: String = line.chars().take(500).collect();
        let mut st = self.state.borrow_mut();
        let log = match kind {
            OpKind::Scan | OpKind::Send => &mut st.log_send,
            OpKind::Receive => &mut st.log_recv,
        };
        log.push(clipped);
        if log.len() > 350 {
            let drop_n = log.len() - 350;
            log.drain(0..drop_n);
        }
    }

    fn set_status(&self, text: &str, spinning: bool) {
        self.state.borrow_mut().status_is_error = false;
        self.w.status_bar.remove_css_class("status-bar-error");
        self.w.status_label.set_text(text);
        self.w.status_spinner.set_visible(spinning);
        if spinning {
            self.w.status_spinner.start();
        } else {
            self.w.status_spinner.stop();
        }
        self.update_status_bar_visibility();
    }

    fn set_status_error(&self, text: &str) {
        self.state.borrow_mut().status_is_error = true;
        self.w.status_bar.add_css_class("status-bar-error");
        self.w.status_label.set_text(text);
        self.w.status_spinner.stop();
        self.w.status_spinner.set_visible(false);
        self.update_status_bar_visibility();
    }

    fn update_status_bar_visibility(&self) {
        let st = self.state.borrow();
        let on_home = self.current_page() == "home";
        let busy = st.op.is_some() || st.checking || st.vpn_checking;
        let is_err = st.status_is_error;
        drop(st);
        let text = self.w.status_label.text();
        let spinning = self.w.status_spinner.is_visible();
        let show = if self.w.compact {
            // The transfer card and the VPN page already show their own status.
            self.w.send_stack.visible_child_name().as_deref() == Some("form") && is_err
        } else if on_home {
            busy || is_err || (spinning && !text.starts_with("Refreshing"))
        } else {
            busy || is_err || spinning || (!text.is_empty() && text.as_str() != "Ready")
        };
        self.w.status_bar.set_visible(show);
    }

    fn show_error(&self, title: &str, detail: &str) {
        let detail = sanitize_detail(detail);
        if self.w.compact {
            self.w.notice_title.set_text(title);
            self.w.notice_detail.set_text(&detail);
            self.w.notice_retry.set_sensitive(true);
            self.w.send_stack.set_visible_child_name("notice");
            self.w.notice_retry.grab_focus();
            return;
        }
        let d = AlertDialog::builder()
            .modal(true)
            .message(title)
            .detail(&detail)
            .buttons(["OK"])
            .build();
        d.show(Some(&self.w.window));
    }

    fn show_page(&self, name: &str) {
        self.w.stack.set_visible_child_name(name);
        let on_home = name == "home";
        let busy = self.state.borrow().op.is_some();
        self.w.back_btn.set_visible(!on_home);
        self.w.back_btn.set_sensitive(!busy);
        self.w.settings_btn.set_visible(name != "settings");
        self.w.settings_btn.set_sensitive(!busy);
        if name == "send" {
            self.update_send_ui();
        } else if name == "settings" {
            if self.w.set_name_entry.text().is_empty() && self.w.set_out_entry.text().is_empty() {
                self.populate_settings_entries();
            }
            self.update_settings_ui();
        } else if name == "home" {
            self.update_home_ui();
        }
        self.update_status_bar_visibility();
    }

    fn go_home(&self) {
        if self.w.compact {
            self.w.window.close();
            return;
        }
        if self.state.borrow().op.is_some() {
            return;
        }
        self.show_page("home");
        self.refresh_all();
    }

    // -----------------------------------------------------------------------
    // One-shot commands
    // -----------------------------------------------------------------------

    fn spawn_cmd(&self, kind: CmdKind, args: Vec<String>) {
        let sc = self.sharectl.clone();
        let tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            let result = backend::run_command(&sc, &args);
            let _ = tx.send(UiMsg::Cmd { kind, result });
        });
    }

    fn refresh_all(&self) {
        self.set_status("Refreshing status…", true);
        self.refresh_after_op();
    }

    fn refresh_after_op(&self) {
        self.spawn_cmd(CmdKind::Status, backend::args_status());
        self.spawn_cmd(CmdKind::Settings, backend::args_settings(None, None));
        self.spawn_cmd(CmdKind::Bonds, backend::args_bonds());
    }

    fn handle_cmd(&self, kind: CmdKind, result: Result<Vec<Value>, String>) {
        match kind {
            CmdKind::Check(action) => {
                self.state.borrow_mut().checking = false;
                self.w.send_stack.set_sensitive(true);
                if self.state.borrow().closing {
                    return;
                }
                self.update_nav();
                self.set_status("Ready", false);
                let status = result.and_then(|events| {
                    events
                        .into_iter()
                        .find(|e| jstr(e, "event") == "status")
                        .ok_or_else(|| "Missing network status".to_string())
                });
                let blocked = status.and_then(|ev| {
                    let reason = network_block(&ev)?;
                    self.apply_status_event(&ev);
                    Ok(reason)
                });
                let (title, detail) = match blocked {
                    Ok(None) => {
                        match action {
                            Launch::Send => self.open_send_form(),
                            Launch::Confirm => self.confirm_checked(),
                            Launch::Receive(enroll) => self.start_receive(enroll),
                        }
                        return;
                    }
                    Ok(Some(reason)) => ("Sharing is paused", reason),
                    Err(e) => ("Couldn’t check your VPN", sanitize_detail(&e)),
                };
                if self.w.compact {
                    self.show_error(title, &detail);
                    return;
                }
                let dialog = AlertDialog::builder()
                    .modal(true)
                    .message(title)
                    .detail(&detail)
                    .buttons(["Cancel", "Check again"])
                    .cancel_button(0)
                    .default_button(0)
                    .build();
                let app = self.rc();
                dialog.choose(
                    Some(&self.w.window),
                    None::<&gio::Cancellable>,
                    move |answer| {
                        if matches!(answer, Ok(1)) {
                            app.check_network(action);
                        }
                    },
                );
            }
            CmdKind::VpnCheck => {
                self.state.borrow_mut().vpn_checking = false;
                match result {
                    Ok(events) => {
                        if let Some(ev) = events.iter().rev().find(|e| jstr(e, "event") == "status")
                        {
                            self.apply_status_event(ev);
                        }
                        if self.state.borrow().op.is_none() {
                            self.w.status_spinner.stop();
                            self.w.status_spinner.set_visible(false);
                            let blocked = self.state.borrow().network_blocked();
                            self.set_status(
                                if blocked {
                                    "VPN is still on."
                                } else {
                                    "Ready to share."
                                },
                                false,
                            );
                        }
                        self.update_nav();
                    }
                    Err(e) => {
                        self.set_status_error("Couldn't check the VPN. Try again.");
                        self.show_error("Couldn't check the VPN", &e);
                        self.update_nav();
                    }
                }
            }
            CmdKind::Status => match result {
                Ok(events) => {
                    if let Some(ev) = events.iter().rev().find(|e| jstr(e, "event") == "status") {
                        self.apply_status_event(ev);
                    }
                    if self.state.borrow().op.is_none()
                        && self.w.status_label.text().starts_with("Refreshing")
                    {
                        self.set_status("Ready", false);
                    } else if self.state.borrow().op.is_none() {
                        self.w.status_spinner.stop();
                        self.w.status_spinner.set_visible(false);
                        self.update_status_bar_visibility();
                    }
                    self.update_settings_ui();
                }
                Err(e) => {
                    self.set_status_error("Couldn't check status. Press F5 to retry.");
                    self.show_error("Couldn't check status", &e);
                }
            },
            CmdKind::Settings => match result {
                Ok(events) => {
                    if let Some(ev) = events.iter().find(|e| jstr(e, "event") == "config") {
                        self.apply_config_event(ev);
                    }
                    self.populate_settings_entries();
                    self.update_settings_ui();
                }
                Err(e) => {
                    set_feedback(
                        &self.w.set_status,
                        &format!("Couldn't load preferences: {e}"),
                        "label-error",
                    );
                }
            },
            CmdKind::Bonds => match result {
                Ok(events) => {
                    let bonds: Vec<Bond> = events
                        .iter()
                        .filter(|e| jstr(e, "event") == "bond")
                        .map(|e| Bond {
                            address: jstr(e, "address"),
                            name: jstr(e, "name"),
                        })
                        .collect();
                    {
                        let mut st = self.state.borrow_mut();
                        let prev = st
                            .selected_bond
                            .and_then(|i| st.bonds.get(i))
                            .map(|b| b.address.clone());
                        st.bonds = bonds;
                        st.selected_bond =
                            prev.and_then(|a| st.bonds.iter().position(|b| b.address == a));
                    }
                    self.update_bonds_ui();
                    self.update_settings_ui();
                    self.update_home_ui();
                }
                Err(e) => {
                    self.w
                        .set_bonds_hint
                        .set_text(&format!("Couldn't load paired Bluetooth phones: {e}"));
                }
            },
            CmdKind::SaveSettings => match result {
                Ok(events) => {
                    if let Some(ev) = events.iter().find(|e| jstr(e, "event") == "config") {
                        self.apply_config_event(ev);
                    }
                    self.populate_settings_entries();
                    self.set_status("Preferences saved.", false);
                    set_feedback(&self.w.set_status, "Preferences saved.", "label-ok");
                    self.refresh_after_op();
                }
                Err(e) => {
                    set_feedback(
                        &self.w.set_status,
                        &format!("Couldn't save: {e}"),
                        "label-error",
                    );
                    self.show_error("Couldn't save preferences", &e);
                }
            },
            CmdKind::Remember | CmdKind::ModeOwner | CmdKind::ModeAsk | CmdKind::Forget => {
                match result {
                    Ok(events) => {
                        if let Some(ev) = events.iter().find(|e| jstr(e, "event") == "config") {
                            self.apply_config_event(ev);
                        }
                        let msg = match kind {
                            CmdKind::Remember => {
                                "Phone remembered. Files will still ask before saving."
                            }
                            CmdKind::ModeOwner => "Auto-accept turned on for your trusted phone.",
                            CmdKind::ModeAsk => "You'll be asked before every incoming file.",
                            CmdKind::Forget => {
                                "Trusted phone removed. Files will ask before saving."
                            }
                            _ => "Updated.",
                        };
                        self.set_status(msg, false);
                        set_feedback(&self.w.set_trust_status, msg, "label-ok");
                        self.refresh_after_op();
                    }
                    Err(e) => {
                        set_feedback(
                            &self.w.set_trust_status,
                            &format!("Couldn't update: {e}"),
                            "label-error",
                        );
                        self.show_error("Couldn't update trusted phone", &e);
                    }
                }
            }
            CmdKind::Recover => match result {
                Ok(_) => {
                    self.set_status("VPN restored.", false);
                    self.refresh_all();
                }
                Err(e) => {
                    self.set_status_error("Couldn't restore VPN.");
                    self.show_error("Couldn't restore VPN", &e);
                }
            },
        }
    }

    fn apply_config_event(&self, ev: &Value) {
        let mut st = self.state.borrow_mut();
        st.config.apply(ev);
        drop(st);
        self.update_home_ui();
        self.update_settings_ui();
    }

    fn apply_status_event(&self, ev: &Value) {
        let mut st = self.state.borrow_mut();
        if let Some(cfg) = ev.get("config") {
            st.config.apply(cfg);
        }
        st.interfaces = jvec_strings(ev, "interfaces");
        if !st.interfaces.contains(&st.selected_iface) {
            st.selected_iface = st.interfaces.first().cloned().unwrap_or_default();
        }
        st.vpn_active = jvec_strings(ev, "vpn");
        st.unmanaged = jvec_strings(ev, "unmanaged");
        st.recovery_pending = jbool(ev, "recovery_pending").unwrap_or(false);
        st.status_loaded = true;
        drop(st);
        self.update_home_ui();
        self.update_iface_dropdown();
        self.update_settings_ui();
        self.update_send_ui();
    }

    // -----------------------------------------------------------------------
    // UI refresh
    // -----------------------------------------------------------------------

    fn update_home_ui(&self) {
        let st = self.state.borrow();
        let cfg = &st.config;
        let display_name = if cfg.name.is_empty() {
            "—"
        } else {
            cfg.name.as_str()
        };
        self.w.home_name.set_text(display_name);
        self.w.home_name.set_ellipsize(pango::EllipsizeMode::End);
        self.w.home_name.set_max_width_chars(16);
        let note = if cfg.mode == "owner" {
            "Files from your trusted phone save automatically."
        } else {
            "Listen for one transfer and ask before saving."
        };
        self.w.home_receive_note.set_text(note);
        set_a11y_desc(&self.w.home_receive_btn, note);

        let folder_short = folder_display_name(&cfg.out);
        let folder_full = shorten_path(&cfg.out);
        self.w.home_folder.set_text(&folder_short);
        self.w
            .home_folder_btn
            .set_tooltip_text(Some(if folder_full.is_empty() {
                "Set a save folder in Settings"
            } else {
                folder_full.as_str()
            }));

        let owner = cfg.owner.clone();
        if cfg.mode == "owner" {
            let owner_name = owner
                .as_deref()
                .and_then(|addr| {
                    st.bonds
                        .iter()
                        .find(|b| b.address == addr)
                        .map(|b| b.name.clone())
                })
                .or_else(|| owner.clone())
                .unwrap_or_else(|| "trusted phone".to_string());
            self.w
                .home_mode
                .set_text(&format!("Auto-saves from {owner_name}"));
        } else {
            self.w.home_mode.set_text("Asks first");
        }

        let blocked = st.network_blocked();
        self.w.home_unmanaged.set_visible(blocked);
        if blocked {
            self.w
                .home_unmanaged_label
                .set_text(if st.recovery_pending {
                    "Restore your connection in Settings before sharing."
                } else {
                    "Your VPN is on. Turn it off to send or receive files."
                });
        }
        drop(st);
        self.update_nav();
    }

    fn update_nav(&self) {
        let st = self.state.borrow();
        let busy = st.op.is_some() || st.checking || st.vpn_checking;
        let ready = st.status_loaded;
        let blocked = st.network_blocked();
        let vpn_checking = st.vpn_checking;
        drop(st);
        let current = self.current_page();
        let on_home = current == "home";
        self.w.back_btn.set_visible(!on_home);
        self.w.back_btn.set_sensitive(!busy);
        self.w.settings_btn.set_visible(current != "settings");
        self.w.settings_btn.set_sensitive(!busy);
        let can_start = !busy && ready && !blocked;
        self.w.home_receive_btn.set_sensitive(can_start);
        self.w.home_send_btn.set_sensitive(can_start);
        self.w.home_check_btn.set_sensitive(!busy && ready);
        self.w
            .home_check_btn
            .set_label(if vpn_checking { "Checking…" } else { "Check" });
        let tip = if !ready {
            Some("Checking device status…")
        } else if blocked {
            Some("Turn off your VPN to share files.")
        } else {
            None
        };
        self.w.home_receive_btn.set_tooltip_text(tip);
        self.w.home_send_btn.set_tooltip_text(tip);
        self.update_status_bar_visibility();
    }

    fn update_iface_dropdown(&self) {
        let st = self.state.borrow();
        let interfaces = st.interfaces.clone();
        let selected = st.selected_iface.clone();
        drop(st);
        self.updating_iface.set(true);
        self.w.set_iface_model.splice(
            0,
            self.w.set_iface_model.n_items(),
            &interfaces.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        );
        let idx = interfaces.iter().position(|i| i == &selected).unwrap_or(0) as u32;
        if !interfaces.is_empty() {
            self.w.set_iface_dd.set_selected(idx);
        }
        self.updating_iface.set(false);
    }

    fn populate_settings_entries(&self) {
        let st = self.state.borrow();
        let name = st.config.name.clone();
        let out = st.config.out.clone();
        drop(st);
        if self.w.set_name_entry.text().as_str() != name {
            self.w.set_name_entry.set_text(&name);
        }
        if self.w.set_out_entry.text().as_str() != out {
            self.w.set_out_entry.set_text(&out);
        }
    }

    fn update_settings_ui(&self) {
        let st = self.state.borrow();
        let cfg = st.config.clone();
        let mode = cfg.mode.clone();
        let owner = cfg.owner.clone();
        let bonds = st.bonds.clone();
        let selected_bond = st.selected_bond;
        let recovery = st.recovery_pending;
        let vpn_active = st.vpn_active.clone();
        drop(st);

        self.w
            .set_session_vpn_label
            .set_text(if vpn_active.is_empty() {
                "VPN is off."
            } else {
                "VPN is on — turn it off before sharing."
            });

        if mode == "owner" {
            set_pill(&self.w.set_mode_pill, "Auto-accept on", "pill-ok");
        } else {
            set_pill(&self.w.set_mode_pill, "Asks first", "pill-muted");
        }
        if let Some(addr) = &owner {
            let name = bonds
                .iter()
                .find(|b| &b.address == addr)
                .map(|b| b.name.clone())
                .unwrap_or_else(|| "unknown phone".to_string());
            let label_text = if mode == "owner" {
                format!("Trusted phone: {name} ({addr}) — files save automatically.")
            } else {
                format!("Saved phone: {name} ({addr}) — currently asking before saving.")
            };
            self.w.set_owner_label.set_text(&label_text);
        } else {
            self.w
                .set_owner_label
                .set_text("No trusted phone saved yet. Every incoming file will ask first.");
        }
        self.w
            .set_owner_btn
            .set_sensitive(owner.is_some() && mode != "owner");
        self.w.set_ask_btn.set_sensitive(mode != "ask");
        self.w.set_forget_btn.set_sensitive(owner.is_some());
        self.w
            .set_remember_btn
            .set_sensitive(selected_bond.is_some());
        self.w.set_recovery_box.set_visible(recovery);
        self.w.set_recover_btn.set_sensitive(recovery);
    }

    fn update_bonds_ui(&self) {
        let st = self.state.borrow();
        let bonds = st.bonds.clone();
        let selected = st.selected_bond;
        drop(st);
        self.updating_lists.set(true);
        while let Some(row) = self.w.set_bonds_list.row_at_index(0) {
            self.w.set_bonds_list.remove(&row);
        }
        if bonds.is_empty() {
            self.w.set_bonds_hint.set_text(
                "No paired Bluetooth phones found yet. Pair your phone in system Bluetooth settings first.",
            );
        } else {
            self.w.set_bonds_hint.set_text(
                "Select a paired phone below. Remembering a phone keeps \"Ask every time\" enabled until you turn on auto-accept.",
            );
            for (idx, bond) in bonds.iter().enumerate() {
                let row_box = GtkBox::new(Orientation::Vertical, 1);
                row_box.set_margin_top(4);
                row_box.set_margin_bottom(4);
                row_box.set_margin_start(6);
                row_box.set_margin_end(6);
                row_box.append(&label(&bond.name, &["device-name"]));
                row_box.append(&label(&bond.address, &["device-meta"]));
                let row = ListBoxRow::new();
                styled(row.clone(), &["device-row"]);
                row.set_child(Some(&row_box));
                self.w.set_bonds_list.append(&row);
                if Some(idx) == selected {
                    self.w.set_bonds_list.select_row(Some(&row));
                }
            }
        }
        self.updating_lists.set(false);
        let selected_now = self.state.borrow().selected_bond;
        self.w
            .set_remember_btn
            .set_sensitive(selected_now.is_some());
    }

    fn update_send_ui(&self) {
        let st = self.state.borrow();
        let cfg = st.config.clone();
        let iface = st.selected_iface.clone();
        let devices = st.devices.clone();
        let selected_device = st.selected_device;
        let files = st.files.clone();
        let scan_running = st.scan_running;
        let has_scanned = st.send_has_scanned;
        let busy = st.op.is_some() || st.checking || st.vpn_checking;
        let blocked = st.network_blocked();
        drop(st);

        self.w.send_as_label.set_text(if cfg.name.is_empty() {
            "ShareCat"
        } else {
            cfg.name.as_str()
        });
        self.w.send_iface_label.set_text(if iface.is_empty() {
            "None found (check Settings)"
        } else {
            &iface
        });

        self.w.send_scan_spinner.set_visible(scan_running);
        if scan_running {
            self.w.send_scan_spinner.start();
            self.w.send_scan_btn.set_sensitive(false);
            set_icon_button_label(&self.w.send_scan_btn, "Scanning…");
        } else {
            self.w.send_scan_spinner.stop();
            set_icon_button_label(
                &self.w.send_scan_btn,
                if has_scanned { "Scan again" } else { "Scan" },
            );
            self.w.send_scan_btn.set_sensitive(!busy);
        }

        // Device rows
        self.updating_lists.set(true);
        while let Some(row) = self.w.send_devices_list.row_at_index(0) {
            self.w.send_devices_list.remove(&row);
        }
        if devices.is_empty() {
            self.w.send_devices_list.set_visible(false);
            self.w.send_devices_hint.set_visible(true);
            if scan_running {
                self.w
                    .send_devices_hint
                    .set_text("Searching nearby… You can add files while we look.");
            } else if has_scanned {
                self.w.send_devices_hint.set_text(
                    "No phones found. Turn on Xiaomi Share, wake your phone and scan again.",
                );
            } else {
                self.w
                    .send_devices_hint
                    .set_text("Turn on Xiaomi Share, then choose Scan.");
            }
        } else {
            self.w.send_devices_hint.set_visible(false);
            self.w.send_devices_list.set_visible(true);
            for (idx, dev) in devices.iter().enumerate() {
                let row_box = GtkBox::new(Orientation::Vertical, 2);
                row_box.set_margin_top(4);
                row_box.set_margin_bottom(4);
                row_box.set_margin_start(6);
                row_box.set_margin_end(6);
                let name = label(&dev.name, &["device-name"]);
                name.set_ellipsize(pango::EllipsizeMode::End);
                row_box.append(&name);
                let mut meta = Vec::new();
                if !dev.brand.is_empty() {
                    meta.push(dev.brand.clone());
                }
                if let Some(sig) = signal_label(dev.rssi) {
                    meta.push(sig.to_string());
                }
                if dev.supports_5ghz {
                    meta.push("5 GHz".to_string());
                }
                let meta_lbl = label(&meta.join(" · "), &["device-meta"]);
                row_box.append(&meta_lbl);
                let row = ListBoxRow::new();
                styled(row.clone(), &["device-row"]);
                let mut tooltip_parts = vec![dev.address.clone()];
                if !dev.sender_id.is_empty() {
                    tooltip_parts.push(format!("ID {}", dev.sender_id));
                }
                if let Some(rssi) = dev.rssi {
                    tooltip_parts.push(format!("{rssi} dBm"));
                }
                row.set_tooltip_text(Some(&tooltip_parts.join(" · ")));
                let device = GtkBox::new(Orientation::Horizontal, 10);
                let icon = Image::from_icon_name("phone-symbolic");
                icon.set_pixel_size(24);
                device.append(&icon);
                row_box.set_hexpand(true);
                device.append(&row_box);
                if selected_device == Some(idx) {
                    device.append(&Image::from_icon_name("object-select-symbolic"));
                }
                row.set_child(Some(&device));
                self.w.send_devices_list.append(&row);
                if Some(idx) == selected_device {
                    self.w.send_devices_list.select_row(Some(&row));
                }
            }
        }
        self.updating_lists.set(false);

        if let Some(idx) = selected_device {
            if let Some(dev) = devices.get(idx) {
                let selected_text = if dev.brand.is_empty() {
                    format!("Selected: {}", dev.name)
                } else {
                    format!("Selected: {} ({})", dev.name, dev.brand)
                };
                self.w.send_selected_label.set_text(&selected_text);
                self.w
                    .send_5ghz_check
                    .set_sensitive(!busy && dev.supports_5ghz);
                // Auto-select faster 5 GHz when the selected phone supports it.
                self.w.send_5ghz_check.set_active(dev.supports_5ghz);
            }
        } else {
            self.w.send_selected_label.set_text("No phone selected.");
            self.w.send_5ghz_check.set_sensitive(false);
        }

        // Files rows
        while let Some(row) = self.w.send_files_list.row_at_index(0) {
            self.w.send_files_list.remove(&row);
        }
        if files.is_empty() {
            self.w.send_files_list.set_visible(false);
            self.w.send_files_hint.set_visible(true);
            self.w.send_files_total.set_text("");
            self.w.send_clear_btn.set_sensitive(false);
        } else {
            self.w.send_files_hint.set_visible(false);
            self.w.send_files_list.set_visible(true);
            self.w.send_clear_btn.set_sensitive(!busy || scan_running);
            let mut total = 0u64;
            for (idx, path) in files.iter().enumerate() {
                let meta = std::fs::metadata(path).ok();
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                total += size;
                let fname = file_name_of(path);
                let row_box = GtkBox::new(Orientation::Horizontal, 8);
                row_box.set_margin_top(4);
                row_box.set_margin_bottom(4);
                row_box.set_margin_start(6);
                row_box.set_margin_end(2);
                let names = GtkBox::new(Orientation::Vertical, 1);
                names.set_hexpand(true);
                let name_lbl = label(&fname, &["file-name"]);
                name_lbl.set_ellipsize(pango::EllipsizeMode::Middle);
                names.append(&name_lbl);
                names.append(&label(&human_bytes(size), &["small", "muted"]));
                row_box.append(&names);
                let rm = Button::from_icon_name("window-close-symbolic");
                rm.set_tooltip_text(Some("Remove file"));
                set_a11y_label(&rm, &format!("Remove {fname}"));
                rm.add_css_class("flat");
                rm.set_sensitive(!busy || scan_running);
                let app = self.rc();
                rm.connect_clicked(move |_| {
                    app.remove_file(idx);
                });
                row_box.append(&rm);
                let row = ListBoxRow::new();
                styled(row.clone(), &["file-row"]);
                row.set_child(Some(&row_box));
                self.w.send_files_list.append(&row);
            }
            self.w.send_files_total.set_text(&format!(
                "{} · {}",
                plural(files.len() as u64, "file", "files"),
                human_bytes(total)
            ));
        }

        // Send button sensitivity + clear reason when disabled
        let can_send = !busy
            && !scan_running
            && !blocked
            && selected_device.is_some()
            && !files.is_empty()
            && !iface.is_empty();
        self.w.send_btn.set_sensitive(can_send);
        if !can_send {
            self.state.borrow_mut().send_confirming = false;
        }
        let confirming = self.state.borrow().send_confirming;
        self.w.send_btn.set_label(if confirming {
            "Confirm & send"
        } else if files.len() == 1 {
            "Send file"
        } else {
            "Send files"
        });
        self.w.send_confirm_cancel.set_visible(confirming);
        if self.w.compact {
            if let Some(file) = files.first() {
                let description = if files.len() == 1 {
                    file_name_of(file)
                } else {
                    format!("{} and {} more", file_name_of(file), files.len() - 1)
                };
                self.w
                    .send_files_total
                    .set_ellipsize(pango::EllipsizeMode::Middle);
                self.w.send_files_total.set_max_width_chars(34);
                self.w.send_files_total.set_text(&description);
                self.w.send_files_total.set_tooltip_text(Some(
                    &files
                        .iter()
                        .map(|f| file_name_of(f))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ));
            }
            self.w.send_selected_label.set_visible(false);
            let confirm_text = if confirming {
                selected_device
                    .and_then(|idx| {
                        self.state
                            .borrow()
                            .devices
                            .get(idx)
                            .map(|d| format!("Send to {}?", d.name))
                    })
                    .unwrap_or_else(|| "Confirm this transfer".to_string())
            } else {
                "Ready to review".to_string()
            };
            self.w.send_form_status.set_text(if can_send && confirming {
                &confirm_text
            } else if can_send {
                "Ready to send"
            } else if blocked {
                "Turn off your VPN"
            } else if scan_running && selected_device.is_some() {
                "Finishing scan…"
            } else if scan_running {
                "Searching nearby…"
            } else if iface.is_empty() {
                "No Wi-Fi adapter"
            } else {
                "Select a phone"
            });
            return;
        }
        if can_send && confirming {
            let device = selected_device
                .and_then(|idx| self.state.borrow().devices.get(idx).map(|d| d.name.clone()))
                .unwrap_or_else(|| "phone".to_string());
            set_feedback(
                &self.w.send_form_status,
                &format!(
                    "Send to {device}? Wi-Fi disconnects during transfer. Accept on your phone."
                ),
                "muted",
            );
        } else if can_send {
            set_feedback(&self.w.send_form_status, "Ready to send", "muted");
        } else if blocked {
            set_feedback(
                &self.w.send_form_status,
                "Turn off your VPN to send files.",
                "label-warn",
            );
        } else if scan_running {
            set_feedback(
                &self.w.send_form_status,
                "Finishing scan for nearby phones…",
                "muted",
            );
        } else if iface.is_empty() {
            set_feedback(
                &self.w.send_form_status,
                "No Wi-Fi adapter found — check Settings.",
                "label-error",
            );
        } else if selected_device.is_none() && files.is_empty() {
            set_feedback(
                &self.w.send_form_status,
                "Select a phone and add at least one file to send.",
                "muted",
            );
        } else if selected_device.is_none() {
            set_feedback(
                &self.w.send_form_status,
                "Select a phone above to continue.",
                "muted",
            );
        } else {
            set_feedback(
                &self.w.send_form_status,
                "Add at least one file above to continue.",
                "muted",
            );
        }
    }

    fn rc(&self) -> Rc<Self> {
        self.me
            .borrow()
            .upgrade()
            .expect("App Rc must be alive while UI callbacks run")
    }

    // -----------------------------------------------------------------------
    // Actions: send
    // -----------------------------------------------------------------------

    fn check_vpn(&self) {
        let mut st = self.state.borrow_mut();
        if st.op.is_some() || st.checking || st.vpn_checking || st.closing {
            return;
        }
        st.vpn_checking = true;
        drop(st);
        self.update_nav();
        self.set_status("Checking VPN…", true);
        self.spawn_cmd(CmdKind::VpnCheck, backend::args_status());
    }

    fn check_network(&self, action: Launch) {
        let mut st = self.state.borrow_mut();
        if st.op.is_some() || st.checking || st.vpn_checking || st.closing {
            return;
        }
        st.checking = true;
        drop(st);
        self.w.send_stack.set_sensitive(false);
        self.update_nav();
        self.set_status("Checking VPN…", true);
        self.spawn_cmd(CmdKind::Check(action), backend::args_status());
    }

    fn show_send(&self) {
        self.check_network(Launch::Send);
    }

    fn open_send_form(&self) {
        if self.state.borrow().op.is_some() {
            return;
        }
        self.w.send_stack.set_visible_child_name("form");
        self.show_page("send");
        self.start_scan();
    }

    fn start_scan(&self) {
        if self.state.borrow().op.is_some() {
            return;
        }
        let mut st = self.state.borrow_mut();
        st.devices.clear();
        st.selected_device = None;
        st.scan_running = true;
        st.send_has_scanned = true;
        st.user_cancelled = false;
        st.log_send.clear();
        drop(st);
        self.update_send_ui();
        let args = backend::args_scan(if self.w.compact { 4 } else { 6 });
        match self.spawn_op(OpKind::Scan, args, false) {
            Ok(()) => {
                self.set_status("Looking for nearby phones…", true);
            }
            Err(e) => {
                self.state.borrow_mut().scan_running = false;
                self.update_send_ui();
                self.set_status_error("Couldn't start scan.");
                self.show_error("Couldn't start scan", &e);
            }
        }
    }

    fn add_files(&self) {
        if self
            .state
            .borrow()
            .op
            .as_ref()
            .is_some_and(|op| op.kind != OpKind::Scan)
        {
            return;
        }
        let dialog = FileDialog::builder()
            .title("Choose files to send")
            .modal(true)
            .build();
        let app = self.rc();
        dialog.open_multiple(
            Some(&self.w.window),
            None::<&gio::Cancellable>,
            move |res| match res {
                Ok(model) => {
                    let mut added = Vec::new();
                    for i in 0..model.n_items() {
                        if let Some(file) =
                            model.item(i).and_then(|o| o.downcast::<gio::File>().ok())
                        {
                            if let Some(path) = file.path() {
                                if let Ok(meta) = std::fs::metadata(&path) {
                                    if meta.is_file() {
                                        added.push(path);
                                    }
                                }
                            }
                        }
                    }
                    app.files_chosen(added);
                }
                Err(e) => {
                    if !e.matches(gtk::DialogError::Dismissed)
                        && !e.matches(gtk::DialogError::Cancelled)
                    {
                        app.set_status_error(&format!("Couldn't open file picker: {e}"));
                    }
                }
            },
        );
    }

    fn files_chosen(&self, added: Vec<PathBuf>) {
        let mut st = self.state.borrow_mut();
        for path in added {
            if !st.files.iter().any(|p| p == &path) {
                st.send_confirming = false;
                st.files.push(path);
            }
        }
        drop(st);
        self.update_send_ui();
    }

    fn remove_file(&self, idx: usize) {
        let mut st = self.state.borrow_mut();
        if idx < st.files.len() {
            st.send_confirming = false;
            st.files.remove(idx);
        }
        drop(st);
        self.update_send_ui();
    }

    fn clear_files(&self) {
        if self
            .state
            .borrow()
            .op
            .as_ref()
            .is_some_and(|op| op.kind != OpKind::Scan)
        {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.files.clear();
        state.send_confirming = false;
        drop(state);
        self.update_send_ui();
    }

    fn select_device(&self, idx: Option<usize>) {
        let mut state = self.state.borrow_mut();
        state.selected_device = idx;
        state.send_confirming = false;
        drop(state);
        self.update_send_ui();
    }

    fn confirm_send(&self) {
        if self.state.borrow().network_blocked() {
            return;
        }
        let armed = self.state.borrow().send_confirming;
        if !armed {
            self.state.borrow_mut().send_confirming = true;
            self.update_send_ui();
            return;
        }
        self.check_network(Launch::Confirm);
    }

    fn cancel_send_confirmation(&self) {
        self.state.borrow_mut().send_confirming = false;
        self.update_send_ui();
    }

    fn confirm_checked(&self) {
        let st = self.state.borrow();
        if st.op.is_some() || st.scan_running {
            return;
        }
        let Some(idx) = st.selected_device else {
            return;
        };
        let Some(dev) = st.devices.get(idx).cloned() else {
            return;
        };
        if st.files.is_empty() {
            return;
        }
        if st.selected_iface.is_empty() {
            drop(st);
            self.show_error(
                "No Wi-Fi adapter found",
                "Check Settings to make sure a Wi-Fi adapter is available.",
            );
            return;
        }
        let cfg = st.config.clone();
        let iface = st.selected_iface.clone();
        let use_5ghz = self.w.send_5ghz_check.is_active() && dev.supports_5ghz;
        let files = st.files.clone();
        drop(st);
        self.start_send(dev, iface, cfg, use_5ghz, files);
    }

    fn start_send(
        &self,
        dev: Device,
        iface: String,
        cfg: Config,
        use_5ghz: bool,
        files: Vec<PathBuf>,
    ) {
        if self.state.borrow().op.is_some() || self.state.borrow().closing {
            return;
        }
        let name = if cfg.name.trim().is_empty() {
            "ShareCat"
        } else {
            cfg.name.trim()
        };
        let iface_arg = if iface.is_empty() {
            None
        } else {
            Some(iface.as_str())
        };
        let args = backend::args_send(
            &dev.address,
            &dev.brand,
            iface_arg,
            Some(name),
            "require-off",
            use_5ghz,
            &files,
        );
        {
            let mut st = self.state.borrow_mut();
            st.log_send.clear();
            st.user_cancelled = false;
            st.send_confirming = false;
        }
        if let Err(e) = self.spawn_op(OpKind::Send, args, false) {
            self.show_error("Couldn't start sending", &e);
            return;
        }
        set_pill(&self.w.send_run_pill, "Sending", "pill-warn");
        self.w
            .send_run_title
            .set_text(&format!("Sending to {}…", dev.name));
        self.w.send_run_sub.set_text(
            "Keep your phone awake and tap Accept on your phone. Connecting can take a few seconds.",
        );
        self.w.send_rate.set_text("");
        self.w.send_run_progress.set_fraction(0.0);
        self.w.send_run_status.set_text("Connecting to phone…");
        self.w.send_cancel_btn.set_visible(true);
        self.w.send_cancel_btn.set_sensitive(true);
        self.w.send_again_btn.set_visible(false);
        self.w.send_home_btn.set_visible(false);
        self.show_page("send");
        self.w.send_stack.set_visible_child_name("run");
        self.set_status(&format!("Sending to {}…", dev.name), true);
    }

    // -----------------------------------------------------------------------
    // Actions: receive
    // -----------------------------------------------------------------------

    fn request_receive(&self, enroll: bool) {
        if self.state.borrow().op.is_some() {
            return;
        }
        self.check_network(Launch::Receive(enroll));
    }

    fn start_receive(&self, enroll: bool) {
        if self.state.borrow().op.is_some() {
            return;
        }
        let (cfg, iface, name) = {
            let st = self.state.borrow();
            (
                st.config.clone(),
                st.selected_iface.clone(),
                st.config.name.clone(),
            )
        };
        if cfg.out.trim().is_empty() {
            self.show_error(
                "No save folder set",
                "Choose a save folder in Settings before receiving files.",
            );
            return;
        }
        if iface.is_empty() {
            self.show_error(
                "No Wi-Fi adapter found",
                "Check Settings to make sure a Wi-Fi adapter is available.",
            );
            return;
        }
        let name = if name.trim().is_empty() {
            "ShareCat".to_string()
        } else {
            name.trim().to_string()
        };
        let args = backend::args_receive(
            cfg.out.trim(),
            if iface.is_empty() {
                None
            } else {
                Some(iface.as_str())
            },
            Some(&name),
            "require-off",
            enroll,
        );
        {
            let mut st = self.state.borrow_mut();
            st.receive_offer_active = false;
            let dialog = st.offer_dialog.take();
            drop(st);
            if let Some(dialog) = dialog {
                dialog.close();
            }
            let mut st = self.state.borrow_mut();
            st.log_recv.clear();
            st.receive_files.clear();
            st.receive_offer_decided = false;
            st.receive_decision = None;
            st.receive_enroll = enroll;
            st.user_cancelled = false;
        }
        if let Err(e) = self.spawn_op(OpKind::Receive, args, enroll) {
            self.show_error("Couldn't start listening", &e);
            return;
        }
        self.w.recv_title.set_text(if enroll {
            "Trust a phone"
        } else {
            "Receive from phone"
        });
        self.w.recv_sub.set_text(if enroll {
            "Send one file from your paired phone to this PC. You'll check its Bluetooth address here before accepting and trusting it."
        } else {
            if cfg.mode == "owner" {
                "Choose this PC on your trusted phone. Files from that phone save automatically."
            } else {
                "Turn on Xiaomi Share on your phone, choose this PC and approve the offer here."
            }
        });
        self.w
            .recv_context
            .set_text(&format!("Saves to {}.", folder_display_name(&cfg.out)));
        set_pill(&self.w.recv_state_pill, "Waiting", "pill-warn");
        self.w.recv_status.set_text(if enroll {
            "Waiting for your paired phone…"
        } else {
            "Waiting for your phone…"
        });
        self.w
            .recv_detail
            .set_text("Keep your phone awake while sending.");
        self.w.recv_progress_card.set_visible(true);
        self.w.recv_progress_bar.set_fraction(0.0);
        self.w.recv_progress_label.set_text("No file yet.");
        self.w.recv_cancel_btn.set_label("Stop listening");
        self.w.recv_cancel_btn.set_visible(true);
        self.w.recv_cancel_btn.set_sensitive(true);
        self.w.recv_again_btn.set_visible(false);
        self.w.recv_home_btn.set_visible(false);
        self.w.recv_open_btn.set_visible(false);
        self.show_page("receive");
        self.set_status(
            if enroll {
                "Waiting for phone to trust…"
            } else {
                "Waiting for incoming file…"
            },
            true,
        );
    }

    fn send_decision(&self, accept: bool) {
        self.send_decision_with_close(accept, true);
    }

    fn send_decision_with_close(&self, accept: bool, close_dialog: bool) {
        let dialog_to_close = {
            let mut st = self.state.borrow_mut();
            if st.receive_offer_decided || !st.receive_offer_active {
                let d = st.offer_dialog.take();
                drop(st);
                if close_dialog {
                    if let Some(dialog) = d {
                        dialog.close();
                    }
                }
                return;
            }
            st.receive_offer_decided = true;
            st.receive_decision = Some(accept);
            st.offer_dialog.take()
        };
        if close_dialog {
            if let Some(dialog) = dialog_to_close {
                dialog.close();
            }
        }
        let result = self
            .state
            .borrow()
            .op
            .as_ref()
            .filter(|o| o.kind == OpKind::Receive)
            .map(|o| o.handle.send_decision(accept))
            .unwrap_or_else(|| Err("no active receive process".to_string()));
        match result {
            Ok(()) => {
                self.log(
                    OpKind::Receive,
                    format!("[gui] decision sent: accept={accept}"),
                );
                if accept {
                    self.w
                        .recv_status
                        .set_text("Accepted — waiting for the transfer to start…");
                    self.w
                        .recv_detail
                        .set_text("Keep your phone awake until it finishes.");
                } else {
                    self.w.recv_status.set_text("File declined.");
                    self.w.recv_detail.set_text("Stopping listener…");
                }
            }
            Err(e) => {
                self.log(OpKind::Receive, format!("[gui] decision failed: {e}"));
                self.w
                    .recv_detail
                    .set_text(&format!("Couldn't send your choice: {e}"));
                self.show_error("Couldn't answer the phone", &e);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Process/event handling
    // -----------------------------------------------------------------------

    fn spawn_op(&self, kind: OpKind, args: Vec<String>, enroll: bool) -> Result<(), String> {
        let id = self.next_op_id.get();
        self.next_op_id.set(id + 1);
        let (op_tx, op_rx) = mpsc::channel::<ProcMsg>();
        let ui_tx = self.ui_tx.clone();
        std::thread::spawn(move || {
            for msg in op_rx {
                if ui_tx.send(UiMsg::Proc { op_id: id, msg }).is_err() {
                    break;
                }
            }
        });
        let handle = backend::spawn_operation(&self.sharectl, &args, op_tx)?;
        self.state.borrow_mut().op = Some(ActiveOp {
            id,
            kind,
            handle,
            enroll,
        });
        self.update_nav();
        Ok(())
    }

    fn handle_event(&self, kind: OpKind, v: Value) {
        let event = jstr(&v, "event");
        self.log(kind, format!("[{event}] {}", v));
        match (kind, event.as_str()) {
            (_, "config") => {
                self.apply_config_event(&v);
            }
            (_, "vpn") => {
                self.log(
                    kind,
                    format!(
                        "[vpn] active={:?} unmanaged={:?}",
                        v.get("active"),
                        v.get("unmanaged")
                    ),
                );
            }
            (_, "vpn_paused") => {
                let provider = jstr(&v, "provider");
                self.set_status(&format!("VPN paused: {provider}"), true);
            }
            (_, "vpn_restored") => {
                let providers = jvec_strings(&v, "providers");
                self.set_status(&format!("VPN restored: {}", providers.join(", ")), false);
            }
            (OpKind::Scan, "scan_started") => {
                let secs = ju64(&v, "seconds");
                self.log(kind, format!("[gui] scanning {secs}s"));
            }
            (OpKind::Scan, "device") => {
                let dev = Device {
                    name: jstr(&v, "name"),
                    address: jstr(&v, "address"),
                    brand: jstr(&v, "brand"),
                    sender_id: jstr(&v, "sender_id"),
                    rssi: v.get("rssi").and_then(Value::as_i64),
                    supports_5ghz: jbool(&v, "supports_5ghz").unwrap_or(false),
                };
                let mut st = self.state.borrow_mut();
                let selected_addr = st
                    .selected_device
                    .and_then(|sel| st.devices.get(sel))
                    .map(|d| d.address.clone());
                if let Some(existing) = st.devices.iter_mut().find(|d| d.address == dev.address) {
                    *existing = dev;
                } else {
                    st.devices.push(dev);
                }
                // Preserve discovery order so rows never move under the pointer.
                if let Some(addr) = selected_addr {
                    st.selected_device = st.devices.iter().position(|d| d.address == addr);
                }
                drop(st);
                self.update_send_ui();
            }
            (OpKind::Scan, "scan_finished") => {
                let count = ju64(&v, "count");
                self.set_status(
                    &format!("{} found", plural(count, "phone", "phones")),
                    false,
                );
            }
            (OpKind::Send, "status") => {
                let msg = jstr(&v, "message");
                if !msg.is_empty() {
                    let stage = send_stage(&msg);
                    self.w.send_run_status.set_text(stage);
                    if !self.w.compact {
                        self.set_status(stage, true);
                    }
                }
            }
            (OpKind::Send, "progress") => {
                self.w
                    .send_run_sub
                    .set_text("Keep the devices nearby until the transfer finishes.");
                if let Some(rate) = send_rate(&v) {
                    self.w.send_rate.set_text(&rate);
                }
                let (frac, text) = parse_send_progress(&v);
                if let Some(f) = frac {
                    self.w.send_run_progress.set_fraction(f);
                } else {
                    self.w.send_run_progress.pulse();
                }
                self.w.send_run_status.set_text(&text);
            }
            (OpKind::Send, "complete") => {
                self.w.send_run_progress.set_fraction(1.0);
                self.w
                    .send_run_status
                    .set_text("Done sending — reconnecting Wi-Fi…");
            }
            (OpKind::Receive, "offer") => {
                self.handle_offer(&v);
            }
            (OpKind::Receive, "progress") => {
                let received = ju64(&v, "received");
                let total = ju64(&v, "total");
                self.w.recv_progress_card.set_visible(true);
                set_pill(&self.w.recv_state_pill, "Receiving", "pill-ok");
                if total > 0 {
                    let frac = (received as f64 / total as f64).clamp(0.0, 1.0);
                    self.w.recv_progress_bar.set_fraction(frac);
                    self.w.recv_progress_label.set_text(&format!(
                        "{} of {} ({:.0}%)",
                        human_bytes(received),
                        human_bytes(total),
                        frac * 100.0
                    ));
                    self.w.recv_status.set_text("Receiving…");
                    self.w.recv_detail.set_text(&format!(
                        "{} of {} saved so far",
                        human_bytes(received),
                        human_bytes(total)
                    ));
                } else {
                    self.w.recv_progress_bar.pulse();
                    self.w.recv_progress_label.set_text("Receiving…");
                    self.w.recv_status.set_text("Receiving…");
                }
                self.set_status("Receiving file…", true);
            }
            (OpKind::Receive, "complete") => {
                let files = jvec_strings(&v, "files");
                self.state.borrow_mut().receive_files = files.clone();
                self.w.recv_progress_card.set_visible(true);
                self.w.recv_progress_bar.set_fraction(1.0);
                if files.is_empty() {
                    self.w.recv_progress_label.set_text("Transfer complete.");
                } else {
                    let names: Vec<String> =
                        files.iter().map(|f| file_name_of(Path::new(f))).collect();
                    self.w
                        .recv_progress_label
                        .set_text(&format!("Saved: {}", names.join(", ")));
                }
                self.w.recv_status.set_text("Saved — finishing up…");
            }
            (OpKind::Receive, "status") => {
                let msg = jstr(&v, "message");
                if !msg.is_empty() {
                    self.w.recv_detail.set_text(&msg);
                }
            }
            (_, "error") => {
                let msg = jstr(&v, "message");
                self.log(kind, format!("[error] {msg}"));
                match kind {
                    OpKind::Send => {
                        self.w
                            .send_run_status
                            .set_text("Something went wrong. Please try again.");
                    }
                    OpKind::Receive => {
                        self.w
                            .recv_detail
                            .set_text("Something went wrong. Please try again.");
                    }
                    _ => {}
                }
                self.set_status_error("Something went wrong.");
            }
            (_, "finished") => {
                let ok = jbool(&v, "ok").unwrap_or(false);
                self.log(kind, format!("[gui] finished ok={ok}; waiting for exit"));
            }
            _ => {}
        }
    }

    fn handle_offer(&self, v: &Value) {
        let sender = jstr(v, "sender");
        let file = jstr(v, "file");
        let count = ju64(v, "count");
        let bytes = ju64(v, "bytes");
        let automatic = jbool(v, "automatic").unwrap_or(false);
        let enroll = jbool(v, "enroll").unwrap_or(false);
        let bond = jstr_opt(v, "bond");
        {
            let mut st = self.state.borrow_mut();
            st.receive_offer_active = false;
            let old = st.offer_dialog.take();
            drop(st);
            if let Some(old) = old {
                old.close();
            }
            let mut st = self.state.borrow_mut();
            st.receive_offer_active = !automatic;
            st.receive_offer_decided = false;
            st.receive_decision = None;
        }
        let summary = format!(
            "{} ({})",
            plural(count, "file", "files"),
            human_bytes(bytes)
        );
        self.w.recv_progress_card.set_visible(true);
        self.w.recv_progress_bar.set_fraction(0.0);
        self.w
            .recv_progress_label
            .set_text(&format!("{sender} wants to send {file} · {summary}"));
        self.w.recv_detail.set_text(if automatic {
            "Saving from your trusted phone."
        } else {
            "Accept or decline within 45 seconds."
        });
        if automatic {
            set_pill(&self.w.recv_state_pill, "Auto-accepting", "pill-ok");
            self.w
                .recv_status
                .set_text("Accepting automatically from your trusted phone…");
            self.set_status("Accepting from trusted phone…", true);
            return;
        }
        let title = if enroll {
            "Accept and trust this phone?"
        } else {
            "Incoming file"
        };
        let existing_owner = self
            .state
            .borrow()
            .config
            .owner
            .clone()
            .unwrap_or_else(|| "none".to_string());

        let dialog = Window::builder()
            .title(title)
            .transient_for(&self.w.window)
            .modal(true)
            .resizable(false)
            .default_width(480)
            .build();
        set_a11y_label(&dialog, title);

        let content = GtkBox::new(Orientation::Vertical, 14);
        content.set_margin_top(22);
        content.set_margin_bottom(20);
        content.set_margin_start(22);
        content.set_margin_end(22);

        content.append(&wrap_label(title, &["offer-title"]));
        content.append(&wrap_label(
            &format!("{sender} wants to send you:"),
            &["small", "muted"],
        ));

        let meta_card = styled(GtkBox::new(Orientation::Vertical, 4), &["offer-meta-card"]);
        meta_card.append(&wrap_label(&file, &["device-name"]));
        meta_card.append(&wrap_label(&summary, &["small", "muted"]));
        content.append(&meta_card);

        if enroll {
            let warn = styled(GtkBox::new(Orientation::Vertical, 3), &["warning-card"]);
            warn.append(&label("Trust this phone?", &["warning-title"]));
            warn.append(&wrap_label(
                &format!(
                    "Bluetooth address: {}\nPrevious trusted phone: {}\nAccepting saves this file and turns on auto-accept for this phone.",
                    bond.as_deref().unwrap_or("unknown"),
                    existing_owner
                ),
                &["small"],
            ));
            content.append(&warn);
        }

        let buttons = GtkBox::new(Orientation::Horizontal, 10);
        let sp = GtkBox::new(Orientation::Horizontal, 0);
        sp.set_hexpand(true);
        buttons.append(&sp);
        let decline = button_with_label("Decline", &["destructive-action"]);
        set_a11y_desc(&decline, "Declines the incoming file");
        let accept = button_with_label(
            if enroll { "Accept & trust" } else { "Accept" },
            &["suggested-action"],
        );
        set_a11y_desc(&accept, "Accepts and saves the incoming file");
        buttons.append(&decline);
        buttons.append(&accept);
        content.append(&buttons);
        dialog.set_child(Some(&content));

        let app_decline = self.rc();
        decline.connect_clicked(move |_| app_decline.send_decision(false));
        let app_accept = self.rc();
        accept.connect_clicked(move |_| app_accept.send_decision(true));

        // Pressing Escape declines cleanly instead of stranding the session.
        let key_ctrl = EventControllerKey::new();
        let app_esc = self.rc();
        key_ctrl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                app_esc.send_decision(false);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        dialog.add_controller(key_ctrl);

        // Closing via the titlebar X declines cleanly too.
        let app_close = self.rc();
        dialog.connect_close_request(move |_| {
            let needs_decline = {
                let st = app_close.state.borrow();
                st.receive_offer_active && !st.receive_offer_decided
            };
            if needs_decline {
                app_close.send_decision_with_close(false, false);
            }
            glib::Propagation::Proceed
        });

        dialog.set_default_widget(Some(&decline));
        decline.grab_focus();
        self.state.borrow_mut().offer_dialog = Some(dialog.clone());
        dialog.present();
    }

    fn handle_exit(
        &self,
        kind: OpKind,
        op_id: u64,
        code: Option<i32>,
        success: bool,
        final_finished_ok: bool,
        error: Option<String>,
    ) {
        let enroll;
        let should_close;
        let decision;
        let cancelled;
        let dialog_to_close;
        {
            let mut st = self.state.borrow_mut();
            if st.op.as_ref().map(|o| o.id) != Some(op_id) {
                return;
            }
            enroll = st.op.as_ref().map(|o| o.enroll).unwrap_or(false);
            st.op = None;
            if kind == OpKind::Scan {
                st.scan_running = false;
            }
            should_close = st.closing;
            decision = st.receive_decision;
            cancelled = st.user_cancelled;
            st.user_cancelled = false;
            st.receive_offer_active = false;
            dialog_to_close = st.offer_dialog.take();
        }
        if let Some(dialog) = dialog_to_close {
            dialog.close();
        }
        self.log(
            kind,
            format!(
                "[gui] process exited code={code:?} success={success} finished_ok={final_finished_ok}{}",
                error
                    .as_deref()
                    .map(|e| format!(" error={e}"))
                    .unwrap_or_default()
            ),
        );
        match kind {
            OpKind::Scan => {
                self.update_nav();
                self.update_send_ui();
                if !success && !cancelled {
                    let msg = error.unwrap_or_else(|| "Scan couldn't finish.".to_string());
                    self.set_status_error(&format!("Scan stopped: {msg}"));
                } else {
                    let count = self.state.borrow().devices.len() as u64;
                    self.set_status(
                        &format!("{} found", plural(count, "phone", "phones")),
                        false,
                    );
                }
            }
            OpKind::Send => {
                let success = success && code == Some(0);
                if success {
                    set_pill(&self.w.send_run_pill, "Sent", "pill-ok");
                    self.w.send_run_title.set_text("Sent!");
                    self.w.send_run_sub.set_text(
                        "Your phone received the files. Wi-Fi should reconnect automatically.",
                    );
                    self.w.send_run_status.set_text("Transfer complete.");
                    self.w.send_run_progress.set_fraction(1.0);
                    self.set_status("Files sent.", false);
                } else if cancelled {
                    set_pill(&self.w.send_run_pill, "Cancelled", "pill-muted");
                    self.w.send_run_title.set_text("Send cancelled");
                    self.w.send_run_sub.set_text(
                        "No further files were sent. Wi-Fi should reconnect automatically.",
                    );
                    self.w.send_run_status.set_text("Stopped by you.");
                    self.set_status("Send cancelled.", false);
                } else {
                    let _ = error;
                    set_pill(&self.w.send_run_pill, "Failed", "pill-error");
                    self.w.send_run_title.set_text("Couldn't send");
                    self.w.send_run_sub.set_text(
                        "Turn on Xiaomi Share and keep your phone awake, then try again.",
                    );
                    self.w
                        .send_run_status
                        .set_text("Something went wrong. Please try again.");
                    self.set_status_error("Couldn't send files.");
                }
                self.w.send_cancel_btn.set_visible(false);
                self.w.send_again_btn.set_label(if self.w.compact {
                    if success {
                        "Send again"
                    } else {
                        "Try again"
                    }
                } else {
                    "Send more"
                });
                self.w.send_again_btn.set_visible(true);
                self.w.send_home_btn.set_visible(true);
                self.update_nav();
                self.update_home_ui();
                if !self.state.borrow().closing {
                    self.refresh_after_op();
                }
            }
            OpKind::Receive => {
                let success = success && code == Some(0);
                let locked = self.state.borrow().closing;
                if success {
                    set_pill(&self.w.recv_state_pill, "Received", "pill-ok");
                    self.w.recv_status.set_text(if enroll {
                        "Phone trusted and file saved!"
                    } else {
                        "File saved!"
                    });
                    let names: Vec<String> = self
                        .state
                        .borrow()
                        .receive_files
                        .iter()
                        .map(|f| file_name_of(Path::new(f)))
                        .collect();
                    let folder = folder_display_name(&self.state.borrow().config.out);
                    if !names.is_empty() {
                        self.w.recv_detail.set_text(&format!("Saved to {folder}."));
                        self.w
                            .recv_progress_label
                            .set_text(&format!("Saved: {}", names.join(", ")));
                    } else if enroll {
                        self.w
                            .recv_detail
                            .set_text("Auto-accept is now enabled for this phone.");
                        self.w.recv_progress_label.set_text("Phone trusted.");
                    } else {
                        self.w.recv_progress_label.set_text("File saved.");
                    }
                    self.w.recv_progress_bar.set_fraction(1.0);
                    self.set_status(
                        if enroll {
                            "Phone trusted."
                        } else {
                            "File received."
                        },
                        false,
                    );
                    self.w.recv_open_btn.set_visible(true);
                } else if decision == Some(false) {
                    set_pill(&self.w.recv_state_pill, "Declined", "pill-muted");
                    self.w
                        .recv_status
                        .set_text("You declined the incoming file.");
                    self.w.recv_detail.set_text("Nothing was saved to this PC.");
                    self.w.recv_progress_label.set_text("No file saved.");
                    self.w.recv_progress_bar.set_fraction(0.0);
                    self.set_status("File declined.", false);
                } else if cancelled {
                    set_pill(&self.w.recv_state_pill, "Stopped", "pill-muted");
                    self.w.recv_status.set_text("Stopped listening.");
                    self.w.recv_detail.set_text("No files were saved.");
                    self.w.recv_progress_label.set_text("Stopped.");
                    self.w.recv_progress_bar.set_fraction(0.0);
                    self.set_status("Stopped listening.", false);
                } else {
                    let _ = error;
                    set_pill(&self.w.recv_state_pill, "Not received", "pill-error");
                    self.w.recv_status.set_text("Couldn't receive file.");
                    self.w
                        .recv_detail
                        .set_text("Try again, or check that your phone is still nearby.");
                    self.w.recv_progress_label.set_text("Nothing was received.");
                    self.w.recv_progress_bar.set_fraction(0.0);
                    self.set_status_error("Couldn't receive file.");
                }
                self.w.recv_cancel_btn.set_visible(false);
                self.w.recv_again_btn.set_label(if enroll {
                    "Listen again (trust)"
                } else {
                    "Listen again"
                });
                self.w.recv_again_btn.set_visible(true);
                self.w.recv_home_btn.set_visible(true);
                self.update_nav();
                self.update_home_ui();
                if locked {
                    let _ = self.w.window.close();
                } else {
                    self.refresh_after_op();
                }
            }
        }
        if should_close {
            let _ = self.w.window.close();
        }
    }

    // -----------------------------------------------------------------------
    // Wiring: send, receive, settings
    // -----------------------------------------------------------------------

    fn wire_send(self: &Rc<Self>) {
        let app = self.clone();
        self.w.send_scan_btn.connect_clicked(move |_| {
            app.show_send();
        });
        let app = self.clone();
        self.w.send_add_btn.connect_clicked(move |_| {
            app.add_files();
        });
        let app = self.clone();
        self.w.send_clear_btn.connect_clicked(move |_| {
            app.clear_files();
        });
        let app = self.clone();
        if self.w.compact {
            self.w.send_devices_list.set_activate_on_single_click(true);
            self.w
                .send_devices_list
                .connect_row_activated(move |_, row| {
                    if app.updating_lists.get() || app.state.borrow().checking {
                        return;
                    }
                    let idx = row.index();
                    if idx < 0 {
                        return;
                    }
                    app.select_device(Some(idx as usize));
                });
        } else {
            self.w
                .send_devices_list
                .connect_row_selected(move |_, row| {
                    if app.updating_lists.get() {
                        return;
                    }
                    app.select_device(row.map(|r| r.index() as usize));
                });
        }
        let app = self.clone();
        self.w.send_btn.connect_clicked(move |_| {
            app.confirm_send();
        });
        let app = self.clone();
        self.w.send_confirm_cancel.connect_clicked(move |_| {
            app.cancel_send_confirmation();
        });
        let app = self.clone();
        self.w.send_cancel_btn.connect_clicked(move |_| {
            app.cancel_active();
        });
        let app = self.clone();
        self.w.send_again_btn.connect_clicked(move |_| {
            if app.w.compact {
                app.show_send();
                return;
            }
            app.w.send_stack.set_visible_child_name("form");
            app.show_page("send");
        });
        let app = self.clone();
        self.w.send_home_btn.connect_clicked(move |_| {
            app.go_home();
        });
    }

    fn wire_receive(self: &Rc<Self>) {
        let app = self.clone();
        self.w.recv_cancel_btn.connect_clicked(move |_| {
            app.cancel_active();
        });
        let app = self.clone();
        self.w.recv_again_btn.connect_clicked(move |_| {
            let enroll = app.state.borrow().receive_enroll;
            app.request_receive(enroll);
        });
        let app = self.clone();
        self.w.recv_home_btn.connect_clicked(move |_| {
            app.go_home();
        });
        let app = self.clone();
        self.w.recv_open_btn.connect_clicked(move |_| {
            app.open_receive_folder();
        });
    }

    fn wire_settings(self: &Rc<Self>) {
        let app = self.clone();
        self.w.set_name_entry.connect_activate(move |_| {
            app.save_settings();
        });
        let app = self.clone();
        self.w.set_out_entry.connect_activate(move |_| {
            app.save_settings();
        });
        for entry in [&self.w.set_name_entry, &self.w.set_out_entry] {
            let app = self.clone();
            let focus = EventControllerFocus::new();
            focus.connect_leave(move |_| {
                app.save_settings();
            });
            entry.add_controller(focus);
        }
        let app = self.clone();
        self.w.set_out_btn.connect_clicked(move |_| {
            let dialog = FileDialog::builder()
                .title("Choose save folder")
                .modal(true)
                .build();
            let app = app.clone();
            let parent = app.w.window.clone();
            dialog.select_folder(Some(&parent), None::<&gio::Cancellable>, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        app.w.set_out_entry.set_text(&path.to_string_lossy());
                        app.save_settings();
                    }
                }
            });
        });
        let app = self.clone();
        self.w.set_iface_dd.connect_selected_notify(move |dd| {
            if app.updating_iface.get() {
                return;
            }
            let idx = dd.selected() as usize;
            let iface = app.state.borrow().interfaces.get(idx).cloned();
            if let Some(iface) = iface {
                app.state.borrow_mut().selected_iface = iface;
                app.update_send_ui();
                app.update_settings_ui();
            }
        });
        let app = self.clone();
        self.w.set_bonds_list.connect_row_selected(move |_, row| {
            if app.updating_lists.get() {
                return;
            }
            app.state.borrow_mut().selected_bond = row.map(|r| r.index() as usize);
            app.update_settings_ui();
        });
        let app = self.clone();
        self.w.set_remember_btn.connect_clicked(move |_| {
            let addr = {
                let st = app.state.borrow();
                st.selected_bond
                    .and_then(|i| st.bonds.get(i))
                    .map(|b| b.address.clone())
            };
            if let Some(addr) = addr {
                app.set_status("Remembering phone…", true);
                app.spawn_cmd(CmdKind::Remember, backend::args_remember(&addr));
            }
        });
        let app = self.clone();
        self.w.set_owner_btn.connect_clicked(move |_| {
            let detail = "Incoming files from your saved phone will save automatically without asking here. This PC checks the phone's Bluetooth pairing address before connecting. Only enable this for a phone you own and trust.";
            let d = AlertDialog::builder()
                .modal(true)
                .message("Turn on auto-accept?")
                .detail(detail)
                .buttons(["Cancel", "Turn on auto-accept"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let app = app.clone();
            let parent = app.w.window.clone();
            d.choose(Some(&parent), None::<&gio::Cancellable>, move |res| {
                if matches!(res, Ok(1)) {
                    app.set_status("Turning on auto-accept…", true);
                    app.spawn_cmd(CmdKind::ModeOwner, backend::args_mode("owner"));
                }
            });
        });
        let app = self.clone();
        self.w.set_ask_btn.connect_clicked(move |_| {
            app.set_status("Switching to ask every time…", true);
            app.spawn_cmd(CmdKind::ModeAsk, backend::args_mode("ask"));
        });
        let app = self.clone();
        self.w.set_forget_btn.connect_clicked(move |_| {
            let d = AlertDialog::builder()
                .modal(true)
                .message("Forget this trusted phone?")
                .detail("This removes the trusted phone here and switches back to asking before every file. It won't unpair the phone from system Bluetooth settings.")
                .buttons(["Cancel", "Forget phone"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let app = app.clone();
            let parent = app.w.window.clone();
            d.choose(Some(&parent), None::<&gio::Cancellable>, move |res| {
                if matches!(res, Ok(1)) {
                    app.set_status("Forgetting phone…", true);
                    app.spawn_cmd(CmdKind::Forget, backend::args_forget());
                }
            });
        });
        let app = self.clone();
        self.w.set_enroll_btn.connect_clicked(move |_| {
            if app.state.borrow().op.is_some() {
                return;
            }
            let detail = "We'll wait for one incoming file from a paired phone. You'll check its Bluetooth address here and confirm before trusting it and turning on auto-accept. Declining keeps your current settings unchanged.";
            let d = AlertDialog::builder()
                .modal(true)
                .message("Trust a phone from the next file?")
                .detail(detail)
                .buttons(["Cancel", "Start waiting"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let app = app.clone();
            let parent = app.w.window.clone();
            d.choose(Some(&parent), None::<&gio::Cancellable>, move |res| {
                if matches!(res, Ok(1)) {
                    app.request_receive(true);
                }
            });
        });
        let app = self.clone();
        self.w.set_recover_btn.connect_clicked(move |_| {
            app.set_status("Restoring VPN…", true);
            app.spawn_cmd(CmdKind::Recover, backend::args_recover());
        });
    }

    fn save_settings(&self) {
        let name = self.w.set_name_entry.text().trim().to_string();
        let out = self.w.set_out_entry.text().trim().to_string();
        if name.is_empty() {
            set_feedback(
                &self.w.set_status,
                "Please enter a visible name.",
                "label-warn",
            );
            self.w.set_name_entry.grab_focus();
            return;
        }
        if out.is_empty() {
            set_feedback(
                &self.w.set_status,
                "Please choose a save folder.",
                "label-warn",
            );
            self.w.set_out_entry.grab_focus();
            return;
        }
        {
            let st = self.state.borrow();
            if st.config.name == name && st.config.out == out {
                return;
            }
        }
        set_feedback(&self.w.set_status, "Saving…", "muted");
        let args = backend::args_settings(Some(&name), Some(&out));
        self.spawn_cmd(CmdKind::SaveSettings, args);
    }

    fn cancel_active(&self) {
        let result = {
            let st = self.state.borrow();
            st.op.as_ref().map(|op| op.handle.cancel())
        };
        match result {
            Some(Ok(())) => {
                let kind = {
                    let mut st = self.state.borrow_mut();
                    st.user_cancelled = true;
                    st.op.as_ref().map(|o| o.kind)
                };
                self.set_status("Stopping…", true);
                if kind == Some(OpKind::Receive) {
                    self.w.recv_cancel_btn.set_sensitive(false);
                    self.w.recv_detail.set_text("Stopping…");
                } else if kind == Some(OpKind::Send) {
                    self.w.send_cancel_btn.set_sensitive(false);
                    self.w
                        .send_run_status
                        .set_text("Cancelling and reconnecting Wi-Fi…");
                }
            }
            Some(Err(e)) => {
                self.show_error("Couldn't stop", &e);
            }
            None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn load_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = CssProvider::new();
    let css = include_str!("../assets/style.css");
    provider.load_from_string(css);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn network_block(status: &Value) -> Result<Option<String>, String> {
    let mut names = Vec::new();
    for key in ["vpn", "unmanaged"] {
        let items = status[key].as_array().ok_or("Incomplete VPN status")?;
        for item in items {
            let id = item.as_str().ok_or("Invalid VPN status")?;
            names.push(match id {
                "mullvad" => "Mullvad",
                s if s.starts_with("nm:") => "NetworkManager VPN",
                s => s.strip_prefix("hook:").unwrap_or(s),
            });
        }
    }
    if status["recovery_pending"]
        .as_bool()
        .ok_or("Missing recovery status")?
    {
        return Ok(Some(
            "A previous VPN restore is pending. Open Settings and restore it before sharing."
                .into(),
        ));
    }
    Ok((!names.is_empty()).then(||format!("Disconnect {} before sharing, then check again. ShareCat won’t change your VPN. You can reconnect it after the transfer.",names.join(", "))))
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let compact = args.get(1).is_some_and(|v| v == "--pick");
    let files: Vec<PathBuf> = args.iter().skip(2).map(PathBuf::from).collect();
    if compact && (files.is_empty() || files.iter().any(|p| !p.is_absolute() || !p.is_file())) {
        eprintln!("--pick requires absolute paths to local files");
        std::process::exit(2);
    }
    let explicit = args
        .iter()
        .position(|a| a == "--sharectl")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let sharectl = match backend::resolve_sharectl(explicit) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("sharecat-gtk: {e}");
            std::process::exit(2);
        }
    };

    let app = Application::builder()
        .application_id(APP_ID)
        .flags(
            gio::ApplicationFlags::HANDLES_COMMAND_LINE
                | if compact {
                    gio::ApplicationFlags::NON_UNIQUE
                } else {
                    gio::ApplicationFlags::empty()
                },
        )
        .build();
    let state: RefCell<Option<Rc<App>>> = RefCell::new(None);
    app.connect_command_line(move |application, command| {
        let mut slot = state.borrow_mut();
        let ui = slot.get_or_insert_with(|| {
            load_css();
            let (widgets, stack) = build_ui(application, compact);
            App::new(sharectl.clone(), widgets, stack)
        });
        ui.w.window.present();
        if compact {
            ui.files_chosen(files.clone());
            ui.show_send();
            return glib::ExitCode::SUCCESS;
        }
        let args = command.arguments();
        let idle = ui.state.borrow().op.is_none() && !ui.state.borrow().checking;
        if idle {
            match args.get(1).and_then(|a| a.to_str()) {
                Some("--send") => ui.show_send(),
                Some("--receive") => ui.request_receive(false),
                Some("--settings") => ui.show_page("settings"),
                _ => {}
            }
        }
        glib::ExitCode::SUCCESS
    });
    if compact {
        app.run_with_args(&["sharecat-gtk"]);
    } else {
        app.run();
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn stream_metrics_use_bytes_and_backend_time() {
        let v = json!({"bytes_sent":1048576, "bytes_total":4194304, "elapsed_ms":500, "total":100});
        assert_eq!(send_rate(&v).as_deref(), Some("Avg  2.0 MB/s"));
        assert_eq!(parse_send_progress(&v).0, Some(0.25));
        let old = json!({"percent": 42, "total":100});
        assert_eq!(parse_send_progress(&old).0, Some(0.42));
        assert_eq!(send_rate(&old), None);
        assert_eq!(send_rate(&json!({"bytes_sent": 42, "elapsed_ms":0})), None);
    }

    #[test]
    fn only_explicit_clear_status_is_allowed() {
        let mut status = json!({"vpn":[],"unmanaged":[],"recovery_pending":false});
        assert_eq!(network_block(&status), Ok(None));
        assert!(network_block(&json!({})).is_err());
        status["unmanaged"] = json!(["tun0"]);
        assert!(network_block(&status).unwrap().is_some());
        status["unmanaged"] = json!([]);
        status["vpn"] = json!(["mullvad"]);
        assert!(network_block(&status).unwrap().unwrap().contains("Mullvad"));
        status["vpn"] = json!([]);
        status["recovery_pending"] = json!(true);
        assert!(network_block(&status).unwrap().is_some());
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    #[ignore = "needs GTK display, uses only the bundled simulated backend"]
    fn picker_with_sample_backend() {
        gtk::init().unwrap();
        let app = Application::builder()
            .application_id("com.maxime.SharePreview")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        load_css();
        let (widgets, stack) = build_ui(&app, true);
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mock-sharectl");
        let ui = App::new(fake, widgets, stack);
        ui.w.window.present();
        ui.files_chosen(vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("README.md")
        ]);
        ui.show_send();
        let pump = |ms| {
            let until = std::time::Instant::now() + Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        pump(1500);
        assert_eq!(ui.state.borrow().devices.len(), 2);
        assert!(ui.state.borrow().op.is_none());
        assert!(!ui.w.send_btn.is_sensitive());
        let row = ui.w.send_devices_list.row_at_index(0).unwrap();
        ui.w.send_devices_list
            .emit_by_name::<()>("row-activated", &[&row]);
        pump(500);
        assert_eq!(ui.state.borrow().selected_device, Some(0));
        assert!(ui.state.borrow().op.is_none());
        let single_window = || {
            assert_eq!(
                gtk::Window::list_toplevels()
                    .iter()
                    .filter(|w| w.is_visible() && w.is::<Window>())
                    .count(),
                1
            );
        };
        ui.w.send_btn.emit_clicked();
        pump(300);
        assert_eq!(ui.w.send_btn.label().as_deref(), Some("Confirm & send"));
        assert!(ui.w.send_confirm_cancel.is_mapped());
        single_window();
        ui.w.send_confirm_cancel.emit_clicked();
        assert!(!ui.state.borrow().send_confirming);
        assert!(ui.state.borrow().op.is_none());
        ui.w.send_btn.emit_clicked();
        ui.w.send_btn.emit_clicked();
        pump(1100);
        single_window();
        assert_eq!(ui.w.send_run_title.text().as_str(), "Sent!");
        assert_eq!(ui.w.send_rate.text().as_str(), "Avg  20.0 MB/s");
        assert_eq!(ui.w.send_run_progress.fraction(), 1.0);
        ui.handle_cmd(CmdKind::Check(Launch::Send), Ok(vec![serde_json::json!({
            "event":"status","interfaces":["wifi0"],"vpn":["mullvad"],"unmanaged":[],"recovery_pending":false
        })]));
        assert!(ui.w.notice_detail.text().contains("Mullvad"));
        pump(300);
        assert!(ui.w.notice_retry.is_mapped());
        single_window();
        ui.w.notice_retry.emit_clicked();
        pump(1100);
        assert_eq!(
            ui.w.send_stack.visible_child_name().as_deref(),
            Some("form")
        );
        single_window();
        ui.w.window.close();
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn version_comparison_is_numeric() {
        assert_eq!(compare_versions("v0.10.0", "v0.9.9"), Some(Ordering::Greater));
        assert_eq!(compare_versions("v1.0.0", "v0.99.99"), Some(Ordering::Greater));
        assert_eq!(compare_versions("v0.1.0", "v0.1.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("0.2.0", "v0.2.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("v0.1.0", "v0.1.1"), Some(Ordering::Less));
        assert_eq!(compare_versions("v1.2.3-rc1", "v1.2.3"), Some(Ordering::Equal));
        assert_eq!(compare_versions("nightly", "v1.0.0"), None);
        assert_eq!(compare_versions("v1.2", "v1.2.0"), None);
        assert!(!update_is_newer("0.1.0", "v0.1.0"));
        assert!(update_is_newer("0.1.0", "v0.2.0"));
        assert_eq!(version_display("v0.2.0"), Some("v0.2.0".to_string()));
        assert_eq!(version_display("0.2.0"), Some("v0.2.0".to_string()));
    }

    #[test]
    fn ignored_version_hides_until_newer_release() {
        assert!(!ignored_suppresses("v0.2.0", None));
        assert!(ignored_suppresses("v0.2.0", Some("v0.2.0")));
        assert!(ignored_suppresses("v0.2.0", Some("0.2.0")));
        assert!(ignored_suppresses("v0.2.0", Some("v0.3.0")));
        assert!(!ignored_suppresses("v0.10.0", Some("v0.9.0")));
        assert!(!ignored_suppresses("v0.2.0", Some("v0.1.9")));
        assert!(!ignored_suppresses("v0.2.0", Some("nonsense")));

        assert!(should_notify_update("0.1.0", "v0.2.0", None));
        assert!(!should_notify_update("0.1.0", "v0.2.0", Some("v0.2.0")));
        assert!(should_notify_update("0.1.0", "v0.3.0", Some("v0.2.0")));
        assert!(!should_notify_update("0.1.0", "v0.1.0", None));
        assert!(!should_notify_update("0.1.0", "v0.1.1", Some("v0.2.0")));
        assert!(!should_notify_update("0.2.0", "v0.2.0", None));
    }

    #[test]
    fn parses_latest_release_and_ignored_state() {
        assert_eq!(
            parse_latest_tag(br#"{"tag_name":" v0.2.0 ","name":"ShareCat"}"#),
            Some("v0.2.0".to_string())
        );
        assert_eq!(parse_latest_tag(br#"{"message":"rate limited"}"#), None);
        assert_eq!(parse_latest_tag(b"not json"), None);
        assert_eq!(
            parse_ignored_update(r#"{"ignored_version":"v0.2.0"}"#),
            Some("v0.2.0".to_string())
        );
        assert_eq!(parse_ignored_update(r#"{"ignored_version":"  "}"#), None);
        assert_eq!(parse_ignored_update("{}"), None);
        assert_eq!(parse_ignored_update("broken"), None);
    }

    #[test]
    fn ignored_state_round_trips_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "sharecat-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("mta-share").join("ignored-update.json");
        assert_eq!(load_ignored_version_from(&path), None);
        save_ignored_version_to(&path, "v0.2.0").unwrap();
        assert_eq!(
            load_ignored_version_from(&path),
            Some("v0.2.0".to_string())
        );
        let mode = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.mode() & 0o777, 0o600);
        save_ignored_version_to(&path, "v0.3.0").unwrap();
        assert_eq!(
            load_ignored_version_from(&path),
            Some("v0.3.0".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
