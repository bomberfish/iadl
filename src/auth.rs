//! Credentials for restricted items. Reuses the config written by the official
//! `ia configure` so there's nothing new to set up.

use std::path::PathBuf;

use crate::cli::Cli;

pub fn cookie(cli: &Cli) -> Option<String> {
    if cli.no_auth {
        return None;
    }
    if let Some(c) = &cli.cookie {
        return Some(c.clone());
    }
    candidates().into_iter().find_map(|p| from_ini(&p))
}

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = std::env::var_os("IA_CONFIG_FILE") {
        v.push(PathBuf::from(p));
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        v.push(PathBuf::from(x).join("internetarchive/ia.ini"));
    }
    if let Some(h) = dirs::home_dir() {
        v.push(h.join(".config/internetarchive/ia.ini"));
        v.push(h.join(".config/ia.ini"));
        v.push(h.join(".ia"));
    }
    v
}

fn from_ini(path: &PathBuf) -> Option<String> {
    let ini = ini::Ini::load_from_file(path).ok()?;
    let sec = ini.section(Some("cookies"))?;
    // values sometimes carry "; expires=...; path=/" baggage
    let get = |k: &str| {
        sec.get(k)
            .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
    };
    let user = get("logged-in-user").filter(|s| !s.is_empty())?;
    let sig = get("logged-in-sig").filter(|s| !s.is_empty())?;
    Some(format!("logged-in-user={user}; logged-in-sig={sig}"))
}
