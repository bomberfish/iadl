//! Non-interactive file selection from --glob / --exclude / --format / --source.

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::cli::{Cli, Source};
use crate::meta::IaFile;

pub struct Filters {
    globs: Option<GlobSet>,
    excludes: Option<GlobSet>,
    formats: Vec<String>,
    sources: Vec<Source>,
}

impl Filters {
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        Ok(Self {
            globs: build(&cli.globs)?,
            excludes: build(&cli.excludes)?,
            formats: cli.formats.iter().map(|f| f.to_lowercase()).collect(),
            sources: cli.sources.clone(),
        })
    }

    pub fn matches(&self, f: &IaFile) -> bool {
        self.globs.as_ref().is_none_or(|g| g.is_match(&f.name))
            && !self.excludes.as_ref().is_some_and(|g| g.is_match(&f.name))
            && (self.formats.is_empty() || {
                let fmt = f.format.to_lowercase();
                self.formats.iter().any(|want| fmt.contains(want.as_str()))
            })
            && (self.sources.is_empty() || self.sources.iter().any(|s| s.as_str() == f.source))
    }
}

fn build(pats: &[String]) -> Result<Option<GlobSet>> {
    if pats.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in pats {
        b.add(
            GlobBuilder::new(p)
                .case_insensitive(true)
                .build()
                .with_context(|| format!("bad glob '{p}'"))?,
        );
    }
    Ok(Some(b.build()?))
}
