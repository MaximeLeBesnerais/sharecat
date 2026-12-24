//! Minimal headless MTA v1 receiver for testing/handoff.
//!
//! Suspends Mullvad VPN while advertising/receiving when it was active at
//! startup, restores it after a completed transfer or on shutdown, and exits
//! cleanly on SIGINT/SIGTERM/SIGHUP.
mod vpn;
mod ipc;

use sharecat_core::{
    BrandId, ReceiveEvent, ReceiveOptions, Receiver, SimpleReceiveCallback,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use vpn::VpnGuard;

fn default_iface() -> String {
    for cand in ["wlp2s0", "wlan0", "wlp0s20f3"] {
        if std::path::Path::new(&format!("/sys/class/net/{cand}")).exists() {
            return cand.to_string();
        }
    }
    "wlan0".to_string()
}

fn dirs_download() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Downloads").join("ShareCat")
}

struct Cli {
    name: String,
    iface: String,
    out: PathBuf,
    once: bool,
    no_vpn: bool,
    observe: bool,
    ipc: bool,
    enroll: bool,
    owner: Option<String>,
}

fn print_usage() {
    eprintln!(
        "Usage: sharecat-headless [OPTIONS]\n\
         \n\
         Options:\n\
           --name <NAME>   Device name advertised over BLE (default: ShareCat)\n\
           --iface <IFACE> Wi-Fi interface for Wi-Fi Direct (default: auto)\n\
           --out <DIR>     Output directory for received files (default: ~/Downloads/ShareCat)\n\
           --once          Exit after the first completed transfer\n\
           --observe       Observe mode: advertise/receive BLE + P2P info, log offer, never accept\n\
           --no-vpn        Do not suspend/restore Mullvad VPN\n\
           -h, --help      Show this help"
    );
}

/// Returns `Ok(None)` for `--help`.
fn parse_cli(args: &[String]) -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        name: "ShareCat".to_string(),
        iface: default_iface(),
        out: dirs_download(),
        once: false,
        no_vpn: false,
        observe: false,
        ipc: false,
        enroll: false,
        owner: None,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--name" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --name".to_string())?;
                cli.name = value.clone();
                i += 2;
            }
            "--iface" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --iface".to_string())?;
                cli.iface = value.clone();
                i += 2;
            }
            "--out" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --out".to_string())?;
                cli.out = PathBuf::from(value);
                i += 2;
            }
            "--once" => {
                cli.once = true;
                i += 1;
            }
            "--no-vpn" => {
                cli.no_vpn = true;
                i += 1;
            }
            "--enroll" => {cli.enroll=true;i+=1;}
            "--ipc" => {cli.ipc=true;i+=1;}
            "--owner" => {cli.owner=Some(args.get(i+1).ok_or("missing owner")?.clone());i+=2;}
            "--observe" => {
                cli.observe = true;
                i += 1;
            }
            _ => {
                // Preserve the original tolerant behavior for unknown args.
                i += 1;
            }
        }
    }
    if cli.enroll && (!cli.ipc || cli.owner.is_some() || cli.observe) { return Err("--enroll requires interactive IPC".into()); }
    if cli.owner.is_some() && !cli.ipc { return Err("--owner requires --ipc".into()); }
    Ok(Some(cli))
}

#[cfg(unix)]
struct ShutdownSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn new() -> anyhow::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignals;

