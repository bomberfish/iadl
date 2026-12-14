//! Turning command-line targets into (identifier, optional path) pairs.

use anyhow::{Context, Result, bail};
use percent_encoding::percent_decode_str;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    /// File (or directory) path inside the item, unencoded. None means the whole item.
    pub path: Option<String>,
}

pub fn parse(raw: &str) -> Result<Target> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty target");
    }
    let looks_like_url = s.contains("://")
        || s.starts_with("archive.org/")
        || s.starts_with("www.archive.org/")
        || s.split('/')
            .next()
            .is_some_and(|h| h.ends_with(".archive.org"));
    if looks_like_url {
        let with_scheme = if s.contains("://") {
            s.to_string()
        } else {
            format!("https://{s}")
        };
        let url = Url::parse(&with_scheme).with_context(|| format!("bad URL: {s}"))?;
        return parse_url(&url).with_context(|| format!("can't make sense of {s}"));
    }

    let (id, path) = match s.split_once('/') {
        Some((id, rest)) => (
            id,
            Some(rest.trim_matches('/').to_string()).filter(|p| !p.is_empty()),
        ),
        None => (s, None),
    };
    check_id(id)?;
    Ok(Target {
        id: id.to_string(),
        path,
    })
}

fn parse_url(url: &Url) -> Result<Target> {
    let host = url.host_str().unwrap_or_default();
    if !(host == "archive.org" || host.ends_with(".archive.org")) {
        bail!("not an archive.org URL");
    }
    let segs: Vec<String> = url
        .path_segments()
        .map(|it| {
            it.filter(|s| !s.is_empty())
                .map(|s| percent_decode_str(s).decode_utf8_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();

    // archive.org/{download,details,metadata}/ID/...
    // ia800000.us.archive.org/12/items/ID/...  (direct node links)
    let (kind, at) = match segs
        .iter()
        .position(|s| matches!(s.as_str(), "download" | "details" | "metadata" | "items"))
    {
        Some(i) => (segs[i].as_str(), i),
        None => bail!("expected a /download/, /details/ or /items/ path"),
    };
    let Some(id) = segs.get(at + 1) else {
        bail!("no identifier in URL")
    };
    check_id(id)?;
    let rest = segs[at + 2..].join("/");
    let path = match kind {
        "details" | "metadata" => None,
        _ => Some(rest).filter(|p| !p.is_empty()),
    };
    Ok(Target {
        id: id.clone(),
        path,
    })
}

fn check_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        bail!("'{id}' is not a valid archive.org identifier");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, path: Option<&str>) -> Target {
        Target {
            id: id.into(),
            path: path.map(Into::into),
        }
    }

    #[test]
    fn forms() {
        assert_eq!(parse("foo").unwrap(), t("foo", None));
        assert_eq!(parse("foo/a b.iso").unwrap(), t("foo", Some("a b.iso")));
        assert_eq!(
            parse("https://archive.org/details/foo").unwrap(),
            t("foo", None)
        );
        assert_eq!(
            parse("https://archive.org/details/foo/bar.mp3").unwrap(),
            t("foo", None)
        );
        assert_eq!(parse("archive.org/download/foo/").unwrap(), t("foo", None));
        assert_eq!(
            parse("https://archive.org/download/foo/dir/a%20b.iso?x=1").unwrap(),
            t("foo", Some("dir/a b.iso"))
        );
        assert_eq!(
            parse("https://ia800300.us.archive.org/12/items/foo/x.zip").unwrap(),
            t("foo", Some("x.zip"))
        );
        assert!(parse("https://example.com/download/foo").is_err());
        assert!(parse("bad id!").is_err());
    }
}
