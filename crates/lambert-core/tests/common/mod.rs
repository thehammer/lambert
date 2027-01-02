//! Shared test support: a scripted, recording [`LinkSources`] and small
//! builders for the host-neutral job and pull-request facts.
//!
//! Each test file compiles this module on its own, so anything one file does
//! not use would warn; hence the blanket `dead_code` allowance.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use lambert_core::pr_names::{NameKind, PrName, PrNames};
use lambert_core::sources::{
    DocPrint, JobFacts, JobState, Landed, LinkSources, PrFacts, PrNamesFact, PrStatus,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixture copies
// ---------------------------------------------------------------------------

pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A fresh temp-dir copy of `tests/fixtures/<name>/`. The fixture itself is
/// never modified.
pub fn copy_fixture(name: &str) -> TempDir {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&from, dir.path());
    dir
}

// ---------------------------------------------------------------------------
// Fact builders
// ---------------------------------------------------------------------------

/// The SHA-256 of `seed`'s bytes: equal seeds give equal fingerprints.
pub fn sha(seed: &str) -> [u8; 32] {
    Sha256::digest(seed.as_bytes()).into()
}

/// A plan fingerprint: `seed` stands for the document's bytes.
pub fn print(seed: &str, first_heading: Option<&str>, node_ids: &[&str]) -> DocPrint {
    DocPrint {
        sha256: sha(seed),
        first_heading: first_heading.map(str::to_string),
        node_ids: node_ids.iter().map(|s| s.to_string()).collect(),
    }
}

/// A queued job with nothing else known; refine it with [`JobFactsExt`].
pub fn job(id: &str) -> JobFacts {
    JobFacts {
        id: id.to_string(),
        title: format!("Job {id}"),
        state: JobState::Queued,
        created_at: None,
        started_at: None,
        finished_at: None,
        pr_url: None,
        retry_count: 0,
        escalation_count: 0,
        plan: None,
        plan_source: None,
    }
}

pub trait JobFactsExt: Sized {
    fn state(self, state: JobState) -> Self;
    fn pr_url(self, url: &str) -> Self;
    fn plan(self, plan: DocPrint) -> Self;
    fn plan_source(self, path: impl Into<PathBuf>) -> Self;
    /// A plan whose `Node:` lines name `node_ids` (and nothing else about it).
    fn names_nodes(self, node_ids: &[&str]) -> Self;
    fn created_at(self, at: DateTime<Utc>) -> Self;
    fn started_at(self, at: DateTime<Utc>) -> Self;
    fn finished_at(self, at: DateTime<Utc>) -> Self;
    fn retry_count(self, n: u32) -> Self;
    fn escalation_count(self, n: u32) -> Self;
}

impl JobFactsExt for JobFacts {
    fn state(mut self, state: JobState) -> Self {
        self.state = state;
        self
    }

    fn pr_url(mut self, url: &str) -> Self {
        self.pr_url = Some(url.to_string());
        self
    }

    fn plan(mut self, plan: DocPrint) -> Self {
        self.plan = Some(plan);
        self
    }

    fn plan_source(mut self, path: impl Into<PathBuf>) -> Self {
        self.plan_source = Some(path.into());
        self
    }

    fn names_nodes(self, node_ids: &[&str]) -> Self {
        let seed = format!("job-plan:{}", self.id);
        self.plan(print(&seed, None, node_ids))
    }

    fn created_at(mut self, at: DateTime<Utc>) -> Self {
        self.created_at = Some(at);
        self
    }

    fn started_at(mut self, at: DateTime<Utc>) -> Self {
        self.started_at = Some(at);
        self
    }

    fn finished_at(mut self, at: DateTime<Utc>) -> Self {
        self.finished_at = Some(at);
        self
    }

    fn retry_count(mut self, n: u32) -> Self {
        self.retry_count = n;
        self
    }

    fn escalation_count(mut self, n: u32) -> Self {
        self.escalation_count = n;
        self
    }
}

/// Cached facts for `url`. A merged PR landed on the default branch unless a
/// test says otherwise with [`PrFactsExt::landed`].
pub fn pr_facts(url: &str, status: PrStatus) -> PrFacts {
    PrFacts {
        landed: match status {
            PrStatus::Merged => Landed::Yes,
            _ => Landed::default(),
        },
        url: url.to_string(),
        title: Some(format!("PR {url}")),
        status,
        merged_at: None,
        updated_at: None,
    }
}

pub trait PrFactsExt: Sized {
    fn merged_at(self, at: DateTime<Utc>) -> Self;
    fn updated_at(self, at: DateTime<Utc>) -> Self;
    fn landed(self, landed: Landed) -> Self;
}

impl PrFactsExt for PrFacts {
    fn merged_at(mut self, at: DateTime<Utc>) -> Self {
        self.merged_at = Some(at);
        self
    }

    fn updated_at(mut self, at: DateTime<Utc>) -> Self {
        self.updated_at = Some(at);
        self
    }

    fn landed(mut self, landed: Landed) -> Self {
        self.landed = landed;
        self
    }
}

// ---------------------------------------------------------------------------
// Names a pull request added
// ---------------------------------------------------------------------------

