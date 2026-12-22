//! A lossless front-matter editor.
//!
//! [`FrontMatterText`] keeps the YAML as the lines it was read from, grouped
//! into top-level entries. Only an entry that is set or removed changes;
//! everything else (comments, unknown keys, key order, blank lines, line
//! endings) is carried through byte for byte.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// A value to write into front matter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum YamlOut {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Date(NaiveDate),
    List(Vec<YamlOut>),
    Map(Vec<(String, YamlOut)>),
}

impl YamlOut {
    pub fn str(s: impl Into<String>) -> Self {
        YamlOut::Str(s.into())
    }

    pub fn strs<S: Into<String>>(items: impl IntoIterator<Item = S>) -> Self {
        YamlOut::List(items.into_iter().map(YamlOut::str).collect())
    }
}

#[derive(Debug, Clone)]
struct Entry {
    /// `None` for a standalone comment or stray line.
    key: Option<String>,
    /// Lines with their endings.
    lines: Vec<String>,
}

impl Entry {
    /// Number of leading lines that are the entry proper; the rest are
    /// trailing blank lines, which survive a `set`.
    fn content_len(&self) -> usize {
        let blanks = self
            .lines
            .iter()
            .rev()
            .take_while(|l| l.trim().is_empty())
            .count();
        (self.lines.len() - blanks).max(1)
    }
}

/// The YAML of a front-matter block, editable one top-level key at a time.
#[derive(Debug, Clone)]
pub struct FrontMatterText {
    entries: Vec<Entry>,
    eol: String,
}

impl FrontMatterText {
    /// Read `text` (the lines between the fences, each with its ending). New
    /// lines use the first line's ending, `\n` when there is none.
    pub fn new(text: &str) -> Self {
        let eol = match text.find('\n') {
            Some(i) if text[..i].ends_with('\r') => "\r\n",
            _ => "\n",
        };
        Self::with_eol(text, eol)
    }

    /// Like [`FrontMatterText::new`] with an explicit line ending for new lines.
    pub fn with_eol(text: &str, eol: &str) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        for line in text.split_inclusive('\n') {
            if let Some(key) = entry_key(line) {
                entries.push(Entry {
                    key: Some(key),
                    lines: vec![line.to_string()],
                });
            } else if line.starts_with('#') {
                entries.push(Entry {
                    key: None,
                    lines: vec![line.to_string()],
                });
            } else if let Some(last) = entries.last_mut() {
                last.lines.push(line.to_string());
            } else {
                entries.push(Entry {
                    key: None,
                    lines: vec![line.to_string()],
                });
            }
        }
        Self {
            entries,
            eol: eol.to_string(),
        }
    }

    /// The raw text of `key`'s entry (without trailing blank lines and
    /// ending), or `None` when the key is absent.
    pub fn get_raw(&self, key: &str) -> Option<String> {
        let e = self.find(key).map(|i| &self.entries[i])?;
        let text: String = e.lines[..e.content_len()].concat();
        Some(text.trim_end_matches(['\r', '\n']).to_string())
    }

    /// Replace `key`'s entry, or append it last when absent. A trailing
    /// ` # comment` on a single-line entry survives when the new value is
    /// also one line.
    pub fn set(&mut self, key: &str, value: &YamlOut) {
        let mut new_lines = render_entry(key, value);
        let eol = self.eol.clone();
        match self.find(key) {
            Some(i) => {
                let entry = &mut self.entries[i];
                let content = entry.content_len();
                if content == 1 && new_lines.len() == 1 {
                    if let Some(comment) = trailing_comment(&entry.lines[0]) {
                        new_lines[0].push_str(comment);
                    }
                }
                let mut lines: Vec<String> = new_lines.into_iter().map(|l| l + &eol).collect();
                lines.extend(entry.lines.drain(content..));
                entry.lines = lines;
            }
            None => {
                if let Some(last) = self.entries.last_mut().and_then(|e| e.lines.last_mut()) {
                    if !last.ends_with('\n') {
                        last.push_str(&eol);
                    }
                }
                self.entries.push(Entry {
                    key: Some(key.to_string()),
                    lines: new_lines.into_iter().map(|l| l + &eol).collect(),
                });
            }
        }
    }

    /// Remove `key`'s entry. Absent keys are ignored.
    pub fn remove(&mut self, key: &str) {
        if let Some(i) = self.find(key) {
            // Blank lines after the entry stay, so paragraphs do not merge.
            let content = self.entries[i].content_len();
            let blanks: Vec<String> = self.entries[i].lines.drain(content..).collect();
            self.entries.remove(i);
            if !blanks.is_empty() {
                self.entries.insert(
                    i,
                    Entry {
                        key: None,
                        lines: blanks,
                    },
                );
            }
        }
    }

    /// The text back, byte-identical to the input when nothing was edited.
    pub fn render(&self) -> String {
        self.entries
            .iter()
            .flat_map(|e| e.lines.iter())
            .cloned()
            .collect()
    }

    fn find(&self, key: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.key.as_deref() == Some(key))
    }
}

