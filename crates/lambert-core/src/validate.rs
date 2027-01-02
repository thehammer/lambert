//! Splitting a file into front matter and body, and validating front matter.
//!
//! [`parse`] reports every fault at once, so an operator fixing a hand edit
//! sees the whole list rather than one problem per attempt.

use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};

use crate::schema::*;

/// Where the front matter sits in a file, in byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// The first line is not `---`.
    NoFrontMatter,
    /// The opening `---` has no closing line.
    Unclosed,
    /// `bytes[fm_start..fm_end]` is the YAML (every line with its ending),
    /// `bytes[body_start..]` is everything after the closing `---` line.
    Block {
        fm_start: usize,
        fm_end: usize,
        body_start: usize,
    },
}

/// Locate the front matter. The first line must be exactly `---` (an optional
/// `\r` allowed) and so must the closing line.
pub fn split(bytes: &[u8]) -> Split {
    let Some((first, fm_start)) = next_line(bytes, 0) else {
        return Split::NoFrontMatter;
    };
    if !is_fence(first) {
        return Split::NoFrontMatter;
    }
    if !first_line_terminated(bytes) {
        return Split::Unclosed;
    }
    let mut pos = fm_start;
    while let Some((line, next)) = next_line(bytes, pos) {
        if is_fence(line) {
            return Split::Block {
                fm_start,
                fm_end: pos,
                body_start: next,
            };
        }
        pos = next;
    }
    Split::Unclosed
}

/// The line starting at `pos` (without its ending) and the offset after it.
fn next_line(bytes: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    if pos >= bytes.len() {
        return None;
    }
    match bytes[pos..].iter().position(|&b| b == b'\n') {
        Some(i) => Some((&bytes[pos..pos + i], pos + i + 1)),
        None => Some((&bytes[pos..], bytes.len())),
    }
}

fn first_line_terminated(bytes: &[u8]) -> bool {
    bytes.contains(&b'\n')
}

fn is_fence(line: &[u8]) -> bool {
    line == b"---" || line == b"---\r"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemCode {
    MissingField,
    InvalidValue,
    Unparseable,
}

/// One fault in front matter. `field` is dotted for nested faults
/// (`approach.summary`, `resolution[1].kind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldProblem {
    pub field: String,
    pub code: ProblemCode,
    pub detail: String,
}

/// A root id: one kebab-case segment.
pub fn is_root_id(s: &str) -> bool {
    is_kebab(s)
}

/// A child id: two or more dot-separated kebab-case segments.
pub fn is_child_id(s: &str) -> bool {
    let mut n = 0;
    for seg in s.split('.') {
        if !is_kebab(seg) {
            return false;
        }
        n += 1;
    }
    n >= 2
}

/// A root or child id.
pub fn is_node_id(s: &str) -> bool {
    is_root_id(s) || is_child_id(s)
}

