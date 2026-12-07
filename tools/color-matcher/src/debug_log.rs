use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_LOCK: Mutex<()> = Mutex::new(());
pub const LOG_PATH: &str = "calibration_debug.log";

pub fn reset_log() {
    let _g = LOG_LOCK.lock().unwrap();
    let _ = std::fs::write(LOG_PATH, "");
}

pub fn log_line(msg: &str) {
    tracing::info!("{}", msg);
    let _g = LOG_LOCK.lock().unwrap();
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(LOG_PATH) {
        let _ = writeln!(f, "[{}] {}", secs, msg);
    }
}
