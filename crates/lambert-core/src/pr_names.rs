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

/// Why a file with a lone delimiter that cannot be made out is partial.
const UNSURE_DELIMITER: &str = "whether a lone delimiter opens or closes a string is not shown";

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
    /// Why a file with a patch was still not all made out.
    unsure: Vec<String>,
    /// `(kind, language, name)` of what removed lines had.
    removed: HashSet<(NameKind, String, String)>,
}

/// Where a `.toml` line stands.
#[derive(Clone, Copy, PartialEq)]
enum Table {
    /// Above every table header, where a key is top-level.
    Top,
    Under,
    /// The hunk starts further down and shows no header.
    Unknown,
}

/// What the new side of one file's patch has.
struct FileReading<'a> {
    path: &'a str,
    language: String,
    /// A `.toml` file whose top-level keys are settings.
    is_toml: bool,
    table: Table,
    names: Vec<PrName>,
    words: Vec<String>,
    /// Set once the rest of the added lines are test code.
    rest_is_test: bool,
    /// The item under `#[cfg(test)]` whose end has not been reached.
    test_item: Option<TestItem>,
    calls: Calls,
    /// Why not all of the file could be made out.
    unsure: BTreeSet<&'static str>,
}

impl<'a> FileReading<'a> {
    fn new(path: &'a str) -> Self {
        let language = language_of(path);
        FileReading {
            path,
            is_toml: language == "toml" && file_name(path) != "Cargo.toml",
            language,
            table: Table::Unknown,
            names: Vec::new(),
            words: Vec::new(),
            rest_is_test: false,
            test_item: None,
            calls: Calls::default(),
            unsure: BTreeSet::new(),
        }
    }

    /// `start` is the first line of the hunk's new side, `context` the text
    /// after its `@@` header.
    fn start_hunk(&mut self, start: usize, context: &str) {
        self.table = match () {
            _ if context.starts_with('[') => Table::Under,
            _ if start <= 1 => Table::Top,
            _ => Table::Unknown,
        };
        self.calls = Calls::default();
    }

