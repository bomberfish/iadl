//! Just enough torrent parsing to map item paths to aria2 --select-file indices.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_bencode::value::Value;

use crate::plan::local_path;

#[derive(Deserialize)]
struct Meta {
    info: Info,
}

#[derive(Deserialize)]
struct Info {
    name: String,
    #[serde(default)]
    files: Option<Vec<TFile>>,
    #[serde(default)]
    length: Option<u64>,
}

#[derive(Deserialize)]
struct TFile {
    length: u64,
    path: Vec<String>,
}

pub struct Torrent {
    /// Top-level directory aria2 creates (the identifier, for IA torrents).
    pub name: String,
    /// (path inside the item, length); aria2's file index is position + 1.
    pub files: Vec<(String, u64)>,
    pub multi: bool,
}

impl Torrent {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let m: Meta = serde_bencode::from_bytes(bytes).context("couldn't parse torrent")?;
        let (files, multi) = match m.info.files {
            Some(fs) => (
                fs.into_iter()
                    .map(|f| (f.path.join("/"), f.length))
                    .collect(),
                true,
            ),
            None => (
                vec![(m.info.name.clone(), m.info.length.unwrap_or(0))],
                false,
            ),
        };
        Ok(Self {
            name: m.info.name,
            files,
            multi,
        })
    }

    /// 1-based index of a file, but only if its length agrees with the
    /// metadata; a stale torrent would fail piece checks for changed files.
    pub fn index_of(&self, path: &str, size: Option<u64>) -> Option<usize> {
        let i = self.files.iter().position(|(p, _)| p == path)?;
        match size {
            Some(s) if s != self.files[i].1 => None,
            _ => Some(i + 1),
        }
    }

    /// Where aria2 puts file `idx` relative to the download dir, by default.
    pub fn default_out(&self, idx: usize) -> String {
        local_path(&if self.multi {
            format!("{}/{}", self.name, self.files[idx - 1].0)
        } else {
            self.name.clone()
        })
    }
}

/// Replace the torrent's web seeds (BEP 19 url-list). IA bakes in storage
/// hosts at creation time and those go stale; aria2 then sits on a dead seed.
/// The info-hash covers only the info dict, so this is safe as long as that
/// dict re-encodes byte-for-byte, which is checked; on any doubt, None.
pub fn with_web_seeds(bytes: &[u8], seeds: &[String]) -> Option<Vec<u8>> {
    let Value::Dict(mut top) = serde_bencode::from_bytes::<Value>(bytes).ok()? else {
        return None;
    };
    let info = serde_bencode::to_bytes(top.get(b"info".as_slice())?).ok()?;
    if !bytes.windows(info.len()).any(|w| w == info.as_slice()) {
        return None;
    }
    top.insert(
        b"url-list".to_vec(),
        Value::List(
            seeds
                .iter()
                .map(|s| Value::Bytes(s.as_bytes().to_vec()))
                .collect(),
        ),
    );
    serde_bencode::to_bytes(&Value::Dict(top)).ok()
}
