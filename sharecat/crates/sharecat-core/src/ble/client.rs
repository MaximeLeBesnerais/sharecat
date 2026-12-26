//! BLE client for connecting to an MTA v1 receiver and exchanging P2P info.
//!
//! Uses BlueZ via `bluer` directly (same stack as the scanner) and keeps the
//! GATT connection open across the Xiaomi warmup + real credentials writes.
//! Writes use ATT Write Request (`WriteOp::Request`), which BlueZ turns into a
//! long write when the JSON exceeds MTU-3 (required by Android's GATT server).

#[path = "direct.rs"]
mod direct;
use crate::ble::{DeviceInfo, MAIN_SERVICE_UUID, P2P_CHAR_UUID, STATUS_CHAR_UUID};
use crate::crypto::{BleSecurity, BleSecurityPersistent};
use crate::wifi::P2pInfo;
use log::{debug, info, warn};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use zbus::proxy;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

#[derive(Debug, thiserror::Error)]
pub enum BleClientError {
    #[error("No Bluetooth adapters found")]
    NoAdapter,

    #[error("Device not found")]
    DeviceNotFound,

    #[error("Service not found: {0}")]
    ServiceNotFound(Uuid),

    #[error("Characteristic not found: {0}")]
    CharacteristicNotFound(Uuid),

    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    #[error("IO error: {0}")]
    IoError(#[from] bluer::Error),

    #[error("Protocol error: {0}")]
    ProtocolError(String),
}

#[proxy(
    interface = "org.freedesktop.DBus.Introspectable",
    default_service = "org.bluez"
)]
trait BluezIntrospectable {
    fn introspect(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "org.freedesktop.DBus.Properties",
    default_service = "org.bluez"
)]
trait BluezProperties {
    fn get(&self, interface_name: String, property_name: String) -> zbus::Result<OwnedValue>;
}

#[proxy(
    interface = "org.bluez.GattCharacteristic1",
    default_service = "org.bluez"
)]
trait BluezGattCharacteristic {
    fn read_value(&self, options: HashMap<String, OwnedValue>) -> zbus::Result<Vec<u8>>;

    fn write_value(&self, value: Vec<u8>, options: HashMap<String, OwnedValue>)
    -> zbus::Result<()>;
}

