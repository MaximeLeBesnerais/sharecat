//! Loopback test harness for SenderServer: no network/Wi-Fi changes.
//! Usage: server_probe [--decline] FILE
//! Prints `PORT <port>` on stdout then waits for the mock phone outcome.

use sharecat_core::{FileEntry, SenderServer, TransferTask, build_stored_zip};
use std::path::PathBuf;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let _ = tracing_log::LogTracer::init();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .try_init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.last().cloned() else {
        eprintln!("usage: server_probe [--decline] FILE");
        std::process::exit(2);
    };
    let path = PathBuf::from(path);
    let meta = std::fs::metadata(&path).expect("stat input");
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let entry = FileEntry {
        path: path.clone(),
        name,
        size: meta.len(),
        mime_type: "application/octet-stream".to_string(),
    };
    let dir = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache/sharecat")
        .join(format!("server-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let zip_path = dir.join("payload.zip");
    let (zip_len, total_size) = build_stored_zip(&[entry.clone()], &zip_path).expect("zip");
    let task = TransferTask {
        task_id: "123456".to_string(),
        files: vec![entry],
        sender_id: "abcd".to_string(),
        sender_name: "ShareCat".to_string(),
    };
    let server = SenderServer::start(task, zip_path, zip_len, total_size, &dir)
        .await
        .expect("start");
    println!("PORT {}", server.port);
    {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }
    // Also expose zip_len/total for the mock script.
    eprintln!("zip_len={zip_len} total_size={total_size} dir={}", dir.display());
    let outcome = server.wait_outcome(Duration::from_secs(20)).await;
    println!("OUTCOME {outcome:?}");
    server.stop();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    match outcome {
        sharecat_core::SendOutcome::Done => {}
        _ => std::process::exit(1),
    }
}
