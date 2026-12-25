//! The inference rules: what a PRD with no front matter most likely says.
//!
//! Every value comes with an evidence string and a [`Strength`]. Inference
//! reads only the file's own text, the plan folders and the job and PR facts
//! the host passes through [`LinkSources`]; it never touches the network.
//!
//! The status rules are a table ([`STATUS_RULES`]): the first rule that
//! matches wins, so the order of the table is the order of the PRD's
//! "Inference" table.

use std::fs;
use std::path::Path;

use chrono::NaiveDate;

use crate::schema::Status;
use crate::sources::{JobFacts, JobState, LinkSources, PrStatus};

/// The plan folders, relative to the lambert root.
const PLAN_DIRS: [&str; 2] = ["docs/plans", ".claude/plans"];
/// Header lines, at most, read from a file.
const HEADER_MAX: usize = 40;

/// How sure a rule is of its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strength {
    /// The file says so in as many words.
    Explicit,
    /// A guess from circumstances; the operator should look.
    Weak,
}

/// A value with the reason for it and how sure the rule is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inferred<T> {
    pub value: T,
    pub evidence: String,
    pub strength: Strength,
}

fn inferred<T>(value: T, strength: Strength, evidence: impl Into<String>) -> Inferred<T> {
    Inferred {
        value,
        evidence: evidence.into(),
        strength,
    }
}

// ---------------------------------------------------------------------------
// The file: header lines, title, Status line, dates
// ---------------------------------------------------------------------------

/// A PRD's text, with the part of it that inference reads for identity.
pub struct PrdText {
    lines: Vec<String>,
    /// The header lines: `lines[header.0..header.1]`.
    header: (usize, usize),
}

impl PrdText {
    pub fn new(text: &str) -> Self {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let header = header_range(&lines);
        PrdText { lines, header }
    }

    fn header(&self) -> &[String] {
        &self.lines[self.header.0..self.header.1]
    }

    /// The first `# ` heading without a leading `PRD:`; the id when there is
    /// no heading.
    pub fn title(&self, id: &str) -> Inferred<String> {
        let heading = self
            .lines
            .iter()
            .find_map(|l| l.strip_prefix("# "))
            .map(strip_prd_prefix)
            .filter(|t| !t.is_empty());
        match heading {
            Some(t) => inferred(
                t.to_string(),
                Strength::Explicit,
                "first `# ` heading, without a leading `PRD:`",
            ),
            None => inferred(
                id.to_string(),
                Strength::Weak,
                "no `# ` heading in the file; used the file id as the title",
            ),
        }
    }

    /// The earliest and latest `YYYY-MM-DD` in the header lines, or the
    /// `fallback` (the file's mtime as a Chicago date) when there is none.
    pub fn dates(&self, fallback: NaiveDate) -> (Inferred<NaiveDate>, Inferred<NaiveDate>) {
        let found: Vec<NaiveDate> = self.header().iter().flat_map(|l| dates_in(l)).collect();
        match (found.iter().min(), found.iter().max()) {
            (Some(&first), Some(&last)) => (
                inferred(
                    first,
                    Strength::Explicit,
                    format!("earliest of {} date(s) in the header lines", found.len()),
                ),
                inferred(
                    last,
                    Strength::Explicit,
                    format!("latest of {} date(s) in the header lines", found.len()),
                ),
            ),
            _ => {
                let why = "no date in the header lines; used the file's mtime as a Chicago date";
                (
                    inferred(fallback, Strength::Weak, why),
                    inferred(fallback, Strength::Weak, why),
                )
            }
        }
    }

    /// The Status line: the first header line matching
    /// `(?i)^\*\*status:\*\*\s*(.*)`, with `**` stripped, and its index in
    /// the file.
    fn status_line(&self) -> Option<(usize, String)> {
        const KEY: &str = "**status:**";
        let (from, to) = self.header;
        (from..to).find_map(|i| {
            let line = &self.lines[i];
            let head = line.get(..KEY.len())?;
            head.eq_ignore_ascii_case(KEY).then(|| {
                let rest = line[KEY.len()..].trim_start().replace("**", "");
                (i, rest.trim().to_string())
            })
        })
    }

