//! JSON-lines helper around `sharecat-core` used by Xiaomi Share GUI.
//!
//! stdout is reserved for machine-readable events (one JSON object per line),
//! all diagnostics go to stderr.
//!
//! Subcommands:
//!   scan  [--seconds N]
//!   send  --address ADDR --name NAME [--iface IFACE] [--sender-name S] FILE...
//!
//! Events (stdout):
//!   {"event":"scan_started","seconds":N}
//!   {"event":"device","name":...,"address":...,"brand":...,"rssi":...,"supports_5ghz":...}
//!   {"event":"scan_finished","count":N}
//!   {"event":"status","message":...}
//!   {"event":"progress","percent":P,"total":T,"bytes_sent":B,"bytes_total":N,"elapsed_ms":M}
//!     (percent/total retain their legacy 0..=100 meaning; byte fields count ZIP bytes)
//!   {"event":"complete"}
//!   {"event":"error","message":...}
//!   {"event":"finished","ok":true|false}         (always the last line)

use sharecat_core::{
    BleScanner, ChannelScanCallback, DiscoveredDevice, SendEvent, SendOptions, Sender,
    SimpleSendCallback,
};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn emit(value: Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn emit_error(message: impl AsRef<str>) {
    emit(json!({ "event": "error", "message": message.as_ref() }));
}

fn emit_finished(ok: bool) {
    emit(json!({ "event": "finished", "ok": ok }));
}

fn device_event(d: &DiscoveredDevice) -> Value {
    json!({
        "event": "device",
        "name": d.name,
        "address": d.address,
        "brand": d.brand,
        "sender_id": d.sender_id,
        "rssi": d.rssi,
        "supports_5ghz": d.supports_5ghz,
    })
}

fn default_iface() -> String {
    // Prefer real wireless interfaces reported by sysfs.
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().join("wireless").exists())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        if let Some(found) = ["wlp2s0", "wlan0", "wlp0s20f3"]
            .iter()
            .find(|c| names.iter().any(|n| n == *c))
        {
            return (*found).to_string();
        }
        if let Some(first) = names.into_iter().next() {
            return first;
        }
    }
    "wpa_supplicant".to_string()
}

fn usage() {
    eprintln!(
        "usage:\n  sharecat-send-cli scan [--seconds N]\n  sharecat-send-cli send [--address ADDR] [--name NAME] [--iface IFACE] [--sender-name S] [--no-5ghz] [--xiaomi] FILE...\n\nIf --address is omitted (or 'auto'), the CLI scans BLE and picks the Xiaomi Share receiver on its receive screen.\nstdout emits JSON lines; logs go to stderr (set SHARECAT_LOG for verbosity)."
    );
}

#[tokio::main]
async fn main() {
    let _ = tracing_log::LogTracer::init();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,sharecat_core=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_target(false)
        .compact()
        .try_init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        usage();
        emit_error("missing subcommand");
        emit_finished(false);
        std::process::exit(2);
    };
    let rest = &args[1..];

    let code = match cmd.as_str() {
        "scan" => run_scan(rest).await,
        "send" => run_send(rest).await,
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        other => {
            emit_error(format!("unknown subcommand: {other}"));
            usage();
            2
        }
    };
    std::process::exit(code);
}

async fn run_scan(args: &[String]) -> i32 {
    let mut seconds: u64 = 8;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" | "-s" if i + 1 < args.len() => {
                seconds = args[i + 1].parse().unwrap_or(8).clamp(2, 60);
                i += 2;
            }
            other => {
                emit_error(format!("unknown scan argument: {other}"));
                emit_finished(false);
                return 2;
            }
        }
    }

    emit(json!({ "event": "scan_started", "seconds": seconds }));

    let scanner = match BleScanner::new().await {
        Ok(s) => s,
        Err(e) => {
            emit_error(format!("Bluetooth scanner unavailable: {e:#}"));
            emit_finished(false);
            return 1;
        }
    };

    let (tx, mut rx) = tokio::sync::mpsc::channel::<DiscoveredDevice>(32);
    let forward = tokio::spawn(async move {
        while let Some(dev) = rx.recv().await {
            emit(device_event(&dev));
        }
    });

    let callback = Arc::new(ChannelScanCallback::new(tx, |d| d));
    let result = scanner
        .scan(Duration::from_secs(seconds), Some(callback))
        .await;
    // The callback (and its sender) is dropped when `scan` returns; wait for
    // the forwarder to flush the remaining devices.
    let _ = forward.await;

    match result {
        Ok(devices) => {
            emit(json!({ "event": "scan_finished", "count": devices.len() }));
            emit_finished(true);
            0
        }
        Err(e) => {
            emit_error(format!("Bluetooth scan failed: {e:#}"));
            emit_finished(false);
            1
        }
    }
}

async fn wait_for_termination() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");
    let mut sighup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
    tokio::select! {
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
        _ = sighup.recv() => "SIGHUP",
    }
}

fn shutdown_signal_future() -> std::pin::Pin<Box<dyn std::future::Future<Output = &'static str> + Send>> {
    Box::pin(wait_for_termination())
}

