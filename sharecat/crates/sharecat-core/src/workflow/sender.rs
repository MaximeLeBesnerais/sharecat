//! 发送端工作流 (PC -> phone, MTA v1)
//!
//! Order of operations:
//! 1. Build an indexed Stored ZIP and start the HTTPS/WSS server (TLS cert).
//! 2. Open a persistent BLE GATT session to the phone (read `DeviceInfo`).
//! 3. Create a real Wi-Fi Direct GO via wpa_supplicant (`192.168.49.1/24` +
//!    dnsmasq DHCP). Wi-Fi credentials are captured first and restored on every
//!    exit path (including `Drop` and the watchdog in `wifi::p2p_sender`).
//! 4. For Xiaomi phones, perform the `DIRECT-WU-` warmup + status polling.
//! 5. Write the real encrypted `P2pInfo` (Write With Response, long write).
//! 6. Wait for the phone to download the ZIP and send its final WSS status.

use crate::ble::{BleClientError, DiscoveredDevice, GattConnector, GattSession};
use crate::crypto::BleSecurityPersistent;
use crate::transfer::{
    FileEntry, SendOutcome, SenderServer, TransferStatus, TransferTask, build_stored_zip,
};
use super::vpn::VpnGuard;
use crate::wifi::{CreatedP2pGo, P2pConfig, WiFiP2pSender};
use log::{debug, info, warn};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const WARM_CACHE_TTL: Duration = Duration::from_secs(60);
const XIAOMI_WARMUP_WAIT: Duration = Duration::from_millis(9900);
const XIAOMI_POLL_TIMEOUT: Duration = Duration::from_millis(4500);
const XIAOMI_POLL_INTERVAL: Duration = Duration::from_millis(150);
const STAGE2_GATT_GRACE: Duration = Duration::from_millis(150);
const FINAL_STATUS_GRACE: Duration = Duration::from_secs(5);
const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

static WARM_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn warm_cache() -> &'static Mutex<HashMap<String, Instant>> {
    WARM_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn warm_key(device: &DiscoveredDevice) -> String {
    let name = device.name.trim();
    if name.is_empty() {
        format!("addr:{}", device.address.to_ascii_lowercase())
    } else {
        format!("name:{}", name.to_ascii_lowercase())
    }
}

fn is_warm(key: &str) -> bool {
    warm_cache()
        .lock()
        .ok()
        .is_some_and(|cache| cache.get(key).is_some_and(|t| t.elapsed() < WARM_CACHE_TTL))
}

fn mark_warm(key: &str) {
    if let Ok(mut cache) = warm_cache().lock() {
        cache.retain(|_, t| t.elapsed() < WARM_CACHE_TTL);
        cache.insert(key.to_string(), Instant::now());
    }
}

fn invalidate_warm(key: &str) {
    if let Ok(mut cache) = warm_cache().lock() {
        cache.remove(key);
    }
}

/// 发送进度回调
pub trait SendProgressCallback: Send + Sync {
    fn on_status(&self, status: &str);
    fn on_progress(&self, sent: u64, total: u64, bytes_sent: u64, bytes_total: u64, elapsed_ms: u64);
    fn on_complete(&self);
    fn on_error(&self, error: &str);
}

/// 发送选项
pub struct SendOptions {
    pub wifi_interface: String,
    pub use_5ghz: bool,
    pub sender_name: String,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            wifi_interface: "wlan0".to_string(),
            use_5ghz: true,
            sender_name: hostname::get()
                .map(|h| h.to_string_lossy().to_string())
                .unwrap_or_else(|_| "ShareCat".to_string()),
        }
    }
}

struct SendDirGuard(PathBuf);

