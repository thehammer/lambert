//! The names a pull request adds, read from its patches.
//!
//! [`read`] is pure: a list of changed files in, a [`PrNames`] out. It reads
//! only what a patch shows, with word rules and a small lexer for comments and
//! strings; it does not parse code. What it could not read is said in
//! [`PrNames::partial`], so that silence is never taken for "nothing there".

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::gate::is_test_file;

/// More added words than this are cut off, and the result is partial.
const MAX_ADDED_WORDS: usize = 20_000;

/// A Swift text with fewer words than this is no UI string.
const UI_STRING_WORDS: usize = 3;

/// What a pull request did to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Removed,
    Renamed,
}

/// One changed file of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
    /// For a renamed file.
    pub previous_path: Option<String>,
    /// Unified hunks, each starting `@@`; `None` when the host gave none. A
    /// `Renamed` file with none is taken for a pure rename, so a host that
    /// knows its contents changed too gives it as `Modified`.
    pub patch: Option<String>,
}

/// The kinds of name that are read. The order is the order they are shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameKind {
    Type,
    Function,
    File,
    UiString,
    Setting,
}

/// One name a pull request adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrName {
    pub kind: NameKind,
    /// For a file, its path; for a UI string, its text.
    pub name: String,
    /// `rust`, `swift`, `toml`, else the file's extension, or `other`.
    pub language: String,
    pub file: String,
}

/// What was read from one pull request. A host may store it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrNames {
    pub names: Vec<PrName>,
    /// Every identifier on an added line of a non-test file.
    pub added_words: BTreeSet<String>,
    /// Why this is not all of what the pull request adds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<String>,
}

/// Read the names the changed files of one pull request add. A name the same
/// pull request also removes is a move, and is left out.
pub fn read(files: &[ChangedFile]) -> PrNames {
    let mut found = Reading::default();
    let mut unread: Vec<&str> = Vec::new();
    for file in files {
        if is_skipped(&file.path) {
            continue;
        }
        match &file.patch {
            Some(patch) => found.patch(file, patch),
            None if has_text_to_read(file) => unread.push(&file.path),
            None => {}
        }
    }
    found.finish(&unread)
}

/// Whether a file that came without a patch had text in it that was not seen.
/// A removed file, a binary one and a pure rename had none to add.
fn has_text_to_read(file: &ChangedFile) -> bool {
    const BINARY: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "icns", "tiff", "heic", "pdf", "zip",
        "gz", "tar", "mp3", "mp4", "mov", "wav", "caf", "ttf", "otf", "woff", "woff2",
    ];
    let is_binary =
        extension(&file.path).is_some_and(|e| BINARY.contains(&e.to_ascii_lowercase().as_str()));
    !matches!(file.status, FileStatus::Removed | FileStatus::Renamed) && !is_binary
}

// ---------------------------------------------------------------------------
// Which files are read
// ---------------------------------------------------------------------------

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The folders of a path, without the file's own name.
fn folders(path: &str) -> impl Iterator<Item = &str> {
    path.rsplit('/').skip(1)
}

fn extension(path: &str) -> Option<&str> {
    file_name(path).rsplit_once('.').map(|(_, ext)| ext)
}

fn language_of(path: &str) -> String {
    match extension(path) {
        Some("rs") => "rust".to_string(),
        Some("swift") => "swift".to_string(),
        Some(ext) => ext.to_ascii_lowercase(),
        None => "other".to_string(),
    }
}

/// Test code, lock files and generated files.
fn is_skipped(path: &str) -> bool {
    is_test_code(path) || is_lock_file(path) || is_generated_path(path)
}

/// [`is_test_file`], and also Swift's tests and mocks, which it does not know.
/// It is not widened itself: other rules depend on it.
fn is_test_code(path: &str) -> bool {
    let name = file_name(path);
    is_test_file(path)
        || ["Tests.swift", "Test.swift", "Mocks.swift"]
            .iter()
            .any(|end| name.ends_with(end))
        || folders(path).any(|folder| folder.ends_with("Tests"))
}

fn is_lock_file(path: &str) -> bool {
    let name = file_name(path);
    name.ends_with(".lock")
        || matches!(
            name,
            "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "Package.resolved"
                | "go.sum"
        )
}

fn is_generated_path(path: &str) -> bool {
    let name = file_name(path);
    name.contains(".generated.")
        || [
            "_generated.rs",
            ".pb.rs",
            ".pb.swift",
            ".g.rs",
            ".min.js",
            ".min.css",
        ]
        .iter()
        .any(|end| name.ends_with(end))
        || folders(path).any(|folder| folder.eq_ignore_ascii_case("generated"))
}