/// One name added in `file`; its language follows the file's extension.
pub fn added_name(kind: NameKind, name: &str, file: &str) -> PrName {
    let language = match file.rsplit_once('.').map(|(_, ext)| ext) {
        Some("rs") => "rust",
        Some("swift") => "swift",
        Some("toml") => "toml",
        Some(ext) => ext,
        None => "other",
    };
    PrName {
        kind,
        name: name.to_string(),
        language: language.to_string(),
        file: file.to_string(),
    }
}

/// A pull request read completely: these names, and each of them that is an
/// identifier as an added word too.
pub fn pr_names(names: Vec<PrName>) -> PrNames {
    let added_words = names
        .iter()
        .map(|n| n.name.clone())
        .filter(|n| n.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .collect();
    PrNames {
        names,
        added_words,
        partial: None,
    }
}

/// A checked answer made for the commit `head`.
pub fn checked(head: &str, names: PrNames) -> PrNamesFact {
    PrNamesFact::Checked {
        head: head.to_string(),
        names,
    }
}

// ---------------------------------------------------------------------------
// FakeSources
// ---------------------------------------------------------------------------

/// A scripted [`LinkSources`] that records every call made to it.
///
/// - `jobs()` returns the scripted jobs.
/// - `doc_print(path)` answers from prints keyed by exact path; anything else
///   is "missing". It never touches the file system.
/// - `canonical_pr(raw)` maps `owner/repo#N` to
///   `https://example.test/owner/repo/pull/N` and passes `http(s)` URLs
///   through; anything else is `None` unless scripted with
///   [`FakeSources::canonical`].
/// - `pr(url)` answers from scripted facts keyed by canonical URL.
/// - `pr_names(url)` answers from [`FakeSources::with_names`]; anything else is
///   not checked.
#[derive(Default)]
pub struct FakeSources {
    jobs: Vec<JobFacts>,
    docs: HashMap<PathBuf, DocPrint>,
    canonical: HashMap<String, String>,
    prs: HashMap<String, PrFacts>,
    names: HashMap<String, PrNamesFact>,
    doc_print_calls: Mutex<Vec<PathBuf>>,
    canonical_pr_calls: Mutex<Vec<String>>,
    pr_calls: Mutex<Vec<String>>,
}

/// The canonical URL the fake gives `owner/repo#N`.
pub fn pr_url(owner_repo: &str, number: u32) -> String {
    format!("https://example.test/{owner_repo}/pull/{number}")
}

impl FakeSources {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_job(mut self, job: JobFacts) -> Self {
        self.jobs.push(job);
        self
    }

    pub fn with_doc(mut self, path: impl Into<PathBuf>, print: DocPrint) -> Self {
        self.docs.insert(path.into(), print);
        self
    }

    /// Script `raw` to canonicalise to `url`, overriding the built-in rule.
    pub fn canonical(mut self, raw: &str, url: &str) -> Self {
        self.canonical.insert(raw.to_string(), url.to_string());
        self
    }

    pub fn with_pr(mut self, facts: PrFacts) -> Self {
        self.prs.insert(facts.url.clone(), facts);
        self
    }

    /// Script what is known of the names the pull request at `url` added.
    pub fn with_names(mut self, url: &str, fact: PrNamesFact) -> Self {
        self.names.insert(url.to_string(), fact);
        self
    }

    /// Every path `doc_print` was asked about, in call order.
    pub fn doc_print_calls(&self) -> Vec<PathBuf> {
        self.doc_print_calls.lock().unwrap().clone()
    }

    /// Every raw reference `canonical_pr` was asked about, in call order.
    pub fn canonical_pr_calls(&self) -> Vec<String> {
        self.canonical_pr_calls.lock().unwrap().clone()
    }

    /// Every URL `pr` was asked about, in call order.
    pub fn pr_calls(&self) -> Vec<String> {
        self.pr_calls.lock().unwrap().clone()
    }
}

impl LinkSources for FakeSources {
    fn jobs(&self) -> &[JobFacts] {
        &self.jobs
    }

    fn doc_print(&self, path: &Path) -> Option<DocPrint> {
        self.doc_print_calls
            .lock()
            .unwrap()
            .push(path.to_path_buf());
        self.docs.get(path).cloned()
    }

    fn canonical_pr(&self, raw: &str) -> Option<String> {
        self.canonical_pr_calls
            .lock()
            .unwrap()
            .push(raw.to_string());
        if let Some(url) = self.canonical.get(raw) {
            return Some(url.clone());
        }
        if raw.starts_with("https://") || raw.starts_with("http://") {
            return Some(raw.to_string());
        }
        let (repo, number) = raw.split_once('#')?;
        let number: u32 = number.parse().ok()?;
        repo.split_once('/')?;
        Some(pr_url(repo, number))
    }

    fn pr(&self, canonical_url: &str) -> Option<PrFacts> {
        self.pr_calls
            .lock()
            .unwrap()
            .push(canonical_url.to_string());
        self.prs.get(canonical_url).cloned()
    }

    fn pr_names(&self, canonical_url: &str) -> PrNamesFact {
        self.names
            .get(canonical_url)
            .cloned()
            .unwrap_or_else(|| PrNamesFact::NotChecked {
                why: "no names are cached".to_string(),
            })
    }
}
