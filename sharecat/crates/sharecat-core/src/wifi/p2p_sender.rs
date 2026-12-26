//! WiFi P2P 发送端 (Group Owner)
//!
//! Creates a real Wi-Fi Direct Group Owner using the system
//! `wpa_supplicant` P2P control interface, assigns the Android P2P GO
//! convention address `192.168.49.1/24`, and runs a small `dnsmasq` DHCP server.
//!
//! Important Linux details:
//! - NetworkManager removes any *new* wpa_supplicant P2P group interface, so
//!   we set `p2p_no_group_iface=1` and run the GO on the primary Wi-Fi
//!   interface (after explicitly disconnecting the station link).
//! - We never stop NetworkManager or wpa_supplicant. Network state is captured
//!   before any change and restored from every exit path, including async
//!   `stop_group()`, `Drop`, and a detached watchdog shell that activates if
//!   this process dies unexpectedly (SIGKILL/panic-abort).
//! - A marker file is only present while our network changes are active, so a
//!   clean exit removes it and the watchdog becomes a no-op.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use log::{debug, info, warn};
use tokio::process::Command;

use crate::wifi::P2pInfo;

const WPA_CTRL_DIR: &str = "/run/wpa_supplicant";
const GO_IP: &str = "192.168.49.1";
const GO_CIDR: &str = "192.168.49.1/24";
const GO_DHCP_RANGE: &str = "192.168.49.2,192.168.49.254,12h";
const GO_FREQ_MHZ: u32 = 2412;
const GO_FREQ_MHZ_5G: u32 = 5180;

/// WiFi P2P 配置
pub struct P2pConfig {
    /// 网络接口名称 (通常是 wlan0)
    pub interface: String,
    /// SSID 前缀
    pub ssid_prefix: String,
    /// 是否使用 5GHz (currently the GO is pinned to 2412 MHz for reliability)
    pub use_5ghz: bool,
}

impl Default for P2pConfig {
    fn default() -> Self {
        Self {
            interface: "wlan0".to_string(),
            ssid_prefix: "DIRECT-".to_string(),
            use_5ghz: true,
        }
    }
}

