//! HTTPS/WSS transfer server for PC -> phone MTA v1 sending.
//!
//! One TLS listener (ephemeral port) serves:
//! - `wss://<go-ip>:<port>/websocket` — version negotiation, `sendRequest`,
//!   status/ack exchange
//! - `https://<go-ip>:<port>/download?taskId=<task>` — the indexed Stored ZIP
//!
//! TLS is accepted with a self-signed P-256 certificate (the phone trusts any
//! certificate); TLS 1.2+ is supported by native-tls/OpenSSL. Every connection
//! must target the P2P GO address `192.168.49.1`, and downloads are only
//! served to the peer IP that claimed the WebSocket.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use futures_util::{SinkExt, StreamExt};
use log::{debug, info, warn};
use native_tls::{Identity, TlsAcceptor as NativeTlsAcceptor};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, broadcast, watch};
use tokio_native_tls::{TlsAcceptor, TlsStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::transfer::protocol::WsMessage;

const GO_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);
const CHUNK_SIZE: usize = 256 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(80);
const FINAL_STATUS_GRACE: Duration = Duration::from_secs(5);
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
}

/// 传输任务
#[derive(Debug, Clone)]
pub struct TransferTask {
    pub task_id: String,
    pub files: Vec<FileEntry>,
    pub sender_id: String,
    pub sender_name: String,
}

/// 传输状态 (broadcast for progress display)
#[derive(Debug, Clone)]
pub enum TransferStatus {
    Pending,
    Accepted,
    Rejected(String),
    Transferring { progress: f64, bytes_sent: u64, bytes_total: u64, elapsed_ms: u64 },
    Completed,
    Failed(String),
}

/// Final outcome of one outgoing transfer attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Done,
    Declined(String),
    Failed(String),
    Cancelled,
}

/// Build the Stored ZIP payload `{index}/{filename}` to a file.
/// Returns `(zip_len, total_original_size)`.
pub fn build_stored_zip(files: &[FileEntry], out_path: &Path) -> anyhow::Result<(u64, u64)> {
    if files.is_empty() {
        bail!("no files to send");
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(out_path)
        .with_context(|| format!("create {}", out_path.display()))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    let mut total_size = 0u64;
    for (i, entry) in files.iter().enumerate() {
        let archive_name = format!("{i}/{}", entry.name.replace('\\', "/"));
        writer
            .start_file(&archive_name, options)
            .with_context(|| format!("zip header for {}", entry.name))?;
        let mut src = std::fs::File::open(&entry.path)
            .with_context(|| format!("open {}", entry.path.display()))?;
        std::io::copy(&mut src, &mut writer)
            .with_context(|| format!("zip {}/{}", i, entry.name))?;
        writer.flush()?;
        total_size = total_size.saturating_add(entry.size);
    }
    let file = writer.finish().context("finish zip")?;
    let zip_len = file.metadata()?.len();
    Ok((zip_len, total_size))
}

struct ServerShared {
    task: TransferTask,
    zip_path: PathBuf,
    zip_len: u64,
    total_size: u64,
    control: Mutex<Option<IpAddr>>,
    outcome_tx: watch::Sender<Option<SendOutcome>>,
    status_tx: broadcast::Sender<TransferStatus>,
    download_finished: AtomicBool,
    stop: AtomicBool,
    last_activity: std::sync::Mutex<Instant>,
    request_sent: AtomicBool,
}

impl ServerShared {
    fn touch_activity(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_elapsed(&self) -> Duration {
        self.last_activity.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }

    fn set_outcome(&self, outcome: SendOutcome) {
        // The phone can reply before the workflow subscribes after its BLE write.
        if self.outcome_tx.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(outcome.clone());
            true
        }) {
            info!("send outcome: {outcome:?}");
            match &outcome {
                SendOutcome::Done => {
                    let _ = self.status_tx.send(TransferStatus::Completed);
                }
                SendOutcome::Declined(reason) => {
                    let _ = self.status_tx.send(TransferStatus::Rejected(reason.clone()));
                }
                SendOutcome::Failed(e) => {
                    let _ = self.status_tx.send(TransferStatus::Failed(e.clone()));
                }
                SendOutcome::Cancelled => {}
            }
        }
    }

    async fn claim_peer(&self, ip: IpAddr) -> bool {
        let mut guard = self.control.lock().await;
        match *guard {
            Some(existing) if existing != ip => false,
            _ => {
                *guard = Some(ip);
                true
            }
        }
    }

    async fn release_peer(&self, ip: IpAddr) {
        let mut guard = self.control.lock().await;
        if *guard == Some(ip) {
            *guard = None;
        }
    }

    async fn peer_allowed(&self, ip: IpAddr) -> bool {
        *self.control.lock().await == Some(ip)
    }
}