/// `^[A-Za-z_][A-Za-z0-9_-]*:` at column 0.
fn entry_key(line: &str) -> Option<String> {
    let mut chars = line.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    for (i, c) in chars {
        if c == ':' {
            return Some(line[..i].to_string());
        }
        if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return None;
        }
    }
    None
}

/// The trailing ` # comment` of a single `key: value` line, including the
/// whitespace before the `#`, without the line ending.
fn trailing_comment(line: &str) -> Option<&str> {
    let line = line.trim_end_matches(['\r', '\n']);
    let colon = line.find(':')?;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_space = false;
    for (i, c) in line.char_indices().skip_while(|(i, _)| *i <= colon) {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' && prev_space => {
                let start = line[..i].trim_end().len();
                return Some(&line[start..]);
            }
            None => {}
        }
        prev_space = c == ' ' || c == '\t';
    }
    None
}

fn scalar(v: &YamlOut) -> Option<String> {
    Some(match v {
        YamlOut::Null => "null".to_string(),
        YamlOut::Bool(b) => b.to_string(),
        YamlOut::Int(i) => i.to_string(),
        YamlOut::Str(s) => render_str(s),
        YamlOut::Date(d) => d.format("%Y-%m-%d").to_string(),
        YamlOut::List(_) | YamlOut::Map(_) => return None,
    })
}

/// Plain when safe, otherwise JSON-escaped double-quoted.
fn render_str(s: &str) -> String {
    if is_plain_safe(s) {
        s.to_string()
    } else {
        serde_json::to_string(s).expect("a string always serialises")
    }
}

fn is_plain_safe(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric()
        || !s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '/' | ':' | '@' | '#' | '-')
        })
    {
        return false;
    }
    if s.contains(": ") || s.contains(" #") || s.ends_with(':') || s.ends_with(' ') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~" | "y" | "n"
    ) {
        return false;
    }
    let digits = lower.replace('_', "");
    !(lower.parse::<f64>().is_ok()
        || digits.parse::<i64>().is_ok()
        || ["0x", "0o", "0b"].iter().any(|p| lower.starts_with(p)))
}

/// A value on one line: scalars, lists of scalars, nested flow, `{}`.
fn flow(v: &YamlOut) -> String {
    match v {
        YamlOut::List(items) => {
            let inner: Vec<String> = items.iter().map(flow).collect();
            format!("[{}]", inner.join(", "))
        }
        YamlOut::Map(pairs) if pairs.is_empty() => "{}".to_string(),
        YamlOut::Map(pairs) => {
            let inner: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{}: {}", render_str(k), flow(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        other => scalar(other).expect("scalar"),
    }
}

fn is_inline(v: &YamlOut) -> bool {
    match v {
        YamlOut::List(items) => items.iter().all(|i| scalar(i).is_some()),
        YamlOut::Map(pairs) => pairs.is_empty(),
        _ => true,
    }
}

fn render_entry(key: &str, v: &YamlOut) -> Vec<String> {
    block_lines(key, v, 0)
}

fn block_lines(key: &str, v: &YamlOut, indent: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    if is_inline(v) {
        return vec![format!("{pad}{key}: {}", flow(v))];
    }
    let mut out = vec![format!("{pad}{key}:")];
    match v {
        YamlOut::Map(pairs) => {
            for (k, v) in pairs {
                out.extend(block_lines(&render_str(k), v, indent + 2));
            }
        }
        YamlOut::List(items) => {
            for item in items {
                match item {
                    YamlOut::Map(pairs) if !pairs.is_empty() => {
                        let mut inner: Vec<String> = pairs
                            .iter()
                            .flat_map(|(k, v)| block_lines(&render_str(k), v, indent + 4))
                            .collect();
                        let first = &inner[0][indent + 4..];
                        inner[0] = format!("{}- {first}", " ".repeat(indent + 2));
                        out.extend(inner);
                    }
                    other => out.push(format!("{pad}  - {}", flow(other))),
                }
            }
        }
        _ => unreachable!("scalars are inline"),
    }
    out
}