// ---------------------------------------------------------------------------
// Reading patches
// ---------------------------------------------------------------------------

/// What has been read so far, and what was removed, by which a move is told.
#[derive(Default)]
struct Reading {
    names: Vec<PrName>,
    words: BTreeSet<String>,
    too_many_words: bool,
    /// `(kind, language, name)` of what removed lines had.
    removed: HashSet<(NameKind, String, String)>,
}

/// What the added lines of one file's patch have.
struct FileReading<'a> {
    path: &'a str,
    language: String,
    /// A `.toml` file whose top-level keys are settings.
    is_toml: bool,
    /// Whether a `.toml` line is under a table header, and so not top-level.
    in_table: bool,
    names: Vec<PrName>,
    words: Vec<String>,
    /// Set once the rest of the added lines are test code.
    rest_is_test: bool,
}

impl<'a> FileReading<'a> {
    fn new(path: &'a str) -> Self {
        let language = language_of(path);
        FileReading {
            path,
            is_toml: language == "toml" && file_name(path) != "Cargo.toml",
            language,
            in_table: false,
            names: Vec::new(),
            words: Vec::new(),
            rest_is_test: false,
        }
    }

    fn name(&mut self, kind: NameKind, name: &str) {
        self.names.push(PrName {
            kind,
            name: name.to_string(),
            language: self.language.clone(),
            file: self.path.to_string(),
        });
    }

    /// Read one added line: `text` as the patch has it, `line` as lexed.
    fn added_line(&mut self, text: &str, line: &Line) {
        if self.rest_is_test {
            return;
        }
        if self.language == "rust" && !line.started_inside && is_test_attribute(&line.code) {
            self.rest_is_test = true;
            return;
        }
        self.words.extend(words(text).map(str::to_string));
        if self.is_toml {
            if !self.in_table && !line.started_inside {
                if let Some(key) = toml_key(text) {
                    self.name(NameKind::Setting, key);
                }
            }
            return;
        }
        if !matches!(self.language.as_str(), "rust" | "swift") {
            return;
        }
        if !line.started_inside {
            if let Some((kind, name)) = top_level_declaration(&self.language, &line.code) {
                self.name(kind, &name);
            }
        }
        for key in setting_keys(&self.language, line) {
            self.name(NameKind::Setting, key);
        }
        if self.language == "swift" {
            for literal in line.literals.iter().filter(|l| is_ui_text(l)) {
                self.name(NameKind::UiString, literal);
            }
        }
    }
}

impl Reading {
    fn patch(&mut self, file: &ChangedFile, patch: &str) {
        let mut here = FileReading::new(&file.path);
        // The new side and the old side each have their own open strings.
        let mut new_side = Lexer::new(&here.language);
        let mut old_side = Lexer::new(&here.language);
        let mut line_number = 0usize;
        let mut generated = false;

        for raw in patch.lines() {
            if raw.starts_with("@@") {
                new_side = Lexer::new(&here.language);
                old_side = Lexer::new(&here.language);
                let (start, context) = hunk_header(raw);
                line_number = start;
                here.in_table = context.starts_with('[');
                continue;
            }
            let mut chars = raw.chars();
            let mark = chars.next().unwrap_or(' ');
            let text = chars.as_str();
            match mark {
                '-' => {
                    let line = old_side.line(text);
                    self.removed_line(&here.language, here.is_toml, text, &line);
                    continue;
                }
                '+' => {}
                ' ' => {
                    old_side.line(text);
                }
                _ => continue,
            }
            // A generator says so at the top of the file.
            if line_number <= 5 && (text.contains("@generated") || text.contains("DO NOT EDIT")) {
                generated = true;
            }
            line_number += 1;
            let line = new_side.line(text);
            if here.is_toml && !line.started_inside && text.starts_with('[') {
                here.in_table = true;
            }
            if mark == '+' {
                here.added_line(text, &line);
            }
        }

        if !generated {
            self.keep(file.status, here);
        }
    }

    /// Take what one file added into what the pull request adds.
    fn keep(&mut self, status: FileStatus, here: FileReading) {
        if status == FileStatus::Added {
            self.names.push(PrName {
                kind: NameKind::File,
                name: here.path.to_string(),
                language: here.language,
                file: here.path.to_string(),
            });
        }
        self.names.extend(here.names);
        for word in here.words {
            if self.words.len() < MAX_ADDED_WORDS {
                self.words.insert(word);
            } else if !self.words.contains(&word) {
                self.too_many_words = true;
            }
        }
    }