    /// The heading of the first section whose title reads as a list of open
    /// decisions or questions.
    fn open_decisions_heading(&self) -> Option<String> {
        self.lines.iter().find_map(|l| {
            let text = heading_text(l)?;
            let lower = text.to_lowercase();
            (lower.contains("open") && (lower.contains("decision") || lower.contains("question")))
                .then(|| text.to_string())
        })
    }

    /// Whether the file settles its decisions: a settled phrase anywhere, or
    /// a `Decided` / `Operator decisions` heading after the Status line.
    fn decisions_settled(&self, status_idx: usize) -> bool {
        const SETTLED: [&str; 6] = [
            "decisions settled",
            "decided by the operator",
            "decisions confirmed",
            "all operator decisions taken",
            "ready for archie",
            "ready-for-archie",
        ];
        let whole = self.lines.join("\n").to_lowercase();
        if SETTLED.iter().any(|p| contains_unnegated(&whole, p)) {
            return true;
        }
        self.lines[status_idx + 1..].iter().any(|l| {
            heading_text(l).is_some_and(|t| {
                let t = t.to_lowercase();
                t.starts_with("decided") || t.starts_with("operator decisions")
            })
        })
    }
}

/// From the first `# ` line to the first line that is `---` or starts with
/// `## `, at most [`HEADER_MAX`] lines. With no `# ` line, the first
/// [`HEADER_MAX`] lines.
fn header_range(lines: &[String]) -> (usize, usize) {
    match lines.iter().position(|l| l.starts_with("# ")) {
        Some(start) => {
            let stop = lines[start + 1..]
                .iter()
                .position(|l| l == "---" || l.starts_with("## "))
                .map_or(lines.len(), |p| start + 1 + p);
            (start, stop.min(start + HEADER_MAX))
        }
        None => (0, lines.len().min(HEADER_MAX)),
    }
}

fn strip_prd_prefix(heading: &str) -> &str {
    let h = heading.trim();
    match h.get(..4) {
        Some(head) if head.eq_ignore_ascii_case("prd:") => h[4..].trim(),
        _ => h,
    }
}

/// The text of a `##`-or-deeper heading line.
fn heading_text(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("##")?;
    Some(rest.trim_start_matches('#').trim())
}

/// Every valid `YYYY-MM-DD` in `line` that is not part of a longer digit run.
fn dates_in(line: &str) -> Vec<NaiveDate> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    for i in 0..bytes.len().saturating_sub(9) {
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
        let after_ok = bytes.get(i + 10).is_none_or(|b| !b.is_ascii_digit());
        if !(before_ok && after_ok) {
            continue;
        }
        if let Some(date) = line
            .get(i..i + 10)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        {
            out.push(date);
        }
    }
    out
}

/// Whether `hay` holds `phrase` somewhere not preceded by `not `. Both lower
/// case. Keeps "not ready for archie" from reading as "ready for archie".
fn contains_unnegated(hay: &str, phrase: &str) -> bool {
    hay.match_indices(phrase)
        .any(|(i, _)| !hay[..i].ends_with("not "))
}

// ---------------------------------------------------------------------------
// Plan docs
// ---------------------------------------------------------------------------

/// A file in a plan folder, with its header text.
pub struct Plan {
    /// Repo-relative, `/`-separated.
    pub rel: String,
    pub name: String,
    header: String,
}

/// Every `*.md` directly in the plan folders under `root`, in path order.
pub fn read_plans(root: &Path) -> Vec<Plan> {
    let mut plans = Vec::new();
    for dir in PLAN_DIRS {
        let Ok(entries) = fs::read_dir(root.join(dir)) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|e| e.metadata().is_ok_and(|m| m.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".md") && !n.starts_with('.'))
            .collect();
        names.sort();
        for name in names {
            let Ok(bytes) = fs::read(root.join(dir).join(&name)) else {
                continue;
            };
            let text = PrdText::new(&String::from_utf8_lossy(&bytes));
            plans.push(Plan {
                rel: format!("{dir}/{name}"),
                header: text.header().join("\n"),
                name,
            });
        }
    }
    plans
}

