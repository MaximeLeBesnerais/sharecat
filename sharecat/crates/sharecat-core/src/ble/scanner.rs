//! BLE Scanner for CatShare (MTA) Compatible Devices
//!
//! Handles discovery of devices broadcasting the CatShare/MTA protocol via BLE.
//! Uses `bluer` to interface with BlueZ.
//!
//! # Logic
//!
//! A receiver is recognised only from MTA-specific advertising data:
//! 1. The 128-bit service UUID `00003331-...` (CatShare base `...008123456789`
//!    or the standard Bluetooth SIG base `...00805f9b34fb`).
//! 2. The 6-byte brand/capability service data under a 16-bit UUID `0xXXYY`
//!    where `X` carries flags (`bit0` = 5 GHz) and `YY` is the brand id
//!    (e.g. Xiaomi advertises `0x1F1E` = flags `0x1f`, brand `0x1e` = Xiaomi).
//! 3. The 27-byte scan-response service data under UUID `0xFFFF`
//!    (`[8..10]` sender id, `[10..len-1]` UTF-8 name, last byte flags).
//!
//! BlueZ fires `DeviceAdded` only once, before the active scan response has
//! necessarily arrived, and rotates random addresses. The scanner therefore
//! polls the BlueZ device properties during the scan and accumulates primary
//! advertisement and scan-response fragments per address.
//!
//! Xiaomi's vendor identity ads (`0xFCC0` / `0xFDAA`) and the generic Xiaomi
//! manufacturer id (`0x038F`) are *not* MTA evidence on their own; treating
//! them as such produced phantom devices with garbage names.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bluer::{Adapter, Device, Session};
use futures_util::StreamExt;
use log::{debug, info};
use uuid::Uuid;

/// Scan Response UUID (Legacy): `0xFFFF`.
const SCAN_RESPONSE_UUID16: u16 = 0xFFFF;
/// Minimum length of the `0xFFFF` payload (`[0..8]` reserved, `[8..10]` sender
/// id, `[10..]` name, `[last]` flags).
const SCAN_RESPONSE_MIN_LEN: usize = 11;
/// Xiaomi vendor service-data UUID carrying the full device name.
const XIAOMI_FULL_NAME_UUID16: u16 = 0xFCC0;

/// The Base UUID suffix for Bluetooth SIG (little-endian layout in `Uuid::as_bytes`).
const BASE_UUID_SUFFIX: [u8; 12] = [
    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb,
];

/// Known brands found in CatShare/MTA protocol
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Brand {
    Xiaomi,
    BlackShark,
    Oppo,
    Realme,
    OnePlus,
    Vivo,
    Meizu,
    Nubia,
    Samsung,
    Zte,
    Smartisan,
    Lenovo,
    Motorola,
    Nio,
    Honor,
    Hisense,
    Asus,
    Rog,
    Unknown(i16),
}

impl std::fmt::Display for Brand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Xiaomi => write!(f, "Xiaomi"),
            Self::BlackShark => write!(f, "Black Shark"),
            Self::Oppo => write!(f, "OPPO"),
            Self::Realme => write!(f, "realme"),
            Self::OnePlus => write!(f, "OnePlus"),
            Self::Vivo => write!(f, "vivo"),
            Self::Meizu => write!(f, "Meizu"),
            Self::Nubia => write!(f, "Nubia"),
            Self::Samsung => write!(f, "Samsung"),
            Self::Zte => write!(f, "ZTE"),
            Self::Smartisan => write!(f, "Smartisan"),
            Self::Lenovo => write!(f, "Lenovo"),
            Self::Motorola => write!(f, "Motorola"),
            Self::Nio => write!(f, "NIO"),
            Self::Honor => write!(f, "Honor"),
            Self::Hisense => write!(f, "Hisense"),
            Self::Asus => write!(f, "Asus"),
            Self::Rog => write!(f, "ROG"),
            Self::Unknown(id) => write!(f, "Unknown ({})", id),
        }
    }
}