/// `^[a-z0-9]+(-[a-z0-9]+)*$`
pub fn is_kebab(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

const GRAINS: &[(&str, Grain)] = &[("goal", Grain::Goal), ("task", Grain::Task)];
const STATUSES: &[(&str, Status)] = &[
    ("framing", Status::Framing),
    ("ready", Status::Ready),
    ("blocked", Status::Blocked),
    ("in-progress", Status::InProgress),
    ("done", Status::Done),
    ("abandoned", Status::Abandoned),
];
const PRIORITIES: &[(&str, Priority)] = &[
    ("high", Priority::High),
    ("medium", Priority::Medium),
    ("low", Priority::Low),
    ("someday", Priority::Someday),
];
const FRAMER_MODES: &[(&str, FramerMode)] = &[
    ("stop_and_ask", FramerMode::StopAndAsk),
    ("pick_and_record", FramerMode::PickAndRecord),
];
const KINDS: &[(&str, ResolutionKind)] = &[
    ("reorder", ResolutionKind::Reorder),
    ("merge", ResolutionKind::Merge),
    ("resolution_node", ResolutionKind::ResolutionNode),
    ("accept", ResolutionKind::Accept),
];
const CONFLICTS: &[(&str, ConflictKind)] = &[
    ("file", ConflictKind::File),
    ("interface", ConflictKind::Interface),
    ("semantic", ConflictKind::Semantic),
];

const JOIN_ANSWERS: &[(&str, JoinAnswerKind)] = &[
    ("owner", JoinAnswerKind::Owner),
    ("first", JoinAnswerKind::First),
    ("separate", JoinAnswerKind::Separate),
    ("same_thing", JoinAnswerKind::SameThing),
    ("order", JoinAnswerKind::Order),
    ("side_by_side", JoinAnswerKind::SideBySide),
    ("dropped", JoinAnswerKind::Dropped),
];

/// Validate front matter YAML (the text between the fences) into a [`Node`].
/// On failure returns every problem found.
pub fn parse(yaml: &str) -> Result<Node, Vec<FieldProblem>> {
    let value: Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(e) => {
            return Err(vec![FieldProblem {
                field: "front_matter".into(),
                code: ProblemCode::Unparseable,
                detail: e.to_string(),
            }])
        }
    };
    let Value::Mapping(map) = value else {
        return Err(vec![FieldProblem {
            field: "front_matter".into(),
            code: ProblemCode::Unparseable,
            detail: "front matter must be a mapping of keys to values".into(),
        }]);
    };
    let mut c = Checker::default();
    let node = c.node(&map);
    if c.problems.is_empty() {
        Ok(node)
    } else {
        Err(c.problems)
    }
}

#[derive(Default)]
struct Checker {
    problems: Vec<FieldProblem>,
}

fn present<'a>(m: &'a Mapping, key: &str) -> Option<&'a Value> {
    m.get(key).filter(|v| !v.is_null())
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

impl Checker {
    fn missing(&mut self, field: &str) {
        self.problems.push(FieldProblem {
            field: field.into(),
            code: ProblemCode::MissingField,
            detail: format!("{field} is required"),
        });
    }

    fn invalid(&mut self, field: &str, detail: impl Into<String>) {
        self.problems.push(FieldProblem {
            field: field.into(),
            code: ProblemCode::InvalidValue,
            detail: detail.into(),
        });
    }

    fn string(&mut self, v: &Value, field: &str, one_line: bool) -> Option<String> {
        match v {
            Value::String(s) if s.trim().is_empty() => {
                self.invalid(field, "must not be empty");
                None
            }
            Value::String(s) if one_line && s.trim_end_matches('\n').contains('\n') => {
                self.invalid(field, "must be a single line");
                None
            }
            Value::String(s) => Some(s.trim_end_matches('\n').to_string()),
            other => {
                self.invalid(field, format!("{} is not a string", show(other)));
                None
            }
        }
    }

    fn req_string(&mut self, m: &Mapping, key: &str, path: &str, one_line: bool) -> String {
        match present(m, key) {
            None => {
                self.missing(path);
                String::new()
            }
            Some(v) => self.string(v, path, one_line).unwrap_or_default(),
        }
    }

    fn opt_string(&mut self, m: &Mapping, key: &str, path: &str) -> Option<String> {
        present(m, key).and_then(|v| self.string(v, path, true))
    }

    fn enum_value<T: Copy>(&mut self, v: &Value, field: &str, table: &[(&str, T)]) -> Option<T> {
        let s = show(v);
        if let (Value::String(_), Some((_, t))) = (v, table.iter().find(|(n, _)| *n == s)) {
            return Some(*t);
        }
        let names: Vec<&str> = table.iter().map(|(n, _)| *n).collect();
        self.invalid(field, format!("\"{s}\" is not one of {}", names.join(", ")));
        None
    }

    fn req_enum<T: Copy>(&mut self, m: &Mapping, key: &str, table: &[(&str, T)]) -> Option<T> {
        match present(m, key) {
            None => {
                self.missing(key);
                None
            }
            Some(v) => self.enum_value(v, key, table),
        }
    }

    fn strings(&mut self, m: &Mapping, key: &str, path: &str) -> Vec<String> {
        match present(m, key) {
            None => Vec::new(),
            Some(v) => self.string_seq(v, path),
        }
    }