    /// Note what a removed line had. Any declaration counts, indented or
    /// private: a name that was there before is not new.
    fn removed_line(&mut self, language: &str, is_toml: bool, text: &str, line: &Line) {
        let mut note = |kind: NameKind, name: &str| {
            let identity = identity(kind, name);
            self.removed.insert((kind, language.to_string(), identity));
        };
        if is_toml {
            if let Some(key) = toml_key(text) {
                note(NameKind::Setting, key);
            }
            return;
        }
        if !line.started_inside {
            if let Some(found) = declaration(language, line.code.trim_start()) {
                note(found.kind, &found.name);
            }
        }
        for key in setting_keys(language, line) {
            note(NameKind::Setting, key);
        }
        for literal in &line.literals {
            note(NameKind::UiString, literal);
        }
    }

    fn finish(self, unread: &[&str]) -> PrNames {
        let removed = self.removed;
        let mut seen = HashSet::new();
        let names = self
            .names
            .into_iter()
            .filter(|n| {
                let identity = identity(n.kind, &n.name);
                !removed.contains(&(n.kind, n.language.clone(), identity))
            })
            .filter(|n| seen.insert((n.kind, n.name.clone(), n.file.clone())))
            .collect();
        let mut why = Vec::new();
        if let Some(first) = unread.first() {
            why.push(match unread.len() {
                1 => format!("{first} came with no patch"),
                n => format!("{first} and {} more files came with no patch", n - 1),
            });
        }
        if self.too_many_words {
            why.push(format!("more than {MAX_ADDED_WORDS} words were added"));
        }
        PrNames {
            names,
            added_words: self.words,
            partial: (!why.is_empty()).then(|| why.join("; ")),
        }
    }
}

/// What makes two names of one kind the same name: a UI string's case and
/// ending punctuation do not.
pub(crate) fn identity(kind: NameKind, name: &str) -> String {
    if kind != NameKind::UiString {
        return name.to_string();
    }
    name.trim()
        .trim_end_matches(['.', ',', '!', '?', ':', ';', '…'])
        .trim_end()
        .to_lowercase()
}

/// The first line number of a hunk's new side, and the text after the header.
fn hunk_header(header: &str) -> (usize, &str) {
    let mut parts = header.splitn(3, "@@");
    let ranges = parts.nth(1).unwrap_or_default();
    let context = parts.next().unwrap_or_default().trim();
    let start = ranges
        .split_whitespace()
        .find_map(|r| r.strip_prefix('+'))
        .and_then(|r| r.split(',').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    (start, context)
}

/// The identifiers of a line.
pub(crate) fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with(|c: char| c.is_alphabetic() || c == '_'))
}

/// `#[cfg(test)]` on an item at the top level, or for the whole file.
fn is_test_attribute(code: &str) -> bool {
    code.starts_with("#[cfg(test)]") || code.starts_with("#![cfg(test)]")
}

/// The key a `.toml` line sets, if it starts at the margin.
fn toml_key(line: &str) -> Option<&str> {
    let (key, _) = line.split_once('=')?;
    if key.starts_with(char::is_whitespace) {
        return None;
    }
    let key = key.trim_end();
    let bare = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .unwrap_or(key);
    let is_key = !bare.is_empty()
        && bare
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
    is_key.then_some(bare)
}

fn is_ui_text(text: &str) -> bool {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphabetic))
        .count()
        >= UI_STRING_WORDS
}

/// The keys a line reads a setting by.
fn setting_keys<'a>(language: &str, line: &'a Line) -> Vec<&'a str> {
    let reads: &[&str] = match language {
        "swift" if line.code.contains("UserDefaults") || line.code.contains("defaults.") => {
            &["@AppStorage(", "forKey: "]
        }
        "swift" => &["@AppStorage("],
        "rust" => &["env::var(", "env::var_os("],
        _ => &[],
    };
    let mut keys = Vec::new();
    for read in reads {
        let call = format!("{read}{LITERAL}");
        for (at, _) in line.code.match_indices(&call) {
            // Which literal of the line this is.
            let index = line.code[..at].matches(LITERAL).count();
            let key = line.literals.get(index).map(String::as_str);
            keys.extend(key.filter(|k| !k.is_empty() && !k.contains(char::is_whitespace)));
        }
    }
    keys
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

struct Declaration {
    kind: NameKind,
    name: String,
    /// Whether another file can see it: `pub` in Rust, not private in Swift.
    visible: bool,
}