impl From<i16> for Brand {
    fn from(id: i16) -> Self {
        // Original logic derived from decompiled Java/Smali code.
        // Some negative values correspond to signed byte interpretations of high keys.
        match id {
            11 => Self::Realme,
            10..=19 => Self::Oppo,
            20..=29 => Self::Vivo,
            32 => Self::BlackShark,
            30..=39 => Self::Xiaomi,
            41..=45 => Self::OnePlus,
            50..=59 => Self::Meizu,
            60..=69 => Self::Nubia,
            70..=75 => Self::Samsung,
            80..=89 => Self::Zte,
            90..=95 => Self::Smartisan,
            100..=109 => Self::Lenovo,
            110..=119 => Self::Motorola,
            120..=129 => Self::Nio,
            140..=149 => Self::Honor,
            // Java signed byte: -86 (0xAA) .. -77
            -86..=-77 | 170..=179 => Self::Hisense,
            // Java signed byte: -96 (0xA0) .. -87
            -96 | 160 => Self::Rog,
            -95..=-87 | 161..=169 => Self::Asus,
            _ => Self::Unknown(id),
        }
    }
}

/// Helper for backward compatibility with existing code
pub fn get_vendor_name(id: i16) -> String {
    Brand::from(id).to_string()
}

#[derive(Debug, Clone)]
pub struct DiscoveredDevice {
    pub name: String,
    pub address: String,
    pub sender_id: String,
    pub brand: String,
    pub brand_id: Option<i16>,
    pub rssi: Option<i16>,
    pub supports_5ghz: bool,
}

#[async_trait]
pub trait ScanCallback: Send + Sync {
    async fn on_device_found(&self, device: DiscoveredDevice);
}

/// 通用的基于 Channel 的扫描回调
///
/// 将发现的设备转换为指定类型的事件并发送到 channel。
pub struct ChannelScanCallback<F, T> {
    tx: tokio::sync::mpsc::Sender<T>,
    map_fn: F,
}

impl<F, T> ChannelScanCallback<F, T>
where
    F: Fn(DiscoveredDevice) -> T + Send + Sync,
    T: Send,
{
    pub fn new(tx: tokio::sync::mpsc::Sender<T>, map_fn: F) -> Self {
        Self { tx, map_fn }
    }
}

#[async_trait]
impl<F, T> ScanCallback for ChannelScanCallback<F, T>
where
    F: Fn(DiscoveredDevice) -> T + Send + Sync,
    T: Send,
{
    async fn on_device_found(&self, device: DiscoveredDevice) {
        let event = (self.map_fn)(device);
        let _ = self.tx.send(event).await;
    }
}

// ---------------------------------------------------------------------------
// Advertisement parsing helpers
// ---------------------------------------------------------------------------

/// Return the 16-bit UUID value if `uuid` is a 16-bit UUID expanded onto the
/// standard Bluetooth SIG base (`0000xxxx-0000-1000-8000-00805f9b34fb`).
fn uuid16(uuid: &Uuid) -> Option<u16> {
    let b = uuid.as_bytes();
    if b[0..2] != [0, 0] || b[4..] != BASE_UUID_SUFFIX {
        return None;
    }
    Some(u16::from_be_bytes([b[2], b[3]]))
}

/// MTA advertisement service UUIDs: `00003331`..`00003334`, regardless of
/// whether the CatShare custom base or the standard SIG base is used.
fn is_mta_adv_uuid(uuid: &Uuid) -> bool {
    let b = uuid.as_bytes();
    b[0] == 0 && b[1] == 0 && b[2] == 0x33 && matches!(b[3], 0x31..=0x34)
}

fn is_known_brand_id(id: u8) -> bool {
    matches!(
        id,
        10..=19 | 20..=29 | 30..=39 | 41..=45 | 50..=59 | 60..=69 | 70..=75 | 80..=89
            | 90..=99 | 100..=109 | 255
    )
}

/// Clean a device name coming from an advertisement.
fn clean_name(raw: &str) -> Option<String> {
    let mut cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect();
    if cleaned.ends_with('\t') {
        cleaned.pop();
        cleaned.push('…');
    }
    let cleaned = cleaned.replace('\t', " ").trim().to_string();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '\u{FFFD}' || c.is_whitespace()) {
        None
    } else {
        Some(cleaned)
    }
}