    fn string_seq(&mut self, v: &Value, path: &str) -> Vec<String> {
        let Value::Sequence(items) = v else {
            self.invalid(path, "must be a list");
            return Vec::new();
        };
        items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| self.string(item, &format!("{path}[{i}]"), true))
            .collect()
    }

    fn ids(&mut self, m: &Mapping, key: &str, path: &str) -> Vec<String> {
        let list = self.strings(m, key, path);
        for (i, id) in list.iter().enumerate() {
            if !is_node_id(id) {
                self.invalid(
                    &format!("{path}[{i}]"),
                    format!("\"{id}\" is not a node id"),
                );
            }
        }
        list
    }

    fn date(&mut self, v: &Value, field: &str) -> Option<NaiveDate> {
        match v {
            Value::String(s) => match parse_date(s) {
                Some(d) => Some(d),
                None => {
                    self.invalid(field, format!("\"{s}\" is not a YYYY-MM-DD date"));
                    None
                }
            },
            other => {
                self.invalid(field, format!("{} is not a YYYY-MM-DD date", show(other)));
                None
            }
        }
    }

    fn req_date(&mut self, m: &Mapping, key: &str) -> NaiveDate {
        let placeholder = NaiveDate::MIN;
        match present(m, key) {
            None => {
                self.missing(key);
                placeholder
            }
            Some(v) => self.date(v, key).unwrap_or(placeholder),
        }
    }

    fn stamp(&mut self, v: &Value, field: &str) -> Option<Stamp> {
        if let Value::String(s) = v {
            if let Some(d) = parse_date(s) {
                return Some(Stamp::Date(d));
            }
            if let Ok(at) = DateTime::parse_from_rfc3339(s) {
                return Some(Stamp::At(at));
            }
        }
        self.invalid(
            field,
            format!("{} is not a YYYY-MM-DD date or RFC 3339 timestamp", show(v)),
        );
        None
    }

    fn req_stamp(&mut self, m: &Mapping, key: &str, path: &str) -> Option<Stamp> {
        match present(m, key) {
            None => {
                self.missing(path);
                None
            }
            Some(v) => self.stamp(v, path),
        }
    }

    fn mapping<'a>(&mut self, v: &'a Value, field: &str) -> Option<&'a Mapping> {
        match v {
            Value::Mapping(m) => Some(m),
            _ => {
                self.invalid(field, "must be a mapping");
                None
            }
        }
    }

    fn node(&mut self, m: &Mapping) -> Node {
        let parent_id = match m.get("parent_id") {
            None => {
                self.missing("parent_id");
                None
            }
            Some(Value::Null) => None,
            Some(v) => self.string(v, "parent_id", true).inspect(|p| {
                if !is_node_id(p) {
                    self.invalid("parent_id", format!("\"{p}\" is not a node id"));
                }
            }),
        };
        let is_root = m.get("parent_id").is_some_and(Value::is_null);

        let node_id = self.req_string(m, "node_id", "node_id", true);
        if !node_id.is_empty() {
            if is_root && !is_root_id(&node_id) {
                self.invalid(
                    "node_id",
                    format!("\"{node_id}\" is not a kebab-case root id"),
                );
            } else if !is_root && parent_id.is_some() && !is_child_id(&node_id) {
                self.invalid(
                    "node_id",
                    format!("\"{node_id}\" is not a dot-separated child id"),
                );
            }
        }
        let title = self.req_string(m, "title", "title", true);
        let grain = self.req_enum(m, "grain", GRAINS);
        let status = self.req_enum(m, "status", STATUSES);
        let is_task = grain == Some(Grain::Task);

        let after = self.ids(m, "after", "after");
        let blocked_on = self.blocked_on(m);
        let needs_reason = blocked_on
            .iter()
            .any(|b| b == "operator" || b.starts_with("question:"));
        let blocked_reason = match present(m, "blocked_reason") {
            Some(v) => self.blocked_reason(v),
            None => {
                if needs_reason {
                    self.problems.push(FieldProblem {
                        field: "blocked_reason".into(),
                        code: ProblemCode::MissingField,
                        detail: "blocked_reason is required when blocked_on has \"operator\" or a \"question:\" entry".into(),
                    });
                }
                None
            }
        };

        let approach = match present(m, "approach") {
            Some(v) => self.mapping(v, "approach").map(|a| self.approach(a)),
            None => {
                if is_task {
                    self.missing("approach");
                }
                None
            }
        };
        let done_when = match present(m, "done_when") {
            Some(v) => self.string(v, "done_when", true),
            None => {
                if is_task {
                    self.missing("done_when");
                }
                None
            }
        };

        let conflicts_with = self.ids(m, "conflicts_with", "conflicts_with");
        let resolution = self.resolutions(m);
        let joins = self.joins(m);
        let for_join = self.opt_string(m, "for_join", "for_join");
        let framer_mode =
            present(m, "framer_mode").and_then(|v| self.enum_value(v, "framer_mode", FRAMER_MODES));
        let lineage = present(m, "lineage").and_then(|v| self.lineage(v));
        let superseded_by = self.opt_string(m, "superseded_by", "superseded_by");
        if let Some(id) = &superseded_by {
            if !is_node_id(id) {
                self.invalid("superseded_by", format!("\"{id}\" is not a node id"));
            }
        }
        let mother_jobs = self.strings(m, "mother_jobs", "mother_jobs");
        let prs = self.strings(m, "prs", "prs");
        let plan_docs = self.strings(m, "plan_docs", "plan_docs");

        let priority =
            present(m, "priority").and_then(|v| self.enum_value(v, "priority", PRIORITIES));
        let tags = self.strings(m, "tags", "tags");
        for (i, tag) in tags.iter().enumerate() {
            if !is_kebab(tag) {
                self.invalid(
                    &format!("tags[{i}]"),
                    format!("\"{tag}\" is not kebab-case"),
                );
            }
        }
        if parent_id.is_some() {
            if priority.is_some() {
                self.invalid("priority", "roots only");
            }
            if present(m, "tags").is_some() {
                self.invalid("tags", "roots only");
            }
        }

        let created = self.req_date(m, "created");
        let updated = self.req_date(m, "updated");

        Node {
            node_id,
            title,
            grain: grain.unwrap_or(Grain::Task),
            status: status.unwrap_or(Status::Framing),
            parent_id,
            after,
            blocked_on,
            blocked_reason,
            approach,
            done_when,
            conflicts_with,
            resolution,
            joins,
            for_join,
            framer_mode,
            lineage,
            superseded_by,
            mother_jobs,
            prs,
            plan_docs,
            priority,
            tags,
            created,
            updated,
        }
    }

    fn blocked_on(&mut self, m: &Mapping) -> Vec<String> {
        let list = self.strings(m, "blocked_on", "blocked_on");
        for (i, entry) in list.iter().enumerate() {
            let ok = entry == "operator"
                || entry
                    .strip_prefix("job:")
                    .or_else(|| entry.strip_prefix("question:"))
                    .is_some_and(|rest| !rest.trim().is_empty())
                || is_node_id(entry);
            if !ok {
                self.invalid(
                    &format!("blocked_on[{i}]"),
                    format!(
                        "\"{entry}\" is not \"operator\", \"job:<id>\", \"question:<id>\" or a node id"
                    ),
                );
            }
        }
        list
    }

    fn blocked_reason(&mut self, v: &Value) -> Option<BlockedReason> {
        match v {
            Value::Mapping(q) => self.question(q).map(BlockedReason::Question),
            other => self
                .string(other, "blocked_reason", true)
                .map(BlockedReason::Line),
        }
    }

    fn question(&mut self, q: &Mapping) -> Option<Question> {
        let base = "blocked_reason";
        let question_id = self.req_string(q, "question_id", &format!("{base}.question_id"), true);
        let what = self.req_string(q, "what", &format!("{base}.what"), false);
        let context = self
            .opt_multiline(q, "context", &format!("{base}.context"))
            .unwrap_or_default();
        let mut options = Vec::new();
        match present(q, "options") {
            None => self.missing(&format!("{base}.options")),
            Some(Value::Sequence(items)) => {
                for (i, item) in items.iter().enumerate() {
                    let path = format!("{base}.options[{i}]");
                    if let Some(o) = self.mapping(item, &path) {
                        let label = self.req_string(o, "label", &format!("{path}.label"), true);
                        let summary =
                            self.req_string(o, "summary", &format!("{path}.summary"), false);
                        options.push(QuestionOption { label, summary });
                    }
                }
                if items.len() < 2 {
                    self.invalid(&format!("{base}.options"), "needs at least two options");
                }
            }
            Some(_) => self.invalid(&format!("{base}.options"), "must be a list"),
        }
        let escalated_from =
            self.opt_string(q, "escalated_from", &format!("{base}.escalated_from"));
        let escalated_at =
            present(q, "escalated_at").and_then(|v| self.stamp(v, &format!("{base}.escalated_at")));
        Some(Question {
            question_id,
            what,
            context,
            options,
            escalated_from,
            escalated_at,
        })
    }

    fn opt_multiline(&mut self, m: &Mapping, key: &str, path: &str) -> Option<String> {
        present(m, key).and_then(|v| self.string(v, path, false))
    }

    fn approach(&mut self, a: &Mapping) -> Approach {
        let summary = self.req_string(a, "summary", "approach.summary", false);
        let commits_to = self.strings(a, "commits_to", "approach.commits_to");
        let touches = self.strings(a, "touches", "approach.touches");
        let constraints_read = self.ids(a, "constraints_read", "approach.constraints_read");
        let interfaces = match present(a, "interfaces") {
            Some(v) => match self.mapping(v, "approach.interfaces") {
                Some(i) => Interfaces {
                    changes: self.strings(i, "changes", "approach.interfaces.changes"),
                    uses: self.strings(i, "uses", "approach.interfaces.uses"),
                    creates: self.strings(i, "creates", "approach.interfaces.creates"),
                },
                None => Interfaces::empty(),
            },
            None => Interfaces::empty(),
        };
        let committed_at = self
            .req_stamp(a, "committed_at", "approach.committed_at")
            .unwrap_or(Stamp::Date(NaiveDate::MIN));
        let mut pick_reason = Vec::new();
        match present(a, "pick_reason") {
            None => {}
            Some(Value::Sequence(items)) => {
                for (i, item) in items.iter().enumerate() {
                    let path = format!("approach.pick_reason[{i}]");
                    if let Some(p) = self.mapping(item, &path) {
                        pick_reason.push(Pick {
                            question: self.req_string(
                                p,
                                "question",
                                &format!("{path}.question"),
                                false,
                            ),
                            chose: self.req_string(p, "chose", &format!("{path}.chose"), false),
                            rejected: self.strings(p, "rejected", &format!("{path}.rejected")),
                            reason: self.req_string(p, "reason", &format!("{path}.reason"), false),
                            at: self
                                .req_stamp(p, "at", &format!("{path}.at"))
                                .unwrap_or(Stamp::Date(NaiveDate::MIN)),
                        });
                    }
                }
            }
            Some(_) => self.invalid("approach.pick_reason", "must be a list"),
        }
        let estimated_lines = match present(a, "estimated_lines") {
            // Saturate: a huge estimate must not wrap to a small one.
            Some(serde_yaml::Value::Number(n)) => n
                .as_u64()
                .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
            _ => 0,
        };
        Approach {
            summary,
            commits_to,
            touches,
            interfaces,
            constraints_read,
            committed_at,
            pick_reason,
            estimated_lines,
        }
    }

    fn resolutions(&mut self, m: &Mapping) -> Vec<Resolution> {
        let mut out = Vec::new();
        match present(m, "resolution") {
            None => {}
            Some(Value::Sequence(items)) => {
                for (i, item) in items.iter().enumerate() {
                    let path = format!("resolution[{i}]");
                    let Some(r) = self.mapping(item, &path) else {
                        continue;
                    };
                    let with = self.req_string(r, "with", &format!("{path}.with"), true);
                    let kind = self.req_enum_at(r, "kind", &path, KINDS);
                    let conflict = self.req_enum_at(r, "conflict", &path, CONFLICTS);
                    let detail = self.req_string(r, "detail", &format!("{path}.detail"), false);
                    let at = self.req_stamp(r, "at", &format!("{path}.at"));
                    let first = self.opt_string(r, "first", &format!("{path}.first"));
                    let node = self.opt_string(r, "node", &format!("{path}.node"));
                    let reason = self.opt_string(r, "reason", &format!("{path}.reason"));
                    if let (Some(kind), Some(conflict), Some(at)) = (kind, conflict, at) {
                        out.push(Resolution {
                            with,
                            kind,
                            conflict,
                            detail,
                            at,
                            first,
                            node,
                            reason,
                        });
                    }
                }
            }
            Some(_) => self.invalid("resolution", "must be a list"),
        }
        out
    }

    fn joins(&mut self, m: &Mapping) -> Vec<JoinAnswer> {
        let mut out = Vec::new();
        for (path, j) in self.mappings(m, "joins", "joins") {
            let answer = self.req_enum_at(j, "answer", &path, JOIN_ANSWERS);
            let at = self.req_stamp(j, "at", &format!("{path}.at"));
            let sides = self
                .mappings(j, "sides", &format!("{path}.sides"))
                .into_iter()
                .map(|(path, s)| JoinSide {
                    node_id: self.req_string(s, "node_id", &format!("{path}.node_id"), true),
                    hash: self.req_string(s, "hash", &format!("{path}.hash"), true),
                })
                .collect();
            let key = self.req_string(j, "key", &format!("{path}.key"), true);
            let by = self.req_string(j, "by", &format!("{path}.by"), true);
            let names = self.strings(j, "names", &format!("{path}.names"));
            let mut text = |key: &str| self.opt_string(j, key, &format!("{path}.{key}"));
            let (owner, first) = (text("owner"), text("first"));
            let (reason, contract, proof) = (text("reason"), text("contract"), text("proof"));
            if let (Some(answer), Some(at)) = (answer, at) {
                out.push(JoinAnswer {
                    key,
                    answer,
                    by,
                    at,
                    names,
                    sides,
                    owner,
                    first,
                    reason,
                    contract,
                    proof,
                });
            }
        }
        out
    }

    /// The mappings in the list at `key`, each with its dotted path.
    fn mappings<'a>(
        &mut self,
        m: &'a Mapping,
        key: &str,
        path: &str,
    ) -> Vec<(String, &'a Mapping)> {
        match present(m, key) {
            None => Vec::new(),
            Some(Value::Sequence(items)) => items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    let path = format!("{path}[{i}]");
                    self.mapping(item, &path).map(|item| (path, item))
                })
                .collect(),
            Some(_) => {
                self.invalid(path, "must be a list");
                Vec::new()
            }
        }
    }

    fn req_enum_at<T: Copy>(
        &mut self,
        m: &Mapping,
        key: &str,
        path: &str,
        table: &[(&str, T)],
    ) -> Option<T> {
        let field = format!("{path}.{key}");
        match present(m, key) {
            None => {
                self.missing(&field);
                None
            }
            Some(v) => self.enum_value(v, &field, table),
        }
    }

    fn lineage(&mut self, v: &Value) -> Option<Lineage> {
        let l = self.mapping(v, "lineage")?;
        let session_id = self.req_string(l, "session_id", "lineage.session_id", true);
        let event_index = match present(l, "event_index") {
            None => {
                self.missing("lineage.event_index");
                0
            }
            Some(v) => v.as_u64().unwrap_or_else(|| {
                self.invalid("lineage.event_index", "must be a non-negative integer");
                0
            }),
        };
        let epoch = match present(l, "epoch") {
            None => 0,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or_else(|| {
                    self.invalid("lineage.epoch", "must be a non-negative integer");
                    0
                }),
        };
        Some(Lineage {
            session_id,
            event_index,
            epoch,
        })
    }
}

impl Interfaces {
    fn empty() -> Self {
        Interfaces {
            changes: Vec::new(),
            uses: Vec::new(),
            creates: Vec::new(),
        }
    }
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    if s.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}