    /// Note what the hunk left unfinished: nothing is carried to the next one.
    fn end_hunk(&mut self, new_side: &Lexer) {
        if self.test_item.take().is_some() {
            self.unsure
                .insert("the end of a `#[cfg(test)]` item is not shown");
        }
        if matches!(new_side.open, Open::Text { .. }) {
            self.unsure
                .insert("a string is still open at the end of a hunk");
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

    /// Read one line of the new side: `text` as the patch has it, `line` as
    /// lexed. Only an added line gives anything; an unchanged one is followed
    /// to see where test items and calls end.
    fn new_line(&mut self, text: &str, line: &Line, added: bool) {
        if self.is_toml && !line.started_inside && text.starts_with('[') {
            self.table = Table::Under;
        }
        if self.rest_is_test {
            return;
        }
        if let Some(item) = &mut self.test_item {
            if item.ends_in(&line.code) {
                self.test_item = None;
            }
            return;
        }
        if added && self.language == "rust" && !line.started_inside {
            // The whole file.
            if line.code.starts_with("#![cfg(test)]") {
                self.rest_is_test = true;
                return;
            }
            if line.code.starts_with("#[cfg(test)]") {
                let mut item = TestItem::default();
                if !item.ends_in(&line.code) {
                    self.test_item = Some(item);
                }
                return;
            }
        }
        let quiet = self.calls.follow(&line.code);
        if added {
            self.added_line(text, line, &quiet);
        }
    }

    /// `quiet` says of each literal of the line whether no user reads it.
    fn added_line(&mut self, text: &str, line: &Line, quiet: &[bool]) {
        self.words.extend(words(text).map(str::to_string));
        if self.is_toml {
            if !line.started_inside {
                if let Some(key) = toml_key(text) {
                    match self.table {
                        Table::Top => self.name(NameKind::Setting, key),
                        Table::Under => {}
                        Table::Unknown => {
                            self.unsure
                                .insert("a key was added where its table is not shown");
                        }
                    }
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
            for (i, literal) in line.literals.iter().enumerate() {
                if quiet.get(i) != Some(&true) && is_ui_text(literal) {
                    self.name(NameKind::UiString, literal);
                }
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
        // The last line of the new side that had any code.
        let mut previous = String::new();
        // Set while in a string that a lone delimiter was taken to open.
        let mut guessed_open = false;

        for raw in patch.lines() {
            if raw.starts_with("@@") {
                here.end_hunk(&new_side);
                new_side = Lexer::new(&here.language);
                old_side = Lexer::new(&here.language);
                let (start, context) = hunk_header(raw);
                line_number = start;
                here.start_hunk(start, context);
                previous.clear();
                guessed_open = false;
                continue;
            }
            let mut chars = raw.chars();
            let mark = chars.next().unwrap_or(' ');
            let text = chars.as_str();
            let mut guesses_open = false;
            match mark {
                '-' => {
                    let line = old_side.line(text);
                    self.removed_line(&here.language, here.is_toml, text, &line);
                    continue;
                }
                '+' => {}
                ' ' => {
                    // A hunk may start inside a string, and then shows its
                    // closing delimiter as if it opened one.
                    if matches!(new_side.open, Open::Nothing) {
                        if let Some(open) = lone_closing(&here.language, text) {
                            let (closes, doubtful) = read_lone_delimiter(text, &previous);
                            if closes {
                                new_side.open = open;
                                old_side.open = open;
                            }
                            guesses_open = !closes;
                            if doubtful {
                                here.unsure.insert(UNSURE_DELIMITER);
                            }
                        }
                    }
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
            // A string guessed to open should end as it began, on a line of
            // its own. Ending anywhere else, it was likely closing one.
            let still_inside =
                matches!(new_side.open, Open::Text { .. }) && line.literals.is_empty();
            if guessed_open && !still_inside {
                guessed_open = false;
                if lone_closing(&here.language, text).is_none() {
                    here.unsure.insert(UNSURE_DELIMITER);
                }
            }
            guessed_open |= guesses_open;
            here.new_line(text, &line, mark == '+');
            if !line.code.trim().is_empty() {
                previous = line.code.trim_end().to_string();
            }
        }
        here.end_hunk(&new_side);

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
        let path = here.path;
        self.unsure
            .extend(here.unsure.iter().map(|why| format!("{path}: {why}")));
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
        if let Some(first) = self.unsure.first() {
            why.push(match self.unsure.len() {
                1 => first.clone(),
                n => format!("{first} (and {} more such places)", n - 1),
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

/// Follows one Rust item to its end: a `;` outside every bracket, or the `}`
/// that closes its body. `code` has no comments or strings.
#[derive(Default)]
struct TestItem {
    depth: i32,
}

impl TestItem {
    fn ends_in(&mut self, code: &str) -> bool {
        for c in code.chars() {
            match c {
                '(' | '[' | '{' => self.depth += 1,
                ')' | ']' => self.depth -= 1,
                '}' => {
                    self.depth -= 1;
                    if self.depth <= 0 {
                        return true;
                    }
                }
                ';' if self.depth == 0 => return true,
                _ => {}
            }
        }
        false
    }
}

/// The calls open on the new side of a hunk.
#[derive(Default)]
struct Calls {
    /// For each open `(`, whether its call takes text that no user reads.
    open: Vec<bool>,
    /// The last line with code, which a line starting `.` goes on from.
    previous: String,
}

impl Calls {
    /// Follow one line, and say of each literal on it whether it is given to a
    /// call that traps, asserts, prints or logs.
    fn follow(&mut self, code: &str) -> Vec<bool> {
        let mut literals = Vec::new();
        for (at, c) in code.char_indices() {
            match c {
                '(' => {
                    let mut before = code[..at].trim_start().to_string();
                    if before.starts_with('.') {
                        before.insert_str(0, &self.previous);
                    }
                    self.open.push(is_quiet_call(&before));
                }
                ')' => {
                    self.open.pop();
                }
                LITERAL => literals.push(self.open.contains(&true)),
                _ => {}
            }
        }
        if !code.trim().is_empty() {
            self.previous = code.trim().to_string();
        }
        literals
    }
}

/// `text` without the identifier it ends with, and that identifier.
fn split_last_word(text: &str) -> (&str, &str) {
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map_or(text.len(), |(i, _)| i);
    text.split_at(start)
}

/// `text` without the `?`, `!` and `(…)` it ends with.
fn without_suffixes(mut text: &str) -> &str {
    loop {
        text = text.trim_end_matches(['?', '!']);
        if !text.ends_with(')') {
            return text;
        }
        let mut depth = 0;
        let opening = text.char_indices().rev().find(|&(_, c)| {
            depth += match c {
                ')' => 1,
                '(' => -1,
                _ => 0,
            };
            depth == 0
        });
        text = &text[..opening.map_or(0, |(i, _)| i)];
    }
}

/// Whether the call whose `(` follows `before` takes text for a developer.
fn is_quiet_call(before: &str) -> bool {
    let (mut rest, name) = split_last_word(before.trim_end());
    match name {
        "fatalError"
        | "precondition"
        | "preconditionFailure"
        | "assert"
        | "assertionFailure"
        | "print"
        | "debugPrint"
        | "NSLog"
        | "os_log"
        | "log" => true,
        // A level is logging only on a logger: any part of what it is called
        // on, as in `Self.log.error` or `Logger(…).debug`.
        "trace" | "debug" | "info" | "notice" | "warning" | "error" | "critical" | "fault" => {
            while let Some(receiver) = rest.trim_end().strip_suffix('.') {
                let (before_it, word) = split_last_word(without_suffixes(receiver));
                if is_logger(word) {
                    return true;
                }
                rest = before_it;
            }
            false
        }
        _ => false,
    }
}

/// `log`, `logger`, `appLog`, `Logger`: but not `dialog`.
fn is_logger(word: &str) -> bool {
    matches!(word, "log" | "logger" | "LOG")
        || ["Log", "Logger", "_log", "_logger"]
            .iter()
            .any(|end| word.ends_with(end))
}

/// What is open before a line that only closes a string: `"""`, `"#;`, `";`.
fn lone_closing(language: &str, text: &str) -> Option<Open> {
    let text = text.trim();
    let quotes = text.chars().take_while(|&c| c == '"').count();
    let after = &text[quotes..];
    let hashes = after.chars().take_while(|&c| c == '#').count();
    let is_lone = after[hashes..]
        .chars()
        .all(|c| matches!(c, ';' | ',' | ')' | ']' | '}'));
    let fits = match language {
        "rust" => quotes == 1,
        "swift" => quotes == 3,
        _ => false,
    };
    (fits && is_lone).then_some(Open::Text {
        hashes,
        triple: quotes == 3,
        raw: language == "rust" && hashes > 0,
    })
}

/// Whether a lone delimiter on an unchanged line is read as closing a string,
/// and whether that is in doubt. `previous` is the code line before it in the
/// hunk, or empty. Where a string could start after it, a bare quote is taken
/// to open one, which is in doubt at once after `,`, where the text of a string
/// often ends too. Any other delimiter there is an unlikely opening.
fn read_lone_delimiter(text: &str, previous: &str) -> (bool, bool) {
    let may_open = previous.ends_with(['=', '(', ',', '[', '{', '&', ':', '+', '?', '|'])
        || previous.ends_with("=>")
        || words(previous).last() == Some("return");
    if !may_open {
        return (true, false);
    }
    let bare = matches!(text.trim(), "\"" | "\"\"\"");
    (!bare, !bare || previous.ends_with(','))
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
            keys.extend(key.filter(|k| {
                !k.is_empty()
                    && !k.contains(char::is_whitespace)
                    && !(language == "rust" && is_ambient_variable(k))
            }));
        }
    }
    keys
}

/// An environment variable the system or the toolchain sets, which is no
/// setting of the program's own.
fn is_ambient_variable(name: &str) -> bool {
    matches!(
        name,
        "HOME" | "PATH" | "USER" | "SHELL" | "TZ" | "TMPDIR" | "LANG" | "CI" | "RUST_LOG"
    ) || name.starts_with("CARGO_")
        || name.starts_with("XDG_")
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