impl Drop for SendDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_send_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache"))
        .join("sharecat");
    std::fs::create_dir_all(&base)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = base.join(format!("session-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn random_alnum(len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..len)
        .map(|_| {
            let idx = (rand::random::<u32>() as usize) % CHARS.len();
            CHARS[idx] as char
        })
        .collect()
}

fn random_hex4() -> String {
    format!("{:04x}", rand::random::<u16>())
}

/// 发送端工作流
pub struct Sender {
    options: SendOptions,
    wifi_sender: WiFiP2pSender,
    security: Arc<BleSecurityPersistent>,
}

impl Sender {
    pub fn new(options: SendOptions) -> anyhow::Result<Self> {
        let wifi_sender = WiFiP2pSender::with_config(P2pConfig {
            interface: options.wifi_interface.clone(),
            use_5ghz: options.use_5ghz,
            ..Default::default()
        });
        let security = Arc::new(BleSecurityPersistent::new()?);
        Ok(Self {
            options,
            wifi_sender,
            security,
        })
    }

    /// Best-effort cleanup of any active GO / Wi-Fi restoration.
    pub async fn cleanup(&self) {
        if let Err(e) = self.wifi_sender.stop_group().await {
            warn!("cleanup warning: {e:#}");
        }
    }

    /// 发送文件到指定设备
    pub async fn send_to_device<C: SendProgressCallback>(
        &self,
        device: &DiscoveredDevice,
        files: Vec<PathBuf>,
        callback: &C,
    ) -> anyhow::Result<()> {
        let _ = &self.security;
        callback.on_status("准备发送...");

        let mut file_entries = Vec::new();
        for path in &files {
            let meta = tokio::fs::metadata(path).await?;
            if !meta.is_file() {
                anyhow::bail!("not a regular file: {}", path.display());
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "file".to_string());
            let mime_type = mime_guess::from_path(path)
                .first()
                .map(|m| m.to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string());
            file_entries.push(FileEntry {
                path: path.clone(),
                name,
                size: meta.len(),
                mime_type,
            });
        }
        if file_entries.is_empty() {
            anyhow::bail!("no files selected to send");
        }

        let task_id = format!("{}", 100_000 + (rand::random::<u32>() % 900_000));
        let sender_id = random_hex4();
        let sender_name = self.options.sender_name.trim();
        let sender_name = if sender_name.is_empty() {
            "ShareCat".to_string()
        } else {
            sender_name.to_string()
        };

        let session_dir = create_send_dir()?;
        let _dir_guard = SendDirGuard(session_dir.clone());

        callback.on_status("打包文件...");
        let zip_path = session_dir.join("payload.zip");
        let zip_entries = file_entries.clone();
        let zip_path_clone = zip_path.clone();
        let (zip_len, total_size) = tokio::task::spawn_blocking(move || {
            build_stored_zip(&zip_entries, &zip_path_clone)
        })
        .await??;
        debug!(
            "prepared zip: {} bytes, original {} bytes, {} files",
            zip_len,
            total_size,
            file_entries.len()
        );

        let task = TransferTask {
            task_id: task_id.clone(),
            files: file_entries,
            sender_id: sender_id.clone(),
            sender_name: sender_name.clone(),
        };
        let server = SenderServer::start(task, zip_path, zip_len, total_size, &session_dir).await?;
        let mut status_rx = server.subscribe_status();
        callback.on_status(&format!("服务器启动于端口 {}", server.port));

        callback.on_status("连接手机蓝牙...");
        let connector = match GattConnector::new().await {
            Ok(c) => c,
            Err(e) => {
                server.stop();
                return Err(anyhow::anyhow!("BLE unavailable: {e}"));
            }
        };
        let mut gatt = match connector.open(&device.address).await {
            Ok(g) => g,
            Err(e) => {
                server.stop();
                return Err(anyhow::anyhow!(
                    "无法连接手机 GATT ({}): {e}",
                    device.address
                ));
            }
        };

        // Suspending Mullvad before taking Wi-Fi down avoids the tunnel dying
        // silently during the GO and lets us restore it reliably afterwards.
        let mut vpn = VpnGuard::start(std::env::var_os("SHARECAT_EXTERNAL_VPN").is_none()).await;
        vpn.suspend().await;

        callback.on_status("创建 Wi-Fi Direct 热点...");
        let go = match self.wifi_sender.create_go(server.port as u16).await {
            Ok(go) => go,
            Err(e) => {
                let _ = gatt.disconnect().await;
                server.stop();
                vpn.restore("P2P GO creation failed").await;
                return Err(e);
            }
        };
        callback.on_status(&format!("热点已创建: {}", go.ssid));

        let warm_key = warm_key(device);
        let is_xiaomi = device
            .brand_id
            .is_some_and(|id| (30..=39).contains(&id))
            || device.brand.eq_ignore_ascii_case("Xiaomi")
            || device.name.to_ascii_lowercase().contains("xiaomi");

        let result: anyhow::Result<()> = async {
            if is_xiaomi && !is_warm(&warm_key) {
                callback.on_status("小米设备预热中（约 10-15 秒）...");
                run_xiaomi_warmup(&connector, &mut gatt, &go, &device.address).await?;
                mark_warm(&warm_key);
            }

            callback.on_status("已获取热点信息，正在发送给手机...");
            let write_res = gatt
                .write_p2p(
                    &sender_id,
                    &go.ssid,
                    &go.psk,
                    &go.mac,
                    go.port,
                    go.freq_mhz,
                    STAGE2_GATT_GRACE,
                    None,
                )
                .await;
            if let Err(e) = write_res {
                warn!("real P2pInfo write failed ({e}); reconnecting GATT once");
                gatt = connector.open(&device.address).await?;
                gatt.write_p2p(
                    &sender_id,
                    &go.ssid,
                    &go.psk,
                    &go.mac,
                    go.port,
                    go.freq_mhz,
                    STAGE2_GATT_GRACE,
                    None,
                )
                .await?;
            }
            let _ = gatt.disconnect().await;

            server.begin_transfer_wait();
            callback.on_status("等待手机连接并完成版本协商...");
            let mut announced_request = false;
            let mut outcome_rx = server.outcome_watch();
            let outcome = loop {
                if let Some(outcome) = outcome_rx.borrow().clone() {
                    break outcome;
                }
                if server.is_download_finished() && server.idle_elapsed() >= FINAL_STATUS_GRACE {
                    break SendOutcome::Done;
                }
                if !announced_request && server.request_sent() {
                    callback.on_status("已发送文件请求，请在手机上确认接收");
                    announced_request = true;
                }
                if server.idle_elapsed() >= TRANSFER_IDLE_TIMEOUT {
                    let reason = if server.request_sent() {
                        "发送文件请求后等待手机响应或下载超时"
                    } else {
                        "等待手机连接或版本协商超时"
                    };
                    break SendOutcome::Failed(reason.into());
                }
                tokio::select! {
                    changed = outcome_rx.changed() => {
                        if changed.is_err() {
                            break SendOutcome::Failed("状态通道关闭".into());
                        }
                    }
                    status = status_rx.recv() => {
                        match status {
                            Ok(TransferStatus::Transferring { progress, bytes_sent, bytes_total, elapsed_ms }) => {
                                callback.on_progress((progress * 100.0) as u64, 100, bytes_sent, bytes_total, elapsed_ms);
                            }
                            Ok(TransferStatus::Completed) => callback.on_status("传输完成！"),
                            Ok(TransferStatus::Rejected(r)) => callback.on_status(&format!("接收端拒绝: {r}")),
                            Ok(TransferStatus::Failed(e)) => callback.on_status(&format!("传输失败: {e}")),
                            _ => {}
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            };

            match outcome {
                SendOutcome::Done => {
                    callback.on_complete();
                    Ok(())
                }
                SendOutcome::Declined(reason) => {
                    Err(anyhow::anyhow!("接收端拒绝: {reason}"))
                }
                SendOutcome::Failed(e) => {
                    if e.contains("超时") || e.contains("timed out") {
                        invalidate_warm(&warm_key);
                    }
                    Err(anyhow::anyhow!("传输失败: {e}"))
                }
                SendOutcome::Cancelled => Err(anyhow::anyhow!("传输已取消")),
            }
        }
        .await;

        let _ = gatt.disconnect().await;
        server.stop();
        match self.wifi_sender.stop_group().await {
            Ok(()) => callback.on_status("已恢复 Wi-Fi 连接"),
            Err(e) => {
                warn!("Wi-Fi restore warning: {e:#}");
                callback.on_status(&format!("Wi-Fi 恢复警告: {e}"));
            }
        }
        vpn.restore("send finished").await;
        if let Err(e) = &result {
            callback.on_error(&e.to_string());
        }
        result
    }
}

async fn run_xiaomi_warmup(
    connector: &GattConnector,
    gatt: &mut GattSession,
    go: &CreatedP2pGo,
    address: &str,
) -> anyhow::Result<()> {
    let warmup_ssid = format!("DIRECT-WU-{}", random_alnum(6));
    let warmup_psk = random_alnum(8);
    let warmup_sender = random_hex4();
    info!("Xiaomi warmup stage 1: ssid={warmup_ssid} port={}", go.port);
    let mut write_res = write_stage1(gatt, &warmup_sender, &warmup_ssid, &warmup_psk, go).await;
    if let Err(e) = write_res {
        warn!("warmup write failed ({e}); reconnecting GATT once");
        *gatt = connector.open(address).await?;
        write_res = write_stage1(gatt, &warmup_sender, &warmup_ssid, &warmup_psk, go).await;
    }
    write_res?;

    tokio::time::sleep(XIAOMI_WARMUP_WAIT).await;

    let deadline = Instant::now() + XIAOMI_POLL_TIMEOUT;
    let mut idle_confirmed = false;
    while Instant::now() < deadline {
        match gatt.read_device_info().await {
            Ok(info) if info.state == 0 => {
                info!("Xiaomi warmup settled (DeviceInfo.state=0)");
                idle_confirmed = true;
                break;
            }
            Ok(info) => debug!("Xiaomi warmup: peer still busy state={}", info.state),
            Err(e) => debug!("Xiaomi warmup status poll failed: {e}"),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(XIAOMI_POLL_INTERVAL)).await;
    }
    if !idle_confirmed {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}

async fn write_stage1(
    gatt: &GattSession,
    sender_id: &str,
    ssid: &str,
    psk: &str,
    go: &CreatedP2pGo,
) -> Result<(), BleClientError> {
    gatt.write_p2p(
        sender_id,
        ssid,
        psk,
        &go.mac,
        go.port,
        go.freq_mhz,
        Duration::ZERO,
        None,
    )
    .await
}

/// 简化的发送回调实现
pub struct SimpleSendCallback {
    tx: mpsc::Sender<SendEvent>,
}

#[derive(Debug, Clone)]
pub enum SendEvent {
    Status(String),
    Progress { sent: u64, total: u64, bytes_sent: u64, bytes_total: u64, elapsed_ms: u64 },
    Complete,
    Error(String),
}

impl SimpleSendCallback {
    pub fn new() -> (Self, mpsc::Receiver<SendEvent>) {
        let (tx, rx) = mpsc::channel(32);
        (Self { tx }, rx)
    }
}

impl SendProgressCallback for SimpleSendCallback {
    fn on_status(&self, status: &str) {
        let _ = self.tx.try_send(SendEvent::Status(status.to_string()));
    }

    fn on_progress(&self, sent: u64, total: u64, bytes_sent: u64, bytes_total: u64, elapsed_ms: u64) {
        let _ = self.tx.try_send(SendEvent::Progress { sent, total, bytes_sent, bytes_total, elapsed_ms });
    }

    fn on_complete(&self) {
        let _ = self.tx.try_send(SendEvent::Complete);
    }

    fn on_error(&self, error: &str) {
        let _ = self.tx.try_send(SendEvent::Error(error.to_string()));
    }
}
