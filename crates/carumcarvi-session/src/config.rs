use std::{fs, path::PathBuf};

/// Local persistence for the single last successfully connected endpoint.
/// Never stores passwords, usernames, history, or discovery data.
pub fn last_endpoint_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("CarumCarvi").join("last-endpoint.txt"))
}

pub fn load_last_endpoint() -> Option<String> {
    let path = last_endpoint_path()?;
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    Some(trimmed.to_owned())
}

pub fn save_last_endpoint(endpoint: &str) {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return;
    }
    let Some(path) = last_endpoint_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, trimmed);
}