/// Reject placeholder / MAC-like names that BlueZ sometimes exposes.
fn is_name_suspicious(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "<unknown>"
        || trimmed.starts_with('(')
        || trimmed.ends_with('$')
        || trimmed.ends_with('\t')
    {
        return true;
    }
    // MAC address style: "AA:BB:CC:DD:EE:FF" or "AA-BB-CC-DD-EE-FF".
    if trimmed.len() == 17 {
        let sep = trimmed.as_bytes()[2];
        if sep == b':' || sep == b'-' {
            let is_mac = trimmed.split(sep as char).count() == 6
                && trimmed
                    .split(sep as char)
                    .all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()));
            if is_mac {
                return true;
            }
        }
    }
    false
}

/// Extract human-readable UTF-8 fragments from Xiaomi's `0xFCC0` payload.
///
/// The full name is split by a binary metadata field, e.g.
/// `测试者's Xia` + binary + `omi 17 Ultra`.
fn parse_xiaomi_full_name(payload: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(payload);
    // Treat control / binary separators as fragment boundaries, like the
    // Python sniffer does with U+FFFD.
    let text: String = text
        .chars()
        .map(|c| if c.is_control() && c != '\t' { '\u{FFFD}' } else { c })
        .collect();
    let mut fragments: Vec<String> = Vec::new();
    for segment in text.split('\u{FFFD}') {
        let filtered: String = segment
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ' || !c.is_ascii())
            .collect();
        let Some(start) = filtered
            .char_indices()
            .find(|(_, c)| c.is_alphanumeric() || (*c as u32) >= 0x4e00)
            .map(|(i, _)| i)
        else {
            continue;
        };
        let candidate = filtered[start..].trim();
        if candidate.chars().count() < 2 {
            continue;
        }
        let has_cjk = candidate
            .chars()
            .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
        let has_words = candidate
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|w| w.len() >= 2);
        if has_cjk || (has_words && candidate.contains(' ')) {
            fragments.push(candidate.to_string());
        }
    }
    if fragments.is_empty() {
        None
    } else {
        clean_name(&fragments.join(""))
    }
}

/// Parse the `0xFFFF` scan-response payload.
/// Returns `(sender_id, name, flags)`.
fn parse_scan_response(payload: &[u8]) -> Option<(String, Option<String>, u8)> {
    if payload.len() < SCAN_RESPONSE_MIN_LEN {
        return None;
    }
    let sender_raw = u16::from_be_bytes([payload[8], payload[9]]);
    let sender_id = format!("{sender_raw:04x}");
    let flags = *payload.last().unwrap_or(&0);
    let raw_name = &payload[10..payload.len() - 1];
    let nul_pos = raw_name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_name.len());
    let name = std::str::from_utf8(&raw_name[..nul_pos])
        .ok()
        .and_then(clean_name);
    Some((sender_id, name, flags))
}

/// Parse the 6-byte brand/capability service data under a 16-bit UUID `0xXXYY`.
/// Returns `(brand_id, supports_5ghz)`.
fn parse_brand_service_data(uuid: u16, payload: &[u8]) -> Option<(u8, bool)> {
    if payload.len() != 6 {
        return None;
    }
    let high = ((uuid >> 8) & 0xFF) as u8;
    let brand_id = (uuid & 0xFF) as u8;
    if brand_id == 0 {
        return None;
    }
    // Standard MTA uses high byte 0x00 / 0x01; Xiaomi HyperOS extends the high
    // byte with flags (e.g. 0x1F1E: bit0 = 5 GHz, low byte 0x1E = Xiaomi).
    let is_standard = (uuid & 0xFE00) == 0x0000;
    let is_known_oem_extended = (high & 0xE0) == 0 && is_known_brand_id(brand_id);
    if !is_standard && !is_known_oem_extended {
        return None;
    }
    Some((brand_id, (high & 0x01) != 0))
}