#[proxy(
    interface = "org.bluez.AgentManager1",
    default_service = "org.bluez",
    default_path = "/org/bluez"
)]
trait BluezAgentManager {
    fn register_agent(&self, agent: ObjectPath<'_>, capability: String) -> zbus::Result<()>;
    fn request_default_agent(&self, agent: ObjectPath<'_>) -> zbus::Result<()>;
    fn unregister_agent(&self, agent: ObjectPath<'_>) -> zbus::Result<()>;
}

const AGENT_PATH: &str = "/org/sharecat/agent1";

#[proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
trait LeAdapter {
    fn connect_device(
        &self,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::Result<OwnedObjectPath>;
}

struct PairingAgent(String);

#[zbus::interface(name = "org.bluez.Agent1")]
impl PairingAgent {
    #[zbus(name = "Release")]
    async fn release(&self) {
        info!("pairing agent released");
    }

    #[zbus(name = "RequestPinCode")]
    async fn request_pin_code(&self, _device: OwnedObjectPath) -> zbus::fdo::Result<String> {
        Err(zbus::fdo::Error::AccessDenied("PIN unsupported".into()))
    }

    #[zbus(name = "DisplayPinCode")]
    async fn display_pin_code(&self, _device: OwnedObjectPath, _pincode: String) {}

    #[zbus(name = "RequestPasskey")]
    async fn request_passkey(&self, _device: OwnedObjectPath) -> zbus::fdo::Result<u32> {
        Err(zbus::fdo::Error::AccessDenied(
            "Passkey entry unsupported".into(),
        ))
    }

    #[zbus(name = "DisplayPasskey")]
    async fn display_passkey(&self, _device: OwnedObjectPath, _passkey: u32, _entered: u16) {}

    #[zbus(name = "RequestConfirmation")]
    async fn request_confirmation(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
    ) -> zbus::fdo::Result<()> {
        if device.as_str() != self.0 {
            return Err(zbus::fdo::Error::AccessDenied("unrelated device".into()));
        }
        warn!(
            "Bluetooth pairing confirmation requested by phone ({device}) passkey={passkey:06}; auto-accepting on PC. Confirm on the phone if prompted."
        );
        Ok(())
    }

    #[zbus(name = "RequestAuthorization")]
    async fn request_authorization(&self, device: OwnedObjectPath) -> zbus::fdo::Result<()> {
        if device.as_str() != self.0 {
            return Err(zbus::fdo::Error::AccessDenied("unrelated device".into()));
        }
        warn!(
            "Bluetooth pairing authorization requested by phone ({device}); auto-accepting on PC. Confirm on the phone if prompted."
        );
        Ok(())
    }

    #[zbus(name = "AuthorizeService")]
    async fn authorize_service(
        &self,
        _device: OwnedObjectPath,
        uuid: String,
    ) -> zbus::fdo::Result<()> {
        // BlueZ 5.72 uses the 2-argument signature `os`. We do not need
        // BR/EDR audio profiles (A2DP/HFP) that the phone may try after
        // bonding; reject those cleanly instead of failing with a D-Bus
        // signature mismatch.
        warn!("rejecting BR/EDR profile authorization for {uuid}");
        Err(zbus::fdo::Error::AccessDenied(
            "not used by Xiaomi Share".into(),
        ))
    }

    #[zbus(name = "Cancel")]
    async fn cancel(&self) {
        info!("pairing agent cancel");
    }
}

/// A live GATT session to the phone's receiver service.
///
/// NOTE: we deliberately avoid bluer's `device.services()` /
/// `Service::characteristics()`. Those call BlueZ's ObjectManager
/// `GetManagedObjects`, which invokes the `Value` getter of every GATT
/// characteristic and issues ATT Read Requests for unrelated protected
/// characteristics (e.g. Media Player Name on HyperOS). That made BlueZ start
/// SMP pairing against the phone. Instead we enumerate service/characteristic
/// object paths with D-Bus `Introspect` and fetch only the `UUID` property,
/// then use `ReadValue`/`WriteValue` on the two MTA characteristics.
pub struct GattSession {
    direct: Option<tokio::sync::Mutex<Option<direct::Direct>>>,
    pub address: String,
    device: bluer::Device,
    zbus: zbus::Connection,
    status_path: String,
    p2p_path: String,
    peer_info: DeviceInfo,
    /// Reuse one sender ECDH keypair/session cipher for every CHAR_P2P write
    /// in this GATT session (warmup + real credentials). Some receivers cache
    /// the sender key from the first write.
    p2p_cipher: std::sync::Mutex<Option<(String, crate::crypto::SessionCipher)>>,
}

impl GattSession {
    pub fn peer_info(&self) -> &DeviceInfo {
        &self.peer_info
    }

    async fn status_proxy(&self) -> Result<BluezGattCharacteristicProxy<'_>, BleClientError> {
        BluezGattCharacteristicProxy::builder(&self.zbus)
            .path(self.status_path.clone())
            .map_err(|e| BleClientError::ProtocolError(format!("status path: {e}")))?
            .build()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("status proxy: {e}")))
    }

    async fn p2p_proxy(&self) -> Result<BluezGattCharacteristicProxy<'_>, BleClientError> {
        BluezGattCharacteristicProxy::builder(&self.zbus)
            .path(self.p2p_path.clone())
            .map_err(|e| BleClientError::ProtocolError(format!("p2p path: {e}")))?
            .build()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("p2p proxy: {e}")))
    }

    pub async fn read_device_info(&self) -> Result<DeviceInfo, BleClientError> {
        if let Some(link) = &self.direct {
            let guard = link.lock().await;
            return guard
                .as_ref()
                .ok_or(BleClientError::DeviceNotFound)?
                .read()
                .await
                .map_err(|e| BleClientError::ProtocolError(e.to_string()));
        }
        let proxy = self.status_proxy().await?;
        let raw = proxy.read_value(HashMap::new()).await.map_err(|e| {
            BleClientError::ConnectionFailed(format!("CHAR_STATUS read failed: {e}"))
        })?;
        if raw.is_empty() {
            return Err(BleClientError::ProtocolError(
                "CHAR_STATUS read returned empty value".into(),
            ));
        }
        let info: DeviceInfo = serde_json::from_slice(&raw).map_err(|e| {
            BleClientError::ProtocolError(format!(
                "invalid DeviceInfo JSON ({} bytes): {e}",
                raw.len()
            ))
        })?;
        Ok(info)
    }

    pub async fn read_device_info_retry(
        &self,
        attempts: u32,
    ) -> Result<DeviceInfo, BleClientError> {
        let mut last_err = None;
        for attempt in 0..attempts.max(1) {
            match self.read_device_info().await {
                Ok(info) => return Ok(info),
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < attempts {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| BleClientError::ProtocolError("status read failed".into())))
    }

    fn build_p2p_payload_cached(
        &self,
        peer_info: &DeviceInfo,
        sender_id: &str,
        ssid: &str,
        psk: &str,
        mac: &str,
        port: u16,
        freq_mhz: u32,
    ) -> anyhow::Result<(Vec<u8>, bool)> {
        let Some(pk) = peer_info
            .key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
        else {
            return build_p2p_payload(peer_info, sender_id, ssid, psk, mac, port, freq_mhz);
        };
        let mut cache = self
            .p2p_cipher
            .lock()
            .map_err(|_| anyhow::anyhow!("p2p cipher lock poisoned"))?;
        if cache.is_none() {
            let (public_key, cipher) = BleSecurity::negotiate_with_peer(pk)?;
            *cache = Some((public_key, cipher));
        }
        let (public_key, cipher) = cache.as_ref().expect("cipher initialized");
        let mut info = P2pInfo::with_encryption(
            sender_id.to_string(),
            cipher.encrypt(ssid)?,
            cipher.encrypt(psk)?,
            cipher.encrypt(mac)?,
            port as i32,
            public_key.clone(),
        );
        info.freq = Some(freq_mhz as i32);
        info.g = Some(1);
        info.m = Some(1);
        info.p = Some(2);
        info.transfer_mode = Some(0);
        Ok((serde_json::to_vec(&info)?, true))
    }

    pub async fn write_p2p(
        &self,
        sender_id: &str,
        ssid: &str,
        psk: &str,
        mac: &str,
        port: u16,
        freq_mhz: u32,
        grace: Duration,
        peer_info: Option<&DeviceInfo>,
    ) -> Result<(), BleClientError> {
        let info = peer_info.unwrap_or(&self.peer_info);
        let (payload, encrypted) = self
            .build_p2p_payload_cached(info, sender_id, ssid, psk, mac, port, freq_mhz)
            .map_err(|e| BleClientError::ProtocolError(e.to_string()))?;
        info!(
            "writing CHAR_P2P: {} bytes (encrypted={encrypted}, ssid_len={}, port={port})",
            payload.len(),
            ssid.len()
        );
        if let Some(link) = &self.direct {
            let mut guard = link.lock().await;
            if let Err(e) = guard
                .as_ref()
                .ok_or(BleClientError::DeviceNotFound)?
                .write(&payload)
                .await
            {
                guard.take();
                return Err(BleClientError::ProtocolError(e.to_string()));
            }
            tokio::time::sleep(grace).await;
            return Ok(());
        }
        let mut options: HashMap<String, OwnedValue> = HashMap::new();
        options.insert(
            "type".to_string(),
            OwnedValue::try_from(Value::from("request"))
                .map_err(|e| BleClientError::ProtocolError(format!("options: {e}")))?,
        );
        let proxy = self.p2p_proxy().await?;
        proxy
            .write_value(payload, options)
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("CHAR_P2P write failed: {e}")))?;
        if !grace.is_zero() {
            tokio::time::sleep(grace).await;
        }
        Ok(())
    }

    pub async fn disconnect(&self) {
        if let Some(link) = &self.direct {
            link.lock().await.take();
            return;
        }
        let _ = self.device.disconnect().await;
    }
}

