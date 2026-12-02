//! Music knowledge read from the *installed* Sonic Pi: synths, FX, samples, scales, chords,
//! language docs and bundled examples. Never hand-maintained, so it matches the user's version.
//!
//! Metadata is extracted by running `extract.rb` with Sonic Pi's own bundled Ruby (offline:
//! it loads Sonic Pi's library files the way Sonic Pi's doc generator does, and never contacts
//! the running app). The result is cached in memory per installation version.

pub mod check;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};

const EXTRACT_RB: &str = include_str!("extract.rb");
/// The real catalog is ~0.8 MB; refuse anything absurd.
const MAX_CATALOG_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    pub default: serde_json::Value,
    #[serde(default)]
    pub doc: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    pub min: Option<serde_json::Value>,
    pub max: Option<serde_json::Value>,
    #[serde(default)]
    pub slidable: bool,
    #[serde(default)]
    pub modulatable: bool,
    #[serde(default)]
    pub bpm_scale: bool,
}

/// A synth or an effect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sound {
    pub name: String,
    #[serde(default)]
    pub doc: String,
    #[serde(default)]
    pub introduced: String,
    #[serde(default)]
    pub params: Vec<Param>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleGroup {
    pub name: String,
    #[serde(default)]
    pub desc: String,
    pub samples: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FnDoc {
    pub name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub doc: String,
    #[serde(default)]
    pub introduced: String,
    #[serde(default)]
    pub accepts_block: bool,
    #[serde(default)]
    pub args: Vec<Vec<String>>,
    #[serde(default)]
    pub opts: BTreeMap<String, String>,
    #[serde(default)]
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub sonic_pi_version: String,
    #[serde(default)]
    pub ruby_version: String,
    pub synths: Vec<Sound>,
    pub fx: Vec<Sound>,
    pub sample_groups: Vec<SampleGroup>,
    pub scales: BTreeMap<String, Vec<f64>>,
    pub chords: BTreeMap<String, Vec<f64>>,
    #[serde(default)]
    pub functions: Vec<FnDoc>,
    /// Built-in function names Sonic Pi's preparser forbids as variable names.
    #[serde(default)]
    pub vec_fns: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// One-line summary: the first sentence of a doc string.
pub fn summary(doc: &str) -> String {
    let first = doc.split(". ").next().unwrap_or(doc).trim();
    let s: String = first.chars().take(200).collect();
    s.trim_end_matches('.').to_string()
}

/// Accept `:tb303`, `"tb303"`, ` TB303 `.
pub fn normalize(name: &str) -> String {
    name.trim()
        .trim_start_matches(':')
        .trim_matches('"')
        .to_lowercase()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Up to 5 closest names: substring matches first, then small edit distances.
pub fn suggest<'a>(query: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let q = normalize(query);
    // Sonic Pi names are short; a long query is not a typo of one, and edit distance on it is
    // expensive (agents can send arbitrarily long strings).
    if q.chars().count() > MAX_NAME_CHARS {
        return Vec::new();
    }
    let mut scored: Vec<(usize, &str)> = names
        .into_iter()
        .filter_map(|n| {
            if n.contains(q.as_str()) || q.contains(n) {
                Some((0, n))
            } else {
                if q.len().abs_diff(n.len()) > (q.len() / 3).max(2) {
                    return None; // cannot be within the edit-distance limit
                }
                let d = edit_distance(&q, n);
                (d <= (q.len() / 3).max(2)).then_some((d, n))
            }
        })
        .collect();
    scored.sort();
    scored
        .into_iter()
        .take(5)
        .map(|(_, n)| n.to_string())
        .collect()
}

/// Longest name we look up or echo back.
pub const MAX_NAME_CHARS: usize = 64;

pub fn clip(name: &str) -> String {
    if name.chars().count() <= MAX_NAME_CHARS {
        name.to_string()
    } else {
        format!("{}…", name.chars().take(MAX_NAME_CHARS).collect::<String>())
    }
}

fn not_found(kind: &str, name: &str, suggestions: Vec<String>, list_tool: &str) -> Error {
    let name = clip(name);
    let hint = if suggestions.is_empty() {
        format!("call {list_tool} to see what this Sonic Pi version provides")
    } else {
        format!(
            "did you mean: {}? ({list_tool} lists all)",
            suggestions.join(", ")
        )
    };
    Error::new(
        ErrorCode::NotFound,
        format!("no {kind} named `{name}` in this Sonic Pi installation"),
    )
    .with_hint(hint)
}

impl Catalog {
    pub fn synth(&self, name: &str) -> Result<&Sound> {
        let n = normalize(name);
        self.synths.iter().find(|s| s.name == n).ok_or_else(|| {
            not_found(
                "synth",
                &n,
                suggest(&n, self.synths.iter().map(|s| s.name.as_str())),
                "list_catalog kind=synths",
            )
        })
    }

    pub fn effect(&self, name: &str) -> Result<&Sound> {
        let n = normalize(name);
        let n = n.strip_prefix("fx_").unwrap_or(&n).to_string();
        self.fx.iter().find(|s| s.name == n).ok_or_else(|| {
            not_found(
                "effect",
                &n,
                suggest(&n, self.fx.iter().map(|s| s.name.as_str())),
                "list_catalog kind=effects",
            )
        })
    }

    pub fn function(&self, name: &str) -> Option<&FnDoc> {
        let n = normalize(name);
        self.functions.iter().find(|f| f.name == n)
    }

    pub fn has_sample(&self, name: &str) -> bool {
        self.sample_groups
            .iter()
            .any(|g| g.samples.iter().any(|s| s == name))
    }

    pub fn all_sample_names(&self) -> impl Iterator<Item = &str> {
        self.sample_groups
            .iter()
            .flat_map(|g| g.samples.iter().map(String::as_str))
    }

    /// Every name an agent might look up, for "did you mean" across kinds.
    pub fn all_names(&self) -> impl Iterator<Item = &str> {
        self.functions
            .iter()
            .map(|f| f.name.as_str())
            .chain(self.synths.iter().map(|s| s.name.as_str()))
            .chain(self.fx.iter().map(|s| s.name.as_str()))
            .chain(self.all_sample_names())
    }
}

// ---------------------------------------------------------------------------------------------
// Bundled examples (plain files in the installation, no Ruby needed)

#[derive(Debug, Clone, Serialize)]
pub struct ExampleInfo {
    /// `<category>/<name>`, e.g. `magician/acid`.
    pub id: String,
    pub category: String,
    /// First comment line of the file, if any.
    pub title: String,
}

pub fn examples_dir(resources_root: &Path) -> PathBuf {
    resources_root.join("etc/examples")
}

pub fn list_examples(dir: &Path) -> std::io::Result<Vec<ExampleInfo>> {
    let mut out = Vec::new();
    for cat in std::fs::read_dir(dir)? {
        let cat = cat?;
        if !cat.file_type()?.is_dir() {
            continue;
        }
        let category = cat.file_name().to_string_lossy().into_owned();
        for f in std::fs::read_dir(cat.path())? {
            let path = f?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rb") {
                continue;
            }
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = crate::sonic_pi::logs::read_range(&path, 0, 4096).unwrap_or_default();
            let title = text
                .lines()
                .find_map(|l| l.trim().strip_prefix('#').map(|c| c.trim().to_string()))
                .unwrap_or_default();
            out.push(ExampleInfo {
                id: format!("{category}/{stem}"),
                category: category.clone(),
                title,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Read one example by id. Ids are validated against the listing, so no path traversal.
pub fn read_example(dir: &Path, id: &str) -> Result<String> {
    let list = list_examples(dir).map_err(|e| {
        Error::new(
            ErrorCode::KnowledgeUnavailable,
            format!("cannot read examples: {e}"),
        )
    })?;
    let id = id.trim().trim_end_matches(".rb");
    let found = list
        .iter()
        .find(|e| e.id == id || e.id.rsplit('/').next() == Some(id));
    let Some(found) = found else {
        let s = suggest(id, list.iter().map(|e| e.id.as_str()));
        return Err(not_found("example", id, s, "get_examples"));
    };
    let path = dir.join(format!("{}.rb", found.id));
    crate::sonic_pi::logs::read_range(&path, 0, 256 * 1024).map_err(|e| {
        Error::new(
            ErrorCode::KnowledgeUnavailable,
            format!("cannot read {}: {e}", path.display()),
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Loading and caching

pub struct Knowledge {
    cfg: Config,
    /// (installation version, catalog)
    cache: tokio::sync::Mutex<Option<(String, Arc<Catalog>)>>,
    /// A recent extraction failure (version, when, error): every name check depends on the catalog,
    /// so without this each call would wait up to the Ruby timeout again.
    failed: std::sync::Mutex<Option<(String, std::time::Instant, Error)>>,
}

/// How long an extraction failure is remembered before trying again.
const RETRY_FAILED_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

impl Knowledge {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            cache: tokio::sync::Mutex::new(None),
            failed: std::sync::Mutex::new(None),
        }
    }

    fn unavailable(msg: impl Into<String>) -> Error {
        Error::new(ErrorCode::KnowledgeUnavailable, msg).with_hint(
            "Sonic Pi must be installed (it does not need to be running). If it is installed somewhere \
             unusual, start the server with --sonic-pi-app <path>.",
        )
    }

    /// Resources root of the installation, for examples.
    pub fn resources_root(&self) -> Result<PathBuf> {
        self.cfg
            .installation()
            .map(|(root, _)| root)
            .ok_or_else(|| Self::unavailable("no Sonic Pi installation found"))
    }

    pub async fn catalog(&self) -> Result<Arc<Catalog>> {
        let (root, ruby) = self
            .cfg
            .installation()
            .ok_or_else(|| Self::unavailable("no Sonic Pi installation found"))?;
        let version = std::fs::read_to_string(root.join("VERSION"))
            .map(|v| v.trim().to_string())
            .unwrap_or_default();

        let mut cache = self.cache.lock().await;
        if let Some((v, c)) = cache.as_ref() {
            if *v == version {
                return Ok(c.clone());
            }
        }
        if let Some((v, at, e)) = self
            .failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            if *v == version && at.elapsed() < RETRY_FAILED_AFTER {
                return Err(e.clone());
            }
        }
        let mut catalog = match extract(&ruby, &root.join("app/server/ruby")).await {
            Ok(c) => c,
            Err(e) => {
                *self.failed.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some((version, std::time::Instant::now(), e.clone()));
                return Err(e);
            }
        };
        catalog.sonic_pi_version = if version.is_empty() {
            "unknown".into()
        } else {
            version.clone()
        };
        for w in &catalog.warnings {
            tracing::warn!("knowledge extraction: {w}");
        }
        let catalog = Arc::new(catalog);
        *cache = Some((version, catalog.clone()));
        Ok(catalog)
    }
}

async fn extract(ruby: &Path, server_ruby_dir: &Path) -> Result<Catalog> {
    let child = tokio::process::Command::new(ruby)
        .arg("--disable=gems")
        .arg("-e")
        .arg(EXTRACT_RB)
        .arg(server_ruby_dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Knowledge::unavailable(format!("cannot start {}: {e}", ruby.display())))?;
    let out = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| Knowledge::unavailable("reading Sonic Pi metadata timed out"))?
        .map_err(|e| Knowledge::unavailable(e.to_string()))?;
    if !out.status.success() {
        let err: String = String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(800)
            .collect();
        return Err(Knowledge::unavailable(format!(
            "metadata extraction failed: {err}"
        )));
    }
    if out.stdout.len() > MAX_CATALOG_BYTES {
        return Err(Knowledge::unavailable("metadata output too large"));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| {
        Knowledge::unavailable(format!(
            "unexpected metadata format (Sonic Pi version change?): {e}"
        ))
    })
}

#[cfg(test)]
pub(crate) fn fixture() -> Catalog {
    let text = include_str!("../../tests/fixtures/catalog.json");
    let mut c: Catalog = serde_json::from_str(text).unwrap();
    c.sonic_pi_version = "5.0.0".into();
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_matches_real_extraction_shape() {
        let c = fixture();
        assert!(
            c.synth("tb303")
                .unwrap()
                .params
                .iter()
                .any(|p| p.name == "cutoff" && p.slidable)
        );
        assert_eq!(c.effect(":fx_reverb").unwrap().name, "reverb");
        assert!(c.function("live_loop").unwrap().examples.len() > 1);
        assert!(c.has_sample("loop_amen"));
        assert!(c.vec_fns.contains(&"scale".to_string()));
    }

    #[test]
    fn unknown_names_get_suggestions() {
        let c = fixture();
        let e = c.synth("tb-303").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert!(e.hint.unwrap().contains("tb303"));
        assert!(
            c.effect("reverbb")
                .unwrap_err()
                .hint
                .unwrap()
                .contains("reverb")
        );
        assert_eq!(suggest("zzzzzz", ["reverb"]), Vec::<String>::new());
    }

    #[test]
    fn summary_is_first_sentence() {
        assert_eq!(summary("Dark and swirly. More text."), "Dark and swirly");
    }

    #[test]
    fn examples_listing_and_safe_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("magician")).unwrap();
        std::fs::write(
            dir.path().join("magician/acid.rb"),
            "# Acid Walk\nuse_bpm 120\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("secret.txt"), "nope").unwrap();
        let l = list_examples(dir.path()).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(
            (l[0].id.as_str(), l[0].title.as_str()),
            ("magician/acid", "Acid Walk")
        );
        assert!(
            read_example(dir.path(), "acid")
                .unwrap()
                .contains("use_bpm")
        );
        assert_eq!(
            read_example(dir.path(), "../secret.txt").unwrap_err().code,
            ErrorCode::NotFound
        );
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::*;

    #[test]
    fn huge_queries_are_cheap_and_not_echoed() {
        let names: Vec<String> = (0..700).map(|i| format!("synth_name_{i}")).collect();
        let big = "x".repeat(1_000_000);
        let t = std::time::Instant::now();
        assert!(suggest(&big, names.iter().map(String::as_str)).is_empty());
        assert!(t.elapsed() < std::time::Duration::from_millis(200));
        let e = not_found("synth", &big, vec![], "list_catalog");
        assert!(e.message.len() < 200);
        assert_eq!(
            suggest("synth_name_1", names.iter().map(String::as_str))[0],
            "synth_name_1"
        );
    }
}
