//! rsd-shim: one per container. Reads a `RuntimeSpec` (JSON) on stdin, detaches, starts the
//! container, prints one `StartReply` line on stdout, then serves `shim.sock` and writes
//! the container's log until it exits. Single-threaded, no async runtime.
mod log;
mod os;
mod shim;

use std::io::{self, Read, Write};

use rsd_runtime::RuntimeError;
use rsd_runtime::proto::StartReply;
use rsd_runtime::spec::RuntimeSpec;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("rsd-shim {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    std::process::exit(run());
}

fn run() -> i32 {
    let spec = match read_spec() {
        Ok(s) => s,
        Err(error) => {
            reply(&StartReply::Failed { error, setup: None });
            return 1;
        }
    };
    if let Err(e) = os::detach() {
        reply(&StartReply::Failed { error: format!("detach: {e}"), setup: None });
        return 1;
    }
    let null = match os::open_null() {
        Ok(f) => f,
        Err(e) => {
            reply(&StartReply::Failed { error: format!("open /dev/null: {e}"), setup: None });
            return 1;
        }
    };
    match shim::Shim::start(spec.clone()) {
        Ok(shim) => {
            reply(&shim.start_reply());
            // Never fails to release the launcher's stdout; only the stderr log is optional.
            if let Err(e) = os::redirect_stdio(&null, &spec.shim_log_path()) {
                eprintln!("rsd-shim: open {}: {e}", spec.shim_log_path().display());
            }
            drop(null);
            shim.run()
        }
        Err(e) => {
            let setup = match &e {
                RuntimeError::Setup(s) => Some(s.clone()),
                _ => None,
            };
            reply(&StartReply::Failed { error: e.to_string(), setup });
            1
        }
    }
}

fn read_spec() -> Result<RuntimeSpec, String> {
    let mut buf = Vec::new();
    io::stdin().read_to_end(&mut buf).map_err(|e| format!("read spec: {e}"))?;
    let spec: RuntimeSpec = serde_json::from_slice(&buf).map_err(|e| format!("parse spec: {e}"))?;
    spec.validate().map_err(|e| e.to_string())?;
    Ok(spec)
}

fn reply(r: &StartReply) {
    let mut out = io::stdout().lock();
    if let Ok(json) = serde_json::to_string(r) {
        let _ = writeln!(out, "{json}");
    }
    let _ = out.flush();
}
