//! Default file locations (socket, snapshot), XDG-flavoured.

use std::path::PathBuf;

fn data_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("everything-linux");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("everything-linux")
}

pub fn default_socket() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        if !x.is_empty() {
            return PathBuf::from(x).join("everything-linux.sock");
        }
    }
    data_dir().join("daemon.sock")
}

pub fn default_snapshot() -> PathBuf {
    data_dir().join("index.bin")
}

pub fn default_root() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
}