/// A declaration of a line with no indentation. A patch does not show the
/// whole file, so taking the margin for the top level is a fair guess.
fn top_level_declaration(language: &str, code: &str) -> Option<(NameKind, String)> {
    if code.starts_with(char::is_whitespace) {
        return None;
    }
    let found = declaration(language, code)?;
    found.visible.then_some((found.kind, found.name))
}

/// The type or free function `code` declares. Extensions and `impl`s declare
/// none.
fn declaration(language: &str, code: &str) -> Option<Declaration> {
    let rust = language == "rust";
    let mut rest = code;
    let mut visible = !rust;
    let mut hidden = false;
    loop {
        rest = rest.trim_start();
        if rust && rest.starts_with("#[") {
            rest = &rest[rest.find(']')? + 1..];
            continue;
        }
        if !rust && rest.starts_with('@') {
            let (_, after) = take_word(&rest[1..]);
            rest = skip_parentheses(after);
            continue;
        }
        let (word, after) = take_word(rest);
        rest = after;
        let kind = match (rust, word) {
            (true, "pub") => {
                visible = true;
                rest = skip_parentheses(rest);
                continue;
            }
            (true, "extern") => {
                rest = rest.trim_start().trim_start_matches(LITERAL);
                continue;
            }
            (true, "async" | "unsafe" | "const" | "auto" | "default") => continue,
            (false, "private" | "fileprivate") => {
                hidden = true;
                rest = skip_parentheses(rest);
                continue;
            }
            (
                false,
                "public" | "internal" | "open" | "package" | "final" | "indirect" | "nonisolated"
                | "distributed" | "static" | "override" | "mutating",
            ) => continue,
            (true, "struct" | "enum" | "trait" | "type")
            | (false, "struct" | "enum" | "protocol" | "class" | "actor" | "typealias") => {
                NameKind::Type
            }
            (true, "fn") | (false, "func") => NameKind::Function,
            _ => return None,
        };
        let (name, _) = take_word(rest.trim_start());
        if !name.starts_with(|c: char| c.is_alphabetic() || c == '_') {
            return None;
        }
        return Some(Declaration {
            kind,
            name: name.to_string(),
            visible: visible && !hidden,
        });
    }
}

/// The identifier `text` starts with, and what follows it.
fn take_word(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    text.split_at(end)
}

/// `text` after the `(…)` it starts with, if it starts with one.
fn skip_parentheses(text: &str) -> &str {
    if !text.starts_with('(') {
        return text;
    }
    let mut depth = 0;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[i + 1..];
                }
            }
            _ => {}
        }
    }
    ""
}

// ---------------------------------------------------------------------------
// Comments and strings
// ---------------------------------------------------------------------------

/// Stands for a string literal in [`Line::code`].
const LITERAL: char = '\u{1}';

/// One line with its comments gone and its strings set aside.
struct Line {
    /// The code, with each string that opens on this line as [`LITERAL`].
    code: String,
    /// Those strings that also close on it, in order; one that does not is
    /// empty.
    literals: Vec<String>,
    /// Whether the line started inside a comment or a string.
    started_inside: bool,
}

#[derive(Clone, Copy)]
enum Open {
    Nothing,
    /// Block comments nest in both languages.
    Comment(u32),
    Text {
        hashes: usize,
        triple: bool,
        /// A Rust raw string, which has no escapes.
        raw: bool,
    },
}

/// Follows what is open from one line of a hunk to the next. A hunk may start
/// inside a string or a comment; only what the patch shows opening is known.
struct Lexer {
    rust: bool,
    reads: bool,
    open: Open,
}

impl Lexer {
    fn new(language: &str) -> Lexer {
        Lexer {
            rust: language == "rust",
            reads: matches!(language, "rust" | "swift"),
            open: Open::Nothing,
        }
    }

