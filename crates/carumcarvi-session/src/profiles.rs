//! Lightweight local persistence for saved connection profiles (MiniVNC-style).
//! Passwords are NEVER saved to disk. Zero extra dependencies (simple TSV format).

use std::{fs, path::PathBuf};

use crate::{endpoint::DEFAULT_PORT, session::SessionMode};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionProfile {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub note: String,
    pub mode: SessionMode,
    pub view_only: bool,
}

impl ConnectionProfile {
    pub fn endpoint_string(&self) -> String {
        if self.port == DEFAULT_PORT {
            self.host.clone()
        } else if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.host
        } else {
            &self.name
        }
    }
}

fn profiles_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("CarumCarvi").join("connections.tsv"))
}

fn sanitize(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ").trim().to_owned()
}

pub fn load_profiles() -> Vec<ConnectionProfile> {
    let Some(path) = profiles_path() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let host = cols[1].trim();
        if host.is_empty() {
            continue;
        }
        let port = cols[2].trim().parse::<u16>().unwrap_or(DEFAULT_PORT);
        let mode = match cols[5].trim() {
            "hps" => SessionMode::HighPerformance,
            _ => SessionMode::Standard,
        };
        let view_only = cols[6].trim() == "1";
        out.push(ConnectionProfile {
            name: cols[0].trim().to_owned(),
            host: host.to_owned(),
            port: if port == 0 { DEFAULT_PORT } else { port },
            username: cols[3].trim().to_owned(),
            note: cols[4].trim().to_owned(),
            mode,
            view_only,
        });
    }
    out
}

pub fn save_profiles(profiles: &[ConnectionProfile]) {
    let Some(path) = profiles_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut buf = String::from("# CarumCarvi saved connections (no passwords stored)\n");
    for p in profiles {
        let mode = match p.mode {
            SessionMode::Standard => "standard",
            SessionMode::HighPerformance => "hps",
        };
        let vo = if p.view_only { "1" } else { "0" };
        buf.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            sanitize(&p.name),
            sanitize(&p.host),
            p.port,
            sanitize(&p.username),
            sanitize(&p.note),
            mode,
            vo,
        ));
    }
    let _ = fs::write(path, buf);
}