/// Result of creating the Wi-Fi Direct Group Owner.
#[derive(Debug, Clone)]
pub struct CreatedP2pGo {
    pub ssid: String,
    pub psk: String,
    /// P2P device address / GO device address to advertise in `P2pInfo.mac`.
    pub mac: String,
    pub iface: String,
    pub ip: String,
    pub port: u16,
    pub freq_mhz: u32,
    pub session_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct GoState {
    iface: String,
    p2p_dev: String,
    previous_wifi: Option<String>,
    session_dir: PathBuf,
    marker_path: PathBuf,
    dnsmasq_pid: Option<u32>,
    p2p_no_group_iface_set: bool,
    group_started: bool,
    dnsmasq_started: bool,
}

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct WiFiP2pSender {
    config: P2pConfig,
    state: Mutex<Option<GoState>>,
    // Serialize multi-step changes across awaits, including on a threaded runtime.
    lifecycle: tokio::sync::Mutex<()>,
}

impl WiFiP2pSender {
    pub fn new(interface: &str) -> Self {
        Self {
            config: P2pConfig {
                interface: interface.to_string(),
                ..Default::default()
            },
            state: Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_config(config: P2pConfig) -> Self {
        Self {
            config,
            state: Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    /// Create a Wi-Fi Direct Group Owner and return its credentials + metadata.
    ///
    /// The caller must keep this object alive until the transfer finishes and
    /// then call [`Self::stop_group`] (or rely on `Drop` / the watchdog).
    pub async fn create_go(&self, port: u16) -> anyhow::Result<CreatedP2pGo> {
        let _guard = self.lifecycle.lock().await;
        let iface = self.config.interface.trim().to_string();
        if iface.is_empty() {
            bail!("Wi-Fi interface is empty");
        }
        if !Path::new(&format!("/sys/class/net/{iface}")).exists() {
            bail!("Wi-Fi interface '{iface}' does not exist");
        }
        let p2p_dev = format!("p2p-dev-{iface}");

        if self.state.lock().map(|g| g.is_some()).unwrap_or(false) {
            bail!("P2P group already exists; call stop_group() first");
        }

        // Make sure the control tools exist and passwordless sudo works before
        // touching the network.
        let status = wpa_cli(&p2p_dev, &["status"]).await;
        match status {
            Ok(out) if out.success && out.stdout.contains("p2p_device_address=") => {
                debug!("wpa_supplicant P2P device ready on {p2p_dev}");
            }
            Ok(out) => bail!(
                "wpa_supplicant P2P device '{p2p_dev}' is not available (status={}, stdout={}, stderr={})",
                out.success,
                out.stdout.trim(),
                out.stderr.trim()
            ),
            Err(e) => bail!(
                "cannot control wpa_supplicant on '{p2p_dev}': {e}. Passwordless sudo for wpa_cli is required"
            ),
        }

        let previous_wifi = capture_previous_wifi(&iface).await;
        info!(
            "P2P GO setup: iface={iface} previous_wifi={}",
            previous_wifi.as_deref().unwrap_or("<none>")
        );

        let session_dir = create_session_dir()?;
        let marker_path = session_dir.join("active");
        // Spawn the offline-proof watchdog before modifying anything.
        spawn_watchdog(&iface, previous_wifi.as_deref(), &session_dir)?;
        std::fs::write(&marker_path, b"active\n")
            .with_context(|| format!("write {}", marker_path.display()))?;

        let mut state = GoState {
            iface: iface.clone(),
            p2p_dev: p2p_dev.clone(),
            previous_wifi,
            session_dir: session_dir.clone(),
            marker_path,
            dnsmasq_pid: None,
            p2p_no_group_iface_set: false,
            group_started: false,
            dnsmasq_started: false,
        };
        // Store state early so every error path below restores Wi-Fi.
        *self.state.lock().unwrap() = Some(state.clone());

        // 1. Use the primary interface for GO operations (NetworkManager
        //    removes separately-created wpa_supplicant group interfaces).
        for target in [&p2p_dev, &iface] {
            let out = wpa_cli(target, &["set", "p2p_no_group_iface", "1"]).await?;
            if !out.success {
                warn!(
                    "wpa_cli set p2p_no_group_iface failed on {target}: {}",
                    out.stderr.trim()
                );
            }
        }
        state.p2p_no_group_iface_set = true;
        *self.state.lock().unwrap() = Some(state.clone());

        // 2. Disconnect the station link (this also suppresses NM auto-connect
        //    for the interface until we explicitly bring the profile back up).
        let _ = nmcli(&["device", "disconnect", &iface]).await;
        wait_until_station_disconnected(&iface, Duration::from_secs(6)).await;
        // Let any in-progress scan settle; wpa_supplicant starts GO after scan.
        tokio::time::sleep(Duration::from_millis(2500)).await;

        // 3. Start autonomous GO (prefer 5 GHz when the user/peer chose it,
        //    falling back to 2.4 GHz if the adapter or regulatory domain refuses).
        let mut go_freq = if self.config.use_5ghz {
            GO_FREQ_MHZ_5G
        } else {
            GO_FREQ_MHZ
        };
        let mut freq_arg = format!("freq={go_freq}");
        let mut add_out = wpa_cli(&p2p_dev, &["p2p_group_add", &freq_arg]).await?;
        if !add_out.is_ok() {
            // Retry once; occasionally the first command races an ongoing scan.
            tokio::time::sleep(Duration::from_millis(800)).await;
            add_out = wpa_cli(&p2p_dev, &["p2p_group_add", &freq_arg]).await?;
        }
        if !add_out.is_ok() && go_freq != GO_FREQ_MHZ {
            warn!(
                "5 GHz P2P GO failed, retrying on 2.4 GHz: {}",
                add_out.stderr.trim()
            );
            tokio::time::sleep(Duration::from_millis(600)).await;
            go_freq = GO_FREQ_MHZ;
            freq_arg = format!("freq={go_freq}");
            add_out = wpa_cli(&p2p_dev, &["p2p_group_add", &freq_arg]).await?;
        }
        if !add_out.is_ok() {
            bail!(
                "p2p_group_add failed: stdout='{}' stderr='{}'",
                add_out.stdout.trim(),
                add_out.stderr.trim()
            );
        }

        // Wait for the GO interface to actually come up. With
        // p2p_no_group_iface=1 it is the primary interface itself.
        let status = wait_for_go_status(&iface, Duration::from_secs(14)).await?;
        state.group_started = true;
        *self.state.lock().unwrap() = Some(state.clone());

        let ssid = parse_status_field(&status, "ssid")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("GO started but no SSID in wpa_cli status"))?;
        let psk_out = wpa_cli(&iface, &["p2p_get_passphrase"]).await?;
        if !psk_out.is_ok() {
            bail!("could not read P2P GO passphrase: '{}'", psk_out.stdout.trim());
        }
        let psk = psk_out.stdout.trim().to_string();
        if psk.starts_with("FAIL") || psk.len() < 8 {
            bail!("invalid P2P GO passphrase: '{psk}'");
        }
        let mac = parse_status_field(&status, "p2p_device_address")
            .or_else(|| {
                std::fs::read_to_string(format!("/sys/class/net/{iface}/address"))
                    .ok()
                    .map(|s| s.trim().to_uppercase())
            })
            .ok_or_else(|| anyhow!("could not determine GO device address"))?;

        info!("P2P GO active: ssid='{ssid}' freq={go_freq} iface={iface} mac={mac}");

        // 4. Assign 192.168.49.1/24 and make sure the link is up.
        let _ = sudo(&["ip", "link", "set", "dev", &iface, "up"]).await;
        let add = sudo(&["ip", "addr", "add", GO_CIDR, "dev", &iface]).await?;
        if !add.success && !add.stderr.to_ascii_lowercase().contains("file exists") {
            bail!(
                "failed to assign {GO_CIDR} to {iface}: {}",
                add.stderr.trim()
            );
        }
        if !interface_has_ip(&iface, GO_IP).await {
            bail!("{GO_IP} was not assigned to {iface}");
        }

        // 5. Small DHCP server for the phone.
        let dnsmasq_pid_file = session_dir.join("dnsmasq.pid");
        let lease_file = session_dir.join("dnsmasq.leases");
        let log_file = session_dir.join("dnsmasq.log");
        let pid_s = dnsmasq_pid_file.to_string_lossy().to_string();
        let lease_s = lease_file.to_string_lossy().to_string();
        let log_s = log_file.to_string_lossy().to_string();
        let range_arg = format!("--dhcp-range={GO_DHCP_RANGE}");
        let start = sudo(&[
            "dnsmasq",
            "--conf-file=/dev/null",
            &format!("--interface={iface}"),
            "--bind-interfaces",
            &range_arg,
            "--dhcp-authoritative",
            "--dhcp-option=option:router,192.168.49.1",
            "--dhcp-option=option:dns-server,192.168.49.1",
            "--no-resolv",
            "--no-hosts",
            &format!("--pid-file={pid_s}"),
            &format!("--dhcp-leasefile={lease_s}"),
            &format!("--log-facility={log_s}"),
        ])
        .await?;
        if !start.success {
            let log_tail = std::fs::read_to_string(&log_file).unwrap_or_default();
            bail!(
                "dnsmasq failed to start: {}{}",
                start.stderr.trim(),
                if log_tail.is_empty() {
                    String::new()
                } else {
                    format!(" (log: {})", log_tail.trim())
                }
            );
        }
        state.dnsmasq_started = true;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let pid_text = std::fs::read_to_string(&dnsmasq_pid_file)
            .with_context(|| format!("read {}", dnsmasq_pid_file.display()))?;
        let pid: u32 = pid_text
            .trim()
            .parse()
            .with_context(|| format!("invalid dnsmasq pid '{}'", pid_text.trim()))?;
        if !process_alive(pid).await {
            let log_tail = std::fs::read_to_string(&log_file).unwrap_or_default();
            bail!("dnsmasq exited immediately (pid {pid}); log: {}", log_tail.trim());
        }
        state.dnsmasq_pid = Some(pid);
        *self.state.lock().unwrap() = Some(state);

        Ok(CreatedP2pGo {
            ssid,
            psk,
            mac,
            iface,
            ip: GO_IP.to_string(),
            port,
            freq_mhz: go_freq,
            session_dir,
        })
    }

    /// Legacy API: create group and return P2pInfo.
    pub async fn create_group(&self, port: i32) -> anyhow::Result<P2pInfo> {
        let go = self.create_go(port as u16).await?;
        Ok(P2pInfo::new(go.ssid, go.psk, go.mac, port))
    }

    /// Stop the GO, kill our dnsmasq, and restore the previous Wi-Fi network.
    pub async fn stop_group(&self) -> anyhow::Result<()> {
        let _guard = self.lifecycle.lock().await;
        let state = self.state.lock().unwrap().take();
        let Some(state) = state else {
            return Ok(());
        };
        info!("stopping P2P GO and restoring Wi-Fi...");
        cleanup_async(&state).await
    }

    /// Get the GO IP address (192.168.49.1 when active).
    pub fn get_hotspot_ip(&self) -> anyhow::Result<String> {
        Ok(GO_IP.to_string())
    }
}

impl Drop for WiFiP2pSender {
    fn drop(&mut self) {
        let state = self.state.lock().ok().and_then(|mut g| g.take());
        if let Some(state) = state {
            // Synchronous safety net; the detached watchdog also covers
            // SIGKILL/abort where Drop never runs.
            cleanup_blocking(&state);
        }
    }
}

async fn cleanup_async(state: &GoState) -> anyhow::Result<()> {
    let mut errors: Vec<String> = Vec::new();
    if let Some(pid) = state.dnsmasq_pid {
        stop_dnsmasq_async(pid).await;
    }
    let _ = sudo(&["ip", "addr", "del", GO_CIDR, "dev", &state.iface]).await;
    if state.group_started {
        let out = wpa_cli(&state.p2p_dev, &["p2p_group_remove", &state.iface]).await;
        match &out {
            Ok(o) if o.is_ok() => info!("Removed P2P GO on {}", state.iface),
            Ok(o) => {
                let _ = wpa_cli(&state.iface, &["p2p_group_remove", &state.iface]).await;
                warn!(
                    "p2p_group_remove on {} returned '{}'",
                    state.iface,
                    o.stdout.trim()
                );
            }
            Err(e) => errors.push(format!("p2p_group_remove: {e}")),
        }
    }
    if state.p2p_no_group_iface_set {
        let _ = wpa_cli(&state.p2p_dev, &["set", "p2p_no_group_iface", "0"]).await;
        let _ = wpa_cli(&state.iface, &["set", "p2p_no_group_iface", "0"]).await;
    }
    if let Err(e) = restore_wifi_async(&state.iface, state.previous_wifi.as_deref()).await {
        errors.push(e);
    }
    if errors.is_empty() {
        let _ = std::fs::remove_file(&state.marker_path);
        let _ = std::fs::remove_file(state.session_dir.join("dnsmasq.pid"));
        info!("Wi-Fi restoration complete");
        Ok(())
    } else {
        // Leave the marker so the watchdog retries on exit.
        Err(anyhow!("cleanup incomplete: {}", errors.join("; ")))
    }
}

fn cleanup_blocking(state: &GoState) {
    if let Some(pid) = state.dnsmasq_pid {
        stop_dnsmasq_blocking(pid);
    }
    let _ = sudo_blocking(&["ip", "addr", "del", GO_CIDR, "dev", &state.iface]);
    if state.group_started {
        let _ = wpa_cli_blocking(&state.p2p_dev, &["p2p_group_remove", &state.iface]);
    }
    if state.p2p_no_group_iface_set {
        let _ = wpa_cli_blocking(&state.p2p_dev, &["set", "p2p_no_group_iface", "0"]);
        let _ = wpa_cli_blocking(&state.iface, &["set", "p2p_no_group_iface", "0"]);
    }
    match restore_wifi_blocking(&state.iface, state.previous_wifi.as_deref()) {
        Ok(()) => {
            let _ = std::fs::remove_file(&state.marker_path);
            let _ = std::fs::remove_file(state.session_dir.join("dnsmasq.pid"));
        }
        Err(e) => eprintln!("[sharecat] Wi-Fi restore pending (watchdog will retry): {e}"),
    }
}

async fn stop_dnsmasq_async(pid: u32) {
    let _ = sudo(&["kill", &pid.to_string()]).await;
    for _ in 0..10 {
        if !process_alive(pid).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = sudo(&["kill", "-9", &pid.to_string()]).await;
}

fn stop_dnsmasq_blocking(pid: u32) {
    let _ = sudo_blocking(&["kill", &pid.to_string()]);
    for _ in 0..10 {
        if !process_alive_blocking(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = sudo_blocking(&["kill", "-9", &pid.to_string()]);
}

async fn restore_wifi_async(iface: &str, previous: Option<&str>) -> Result<(), String> {
    let Some(prev) = previous.filter(|s| !s.trim().is_empty()) else {
        // No known previous connection: ask NM to bring the device back.
        let _ = nmcli(&["device", "connect", iface]).await;
        for _ in 0..12 {
            if nmcli_device_connected(iface).await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        return Err(format!("could not reconnect {iface}"));
    };
    info!("Restoring Wi-Fi connection '{prev}' on {iface}");
    for attempt in 1..=4 {
        if nmcli_connection_active(iface, prev).await {
            return Ok(());
        }
        match nmcli(&["connection", "up", prev, "ifname", iface]).await {
            Ok(out) if out.is_ok() => {
                info!("nmcli connection up '{prev}' succeeded (attempt {attempt})");
            }
            Ok(out) => {
                warn!(
                    "nmcli connection up '{prev}' failed (attempt {attempt}): {}",
                    out.stderr.trim()
                );
            }
            Err(e) => warn!("nmcli error (attempt {attempt}): {e}"),
        }
        for _ in 0..16 {
            if nmcli_connection_active(iface, prev).await {
                info!("Restored Wi-Fi connection: {prev}");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let _ = nmcli(&["device", "connect", iface]).await;
    for _ in 0..10 {
        if nmcli_connection_active(iface, prev).await || nmcli_device_connected(iface).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("could not restore Wi-Fi connection '{prev}' on {iface}"))
}

fn restore_wifi_blocking(iface: &str, previous: Option<&str>) -> Result<(), String> {
    let Some(prev) = previous.filter(|s| !s.trim().is_empty()) else {
        let _ = nmcli_blocking(&["device", "connect", iface]);
        for _ in 0..12 {
            if nmcli_device_connected_blocking(iface) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        return Err(format!("could not reconnect {iface}"));
    };
    for attempt in 1..=3 {
        if nmcli_connection_active_blocking(iface, prev) {
            return Ok(());
        }
        let _ = nmcli_blocking(&["connection", "up", prev, "ifname", iface]);
        for _ in 0..12 {
            if nmcli_connection_active_blocking(iface, prev) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        std::thread::sleep(Duration::from_millis(500));
        let _ = attempt;
    }
    let _ = nmcli_blocking(&["device", "connect", iface]);
    for _ in 0..10 {
        if nmcli_connection_active_blocking(iface, prev) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("could not restore Wi-Fi connection '{prev}' on {iface}"))
}

async fn capture_previous_wifi(iface: &str) -> Option<String> {
    let out = nmcli(&[
        "-t",
        "-f",
        "NAME,TYPE,DEVICE",
        "connection",
        "show",
        "--active",
    ])
    .await
    .ok()?;
    if !out.success {
        return None;
    }
    parse_active_wifi(&out.stdout, iface)
}

fn parse_active_wifi(text: &str, iface: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.rsplitn(3, ':');
        let (Some(dev), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if dev == iface
            && kind == "802-11-wireless"
            && !name.starts_with("sharecat-wifi-")
            && !name.starts_with("DIRECT-")
        {
            return Some(name.to_string());
        }
    }
    None
}

fn create_session_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))?;
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache"))
        .join("sharecat");
    std::fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("send-{}-{}-{}", std::process::id(), seq, now_nanos()));
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

fn spawn_watchdog(iface: &str, previous: Option<&str>, session_dir: &Path) -> anyhow::Result<()> {
    let script = r#"
marker="$4/active"
while kill -0 "$1" 2>/dev/null; do sleep 1; done
[ -f "$marker" ] || exit 0
IFACE="$2"; PREV="$3"; SESS="$4"; P2PDEV="p2p-dev-$IFACE"; SOCK=/run/wpa_supplicant
WPA=$(command -v wpa_cli 2>/dev/null || echo /usr/sbin/wpa_cli)
if [ -f "$SESS/dnsmasq.pid" ]; then
  PID=$(cat "$SESS/dnsmasq.pid" 2>/dev/null || true)
  if [ -n "$PID" ]; then
    sudo -n kill "$PID" >/dev/null 2>&1 || true
    sleep 0.3
    sudo -n kill -9 "$PID" >/dev/null 2>&1 || true
  fi
  rm -f "$SESS/dnsmasq.pid"
fi
sudo -n ip addr del 192.168.49.1/24 dev "$IFACE" >/dev/null 2>&1 || true
sudo -n "$WPA" -p "$SOCK" -i "$P2PDEV" p2p_group_remove "$IFACE" >/dev/null 2>&1 || true
sudo -n "$WPA" -p "$SOCK" -i "$P2PDEV" set p2p_no_group_iface 0 >/dev/null 2>&1 || true
sudo -n "$WPA" -p "$SOCK" -i "$IFACE" set p2p_no_group_iface 0 >/dev/null 2>&1 || true
if [ -n "$PREV" ]; then
  for i in 1 2 3 4 5 6 7 8; do
    nmcli connection up "$PREV" ifname "$IFACE" >/dev/null 2>&1 && break
    sleep 1
  done
else
  nmcli device connect "$IFACE" >/dev/null 2>&1 || true
fi
VPN_MARK="$HOME/.cache/sharecat/vpn-active"
if [ -f "$VPN_MARK" ] && command -v mullvad >/dev/null 2>&1; then
  for i in 1 2 3; do
    mullvad connect >/dev/null 2>&1 && break
    sleep 2
  done
  rm -f "$VPN_MARK"
fi
rm -f "$marker"
exit 0
"#;
    let log_path = session_dir.join("watchdog.log");
    let log = std::fs::File::create(&log_path)
        .with_context(|| format!("create {}", log_path.display()))?;
    let log_err = log.try_clone().ok();
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(script)
        .arg("sharecat-watchdog")
        .arg(std::process::id().to_string())
        .arg(iface)
        .arg(previous.unwrap_or(""))
        .arg(session_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(log_err.map(Stdio::from).unwrap_or_else(Stdio::null));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().context("spawn Wi-Fi restore watchdog")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Command helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct CmdOut {
    success: bool,
    stdout: String,
    stderr: String,
}

impl CmdOut {
    fn is_ok(&self) -> bool {
        self.success
            && !self
                .stdout
                .trim()
                .eq_ignore_ascii_case("FAIL")
    }
}

async fn run(program: &str, args: &[String]) -> anyhow::Result<CmdOut> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("run {program} {}", args.join(" ")))?;
    Ok(CmdOut {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    })
}

async fn sudo(args: &[&str]) -> anyhow::Result<CmdOut> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("-n".to_string());
    full.extend(args.iter().map(|s| (*s).to_string()));
    run("sudo", &full).await
}

async fn nmcli(args: &[&str]) -> anyhow::Result<CmdOut> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    run("nmcli", &owned).await
}

async fn wpa_cli(iface: &str, args: &[&str]) -> anyhow::Result<CmdOut> {
    // Prefer the absolute binary path if available (sudo secure_path normally
    // includes /usr/sbin; this also works with custom sudo configs).
    let program = if Path::new("/usr/sbin/wpa_cli").exists() {
        "/usr/sbin/wpa_cli"
    } else {
        "wpa_cli"
    };
    let mut full: Vec<String> = vec![
        "-n".into(),
        program.into(),
        "-p".into(),
        WPA_CTRL_DIR.into(),
        "-i".into(),
        iface.into(),
    ];
    full.extend(args.iter().map(|s| (*s).to_string()));
    run("sudo", &full).await
}

fn sudo_blocking(args: &[&str]) -> CmdOut {
    let mut full = vec!["-n".to_string()];
    full.extend(args.iter().map(|s| (*s).to_string()));
    run_blocking("sudo", &full)
}

fn wpa_cli_blocking(iface: &str, args: &[&str]) -> CmdOut {
    let program = if Path::new("/usr/sbin/wpa_cli").exists() {
        "/usr/sbin/wpa_cli"
    } else {
        "wpa_cli"
    };
    let mut full: Vec<String> = vec![
        "-n".into(),
        program.into(),
        "-p".into(),
        WPA_CTRL_DIR.into(),
        "-i".into(),
        iface.into(),
    ];
    full.extend(args.iter().map(|s| (*s).to_string()));
    run_blocking("sudo", &full)
}

fn nmcli_blocking(args: &[&str]) -> CmdOut {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    run_blocking("nmcli", &owned)
}

fn run_blocking(program: &str, args: &[String]) -> CmdOut {
    match std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => CmdOut {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        },
        Err(e) => CmdOut {
            success: false,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

async fn process_alive(pid: u32) -> bool {
    let out = sudo(&["kill", "-0", &pid.to_string()]).await;
    matches!(out, Ok(o) if o.success)
}

fn process_alive_blocking(pid: u32) -> bool {
    sudo_blocking(&["kill", "-0", &pid.to_string()]).success
}

async fn interface_has_ip(iface: &str, ip: &str) -> bool {
    let out = sudo(&["ip", "-4", "-o", "addr", "show", "dev", iface]).await;
    matches!(out, Ok(o) if o.stdout.contains(ip))
}

async fn wait_until_station_disconnected(iface: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(out) = nmcli(&["-t", "-f", "DEVICE,STATE", "device", "status"]).await
            && out
                .stdout
                .lines()
                .any(|l| l.starts_with(&format!("{iface}:")) && l.contains(":disconnected"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_go_status(iface: &str, timeout: Duration) -> anyhow::Result<String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        match wpa_cli(iface, &["status"]).await {
            Ok(out) if out.success => {
                last = out.stdout.clone();
                let ready = parse_status_field(&out.stdout, "ssid").is_some()
                    && last.contains("wpa_state=COMPLETED")
                    && (last.contains("mode=P2P GO") || last.contains("mode=GO"));
                if ready {
                    return Ok(out.stdout);
                }
            }
            Ok(out) => last = out.stdout,
            Err(e) => debug!("status poll error: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(anyhow!(
        "GO did not become active on {iface} within {}s (last status: {})",
        timeout.as_secs(),
        last.trim()
    ))
}

fn parse_status_field(status: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    status
        .lines()
        .find_map(|l| l.strip_prefix(&prefix).map(|v| v.trim().to_string()))
}

async fn nmcli_device_connected(iface: &str) -> bool {
    match nmcli(&["-t", "-f", "DEVICE,STATE", "device", "status"]).await {
        Ok(out) => out
            .stdout
            .lines()
            .any(|l| l.starts_with(&format!("{iface}:")) && l.contains(":connected")),
        Err(_) => false,
    }
}

async fn nmcli_connection_active(iface: &str, name: &str) -> bool {
    match nmcli(&[
        "-t",
        "-f",
        "DEVICE,STATE,CONNECTION",
        "device",
        "status",
    ])
    .await
    {
        Ok(out) => out.stdout.lines().any(|l| {
            let mut parts = l.splitn(3, ':');
            matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(d), Some(s), Some(c)) if d == iface && s == "connected" && c == name
            )
        }),
        Err(_) => false,
    }
}

fn nmcli_device_connected_blocking(iface: &str) -> bool {
    let out = nmcli_blocking(&["-t", "-f", "DEVICE,STATE", "device", "status"]);
    out.stdout
        .lines()
        .any(|l| l.starts_with(&format!("{iface}:")) && l.contains(":connected"))
}

fn nmcli_connection_active_blocking(iface: &str, name: &str) -> bool {
    let out = nmcli_blocking(&[
        "-t",
        "-f",
        "DEVICE,STATE,CONNECTION",
        "device",
        "status",
    ]);
    out.stdout.lines().any(|l| {
        let mut parts = l.splitn(3, ':');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(d), Some(s), Some(c)) if d == iface && s == "connected" && c == name
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_credentials_unused() {
        // Existing tests only checked credential shape before; the GO now
        // uses wpa_supplicant's generated SSID/passphrase.
        let sender = WiFiP2pSender::new("wlan0");
        assert_eq!(sender.get_hotspot_ip().unwrap(), "192.168.49.1");
    }

    #[test]
    fn test_parse_active_wifi() {
        let text = "lo:loopback:lo\nExampleNet:802-11-wireless:wlp2s0\n";
        assert_eq!(parse_active_wifi(text, "wlp2s0").as_deref(), Some("ExampleNet"));
        assert_eq!(parse_active_wifi(text, "wlan0"), None);
    }

    #[test]
    fn test_parse_status_field() {
        let status = "bssid=02:00:00:00:00:01\nssid=DIRECT-Fg\nmode=P2P GO\nwpa_state=COMPLETED\np2p_device_address=02:00:00:00:00:02\n";
        assert_eq!(parse_status_field(status, "ssid").as_deref(), Some("DIRECT-Fg"));
        assert_eq!(parse_status_field(status, "mode").as_deref(), Some("P2P GO"));
        assert_eq!(
            parse_status_field(status, "p2p_device_address").as_deref(),
            Some("02:00:00:00:00:02")
        );
    }
}
