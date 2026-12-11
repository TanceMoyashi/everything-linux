//! Default file locations (socket, snapshot), XDG-flavoured.

use std::path::PathBuf;

fn data_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("tutto");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("tutto")
}

pub fn default_socket() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        if !x.is_empty() {
            return PathBuf::from(x).join("tutto.sock");
        }
    }
    data_dir().join("daemon.sock")
}

pub fn default_snapshot() -> PathBuf {
    data_dir().join("index.bin")
}

pub fn default_journal() -> PathBuf {
    data_dir().join("journal.jsonl")
}

pub fn default_root() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
}