/// The plans that belong to one PRD, with the reason.
pub struct PlanDocs {
    /// Repo-relative, sorted.
    pub paths: Vec<String>,
    pub evidence: String,
}

/// The plans whose header names `prds/<id>.md`, plus one hop: plans whose
/// header names one of those by file name.
pub fn select_plans(id: &str, plans: &[Plan]) -> PlanDocs {
    let needle = format!("prds/{id}.md");
    let direct: Vec<&Plan> = plans
        .iter()
        .filter(|p| p.header.contains(&needle))
        .collect();
    let hopped: Vec<&Plan> = plans
        .iter()
        .filter(|p| !direct.iter().any(|d| d.rel == p.rel))
        .filter(|p| direct.iter().any(|d| names_file(&p.header, &d.name)))
        .collect();

    let mut paths: Vec<String> = direct
        .iter()
        .chain(&hopped)
        .map(|p| p.rel.clone())
        .collect();
    paths.sort();
    let evidence = if paths.is_empty() {
        "no plan in the plan folders names this file".to_string()
    } else {
        let first: Vec<&str> = paths
            .iter()
            .take(3)
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect();
        format!(
            "{} plan(s) name this file, {} of them by one hop; first: {}",
            paths.len(),
            hopped.len(),
            first.join(", ")
        )
    };
    PlanDocs { paths, evidence }
}

/// Whether `header` holds `name` as a whole file name (not the tail of a
/// longer one).
fn names_file(header: &str, name: &str) -> bool {
    header.match_indices(name).any(|(i, _)| {
        header[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.')))
    })
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/// What the status rules decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusOutcome {
    pub status: Inferred<Status>,
    /// `blocked_on`, for a blocked file.
    pub blocked_on: Vec<String>,
    /// `blocked_reason`, for a blocked file.
    pub blocked_reason: Option<String>,
    pub blocked_reason_evidence: Option<String>,
    /// `superseded_by`, for an abandoned file whose successor is named.
    pub superseded_by: Option<String>,
    /// Why `superseded_by` is what it is, for any abandoned file.
    pub superseded_by_evidence: Option<String>,
    /// An abandoned file whose successor the Status line does not name.
    pub successor_unnamed: bool,
}

impl StatusOutcome {
    fn of(status: Status, strength: Strength, evidence: impl Into<String>) -> Self {
        StatusOutcome {
            status: inferred(status, strength, evidence),
            blocked_on: Vec::new(),
            blocked_reason: None,
            blocked_reason_evidence: None,
            superseded_by: None,
            superseded_by_evidence: None,
            successor_unnamed: false,
        }
    }
}

/// Everything a status rule may look at.
pub struct StatusCtx<'a> {
    pub id: &'a str,
    pub text: &'a PrdText,
    /// Stems of every covered PRD.
    pub covered: &'a [String],
    /// Jobs reaching the file through its `plan_docs`.
    pub jobs: &'a [&'a JobFacts],
    pub has_plans: bool,
    /// Lower case.
    pub open_phrases: &'a [String],
    pub sources: &'a dyn LinkSources,
}

struct StatusView<'a> {
    ctx: &'a StatusCtx<'a>,
    /// Index in the file and lower-cased text of the Status line.
    line: Option<(usize, String)>,
}

type StatusRule = fn(&StatusView) -> Option<StatusOutcome>;

/// The PRD's "Inference" table, in order: the first rule that matches wins.
const STATUS_RULES: [StatusRule; 4] = [abandoned, done, in_progress, blocked];

/// The status of the file. Never `ready`: only the operator readies a PRD.
pub fn infer_status(ctx: &StatusCtx) -> StatusOutcome {
    let status = StatusView {
        ctx,
        line: ctx.text.status_line().map(|(i, s)| (i, s.to_lowercase())),
    };
    STATUS_RULES
        .iter()
        .find_map(|rule| rule(&status))
        .unwrap_or_else(|| framing(ctx))
}

fn framing(ctx: &StatusCtx) -> StatusOutcome {
    let (strength, evidence) = if ctx.has_plans || !ctx.jobs.is_empty() {
        (
            Strength::Weak,
            "no rule matched, and the file has plans or jobs",
        )
    } else {
        (
            Strength::Explicit,
            "no rule matched, and the file has no plans and no jobs",
        )
    };
    StatusOutcome::of(Status::Framing, strength, evidence)
}