#[derive(Debug, Default, Clone)]
struct ParsedAdv {
    has_mta_uuid: bool,
    brand_id: Option<i16>,
    brand_5ghz: bool,
    scan_sender: Option<String>,
    scan_name: Option<String>,
    scan_5ghz: bool,
    xiaomi_full_name: Option<String>,
    local_name: Option<String>,
    rssi: Option<i16>,
}

impl ParsedAdv {
    fn has_signal(&self) -> bool {
        self.has_mta_uuid
            || self.brand_id.is_some()
            || self.scan_sender.is_some()
            || self.scan_name.is_some()
    }

    // Device1.UUIDs / ServiceData can be cached long after a bonded phone
    // leaves, and stale RPA paths remain in BlueZ. Only a live RSSI proves the
    // advertisement is current; otherwise a cached path can shadow the phone's
    // current rotating address.
    fn usable_for_scan(&self) -> bool {
        self.has_signal() && self.rssi.is_some()
    }

    /// Parse a service-data entry, updating `self`.
    fn apply_service_data(&mut self, uuid: u16, payload: &[u8]) {
        if uuid == SCAN_RESPONSE_UUID16 && payload.len() >= SCAN_RESPONSE_MIN_LEN {
            if let Some((sender_id, name, flags)) = parse_scan_response(payload) {
                self.scan_sender = Some(sender_id);
                if name.is_some() {
                    self.scan_name = name;
                }
                self.scan_5ghz = (flags & 0x01) != 0;
            }
            return;
        }
        if uuid == XIAOMI_FULL_NAME_UUID16 {
            if let Some(full) = parse_xiaomi_full_name(payload) {
                self.xiaomi_full_name = Some(full);
            }
            return;
        }
        if let Some((brand_id, five_ghz)) = parse_brand_service_data(uuid, payload) {
            self.brand_id = Some(brand_id as i16);
            self.brand_5ghz = five_ghz;
        }
    }
}

#[derive(Debug, Clone)]
struct DeviceState {
    address: String,
    has_mta_uuid: bool,
    brand_id: Option<i16>,
    brand_5ghz: bool,
    scan_sender: Option<String>,
    scan_name: Option<String>,
    scan_5ghz: bool,
    xiaomi_full_name: Option<String>,
    local_name: Option<String>,
    rssi: Option<i16>,
    emitted: bool,
    last_emitted: Option<String>,
    last_seen: Instant,
}

impl DeviceState {
    fn new(addr: bluer::Address) -> Self {
        Self {
            address: addr.to_string(),
            has_mta_uuid: false,
            brand_id: None,
            brand_5ghz: false,
            scan_sender: None,
            scan_name: None,
            scan_5ghz: false,
            xiaomi_full_name: None,
            local_name: None,
            rssi: None,
            emitted: false,
            last_emitted: None,
            last_seen: Instant::now(),
        }
    }

    fn apply(&mut self, adv: &ParsedAdv, now: Instant) {
        self.last_seen = now;
        if adv.has_mta_uuid {
            self.has_mta_uuid = true;
        }
        if adv.brand_id.is_some() {
            self.brand_id = adv.brand_id;
        }
        if adv.brand_5ghz {
            self.brand_5ghz = true;
        }
        if adv.scan_5ghz {
            self.scan_5ghz = true;
        }
        if adv.scan_sender.is_some() {
            self.scan_sender = adv.scan_sender.clone();
        }
        if adv.scan_name.is_some() {
            self.scan_name = adv.scan_name.clone();
        }
        if adv.xiaomi_full_name.is_some() {
            self.xiaomi_full_name = adv.xiaomi_full_name.clone();
        }
        if adv.local_name.is_some() {
            self.local_name = adv.local_name.clone();
        }
        if adv.rssi.is_some() {
            self.rssi = adv.rssi;
        }
    }

    fn is_mta(&self) -> bool {
        self.has_mta_uuid || self.brand_id.is_some() || self.scan_sender.is_some()
    }

    fn sender_id(&self) -> String {
        self.scan_sender.clone().unwrap_or_else(|| "0000".to_string())
    }