fn build_p2p_payload(
    peer_info: &DeviceInfo,
    sender_id: &str,
    ssid: &str,
    psk: &str,
    mac: &str,
    port: u16,
    freq_mhz: u32,
) -> anyhow::Result<(Vec<u8>, bool)> {
    let negotiated = match peer_info.key.as_deref() {
        Some(pk) if !pk.trim().is_empty() => {
            let (public_key, cipher) = BleSecurity::negotiate_with_peer(pk)?;
            Some((public_key, cipher))
        }
        _ => None,
    };
    let info = match &negotiated {
        Some((public_key, cipher)) => P2pInfo::with_encryption(
            sender_id.to_string(),
            cipher.encrypt(ssid)?,
            cipher.encrypt(psk)?,
            cipher.encrypt(mac)?,
            port as i32,
            public_key.clone(),
        ),
        None => {
            let mut p = P2pInfo::new(
                ssid.to_string(),
                psk.to_string(),
                mac.to_string(),
                port as i32,
            );
            p.id = Some(sender_id.to_string());
            p
        }
    };
    let mut info = info;
    info.freq = Some(freq_mhz as i32);
    info.g = Some(1);
    info.m = Some(1);
    info.p = Some(2);
    info.transfer_mode = Some(0);
    let bytes = serde_json::to_vec(&info)?;
    Ok((bytes, negotiated.is_some()))
}

pub struct GattConnector {
    adapter: bluer::Adapter,
    adapter_name: String,
    zbus: zbus::Connection,
}