fn abandoned(s: &StatusView) -> Option<StatusOutcome> {
    const WORDS: [&str; 3] = ["superseded", "abandoned", "will not be built"];
    let (_, line) = s.line.as_ref()?;
    let word = WORDS.iter().find(|w| line.contains(**w))?;
    let mut out = StatusOutcome::of(
        Status::Abandoned,
        Strength::Explicit,
        format!("the Status line says \"{word}\""),
    );
    let named = named_successors(line, s.ctx);
    if let [only] = named.as_slice() {
        out.superseded_by = Some(only.clone());
        out.superseded_by_evidence = Some("the Status line names this covered PRD".to_string());
    } else {
        let note = if named.is_empty() {
            "successor not named in the Status line"
        } else {
            "successor not named: the Status line names more than one PRD"
        };
        out.status.evidence = format!("{}; {note}", out.status.evidence);
        out.superseded_by_evidence = Some(note.to_string());
        out.successor_unnamed = true;
    }
    Some(out)
}

/// Covered PRDs (other than this one) the Status line names, as
/// `prds/<x>.md` or `` `<x>` ``.
fn named_successors(line: &str, ctx: &StatusCtx) -> Vec<String> {
    ctx.covered
        .iter()
        .filter(|stem| stem.as_str() != ctx.id)
        .filter(|stem| {
            let stem = stem.to_lowercase();
            line.contains(&format!("prds/{stem}.md")) || line.contains(&format!("`{stem}`"))
        })
        .cloned()
        .collect()
}

fn done(s: &StatusView) -> Option<StatusOutcome> {
    let jobs = s.ctx.jobs;
    if jobs.is_empty() || !jobs.iter().all(|j| shipped(j, s.ctx.sources)) {
        return None;
    }
    Some(StatusOutcome::of(
        Status::Done,
        Strength::Weak,
        format!(
            "{} job(s) reach the file through plan_docs; all succeeded and their PRs are merged (cached state)",
            jobs.len()
        ),
    ))
}

/// A succeeded job whose PR is cached as merged. An unknown or missing PR
/// state counts as not merged.
fn shipped(job: &JobFacts, sources: &dyn LinkSources) -> bool {
    job.state == JobState::Succeeded
        && job
            .pr_url
            .as_deref()
            .and_then(|url| sources.pr(url))
            .is_some_and(|pr| pr.status == PrStatus::Merged)
}

fn in_progress(s: &StatusView) -> Option<StatusOutcome> {
    let n = s.ctx.jobs.len();
    (n > 0).then(|| {
        StatusOutcome::of(
            Status::InProgress,
            Strength::Weak,
            format!("{n} job(s) reach the file through plan_docs and the work is not all merged"),
        )
    })
}

fn blocked(s: &StatusView) -> Option<StatusOutcome> {
    const PHRASES: [&str; 7] = [
        "decisions open",
        "not ready for archie",
        "before archie",
        "nothing decided",
        "waiting on",
        "until he answers",
        "after the operator answers",
    ];
    let (idx, line) = s.line.as_ref()?;
    let phrase = PHRASES
        .iter()
        .copied()
        .chain(s.ctx.open_phrases.iter().map(String::as_str))
        .find(|p| !p.is_empty() && line.contains(p))?;
    if s.ctx.text.decisions_settled(*idx) {
        return None;
    }
    let heading = s.ctx.text.open_decisions_heading();
    let where_ = heading.as_deref().unwrap_or("see Status line");
    let mut out = StatusOutcome::of(
        Status::Blocked,
        Strength::Explicit,
        format!("the Status line says \"{phrase}\" and the file does not settle its decisions"),
    );
    out.blocked_on = vec!["operator".to_string()];
    out.blocked_reason = Some(format!("Decisions open in the PRD: {where_}"));
    out.blocked_reason_evidence = Some(match &heading {
        Some(h) => format!("the section \"{h}\" lists them"),
        None => "no section lists them; pointing at the Status line".to_string(),
    });
    Some(out)
}