    fn brand_name(&self) -> String {
        match self.brand_id {
            Some(id) => Brand::from(id).to_string(),
            None => "MTA v1".to_string(),
        }
    }

    /// True once enough scan-response/identity data is available to show the
    /// device to the user without a generic placeholder.
    fn is_complete(&self) -> bool {
        self.is_mta()
            && (self.scan_name.is_some()
                || self.local_name.is_some()
                || self.xiaomi_full_name.is_some())
    }

    fn resolved_name(&self) -> String {
        let brand = self.brand_name();
        let sender = self.sender_id();
        if let Some(name) = &self.scan_name {
            return name.clone();
        }
        if let Some(name) = &self.local_name {
            return name.clone();
        }
        if let Some(name) = &self.xiaomi_full_name {
            return name.clone();
        }
        if sender != "0000" {
            format!("{brand} {}", sender)
        } else {
            format!("{brand} device")
        }
    }

    /// Stable fingerprint of the fields the GUI displays. Brand data often
    /// arrives in a later BlueZ property refresh than the scan-response name;
    /// re-emit when these fields improve instead of freezing the first snapshot.
    fn emit_fingerprint(&self) -> String {
        format!(
            "{}|{}|{:?}|{}",
            self.resolved_name(),
            self.sender_id(),
            self.brand_id,
            self.brand_5ghz || self.scan_5ghz
        )
    }

    fn to_device(&self) -> DiscoveredDevice {
        DiscoveredDevice {
            name: self.resolved_name(),
            address: self.address.clone(),
            sender_id: self.sender_id(),
            brand: self.brand_name(),
            brand_id: self.brand_id,
            rssi: self.rssi,
            supports_5ghz: self.brand_5ghz || self.scan_5ghz,
        }
    }
}

pub struct BleScanner {
    session: Session,
}

impl BleScanner {
    pub async fn new() -> anyhow::Result<Self> {
        let session = Session::new().await?;
        Ok(Self { session })
    }