#[cfg(not(unix))]
impl ShutdownSignals {
    fn new() -> anyhow::Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

fn signal_exit_code(signal: &str) -> u8 {
    match signal {
        "SIGINT" => 130,
        "SIGTERM" => 143,
        "SIGHUP" => 129,
        _ => 0,
    }
}

/// Stop the event logger task without leaving it running or blocked.
async fn cleanup_logger(mut logger: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(Duration::from_millis(500), &mut logger)
        .await
        .is_err()
    {
        logger.abort();
        let _ = logger.await;
    }
}

enum SessionOutcome {
    Signal(&'static str),
    Session(anyhow::Result<Vec<PathBuf>>),
}

async fn run(cli: Cli) -> anyhow::Result<u8> {
    std::fs::create_dir_all(&cli.out)?;
    eprintln!(
        "[sharecat] name={} iface={} out={} mode={}",
        cli.name,
        cli.iface,
        cli.out.display(),
        if cli.observe { "OBSERVE (never accepts)" } else { "receive" }
    );

    // Install signal handlers before touching the VPN so an early
    // SIGINT/SIGTERM/SIGHUP can still go through graceful restore.
    let mut signals = ShutdownSignals::new()?;
    let mut vpn = VpnGuard::start(!cli.no_vpn).await;

    loop {
        // Keep the VPN off before advertising/listening. After a completed
        // transfer restored it, this suspends it again for the next cycle.
        vpn.suspend().await;

        let options = ReceiveOptions {
            device_name: cli.name.clone(),
            wifi_interface: cli.iface.clone(),
            output_dir: cli.out.clone(),
            auto_accept: !cli.observe,
            brand_id: BrandId::Oppo,
            supports_5ghz: true,
        };
        let receiver = match Receiver::new(options) {
            Ok(receiver) => receiver,
            Err(e) => {
                eprintln!("[sharecat] failed to initialize receiver: {e:#}");
                vpn.restore("receiver init failure").await;
                return Ok(1);
            }
        };

        let (callback, mut rx) = SimpleReceiveCallback::new(!cli.observe);
        let logger = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    ReceiveEvent::Status(s) => eprintln!("[status] {s}"),
                    ReceiveEvent::Request(r) => eprintln!(
                        "[request] {} -> {} ({} files, {} bytes)",
                        r.sender_name, r.file_name, r.file_count, r.total_size
                    ),
                    ReceiveEvent::Progress { received, total } => {
                        eprintln!("[progress] {received}/{total}")
                    }
                    ReceiveEvent::Complete(files) => eprintln!("[complete] {files:?}"),
                    ReceiveEvent::Error(e) => eprintln!("[error] {e}"),
                }
            }
        });

        eprintln!("[sharecat] starting receiver (advertising BLE)...");
        let mut session = Box::pin(receiver.start(&callback));
        let outcome = tokio::select! {
            biased;
            sig = signals.recv() => SessionOutcome::Signal(sig),
            res = session.as_mut() => SessionOutcome::Session(res),
        };
        // Cancel/drop the in-flight `Receiver::start` future first: this drops
        // the GATT advertisement handle and any `WiFiP2pReceiver` (whose Drop
        // removes the temporary Wi-Fi Direct connection). Then release the
        // callback so the logger channel closes and the task can finish.
        drop(session);
        drop(receiver);
        drop(callback);
        cleanup_logger(logger).await;

        match outcome {
            SessionOutcome::Signal(sig) => {
                eprintln!("[sharecat] received {sig}; shutting down");
                vpn.restore(&format!("shutdown: {sig}")).await;
                eprintln!("[sharecat] stopped");
                return Ok(signal_exit_code(sig));
            }
            SessionOutcome::Session(Ok(files)) => {
                eprintln!("[sharecat] session done: {files:?}");
                vpn.restore("transfer completed").await;
                if cli.once {
                    eprintln!("[sharecat] exiting after completed transfer (--once)");
                    return Ok(0);
                }
                eprintln!("[sharecat] restarting advertising in 2s...");
            }
            SessionOutcome::Session(Err(e)) => {
                eprintln!("[sharecat] session error: {e:#}");
                eprintln!("[sharecat] restarting advertising in 2s...");
            }
        }

        tokio::select! {
            biased;
            sig = signals.recv() => {
                eprintln!("[sharecat] received {sig}; shutting down");
                vpn.restore(&format!("shutdown: {sig}")).await;
                eprintln!("[sharecat] stopped");
                return Ok(signal_exit_code(sig));
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = tracing_log::LogTracer::init();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,sharecat_core=debug"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .try_init();

    let args: Vec<String> = std::env::args().collect();
    let cli = match parse_cli(&args) {
        Ok(Some(cli)) => cli,
        Ok(None) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("[sharecat] {e}");
            print_usage();
            return ExitCode::from(2);
        }
    };

    if cli.ipc {
        return ipc::run(cli).await;
    }
    match run(cli).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("[error] {e:#}");
            ExitCode::from(1)
        }
    }
}