    fn line(&mut self, text: &str) -> Line {
        let mut line = Line {
            code: String::new(),
            literals: Vec::new(),
            started_inside: !matches!(self.open, Open::Nothing),
        };
        if !self.reads {
            line.code = text.to_string();
            return line;
        }
        let chars: Vec<char> = text.chars().collect();
        let starts = |i: usize, what: &str| {
            what.chars()
                .enumerate()
                .all(|(k, c)| chars.get(i + k) == Some(&c))
        };
        // The literal being read, if it opened on this line.
        let mut literal: Option<(String, usize)> = None;
        // Whether that string may run past its line.
        let mut may_carry = false;
        let mut i = 0;
        while i < chars.len() {
            match self.open {
                Open::Comment(depth) => {
                    if starts(i, "*/") {
                        self.open = match depth {
                            1 => Open::Nothing,
                            _ => Open::Comment(depth - 1),
                        };
                        i += 2;
                    } else if starts(i, "/*") {
                        self.open = Open::Comment(depth + 1);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                Open::Text {
                    hashes,
                    triple,
                    raw,
                } => {
                    let quotes = if triple { 3 } else { 1 };
                    let closes = (0..quotes).all(|k| chars.get(i + k) == Some(&'"'))
                        && (0..hashes).all(|k| chars.get(i + quotes + k) == Some(&'#'));
                    if closes {
                        if let Some((read, index)) = literal.take() {
                            line.literals[index] = read;
                        }
                        self.open = Open::Nothing;
                        i += quotes + hashes;
                        continue;
                    }
                    let mut take = 1;
                    if !raw && chars[i] == '\\' {
                        take = if !self.rust && starts(i + 1, "(") {
                            interpolation_length(&chars[i..])
                        } else {
                            2
                        };
                    }
                    if let Some((read, _)) = &mut literal {
                        read.extend(chars.iter().skip(i).take(take));
                    }
                    i += take;
                }
                Open::Nothing => {
                    let c = chars[i];
                    if starts(i, "//") {
                        break;
                    }
                    if starts(i, "/*") {
                        self.open = Open::Comment(1);
                        i += 2;
                        continue;
                    }
                    // A char literal, which may hold a quote; else a lifetime.
                    if self.rust && c == '\'' {
                        line.code.push(c);
                        i += char_literal_length(&chars[i..]).unwrap_or(1);
                        continue;
                    }
                    let Some((quote, hashes, raw)) = self.string_opening(&chars, i, &line.code)
                    else {
                        line.code.push(c);
                        i += 1;
                        continue;
                    };
                    let triple = !self.rust && starts(quote, "\"\"\"");
                    // A hunk that starts inside a Rust string shows its
                    // closing quote as an opening one. Only a quote that
                    // looks like an opening one is followed to later lines.
                    may_carry = triple
                        || raw
                        || (self.rust
                            && (line.code.trim_end().is_empty()
                                || line.code.trim_end().ends_with(['=', '(', ',', '&', '['])
                                || text.ends_with('\\')));
                    line.code.push(LITERAL);
                    line.literals.push(String::new());
                    literal = (!triple).then(|| (String::new(), line.literals.len() - 1));
                    self.open = Open::Text {
                        hashes,
                        triple,
                        raw,
                    };
                    i = quote + if triple { 3 } else { 1 };
                }
            }
        }
        // A string opened on an earlier line was already known to carry.
        let opened_here = !line.literals.is_empty();
        if matches!(self.open, Open::Text { .. }) && opened_here && !may_carry {
            self.open = Open::Nothing;
        }
        line
    }

    /// The string that opens at `chars[i]`, if one does: where its first quote
    /// is, how many `#` go with it, and whether it is a Rust raw string. `code`
    /// is the line's code so far.
    fn string_opening(&self, chars: &[char], i: usize, code: &str) -> Option<(usize, usize, bool)> {
        let hashes_from = |at: usize| chars[at..].iter().take_while(|&&c| c == '#').count();
        let quote_at = |at: usize| chars.get(at) == Some(&'"');
        // `r` starts a raw string unless it ends a word; `br` does too.
        let is_raw_prefix = self.rust
            && chars[i] == 'r'
            && !code.ends_with(|p: char| p.is_alphanumeric() && p != 'b');
        if is_raw_prefix {
            let hashes = hashes_from(i + 1);
            if quote_at(i + 1 + hashes) {
                return Some((i + 1 + hashes, hashes, true));
            }
        }
        if quote_at(i) {
            return Some((i, 0, false));
        }
        // Swift's `#"…"#`.
        let hashes = hashes_from(i);
        (!self.rust && hashes > 0 && quote_at(i + hashes)).then_some((i + hashes, hashes, false))
    }
}

/// The length of the Rust char literal that `chars`, starting `'`, starts with;
/// `None` for a lifetime.
fn char_literal_length(chars: &[char]) -> Option<usize> {
    match chars.get(1) {
        Some('\\') => chars
            .iter()
            .skip(3)
            .position(|&c| c == '\'')
            .map(|at| at + 4),
        _ => (chars.get(2) == Some(&'\'')).then_some(3),
    }
}

/// The length of the Swift interpolation `\(…)` that `chars` starts with, so
/// that quotes inside it do not end the string around it.
fn interpolation_length(chars: &[char]) -> usize {
    let mut depth = 0;
    for (i, c) in chars.iter().enumerate().skip(1) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    chars.len()
}