    pub async fn scan(
        &self,
        timeout: Duration,
        callback: Option<Arc<dyn ScanCallback>>,
    ) -> anyhow::Result<Vec<DiscoveredDevice>> {
        let adapter = self.init_adapter().await?;

        info!(
            "Starting BLE scan for {}s on {}",
            timeout.as_secs(),
            adapter.name()
        );

        // Keep the discovery stream alive for the whole scan. BlueZ only
        // reports DeviceAdded once, so we poll device properties for scan
        // response updates while draining this stream.
        let mut device_events = adapter.discover_devices().await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut states: HashMap<bluer::Address, DeviceState> = HashMap::new();
        let mut emitted_senders: HashSet<String> = HashSet::new();
        let mut known_addrs: HashSet<bluer::Address> = HashSet::new();

        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = ticker.tick() => {
                    self.refresh(&adapter, &mut states, &mut emitted_senders, callback.as_ref()).await;
                }
                event = device_events.next() => {
                    match event {
                        None => break,
                        Some(bluer::AdapterEvent::DeviceAdded(addr)) => {
                            // The stream replays all already-known devices on
                            // startup; only refresh immediately for genuinely
                            // new arrivals (scan-response updates are picked
                            // up by the polling ticker).
                            if known_addrs.insert(addr) {
                                self.refresh(&adapter, &mut states, &mut emitted_senders, callback.as_ref()).await;
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        // Final poll to catch updates that arrived right at the deadline.
        self.refresh(&adapter, &mut states, &mut emitted_senders, callback.as_ref()).await;

        // Flush MTA devices that never received a scan response / name.
        let now = Instant::now();
        let mut pending: Vec<bluer::Address> = states
            .iter()
            .filter(|(_, s)| {
                s.is_mta()
                    && !s.emitted
                    && now.duration_since(s.last_seen) < Duration::from_secs(30)
            })
            .map(|(addr, _)| *addr)
            .collect();
        pending.sort();
        for addr in pending {
            let Some(state) = states.get_mut(&addr) else {
                continue;
            };
            let dev = state.to_device();
            let sender = dev.sender_id.clone();
            if sender == "0000" || emitted_senders.insert(sender) {
                state.emitted = true;
                if let Some(cb) = callback.as_ref() {
                    debug!("Matched MTA device (fallback): {} ({})", dev.name, dev.address);
                    cb.on_device_found(dev).await;
                }
            }
        }

        // Deduplicate rotating addresses by sender id, preferring the most
        // recently seen address.
        let mut seen_senders: HashSet<String> = HashSet::new();
        let mut devices: Vec<DiscoveredDevice> = Vec::new();
        let mut all: Vec<&DeviceState> = states
            .values()
            .filter(|s| s.is_mta() && now.duration_since(s.last_seen) < Duration::from_secs(30))
            .collect();
        all.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        for state in all {
            let dev = state.to_device();
            if dev.sender_id != "0000" && !seen_senders.insert(dev.sender_id.clone()) {
                continue;
            }
            if dev.sender_id == "0000" && devices.iter().any(|d| d.address == dev.address) {
                continue;
            }
            devices.push(dev);
        }

        info!("Scan complete. Found {} devices.", devices.len());
        Ok(devices)
    }

    async fn init_adapter(&self) -> bluer::Result<Adapter> {
        let adapter = self.session.default_adapter().await?;
        adapter.set_powered(true).await?;
        // MTA advertising is BLE only. Enabling DuplicateData makes BlueZ
        // emit PropertiesChanged whenever ServiceData / ManufacturerData
        // changes, which is what brings in scan-response fragments (0xFFFF)
        // after the initial DeviceAdded event.
        adapter
            .set_discovery_filter(bluer::DiscoveryFilter {
                transport: bluer::DiscoveryTransport::Le,
                duplicate_data: true,
                ..Default::default()
            })
            .await?;
        Ok(adapter)
    }

    async fn refresh(
        &self,
        adapter: &Adapter,
        states: &mut HashMap<bluer::Address, DeviceState>,
        emitted_senders: &mut HashSet<String>,
        callback: Option<&Arc<dyn ScanCallback>>,
    ) {
        let addrs = match adapter.device_addresses().await {
            Ok(addrs) => addrs,
            Err(e) => {
                debug!("Failed to list BlueZ devices: {e:?}");
                return;
            }
        };
        let now = Instant::now();
        for addr in addrs {
            let Ok(device) = adapter.device(addr) else {
                continue;
            };
            let adv = match self.read_advertisement(&device).await {
                Ok(adv) => adv,
                Err(e) => {
                    debug!("Failed to read advertisement for {addr}: {e:?}");
                    continue;
                }
            };
            if !adv.usable_for_scan() {
                continue;
            }
            let state = states
                .entry(addr)
                .or_insert_with(|| DeviceState::new(addr));
            state.apply(&adv, now);

            if state.is_complete() {
                let fingerprint = state.emit_fingerprint();
                let changed = state.last_emitted.as_deref() != Some(&fingerprint);
                if changed {
                    let dev = state.to_device();
                    let dedup = dev.sender_id != "0000";
                    if state.emitted || !dedup || emitted_senders.insert(dev.sender_id.clone()) {
                        state.emitted = true;
                        state.last_emitted = Some(fingerprint);
                        if let Some(cb) = callback {
                            debug!("Matched CatShare device: {} ({})", dev.name, addr);
                            cb.on_device_found(dev).await;
                        }
                    }
                }
            }
        }

        // Drop stale fragments after 30 s (covers rotating random addresses).
        states.retain(|_, s| now.duration_since(s.last_seen) <= Duration::from_secs(30));
    }

    async fn read_advertisement(&self, device: &Device) -> anyhow::Result<ParsedAdv> {
        let mut adv = ParsedAdv::default();

        let uuids = device.uuids().await?.unwrap_or_default();
        if uuids.iter().any(is_mta_adv_uuid) {
            adv.has_mta_uuid = true;
        }

        // Primary + scan-response service data as merged by BlueZ.
        let service_data = device.service_data().await?.unwrap_or_default();
        let advertising_data = device
            .advertising_data()
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        for (uuid, payload) in &service_data {
            if let Some(u16) = uuid16(uuid) {
                adv.apply_service_data(u16, payload);
            }
        }
        for (ad_type, value) in &advertising_data {
            match *ad_type {
                0x16 if value.len() >= 2 => {
                    let u16 = u16::from_le_bytes([value[0], value[1]]);
                    adv.apply_service_data(u16, &value[2..]);
                }
                0x08 | 0x09 => {
                    if let Some(name) = clean_name(&String::from_utf8_lossy(value)) {
                        if !is_name_suspicious(&name) {
                            adv.local_name = Some(name);
                        }
                    }
                }
                _ => {}
            }
        }

        if !adv.has_signal() {
            return Ok(adv);
        }

        adv.rssi = device.rssi().await.ok().flatten();

        // Only query the GAP name for devices that look like MTA receivers.
        if adv.local_name.is_none() {
            if let Some(name) = device.name().await.ok().flatten() {
                if let Some(cleaned) = clean_name(&name) {
                    if !is_name_suspicious(&cleaned) {
                        adv.local_name = Some(cleaned);
                    }
                }
            }
        }

        Ok(adv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_uuid_alone_is_not_a_receiver() {
        let mut adv = ParsedAdv { has_mta_uuid: true, ..Default::default() };
        assert!(!adv.usable_for_scan());
        adv.rssi = Some(-55);
        assert!(adv.usable_for_scan());
        adv.rssi = None;
        adv.scan_sender = Some("abcd".into());
        assert!(!adv.usable_for_scan());
    }

    fn hex(s: &str) -> Vec<u8> {
        let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..cleaned.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&cleaned[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_xiaomi_scan_response() {
        let payload = hex("00000000000000008272e6b58be8af95e880852773205869610901");
        assert_eq!(payload.len(), 27);
        let (sender, name, flags) = parse_scan_response(&payload).unwrap();
        assert_eq!(sender, "8272");
        assert_eq!(name.as_deref(), Some("测试者's Xia…"));
        assert_eq!(flags, 0x01);
    }

    #[test]
    fn parses_brand_service_data_and_rejects_xiaomi_vendor_ads() {
        let payload = hex("827200000000");
        assert_eq!(parse_brand_service_data(0x1F1E, &payload), Some((0x1E, true)));
        assert_eq!(parse_brand_service_data(0x001E, &payload), Some((0x1E, false)));
        assert_eq!(parse_brand_service_data(0x011E, &payload), Some((0x1E, true)));
        // 0xFDAA is a Xiaomi identity ad with a 27-byte payload; it must not
        // be mistaken for the MTA 0xFFFF scan response or brand data.
        let fdaa = hex("830cf3e6b58be8af95e88085277320586961836f6d6920313720ff");
        assert_eq!(parse_brand_service_data(0xFDAA, &fdaa), None);
    }

    #[test]
    fn reconstructs_xiaomi_full_name() {
        let payload = hex(
            "0349017f0625487a0909db3f80b57a03010319a30300e37c2f\
             e6b58be8af95e88085277320586961a50105b1020101bc0e010c\
             6f6d6920313720556c747261",
        );
        assert_eq!(
            parse_xiaomi_full_name(&payload).as_deref(),
            Some("测试者's Xiaomi 17 Ultra")
        );
    }

    #[test]
    fn recognizes_mta_service_uuids() {
        let cat = Uuid::parse_str("00003331-0000-1000-8000-008123456789").unwrap();
        let sig = Uuid::parse_str("00003331-0000-1000-8000-00805f9b34fb").unwrap();
        let fdaa = Uuid::parse_str("0000fdaa-0000-1000-8000-00805f9b34fb").unwrap();
        assert!(is_mta_adv_uuid(&cat));
        assert!(is_mta_adv_uuid(&sig));
        assert!(!is_mta_adv_uuid(&fdaa));
        assert_eq!(uuid16(&sig), Some(0x3331));
        assert_eq!(uuid16(&fdaa), Some(0xFDAA));
    }
}
