//! One incoming offer per process. The launcher owns VPN lifetime.
use super::*;
use sharecat_core::{ReceiveProgressCallback, ReceiveRequest};
use serde_json::{Value, json};
use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};

struct Events {
    owner: bool,
    enroll: bool,
    bond: std::sync::OnceLock<String>,
    observe: bool,
    answered: AtomicBool,
    cancelled: std::sync::Arc<AtomicBool>,
}
fn decision(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|v| v == json!({"accept":true}))
}
impl ReceiveProgressCallback for Events {
    fn on_listening(&self, name: &str) {
        println!("{}", json!({"event":"listening","name":name}));
    }
    fn enrolling_owner(&self) -> bool {
        self.enroll
    }
    fn on_verified_bond(&self, address: &str) {
        let _ = self.bond.set(address.to_owned());
    }
    fn on_status(&self, s: &str) {
        println!("{}", json!({"event":"status","message":s}));
    }
    fn on_request(&self, r: &ReceiveRequest) -> bool {
        if self.enroll && self.bond.get().is_none() {
            return false;
        }
        if self.answered.swap(true, Ordering::SeqCst) {
            return false;
        }
        println!(
            "{}",
            json!({"event":"offer","enroll":self.enroll,"bond":self.bond.get(),"sender":r.sender_name,"file":r.file_name,"count":r.file_count,"bytes":r.total_size,"automatic":self.owner && !self.observe})
        );
        if self.observe {
            return false;
        }
        if self.owner {
            return true;
        }
        let terminal = std::io::stdin().is_terminal();
        if terminal {
            if let Some(address) = self.bond.get().filter(|_| self.enroll) {
                eprintln!(
                    "Accept {} file(s) and make {address} the only trusted sender, replacing any previous owner? [y/N]",
                    r.file_count
                );
            } else {
                eprintln!("Accept {} file(s)? [y/N]", r.file_count);
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let ok = std::io::stdin().read_line(&mut line).is_ok()
                && (decision(&line)
                    || (terminal
                        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")));
            let _ = tx.send(ok);
        });
        for _ in 0..450 {
            if self.cancelled.load(Ordering::Acquire) {
                return false;
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) => {
                    eprintln!(
                        "{}",
                        if v {
                            "Incoming offer accepted"
                        } else {
                            "Incoming offer declined"
                        }
                    );
                    return v;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
                _ => {}
            }
        }
        eprintln!("Incoming offer expired");
        false
    }
    fn on_progress(&self, received: u64, total: u64) {
        println!(
            "{}",
            json!({"event":"progress","received":received,"total":total})
        );
    }
    fn on_complete(&self, files: Vec<PathBuf>) {
        println!("{}", json!({"event":"complete","files":files}));
    }
    fn on_error(&self, e: &str) {
        eprintln!("{e}");
    }
}
async fn session(cli: Cli) -> anyhow::Result<()> {
    std::fs::create_dir_all(&cli.out)?;
    let mut signals = ShutdownSignals::new()?;
    let receiver = Receiver::new(ReceiveOptions {
        device_name: cli.name,
        wifi_interface: cli.iface,
        output_dir: cli.out,
        auto_accept: false,
        brand_id: BrandId::Oppo,
        supports_5ghz: true,
    })?;
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let callback = Events {
        cancelled: cancelled.clone(),
        owner: cli.owner.is_some(),
        enroll: cli.enroll,
        bond: Default::default(),
        observe: cli.observe,
        answered: AtomicBool::new(false),
    };
    // Run synchronous offer callbacks on a worker so cancellation remains responsive.
    let mut worker = tokio::spawn(async move {
        receiver
            .start_filtered(&callback, cli.owner.as_deref())
            .await
    });
    tokio::select! {
        result=&mut worker=>{result??;Ok(())},
        sig=signals.recv()=>{cancelled.store(true,Ordering::Release);worker.abort();let _=worker.await;anyhow::bail!("cancelled: {sig}")}
    }
}
pub(super) async fn run(cli: Cli) -> ExitCode {
    let result = session(cli).await;
    if let Err(e) = &result {
        println!("{}", json!({"event":"error","message":format!("{e:#}")}));
    }
    println!("{}", json!({"event":"finished","ok":result.is_ok()}));
    ExitCode::from(u8::from(result.is_err()))
}
#[test]
fn strict_decision() {
    assert!(decision(r#"{"accept":true}"#));
    for s in ["", "true", r#"{"accept":false}"#, r#"{"accept":"true"}"#] {
        assert!(!decision(s));
    }
}
