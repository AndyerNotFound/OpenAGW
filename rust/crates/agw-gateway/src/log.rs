//! Logging in the Node gateway's shape: `[HH:MM:SS] message` on stderr.
//!
//! The timestamp is UTC, matching `util.js: ts()` (`toISOString().slice(11, 19)`). The
//! buffered file sink and rotation live in `logfile.js` and are not ported yet; when they are,
//! they slot in behind these two functions.

use std::time::{SystemTime, UNIX_EPOCH};

fn hms() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) % 86_400;
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

pub fn info(msg: &str) {
    eprintln!("[{}] {}", hms(), msg);
}

pub fn err(msg: &str) {
    eprintln!("[{}] {}", hms(), msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_is_utc_hms() {
        let s = hms();
        assert_eq!(s.len(), 8);
        assert_eq!(s.as_bytes()[2], b':');
    }
}
