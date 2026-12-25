//! A download plan: what aria2 should fetch, with which per-download options.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Map, Value, json};

pub struct Job {
    /// Human-facing name (path inside the item, or "<id> (torrent, N files)").
    pub label: String,
    pub kind: Kind,
    pub size: Option<u64>,
    /// Per-download aria2 options; keys may repeat (header, index-out).
    pub opts: Vec<(String, String)>,
}

pub enum Kind {
    Http {
        uris: Vec<String>,
    },
    Torrent {
        url: String,
        bytes: Vec<u8>,
        files: usize,
        /// Unselected files aria2 will create as placeholders, that didn't
        /// exist before; removed once the torrent completes.
        cleanup: Vec<std::path::PathBuf>,
    },
}

impl Job {
    pub fn is_torrent(&self) -> bool {
        matches!(self.kind, Kind::Torrent { .. })
    }

    /// Options as an aria2 RPC options struct.
    pub fn rpc_options(&self) -> Map<String, Value> {
        const MULTI: &[&str] = &["header", "index-out"];
        let mut m = Map::new();
        for (k, v) in &self.opts {
            if MULTI.contains(&k.as_str()) {
                m.entry(k.clone())
                    .or_insert_with(|| Value::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(Value::String(v.clone()));
            } else {
                m.insert(k.clone(), Value::String(v.clone()));
            }
        }
        m
    }

    pub fn to_json(&self) -> Value {
        let (kind, uris, files) = match &self.kind {
            Kind::Http { uris } => ("http", uris.clone(), 1),
            Kind::Torrent { url, files, .. } => ("torrent", vec![url.clone()], *files),
        };
        let opts: Map<String, Value> = self
            .rpc_options()
            .into_iter()
            .filter(|(k, _)| k != "header") // don't leak cookies into logs
            .collect();
        json!({ "label": self.label, "kind": kind, "uris": uris, "size": self.size, "files": files, "options": opts })
    }
}

/// Render jobs as an aria2 input file (`aria2c -i`). `torrent_path` maps a job
/// index to a local .torrent; without one the torrent's URL is used and aria2
/// follows it.
pub fn input_file(jobs: &[Job], torrent_path: impl Fn(usize) -> Option<String>) -> String {
    let mut s = String::new();
    if jobs
        .iter()
        .enumerate()
        .any(|(i, j)| j.is_torrent() && torrent_path(i).is_none())
    {
        s.push_str("# IA torrents can list stale web seeds; ia swaps in live nodes when it runs aria2c itself\n");
    }
    for (i, job) in jobs.iter().enumerate() {
        match &job.kind {
            Kind::Http { uris } => s.push_str(&uris.join("\t")),
            Kind::Torrent { url, .. } => {
                s.push_str(&torrent_path(i).unwrap_or_else(|| url.clone()))
            }
        }
        s.push('\n');
        for (k, v) in &job.opts {
            let _ = writeln!(s, " {k}={v}");
        }
    }
    s
}

pub fn dir_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// An item path as it's stored on disk. Windows doesn't allow some characters
/// that archive.org does, so they're %-encoded there.
pub fn local_path(name: &str) -> String {
    if cfg!(windows) {
        escape_windows(name)
    } else {
        name.to_string()
    }
}

/// The same encoding aria2 uses for torrent paths on Windows, so a file has
/// one name however it's downloaded. '/' stays, as the separator.
fn escape_windows(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_control() || "\"*:<>?\\|".contains(c) {
            let _ = write!(s, "%{:02X}", c as u32);
        } else {
            s.push(c);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names() {
        assert_eq!(escape_windows("disc 1/a: b?.flac"), "disc 1/a%3A b%3F.flac");
        assert_eq!(escape_windows("..\\x\t|é"), "..%5Cx%09%7Cé");
    }
}
