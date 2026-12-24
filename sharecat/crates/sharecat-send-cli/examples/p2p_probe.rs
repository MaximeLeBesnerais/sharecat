//! Standalone P2P GO create/restore probe (no BLE/phone involved).
//! Usage: cargo run --release -p sharecat-send-cli --example p2p_probe -- [iface]

use sharecat_core::{P2pConfig, WiFiP2pSender};
use std::time::Duration;

#[tokio::main]
async fn main() {
    let iface = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "wlp2s0".to_string());
    eprintln!("[probe] iface={iface}");
    let sender = WiFiP2pSender::with_config(P2pConfig {
        interface: iface,
        ..Default::default()
    });
    match sender.create_go(45555).await {
        Ok(go) => {
            println!(
                "GO_OK ssid={} psk={} mac={} ip={} iface={} port={} dir={}",
                go.ssid,
                go.psk,
                go.mac,
                go.ip,
                go.iface,
                go.port,
                go.session_dir.display()
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        Err(e) => {
            eprintln!("CREATE_FAILED: {e:#}");
        }
    }
    match sender.stop_group().await {
        Ok(()) => eprintln!("[probe] stop_group ok"),
        Err(e) => eprintln!("[probe] stop_group failed: {e:#}"),
    }
    // Let the watchdog observe our clean exit with the marker removed.
    tokio::time::sleep(Duration::from_millis(300)).await;
}