async fn run_send(args: &[String]) -> i32 {
    let mut address = String::new();
    let mut name = String::new();
    let mut iface: Option<String> = None;
    let mut sender_name = "ShareCat".to_string();
    let mut use_5ghz = true;
    let mut force_xiaomi = false;
    let mut scan_seconds: u64 = 6;
    let mut files: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--address" | "-a" if i + 1 < args.len() => {
                address = args[i + 1].clone();
                i += 2;
            }
            "--name" | "-n" if i + 1 < args.len() => {
                name = args[i + 1].clone();
                i += 2;
            }
            "--iface" if i + 1 < args.len() => {
                iface = Some(args[i + 1].clone());
                i += 2;
            }
            "--sender-name" if i + 1 < args.len() => {
                sender_name = args[i + 1].clone();
                i += 2;
            }
            "--seconds" | "-s" if i + 1 < args.len() => {
                scan_seconds = args[i + 1].parse().unwrap_or(6).clamp(3, 30);
                i += 2;
            }
            "--xiaomi" => {
                force_xiaomi = true;
                i += 1;
            }
            "--no-5ghz" => {
                use_5ghz = false;
                i += 1;
            }
            "--" => {
                files.extend(args[i + 1..].iter().map(PathBuf::from));
                break;
            }
            arg if arg.starts_with('-') => {
                emit_error(format!("unknown send argument: {arg}"));
                emit_finished(false);
                return 2;
            }
            path => {
                files.push(PathBuf::from(path));
                i += 1;
            }
        }
    }

    if files.is_empty() {
        emit_error("no files selected to send");
        emit_finished(false);
        return 2;
    }
    for f in &files {
        match std::fs::metadata(f) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                emit_error(format!("not a regular file: {}", f.display()));
                emit_finished(false);
                return 2;
            }
            Err(e) => {
                emit_error(format!("cannot read {}: {e}", f.display()));
                emit_finished(false);
                return 2;
            }
        }
    }

    let device = if address.trim().is_empty() || address.eq_ignore_ascii_case("auto") {
        emit(json!({
            "event": "status",
            "message": "正在扫描手机 (请保持小米互传/小米分享的接收界面打开)..."
        }));
        let scanner = match BleScanner::new().await {
            Ok(s) => s,
            Err(e) => {
                emit_error(format!("Bluetooth scanner unavailable: {e:#}"));
                emit_finished(false);
                return 1;
            }
        };
        let devices = match scanner.scan(Duration::from_secs(scan_seconds), None).await {
            Ok(d) => d,
            Err(e) => {
                emit_error(format!("Bluetooth scan failed: {e:#}"));
                emit_finished(false);
                return 1;
            }
        };
        let picked = if !name.trim().is_empty() {
            devices.iter().find(|d| {
                d.name.to_lowercase().contains(&name.to_lowercase())
                    || d.sender_id.eq_ignore_ascii_case(name.trim())
            })
        } else {
            devices.first()
        };
        let Some(d) = picked else {
            emit_error(format!(
                "未找到小米互传接收端 (扫描 {}s 发现 {} 个设备). 请把手机留在小米分享的接收界面后重试",
                scan_seconds,
                devices.len()
            ));
            emit_finished(false);
            return 1;
        };
        emit(json!({
            "event": "status",
            "message": format!("找到设备: {} ({}) sender={} brand={}", d.name, d.address, d.sender_id, d.brand)
        }));
        d.clone()
    } else {
        DiscoveredDevice {
            name: if name.trim().is_empty() {
                address.clone()
            } else {
                name.clone()
            },
            address,
            sender_id: String::new(),
            brand: if force_xiaomi {
                "Xiaomi".to_string()
            } else {
                String::new()
            },
            brand_id: if force_xiaomi { Some(30) } else { None },
            rssi: None,
            supports_5ghz: use_5ghz,
        }
    };

    let iface = iface
        .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
        .unwrap_or_else(default_iface);
    let use_5ghz = use_5ghz && device.supports_5ghz;

    eprintln!(
        "[send-cli] target={} ({}) sender_id={} brand={} iface={} files={} sender_name={sender_name}",
        device.name,
        device.address,
        device.sender_id,
        device.brand,
        iface,
        files.len()
    );

    let options = SendOptions {
        wifi_interface: iface,
        use_5ghz,
        sender_name,
    };

    let sender = match Sender::new(options) {
        Ok(s) => s,
        Err(e) => {
            emit_error(format!("Failed to initialise sender: {e:#}"));
            emit_finished(false);
            return 1;
        }
    };

    let (callback, mut rx) = SimpleSendCallback::new();
    let forward = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                SendEvent::Status(s) => emit(json!({ "event": "status", "message": s })),
                SendEvent::Progress { sent, total, bytes_sent, bytes_total, elapsed_ms } => {
                    emit(json!({ "event": "progress", "percent": sent, "total": total,
                        "bytes_sent": bytes_sent, "bytes_total": bytes_total, "elapsed_ms": elapsed_ms }))
                }
                SendEvent::Complete => emit(json!({ "event": "complete" })),
                // The final Result emits the error after Wi-Fi cleanup.
                SendEvent::Error(_) => {}
            }
        }
    });

    let outcome: Result<(), String> = {
        let mut send_fut = Box::pin(sender.send_to_device(&device, files, &callback));
        let signal_fut = shutdown_signal_future();
        tokio::pin!(signal_fut);
        tokio::select! {
            res = &mut send_fut => match res {
                Ok(()) => Ok(()),
                Err(e) => Err(format!("{e:#}")),
            },
            sig = &mut signal_fut => {
                // Drop the in-flight future first so its RAII guards release
                // the server; then explicitly restore Wi-Fi/VPN.
                drop(send_fut);
                forward.abort();
                sender.cleanup().await;
                emit_error(format!("Send cancelled ({sig})"));
                emit_finished(false);
                return 130;
            }
        }
    };

    // Close the callback channel so the forwarder flushes its last events.
    drop(callback);
    let _ = tokio::time::timeout(Duration::from_secs(2), forward).await;

    match outcome {
        Ok(()) => {
            emit_finished(true);
            0
        }
        Err(message) => {
            let _ = sender.cleanup().await;
            emit_error(message);
            emit_finished(false);
            1
        }
    }
}