pub struct SenderServer {
    pub port: u16,
    pub task_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub files: Vec<FileEntry>,
    pub zip_len: u64,
    pub total_size: u64,
    shared: Arc<ServerShared>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl SenderServer {
    pub async fn start(
        task: TransferTask,
        zip_path: PathBuf,
        zip_len: u64,
        total_size: u64,
        session_dir: &Path,
    ) -> anyhow::Result<Self> {
        let acceptor = build_tls_acceptor(session_dir).await?;
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .context("bind HTTPS/WSS listener")?;
        let port = listener.local_addr()?.port();
        let (outcome_tx, _outcome_rx) = watch::channel(None);
        let (status_tx, _status_rx) = broadcast::channel(32);
        let shared = Arc::new(ServerShared {
            task: task.clone(),
            zip_path,
            zip_len,
            total_size,
            control: Mutex::new(None),
            outcome_tx,
            status_tx,
            download_finished: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            last_activity: std::sync::Mutex::new(Instant::now()),
            request_sent: AtomicBool::new(false),
        });
        let shared_accept = shared.clone();
        let accept_task = tokio::spawn(async move {
            info!("TLS/WSS sender server listening on port {port}");
            loop {
                if shared_accept.stop.load(Ordering::Acquire) {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(200), listener.accept()).await {
                    Ok(Ok((stream, peer))) => {
                        let local_ip = stream.local_addr().map(|a| a.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                        let loopback_test = local_ip.is_loopback() && peer.ip().is_loopback();
                        let local_ok = local_ip == IpAddr::V4(GO_IP) || loopback_test;
                        let peer_ok = is_p2p_peer(peer.ip()) || loopback_test;
                        if !local_ok || !peer_ok {
                            debug!("ignoring connection from {peer} to {local_ip} on non-GO address");
                            continue;
                        }
                        let shared_conn = shared_accept.clone();
                        let acceptor_conn = acceptor.clone();
                        tokio::spawn(async move {
                            if let Err(e) =
                                handle_connection(stream, peer, acceptor_conn, shared_conn).await
                            {
                                debug!("TLS connection from {peer} ended: {e:#}");
                            }
                        });
                    }
                    Ok(Err(e)) => {
                        warn!("server accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(_) => {}
                }
            }
            debug!("sender accept loop stopped");
        });

        Ok(Self {
            port,
            task_id: task.task_id,
            sender_id: task.sender_id,
            sender_name: task.sender_name,
            files: task.files,
            zip_len,
            total_size,
            shared,
            accept_task: Some(accept_task),
        })
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<TransferStatus> {
        self.shared.status_tx.subscribe()
    }

    pub fn outcome_watch(&self) -> watch::Receiver<Option<SendOutcome>> {
        self.shared.outcome_tx.subscribe()
    }

    pub fn is_download_finished(&self) -> bool {
        self.shared.download_finished.load(Ordering::Acquire)
    }

    pub fn begin_transfer_wait(&self) {
        self.shared.touch_activity();
    }

    pub fn request_sent(&self) -> bool {
        self.shared.request_sent.load(Ordering::Acquire)
    }

    pub fn idle_elapsed(&self) -> Duration {
        self.shared.idle_elapsed()
    }

    pub async fn wait_outcome(&self, idle_timeout: Duration) -> SendOutcome {
        self.shared.touch_activity();
        let mut rx = self.shared.outcome_tx.subscribe();
        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return outcome;
            }
            if self.shared.stop.load(Ordering::Acquire) {
                return SendOutcome::Cancelled;
            }
            match tokio::time::timeout(Duration::from_millis(200), rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => return SendOutcome::Failed("server closed".into()),
                Err(_) => {}
            }
            let idle = self.shared.idle_elapsed();
            if self.shared.download_finished.load(Ordering::Acquire)
                && idle >= FINAL_STATUS_GRACE
            {
                return SendOutcome::Done;
            }
            if idle >= idle_timeout {
                return SendOutcome::Failed("peer connection timed out".into());
            }
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = &self.accept_task {
            t.abort();
        }
    }
}

impl Drop for SenderServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.accept_task.take() {
            t.abort();
        }
    }
}

async fn build_tls_acceptor(session_dir: &Path) -> anyhow::Result<TlsAcceptor> {
    let cert_path = session_dir.join("cert.pem");
    let key_path = session_dir.join("key.pem");
    if !cert_path.exists() || !key_path.exists() {
        let output = tokio::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .args([
                "-days",
                "1",
                "-subj",
                "/CN=ShareCat",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1,IP:192.168.49.1,IP:192.168.137.1",
            ])
            .output()
            .await
            .context("run openssl to generate self-signed TLS certificate")?;
        if !output.status.success() {
            bail!(
                "openssl certificate generation failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    let cert = std::fs::read(&cert_path)?;
    let key = std::fs::read(&key_path)?;
    let identity = Identity::from_pkcs8(&cert, &key)
        .context("load TLS certificate/key (PKCS#8)")?;
    let native = NativeTlsAcceptor::new(identity).context("create TLS acceptor")?;
    Ok(TlsAcceptor::from(native))
}

fn is_p2p_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.octets()[0] == 192 && v4.octets()[1] == 168 && v4.octets()[2] == 49,
        IpAddr::V6(_) => false,
    }
}

struct HttpHead {
    method: String,
    target: String,
    _headers: HashMap<String, String>,
    raw_head: Vec<u8>,
    leftover: Vec<u8>,
}

async fn read_http_head<S: AsyncRead + Unpin>(stream: &mut S) -> anyhow::Result<HttpHead> {
    let mut raw = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let raw_head = raw[..pos + 4].to_vec();
            let leftover = raw[pos + 4..].to_vec();
            let head_text = &raw[..pos];
            let text = std::str::from_utf8(head_text).context("non-UTF-8 HTTP head")?;
            let mut lines = text.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("").to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            return Ok(HttpHead {
                method,
                target,
                _headers: headers,
                raw_head,
                leftover,
            });
        }
        if raw.len() > MAX_HTTP_HEADER_BYTES {
            bail!("HTTP header too large");
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            bail!("EOF before end of HTTP headers");
        }
        raw.extend_from_slice(&buf[..n]);
    }
}

async fn write_http_error<S: AsyncWrite + Unpin>(stream: &mut S, code: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn handle_connection(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    acceptor: TlsAcceptor,
    shared: Arc<ServerShared>,
) -> anyhow::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut tls: TlsStream<TcpStream> =
        match tokio::time::timeout(Duration::from_secs(8), acceptor.accept(stream)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => bail!("TLS handshake failed: {e}"),
            Err(_) => bail!("TLS handshake timed out"),
        };
    let head = match tokio::time::timeout(Duration::from_secs(10), read_http_head(&mut tls)).await
    {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => bail!("HTTP head error: {e:#}"),
        Err(_) => bail!("HTTP head timed out"),
    };
    if shared.stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let (path, query) = match head.target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (head.target.as_str(), ""),
    };

