//! Read-only GATT probe: opens the BLE session, reads DeviceInfo, disconnects.
//! Usage: cargo run --release -p sharecat-send-cli --example gatt_probe -- <address>

use sharecat_core::{BleScanner, GattConnector};
use std::time::Duration;

#[tokio::main]
async fn main() {
    let _ = tracing_log::LogTracer::init();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .try_init();
    let mut address = std::env::args().nth(1).unwrap_or_default();
    if address.is_empty() || address == "auto" {
        eprintln!("[probe] scanning...");
        let scanner = BleScanner::new().await.expect("scanner");
        let devices = scanner
            .scan(Duration::from_secs(6), None)
            .await
            .expect("scan");
        for d in &devices {
            eprintln!("found: {} {} sender={} brand={}", d.name, d.address, d.sender_id, d.brand);
        }
        let Some(d) = devices.first() else {
            eprintln!("no MTA device found");
            std::process::exit(1);
        };
        address = d.address.clone();
    }
    eprintln!("[probe] opening GATT to {address}");
    let connector = GattConnector::new().await.expect("connector");
    match connector.open(&address).await {
        Ok(session) => {
            println!("GATT_OK info={:?}", session.peer_info());
            session.disconnect().await;
        }
        Err(e) => {
            eprintln!("GATT_FAILED: {e}");
            std::process::exit(1);
        }
    }
}