impl GattConnector {
    pub async fn new() -> Result<Self, BleClientError> {
        let session = bluer::Session::new().await?;
        // Avoid Session::default_adapter(): it calls BlueZ GetManagedObjects,
        // which invokes the Value getter of every characteristic of any
        // currently-connected device and can trigger unwanted ATT reads /
        // pairing. hci0 is the standard single-adapter name on this system;
        // fall back to enumeration only if it is missing.
        let adapter = match session.adapter("hci0") {
            Ok(a) => a,
            Err(_) => session
                .default_adapter()
                .await
                .map_err(|_| BleClientError::NoAdapter)?,
        };
        let adapter_name = adapter.name().to_string();
        let zbus = zbus::Connection::system()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("system D-Bus: {e}")))?;
        Ok(Self {
            adapter,
            adapter_name,
            zbus,
        })
    }

    pub async fn open(&self, address: &str) -> Result<GattSession, BleClientError> {
        let addr: bluer::Address = address
            .trim()
            .parse()
            .map_err(|e| BleClientError::ConnectionFailed(format!("invalid BLE address: {e}")))?;
        let mut device = self
            .adapter
            .device(addr)
            .map_err(|e| BleClientError::ConnectionFailed(format!("device lookup failed: {e}")))?;
        let mut device_path = format!(
            "/org/bluez/{}/dev_{}",
            self.adapter_name,
            addr.to_string().to_uppercase().replace(':', "_")
        );

        // BlueZ keeps the original object path after resolving a private
        // address. ConnectDevice needs the current identity and bearer type.
        let mut identity = self
            .get_property_string(&device_path, "org.bluez.Device1", "Address")
            .await?;
        if identity.is_none() {
            let root = format!("/org/bluez/{}", self.adapter_name);
            for path in self.introspect_children(&root).await? {
                let Some((_, suffix)) = path.rsplit_once("/dev_") else {
                    continue;
                };
                let Ok(candidate) = suffix.replace('_', ":").parse() else {
                    continue;
                };
                let current = self
                    .get_property_string(&path, "org.bluez.Device1", "Address")
                    .await?;
                if current
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&addr.to_string()))
                {
                    device = self.adapter.device(candidate)?;
                    device_path = path;
                    identity = current;
                    break;
                }
            }
        }
        let identity = identity.unwrap_or_else(|| addr.to_string());
        let kind = self
            .get_property_string(&device_path, "org.bluez.Device1", "AddressType")
            .await?
            .unwrap_or_else(|| "random".into());
        let bonded = device.is_paired().await.unwrap_or(false);
        if !bonded && std::env::var_os("SHARECAT_SYSTEM_AGENT").is_none() {
            if let Err(e) = register_pairing_agent(&self.zbus, &device_path).await {
                warn!("could not register BlueZ pairing agent: {e}");
            }
        }
        let was_connected = device.is_connected().await.unwrap_or(false);
        let path_address = device_path
            .rsplit_once("/dev_")
            .and_then(|(_, tail)| tail.replace('_', ":").parse::<bluer::Address>().ok());
        // A bonded phone with a resolvable private address keeps its original
        // RPA-derived D-Bus path, while Device1.Address is the public identity.
        // Direct ATT cannot connect to that public identity; let BlueZ resolve
        // the current RPA via Device1.Connect instead.
        let rotated_identity = path_address
            .is_some_and(|path_addr| !path_addr.to_string().eq_ignore_ascii_case(&identity));
        // Keep active scanning through connection setup. Passive controller
        // filtering can miss a bonded peer advertising under a rotated RPA.
        let discovery_guard = if bonded || rotated_identity {
            self.adapter.discover_devices().await.ok()
        } else {
            None
        };
        // Try the kernel's direct ATT bearer to the current advertised address
        // first. This works for both public-address phones (Xiaomi 17 Ultra)
        // and bonded phones that rotate resolvable private addresses (Xiaomi
        // 15), and avoids BlueZ's classic/GATT resolution quirks.
        let direct_addr: bluer::Address = addr;
        let direct_kind = if identity.eq_ignore_ascii_case(&direct_addr.to_string()) {
            kind.clone()
        } else {
            "random".to_string()
        };
        if let (Ok(peer), Ok(ty)) = (
            direct_addr.to_string().parse::<bluer::Address>(),
            direct_kind.parse::<bluer::AddressType>(),
        ) {
            match tokio::time::timeout(Duration::from_secs(15), async {
                let mut busy_count = 0;
                for attempt in 1..=4 {
                    match direct::Direct::open(peer, ty).await {
                        Err(e) if attempt < 4 => {
                            warn!("direct ATT attempt {attempt}: {e:#}");
                            if e.downcast_ref::<std::io::Error>()
                                .and_then(|io| io.raw_os_error())
                                == Some(libc::EBUSY)
                            {
                                busy_count += 1;
                                if busy_count == 2
                                    && device.is_connected().await.unwrap_or(false)
                                    && !device.is_services_resolved().await.unwrap_or(true)
                                    && only_le_link(&identity).await
                                {
                                    warn!("Releasing unresolved LE connection before ATT retry");
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(5),
                                        device.disconnect(),
                                    )
                                    .await;
                                }
                            } else {
                                busy_count = 0;
                            }
                            tokio::time::sleep(Duration::from_millis(900)).await;
                        }
                        result => return result,
                    }
                }
                unreachable!()
            })
            .await
            {
                Ok(Ok((link, peer_info))) => {
                    info!("MTA ready over encrypted ATT on {identity}");
                    return Ok(GattSession {
                        direct: Some(tokio::sync::Mutex::new(Some(link))),
                        address: identity,
                        device,
                        zbus: self.zbus.clone(),
                        status_path: String::new(),
                        p2p_path: String::new(),
                        peer_info,
                        p2p_cipher: std::sync::Mutex::new(None),
                    });
                }
                Ok(Err(e)) => warn!("direct ATT failed: {e:#}. Trying BlueZ"),
                Err(_) => warn!("direct ATT timeout. Trying BlueZ"),
            }
        }
        let connect = async {
            let proxy = LeAdapterProxy::builder(&self.zbus)
                .path(format!("/org/bluez/{}", self.adapter_name))?
                .build()
                .await?;
            let props = HashMap::from([
                (
                    "Address".into(),
                    OwnedValue::try_from(Value::from(identity.clone()))?,
                ),
                (
                    "AddressType".into(),
                    OwnedValue::try_from(Value::from(kind.clone()))?,
                ),
            ]);
            proxy.connect_device(props).await
        };
        if rotated_identity {
            let rpa = path_address
                .map(|a| a.to_string())
                .unwrap_or_else(|| identity.clone());
            info!("opening LE link to RPA {rpa} (bonded identity {identity}, path {device_path})");
            let rpa_connect = async {
                let proxy = LeAdapterProxy::builder(&self.zbus)
                    .path(format!("/org/bluez/{}", self.adapter_name))?
                    .build()
                    .await?;
                let props = HashMap::from([
                    (
                        "Address".into(),
                        OwnedValue::try_from(Value::from(rpa.clone()))?,
                    ),
                    (
                        "AddressType".into(),
                        OwnedValue::try_from(Value::from("random"))?,
                    ),
                ]);
                proxy.connect_device(props).await
            };
            match tokio::time::timeout(Duration::from_secs(18), rpa_connect).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    warn!("LE ConnectDevice({rpa}): {e}; trying Device1.Connect");
                    match tokio::time::timeout(Duration::from_secs(15), device.connect()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            return Err(BleClientError::ConnectionFailed(e.to_string()));
                        }
                        Err(_) => {
                            return Err(BleClientError::ConnectionFailed(format!(
                                "LE connection to {rpa} timed out. Keep Xiaomi Share open and rescan"
                            )));
                        }
                    }
                }
                Err(_) => {
                    return Err(BleClientError::ConnectionFailed(format!(
                        "LE connection to {rpa} timed out. Keep Xiaomi Share open and rescan"
                    )));
                }
            }
        } else {
        info!("opening LE link to {identity} ({kind}, path {device_path})");
        match tokio::time::timeout(Duration::from_secs(18), connect).await {
            Ok(Ok(path)) => {
                device_path = path.to_string();
                if let Some(addr) = device_path
                    .rsplit_once("/dev_")
                    .and_then(|(_, tail)| tail.replace('_', ":").parse().ok())
                {
                    device = self.adapter.device(addr)?;
                }
            }
            Ok(Err(e)) => {
                warn!("LE ConnectDevice: {e}");
                if !device.is_connected().await.unwrap_or(false) {
                    // A generic connect can select classic audio. Only use it
                    // on BlueZ installations without Adapter1.ConnectDevice.
                    if !matches!(&e, zbus::Error::MethodError(name, _, _) if matches!(name.as_str(),
                        "org.freedesktop.DBus.Error.UnknownMethod" | "org.bluez.Error.NotSupported"))
                    {
                        return Err(BleClientError::ConnectionFailed(e.to_string()));
                    }
                    tokio::time::timeout(Duration::from_secs(15), device.connect())
                        .await
                        .map_err(|_| {
                            BleClientError::ConnectionFailed("Device1.Connect timed out".into())
                        })??;
                }
            }
            Err(_) if !device.is_connected().await.unwrap_or(false) => {
                if !was_connected {
                    let _ = tokio::time::timeout(Duration::from_secs(3), device.disconnect()).await;
                }
                return Err(BleClientError::ConnectionFailed(format!(
                    "LE connection to {identity} timed out. Keep Xiaomi Share open and rescan"
                )));
            }
            Err(_) => warn!("LE connect timed out. Checking GATT readiness"),
        }
        }
        if !bonded {
            // Xiaomi/Android receivers can hide MTA GATT characteristics until
            // the LE link is paired/bonded. Our agent is already registered
            // (see register_pairing_agent above); the phone shows the confirm.
            info!("requesting LE pairing with {identity} (confirm on the phone)");
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut pair_fut = Box::pin(device.pair());
            loop {
                tokio::select! {
                    res = &mut pair_fut => {
                        match res {
                            Ok(()) => info!("LE pairing completed with {identity}"),
                            Err(e) => warn!("LE pairing failed: {e}"),
                        }
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        // BlueZ's Pair() can stay pending after the bond is
                        // already created. Continue as soon as the phone
                        // confirms so the transfer starts immediately.
                        if device.is_paired().await.unwrap_or(false) {
                            info!("phone confirmed pairing; continuing with {identity}");
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            break;
                        }
                        if Instant::now() >= deadline {
                            warn!("LE pairing timed out; continuing with GATT discovery");
                            break;
                        }
                    }
                }
            }
        }
        drop(discovery_guard);
        let discovery = tokio::time::timeout(
            Duration::from_secs(40),
            self.discover_with_retries(&device_path, address),
        )
        .await
        .unwrap_or_else(|_| {
            Err(BleClientError::ConnectionFailed(
                "GATT D-Bus timeout".into(),
            ))
        });
        if discovery.is_err() && !was_connected {
            let _ = tokio::time::timeout(Duration::from_secs(3), device.disconnect()).await;
        }
        let (status_path, p2p_path, peer_info) = discovery?;

        Ok(GattSession {
            direct: None,
            address: address.to_string(),
            device,
            zbus: self.zbus.clone(),
            status_path,
            p2p_path,
            peer_info,
            p2p_cipher: std::sync::Mutex::new(None),
        })
    }

    async fn introspect_children(&self, path: &str) -> Result<Vec<String>, BleClientError> {
        let proxy = BluezIntrospectableProxy::builder(&self.zbus)
            .path(path.to_string())
            .map_err(|e| BleClientError::ProtocolError(format!("introspect path: {e}")))?
            .build()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("introspect proxy: {e}")))?;
        let xml = proxy
            .introspect()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("introspect {path}: {e}")))?;
        let mut children = Vec::new();
        let mut rest = xml.as_str();
        while let Some(pos) = rest.find("<node name=\"") {
            rest = &rest[pos + "<node name=\"".len()..];
            if let Some(end) = rest.find('"') {
                let name = &rest[..end];
                if !name.is_empty() && !name.contains('/') {
                    children.push(format!("{path}/{name}"));
                }
                rest = &rest[end..];
            } else {
                break;
            }
        }
        Ok(children)
    }

    async fn get_property_string(
        &self,
        path: &str,
        interface: &str,
        property: &str,
    ) -> Result<Option<String>, BleClientError> {
        let proxy = BluezPropertiesProxy::builder(&self.zbus)
            .path(path.to_string())
            .map_err(|e| BleClientError::ProtocolError(format!("properties path: {e}")))?
            .build()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("properties proxy: {e}")))?;
        match proxy.get(interface.to_string(), property.to_string()).await {
            Ok(value) => match String::try_from(value) {
                Ok(s) => Ok(Some(s)),
                Err(e) => {
                    debug!("property {property} on {path} not a string: {e}");
                    Ok(None)
                }
            },
            Err(e) => {
                debug!("property {interface}.{property} fetch failed for {path}: {e}");
                Ok(None)
            }
        }
    }

    async fn service_uuid(&self, path: &str) -> Result<Option<String>, BleClientError> {
        Ok(self
            .get_property_string(path, "org.bluez.GattService1", "UUID")
            .await?
            .map(|s| canon_uuid(&s)))
    }

    async fn characteristic_uuid(&self, path: &str) -> Result<Option<String>, BleClientError> {
        Ok(self
            .get_property_string(path, "org.bluez.GattCharacteristic1", "UUID")
            .await?
            .map(|s| canon_uuid(&s)))
    }

    async fn find_mta_chars(
        &self,
        device_path: &str,
    ) -> Result<Option<(String, String)>, BleClientError> {
        let target_service = canon_uuid(&MAIN_SERVICE_UUID.to_string());
        let target_status = canon_uuid(&STATUS_CHAR_UUID.to_string());
        let target_p2p = canon_uuid(&P2P_CHAR_UUID.to_string());
        let services = match self.introspect_children(device_path).await {
            Ok(v) => v,
            Err(e) => {
                debug!("introspect {device_path} failed: {e}");
                return Ok(None);
            }
        };
        for service_path in services {
            let leaf = service_path.rsplit('/').next().unwrap_or("");
            if !leaf.starts_with("service") {
                continue;
            }
            let Some(uuid) = self.service_uuid(&service_path).await? else {
                continue;
            };
            if uuid != target_service {
                continue;
            }
            let chars = self.introspect_children(&service_path).await?;
            let mut status_path = None;
            let mut p2p_path = None;
            for char_path in chars {
                let leaf = char_path.rsplit('/').next().unwrap_or("");
                if !leaf.starts_with("char") {
                    continue;
                }
                let Some(cu) = self.characteristic_uuid(&char_path).await? else {
                    continue;
                };
                if cu == target_status {
                    status_path = Some(char_path);
                } else if cu == target_p2p {
                    p2p_path = Some(char_path);
                }
            }
            if let (Some(s), Some(p)) = (status_path, p2p_path) {
                return Ok(Some((s, p)));
            }
        }
        Ok(None)
    }

    async fn read_status_path(&self, status_path: &str) -> Result<DeviceInfo, BleClientError> {
        let proxy = BluezGattCharacteristicProxy::builder(&self.zbus)
            .path(status_path.to_string())
            .map_err(|e| BleClientError::ProtocolError(format!("status path: {e}")))?
            .build()
            .await
            .map_err(|e| BleClientError::ConnectionFailed(format!("status proxy: {e}")))?;
        let raw = proxy.read_value(HashMap::new()).await.map_err(|e| {
            BleClientError::ConnectionFailed(format!("CHAR_STATUS read failed: {e}"))
        })?;
        if raw.is_empty() {
            return Err(BleClientError::ProtocolError("CHAR_STATUS empty".into()));
        }
        serde_json::from_slice::<DeviceInfo>(&raw).map_err(|e| {
            BleClientError::ProtocolError(format!(
                "invalid DeviceInfo JSON ({} bytes): {e}",
                raw.len()
            ))
        })
    }

    async fn discover_with_retries(
        &self,
        device_path: &str,
        address: &str,
    ) -> Result<(String, String, DeviceInfo), BleClientError> {
        // BlueZ's built-in MCP/GAP plugins read some (possibly protected)
        // characteristics on connect, which can start pairing. The registered
        // agent auto-accepts on the PC side; the user only has to confirm on
        // the phone once. Keep the connection alive while waiting for that.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
        let mut announced_wait = false;
        let mut last_err: Option<String> = None;
        while tokio::time::Instant::now() < deadline {
            match self.find_mta_chars(device_path).await {
                Ok(Some((status_path, p2p_path))) => {
                    match self.read_status_path(&status_path).await {
                        Ok(info) => {
                            info!(
                                "BLE DeviceInfo: state={} has_key={} cat_share={:?} mac={}",
                                info.state,
                                info.key.as_deref().is_some_and(|k| !k.is_empty()),
                                info.cat_share,
                                info.mac
                            );
                            return Ok((status_path, p2p_path, info));
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                            if !announced_wait {
                                warn!("MTA status read failed on {address}: {e}");
                                announced_wait = true;
                            }
                        }
                    }
                }
                Ok(None) => {
                    last_err = Some("MTA GATT service not discovered yet".into());
                    if !announced_wait {
                        warn!("Waiting for MTA service 9955. Keep Xiaomi Share open on the phone.");
                        announced_wait = true;
                    }
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }

        Err(BleClientError::ConnectionFailed(format!(
            "GATT/MTA service not ready before timeout: {}",
            last_err.unwrap_or_else(|| "unknown error".into())
        )))
    }
}

async fn register_pairing_agent(
    zbus: &zbus::Connection,
    target: &str,
) -> Result<(), BleClientError> {
    let registered = zbus
        .object_server()
        .at(AGENT_PATH, PairingAgent(target.to_owned()))
        .await
        .map_err(|e| BleClientError::ConnectionFailed(format!("register agent object: {e}")))?;
    if !registered {
        return Ok(());
    }
    debug!("pairing agent object registered={registered} path={AGENT_PATH}");
    let agent_path = ObjectPath::try_from(AGENT_PATH)
        .map_err(|e| BleClientError::ProtocolError(format!("agent path: {e}")))?;
    let manager = BluezAgentManagerProxy::new(zbus)
        .await
        .map_err(|e| BleClientError::ConnectionFailed(format!("AgentManager proxy: {e}")))?;
    manager
        .register_agent(agent_path.clone(), "KeyboardDisplay".to_string())
        .await
        .map_err(|e| BleClientError::ConnectionFailed(format!("RegisterAgent: {e}")))?;
    if let Err(e) = manager.request_default_agent(agent_path).await {
        debug!("RequestDefaultAgent: {e}");
    }
    info!("BlueZ pairing agent registered at {AGENT_PATH}");
    Ok(())
}

fn canon_uuid(s: &str) -> String {
    let trimmed = s.trim();
    if let Ok(u) = Uuid::parse_str(trimmed) {
        u.to_string()
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(short) = lower.strip_prefix("0x") {
            let n = u16::from_str_radix(short, 16).unwrap_or(0);
            format!("0000{n:04x}-0000-1000-8000-00805f9b34fb")
        } else if lower.len() == 4 && lower.chars().all(|c| c.is_ascii_hexdigit()) {
            format!("0000{lower}-0000-1000-8000-00805f9b34fb")
        } else {
            lower
        }
    }
}

pub struct BleClient {
    _security: Option<Arc<BleSecurityPersistent>>,
}

impl BleClient {
    pub async fn new() -> Result<Self, BleClientError> {
        // Validate that an adapter / session is available.
        let _connector = GattConnector::new().await?;
        Ok(Self { _security: None })
    }

    pub fn with_security(mut self, security: Arc<BleSecurityPersistent>) -> Self {
        self._security = Some(security);
        self
    }

    /// Legacy one-shot handshake API (used by older callers/tests). The new
    /// sender workflow uses `GattConnector::open` directly to keep the session
    /// alive across the Xiaomi warmup.
    pub async fn connect_and_handshake(
        &self,
        device_address: &str,
        p2p_info: &P2pInfo,
        sender_id: &str,
    ) -> Result<DeviceInfo, BleClientError> {
        let connector = GattConnector::new().await?;
        let session = connector.open(device_address).await?;
        let peer_info = session.peer_info().clone();
        session
            .write_p2p(
                sender_id,
                &p2p_info.ssid,
                &p2p_info.psk,
                &p2p_info.mac,
                p2p_info.port as u16,
                p2p_info.freq.map(|v| v as u32).unwrap_or(2412),
                Duration::from_millis(150),
                None,
            )
            .await?;
        session.disconnect().await;
        Ok(peer_info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pairing_confirmation_is_scoped_to_selected_device() {
        let target = "/org/bluez/hci0/dev_42_F7_1A_47_99_7C";
        let agent = PairingAgent(target.to_owned());
        let other = OwnedObjectPath::try_from("/org/bluez/hci0/dev_01_02_03_04_05_06").unwrap();
        assert!(
            agent
                .request_confirmation(other.clone(), 123456)
                .await
                .is_err()
        );
        assert!(agent.request_authorization(other).await.is_err());
        assert!(
            agent
                .request_confirmation(OwnedObjectPath::try_from(target).unwrap(), 123456)
                .await
                .is_ok()
        );
    }
}

// Device1.Disconnect affects all bearers. Skip recovery if we cannot rule
// out a classic profile (including audio) on this specific phone.
fn le_only(connections: &str, identity: &str) -> bool {
    let mut found = false;
    for line in connections.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.iter().any(|v| v.eq_ignore_ascii_case(identity)) {
            if fields.get(1) != Some(&"LE") {
                return false;
            }
            found = true;
        }
    }
    found
}

async fn only_le_link(identity: &str) -> bool {
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::process::Command::new("/usr/bin/hcitool")
            .arg("con")
            .kill_on_drop(true)
            .output(),
    )
    .await;
    matches!(result, Ok(Ok(out)) if out.status.success() && le_only(&String::from_utf8_lossy(&out.stdout),identity))
}

#[test]
fn avoid_disrupting_classic_profiles() {
    let id = "AA:BB:CC:DD:EE:FF";
    assert!(!le_only("", id));
    assert!(le_only(&format!("Connections:\n < LE {id} handle 512"), id));
    assert!(!le_only(
        &format!("< LE {id} handle 512\n > ACL {id} handle 1"),
        id
    ));
}