    if head.method == "GET" && path == "/websocket" {
        if !shared.claim_peer(peer.ip()).await {
            write_http_error(&mut tls, "409 Conflict", "another peer owns this transfer").await;
            return Ok(());
        }
        let mut prefix = head.raw_head;
        prefix.extend_from_slice(&head.leftover);
        let prefixed = PrefixedStream {
            prefix,
            pos: 0,
            inner: tls,
        };
        match tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::accept_async(prefixed),
        )
        .await
        {
            Ok(Ok(ws)) => {
                run_sender_ws(ws, shared.clone()).await;
            }
            Ok(Err(e)) => {
                warn!("WebSocket handshake failed: {e}");
            }
            Err(_) => warn!("WebSocket handshake timed out"),
        }
        shared.release_peer(peer.ip()).await;
    } else if head.method == "GET" && path == "/download" {
        let req_task = query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == "taskId")
            .map(|(_, v)| v);
        if !shared.peer_allowed(peer.ip()).await || req_task != Some(shared.task.task_id.as_str()) {
            write_http_error(&mut tls, "404 Not Found", "not found").await;
            return Ok(());
        }
        serve_zip_download(&mut tls, &shared).await;
    } else {
        write_http_error(&mut tls, "404 Not Found", "not found").await;
    }
    Ok(())
}

struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.prefix.len() {
            let remaining = &this.prefix[this.pos..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn run_sender_ws<S>(mut ws: WebSocketStream<S>, shared: Arc<ServerShared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    shared.touch_activity();
    shared.request_sent.store(false, Ordering::Release);
    info!("WebSocket connected");
    let ver = WsMessage::version_negotiation(0).to_string();
    if let Err(e) = ws.send(Message::Text(ver.into())).await {
        shared.set_outcome(SendOutcome::Failed(format!(
            "send versionNegotiation failed: {e}"
        )));
        return;
    }
    let _ = ws.flush().await;

    loop {
        if shared.stop.load(Ordering::Acquire) {
            shared.set_outcome(SendOutcome::Cancelled);
            return;
        }
        let next = tokio::time::timeout(Duration::from_millis(250), ws.next()).await;
        let message = match next {
            Err(_) => continue,
            Ok(None) => {
                finish_ws_closed(&shared, "peer closed websocket");
                return;
            }
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(e))) => {
                finish_ws_closed(&shared, &format!("websocket read error: {e}"));
                return;
            }
        };
        let text = match message {
            Message::Text(t) => t.to_string(),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => {
                finish_ws_closed(&shared, "peer closed websocket");
                return;
            }
            _ => continue,
        };
        shared.touch_activity();
        let Some(parsed) = WsMessage::parse(&text) else {
            warn!("Ignoring malformed WebSocket message ({} bytes)", text.len());
            continue;
        };
        let lower = parsed.name.to_ascii_lowercase();
        debug!(
            "WS received: type={} id={} name={}",
            parsed.msg_type, parsed.id, parsed.name
        );
        if parsed.msg_type.eq_ignore_ascii_case("ack") {
            if lower == "versionnegotiation" && !shared.request_sent.load(Ordering::Acquire) {
                let payload = build_send_request(&shared);
                let msg = WsMessage::action(1, "sendRequest", Some(payload));
                if let Err(e) = ws.send(Message::Text(msg.to_string().into())).await {
                    shared.set_outcome(SendOutcome::Failed(format!(
                        "send sendRequest failed: {e}"
                    )));
                    return;
                }
                shared.request_sent.store(true, Ordering::Release);
                info!("Version negotiation acknowledged, sendRequest sent");
            } else if lower == "sendrequest" {
                info!("Phone acknowledged sendRequest");
            }
            continue;
        }
        if parsed.msg_type.eq_ignore_ascii_case("action") {
            let ack_payload = if lower == "wlanbandwidth" {
                Some(json!({ "speed": "10.00" }))
            } else {
                None
            };
            let ack = WsMessage::ack(parsed.id, &parsed.name, ack_payload);
            if let Err(e) = ws.send(Message::Text(ack.to_string().into())).await {
                shared.set_outcome(SendOutcome::Failed(format!("send ack failed: {e}")));
                return;
            }
            let _ = ws.flush().await;
            if lower == "status" {
                let payload = parsed.payload.as_ref();
                let status_type = payload
                    .and_then(|p| p.get("type"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let reason = payload
                    .and_then(|p| p.get("reason"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let outcome = match status_type {
                    1 => SendOutcome::Done,
                    3 => SendOutcome::Declined(reason),
                    other => SendOutcome::Failed(format!("peer status {other}: {reason}")),
                };
                shared.set_outcome(outcome);
                // Give the ack a moment to reach the phone before closing.
                tokio::time::sleep(Duration::from_millis(300)).await;
                return;
            }
        }
    }
}

fn finish_ws_closed(shared: &ServerShared, reason: &str) {
    if shared.outcome_tx.borrow().is_some() {
        return;
    }
    let outcome = if shared.download_finished.load(Ordering::Acquire) {
        SendOutcome::Done
    } else {
        SendOutcome::Failed(reason.to_string())
    };
    shared.set_outcome(outcome);
}

fn build_send_request(shared: &ServerShared) -> serde_json::Value {
    let count = shared.task.files.len();
    let mime_type = if count == 1 {
        shared.task.files[0].mime_type.clone()
    } else {
        let first = shared
            .task
            .files
            .first()
            .map(|f| f.mime_type.as_str())
            .unwrap_or("application/octet-stream");
        if shared.task.files.iter().all(|f| f.mime_type == first) {
            first.to_string()
        } else {
            "*/*".to_string()
        }
    };
    let file_name = shared
        .task
        .files
        .first()
        .map(|f| f.name.clone())
        .unwrap_or_default();
    json!({
        "taskId": shared.task.task_id,
        "id": shared.task.task_id,
        "senderId": shared.task.sender_id,
        "senderName": shared.task.sender_name,
        "fileName": file_name,
        "mimeType": mime_type,
        "fileCount": count,
        "totalSize": shared.total_size,
    })
}

async fn serve_zip_download<S: AsyncRead + AsyncWrite + Unpin>(
    tls: &mut S,
    shared: &Arc<ServerShared>,
) {
    shared.touch_activity();
    info!("download started: zip_len={} total_size={}", shared.zip_len, shared.total_size);
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        shared.zip_len
    );
    if let Err(e) = tls.write_all(header.as_bytes()).await {
        debug!("download header write failed: {e}");
        return;
    }
    let mut file = match tokio::fs::File::open(&shared.zip_path).await {
        Ok(f) => f,
        Err(e) => {
            warn!("open zip failed: {e}");
            return;
        }
    };
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut sent = 0u64;
    let total = shared.zip_len.max(1);
    let stream_started = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_INTERVAL;
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let n = match file.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                debug!("zip read failed: {e}");
                return;
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = tls.write_all(&buf[..n]).await {
            debug!("download write failed after {sent} bytes: {e}");
            return;
        }
        shared.touch_activity();
        sent = sent.saturating_add(n as u64);
        if last_emit.elapsed() >= PROGRESS_INTERVAL {
            let progress = (sent.min(total) as f64) / (total as f64);
            let _ = shared
                .status_tx
                .send(TransferStatus::Transferring {
                    progress, bytes_sent: sent.min(shared.zip_len), bytes_total: shared.zip_len,
                    elapsed_ms: stream_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                });
            last_emit = Instant::now();
        }
    }
    if let Err(e) = tls.flush().await {
        debug!("download flush failed: {e}");
        return;
    }
    shared.download_finished.store(true, Ordering::Release);
    shared.touch_activity();
    let _ = shared
        .status_tx
        .send(TransferStatus::Transferring {
            progress: 1.0, bytes_sent: shared.zip_len, bytes_total: shared.zip_len,
            elapsed_ms: stream_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        });
    info!("download finished: sent {sent} bytes");

    // Hold the download connection open until the WS status exchange finishes
    // (MIUI aborts with error 127 if the download socket closes too early).
    let mut outcome_rx = shared.outcome_tx.subscribe();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if outcome_rx.borrow().is_some()
            || shared.stop.load(Ordering::Acquire)
            || Instant::now() >= deadline
        {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(200), outcome_rx.changed()).await;
    }
    let _ = tls.flush().await;
    let _ = tls.shutdown().await;
}
