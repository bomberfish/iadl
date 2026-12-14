//! The archive.org metadata API.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub struct Item {
    #[serde(skip)]
    pub id: String,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub d1: Option<String>,
    #[serde(default)]
    pub d2: Option<String>,
    #[serde(default)]
    pub workable_servers: Vec<String>,
    /// Copies outside the main US cluster (e.g. dnNNNNNN.ca.archive.org),
    /// each with its own directory.
    #[serde(default)]
    pub alternate_locations: AltLocations,
    #[serde(default)]
    pub files: Vec<IaFile>,
    #[serde(default)]
    pub metadata: serde_json::Map<String, Value>,
    #[serde(default, deserialize_with = "de_bool")]
    pub is_dark: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct AltLocations {
    #[serde(default)]
    pub workable: Vec<AltLocation>,
}

#[derive(Debug, Deserialize)]
pub struct AltLocation {
    pub server: String,
    pub dir: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IaFile {
    pub name: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub format: String,
    #[serde(default, deserialize_with = "de_num")]
    pub size: Option<u64>,
    #[serde(default)]
    pub md5: Option<String>,
    #[serde(default, deserialize_with = "de_num")]
    pub mtime: Option<u64>,
    #[serde(default, deserialize_with = "de_bool")]
    pub private: bool,
}

impl Item {
    pub fn title(&self) -> String {
        match self.metadata.get("title") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a
                .first()
                .and_then(Value::as_str)
                .unwrap_or(&self.id)
                .to_string(),
            _ => self.id.clone(),
        }
    }

    /// Working storage hosts: the main pair, then (unless excluded) the
    /// alternate locations the metadata API lists separately.
    pub fn servers(&self, alternates: bool) -> Vec<String> {
        let mut v: Vec<String> = if !self.workable_servers.is_empty() {
            self.workable_servers.clone()
        } else {
            self.d1.iter().chain(self.d2.iter()).cloned().collect()
        };
        if alternates {
            for a in &self.alternate_locations.workable {
                if !v.contains(&a.server) {
                    v.push(a.server.clone());
                }
            }
        }
        v
    }

    /// The item's directory on `server`; alternates keep theirs elsewhere.
    pub fn dir_for(&self, server: &str) -> &str {
        self.alternate_locations
            .workable
            .iter()
            .find(|a| a.server == server)
            .map(|a| a.dir.as_str())
            .unwrap_or_else(|| self.dir.as_deref().unwrap_or_default())
    }

    pub fn torrent_name(&self) -> String {
        format!("{}_archive.torrent", self.id)
    }

    pub fn torrent_file(&self) -> Option<&IaFile> {
        let name = self.torrent_name();
        self.files.iter().find(|f| f.name == name)
    }

    pub fn node_url(&self, server: &str, path: &str) -> String {
        let dir = self.dir_for(server);
        format!("https://{server}{dir}/{}", encode_path(path))
    }

    pub fn redirect_url(&self, path: &str) -> String {
        format!(
            "https://archive.org/download/{}/{}",
            self.id,
            encode_path(path)
        )
    }
}

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encode each segment of a path, keeping the slashes.
pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|s| utf8_percent_encode(s, SEGMENT).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

pub async fn fetch(client: &reqwest::Client, id: &str) -> Result<Item> {
    let url = format!("https://archive.org/metadata/{id}");
    let mut last_err = None;
    for attempt in 0..4u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt))).await;
        }
        let res = client
            .get(&url)
            .timeout(Duration::from_secs(45))
            .send()
            .await;
        let resp = match res.and_then(|r| r.error_for_status()) {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(anyhow::Error::from(e));
                continue;
            }
        };
        let mut item: Item = resp
            .json()
            .await
            .with_context(|| format!("bad metadata for '{id}'"))?;
        item.id = id.to_string();
        if item.is_dark {
            bail!("item '{id}' is dark (withdrawn from public access)");
        }
        if item.dir.is_none() {
            bail!("item '{id}' not found");
        }
        return Ok(item);
    }
    Err(last_err.unwrap()).with_context(|| format!("metadata request for '{id}' failed"))
}

fn de_num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

fn de_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Bool(b) => b,
        Value::String(s) => s.eq_ignore_ascii_case("true"),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn encode() {
        assert_eq!(super::encode_path("a b/c#d?.iso"), "a%20b/c%23d%3F.iso");
    }
}
