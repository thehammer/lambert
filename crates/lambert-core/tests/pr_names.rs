//! What is read from a pull request's patches: the names it adds, the words on
//! its added lines, and whether all of it could be read.
//!
//! Every patch here is made up, in the code host's unified-hunk shape.

use lambert_core::pr_names::{read, ChangedFile, FileStatus, PrNames};
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Patches
// ---------------------------------------------------------------------------

/// One hunk from lines that carry their own ` `, `+` or `-`.
fn hunk(lines: &[&str]) -> String {
    let old = lines.iter().filter(|l| !l.starts_with('+')).count();
    let new = lines.iter().filter(|l| !l.starts_with('-')).count();
    format!("@@ -1,{old} +1,{new} @@\n{}", lines.join("\n"))
}

fn file(path: &str, status: FileStatus, patch: Option<String>) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        status,
        previous_path: None,
        patch,
    }
}

/// A modified file with these lines added.
fn adds(path: &str, lines: &[&str]) -> ChangedFile {
    let lines: Vec<String> = lines.iter().map(|l| format!("+{l}")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    file(path, FileStatus::Modified, Some(hunk(&lines)))
}

/// A modified file whose hunk is exactly these lines.
fn edits(path: &str, lines: &[&str]) -> ChangedFile {
    file(path, FileStatus::Modified, Some(hunk(lines)))
}

/// A new file with these lines.
fn new_file(path: &str, lines: &[&str]) -> ChangedFile {
    ChangedFile {
        status: FileStatus::Added,
        ..adds(path, lines)
    }
}

// ---------------------------------------------------------------------------
// Reading answers
// ---------------------------------------------------------------------------

/// A value as its serialized string.
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value).unwrap() {
        Value::String(s) => s,
        other => panic!("not a string: {other}"),
    }
}

/// The names of one kind, sorted.
fn of_kind(names: &PrNames, kind: &str) -> Vec<String> {
    let mut found: Vec<String> = names
        .names
        .iter()
        .filter(|n| tag(&n.kind) == kind)
        .map(|n| n.name.clone())
        .collect();
    found.sort();
    found
}

/// Every name as `(kind, name)`, sorted.
fn all(names: &PrNames) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = names
        .names
        .iter()
        .map(|n| (tag(&n.kind), n.name.clone()))
        .collect();
    found.sort();
    found
}

// ---------------------------------------------------------------------------
// L6-5: each kind of name
// ---------------------------------------------------------------------------

#[test]
fn a_rust_type_is_a_name_only_when_it_is_public_and_at_the_top_level() {
    let found = read(&[adds(
        "src/shelf.rs",
        &[
            "pub struct Alpha<T> {",
            "pub(crate) enum Beta {",
            "pub trait Gamma: Send {",
            "pub type Delta = u8;",
            "struct Hidden;",
            "    pub struct Nested;",
            "impl Alpha<u8> {",
            "impl Gamma for Beta {}",
        ],
    )]);

    assert_eq!(of_kind(&found, "type"), ["Alpha", "Beta", "Delta", "Gamma"]);
    assert!(found
        .names
        .iter()
        .all(|n| n.language == "rust" && n.file == "src/shelf.rs"));
}

#[test]
fn a_swift_type_is_a_name_when_it_is_top_level_not_private_and_not_an_extension() {
    let found = read(&[adds(
        "App/Shelf.swift",
        &[
            "struct Alpha: View {",
            "final class Beta {",
            "public enum Gamma {",
            "protocol Delta {",
            "actor Epsilon {",
            "typealias Zeta = Int",
            "private struct Hidden {",
            "fileprivate final class Buried {",
            "extension Alpha {",
            "    struct Nested {",
        ],
    )]);

    assert_eq!(
        of_kind(&found, "type"),
        ["Alpha", "Beta", "Delta", "Epsilon", "Gamma", "Zeta"]
    );
    assert!(found.names.iter().all(|n| n.language == "swift"));
}

#[test]
fn a_function_is_a_name_when_it_is_free_at_the_top_level_and_rust_needs_pub() {
    let found = read(&[
        adds(
            "src/archive.rs",
            &[
                "pub fn load_archive() -> u8 {",
                "pub async fn send_digest() {}",
                "fn private_helper() {}",
                "    pub fn method_name(&self) {}",
            ],
        ),
        adds(
            "App/Archive.swift",
            &[
                "func pruneArchive() {",
                "public func sendReport() async {",
                "    func insideAType() {}",
            ],
        ),
    ]);

    assert_eq!(
        of_kind(&found, "function"),
        ["load_archive", "pruneArchive", "sendReport", "send_digest"]
    );
}

#[test]
fn a_file_the_pr_adds_is_a_name_by_its_full_path_and_a_changed_one_is_not() {
    let found = read(&[
        new_file("web/panels/shelf.ts", &["const a = 1;"]),
        new_file("scripts/Makefile", &["all:"]),
        adds("src/lib.rs", &["mod shelf;"]),
    ]);

    assert_eq!(
        of_kind(&found, "file"),
        ["scripts/Makefile", "web/panels/shelf.ts"]
    );
    let language = |path: &str| {
        let name = found.names.iter().find(|n| n.file == path).unwrap();
        name.language.clone()
    };
    assert_eq!(language("web/panels/shelf.ts"), "ts");
    assert_eq!(language("scripts/Makefile"), "other");
}

#[test]
fn a_swift_text_of_three_words_or_more_is_a_ui_string_and_a_shorter_one_is_not() {
    let found = read(&[
        adds(
            "App/Shelf.swift",
            &[
                "    Text(\"Save the whole shelf\")",
                "    Button(\"Save shelf\") {}",
                "    Label(\"Done\", systemImage: \"checkmark\")",
            ],
        ),
        adds("src/shelf.rs", &["    log(\"saved the whole shelf\");"]),
    ]);

    assert_eq!(of_kind(&found, "ui_string"), ["Save the whole shelf"]);
}

#[test]
fn a_key_read_from_app_storage_user_defaults_or_the_environment_is_a_setting() {
    let found = read(&[
        adds(
            "App/Prefs.swift",
            &[
                "    @AppStorage(\"showArchivedShelves\") private var show = false",
                "    UserDefaults.standard.set(true, forKey: \"didSeeTour\")",
            ],
        ),
        adds(
            "src/prefs.rs",
            &["    let dir = std::env::var(\"SHELF_CACHE_DIR\");"],
        ),
    ]);

    assert_eq!(
        of_kind(&found, "setting"),
        ["SHELF_CACHE_DIR", "didSeeTour", "showArchivedShelves"]
    );
}

#[test]
fn a_new_top_level_key_of_a_toml_file_is_a_setting_but_not_one_of_a_cargo_manifest() {
    let found = read(&[
        new_file(
            "config/app.toml",
            &[
                "retry_limit = 3",
                "# poll_ghost = 1",
                "[server]",
                "listen_port = 80",
            ],
        ),
        new_file("crates/shelf/Cargo.toml", &["resolver = \"2\""]),
        edits(
            "config/jobs.toml",
            &["-batch_size = 10", "+batch_size = 20", "+drain_seconds = 5"],
        ),
    ]);

    assert_eq!(of_kind(&found, "setting"), ["drain_seconds", "retry_limit"]);
}

// ---------------------------------------------------------------------------
// L6-3: what is not a name
// ---------------------------------------------------------------------------

#[test]
fn a_name_the_same_pr_also_removes_is_a_move_and_is_dropped() {
    let found = read(&[
        edits(
            "src/old.rs",
            &["-pub struct Ledger {", "-pub fn load_ledger() {}"],
        ),
        adds(
            "src/moved.rs",
            &[
                "pub struct Ledger {",
                "pub fn load_ledger() {}",
                "pub struct Fresh;",
            ],
        ),
    ]);

    assert_eq!(all(&found), [("type".to_string(), "Fresh".to_string())]);
}

#[test]
fn comments_and_the_inside_of_multi_line_strings_give_no_names() {
    let found = read(&[
        adds(
            "src/sample.rs",
            &[
                "// let dir = std::env::var(\"COMMENT_KEY\");",
                "/*",
                "pub struct InBlockComment;",
                "*/",
                "const SAMPLE: &str = r#\"",
                "pub struct InRustString;",
                "\"#;",
                "pub struct RealRust;",
            ],
        ),
        adds(
            "App/Sample.swift",
            &[
                "    // Text(\"This is only a comment\")",
                "let sample = \"\"\"",
                "struct InSwiftString {}",
                "\"\"\"",
                "struct RealSwift {}",
            ],
        ),
        edits(
            "App/Older.swift",
            &[" let older = \"\"\"", "+struct InOlderString {}", " \"\"\""],
        ),
    ]);

    assert_eq!(
        all(&found),
        [
            ("type".to_string(), "RealRust".to_string()),
            ("type".to_string(), "RealSwift".to_string()),
        ]
    );
}

#[test]
fn nothing_in_a_test_file_is_a_name_or_an_added_word() {
    for path in [
        "tests/shelf.rs",
        "App/ShelfTests.swift",
        "App/ShelfTest.swift",
        "App/ShelfMocks.swift",
        "AppTests/Support.swift",
    ] {
        let line = if path.ends_with(".rs") {
            "pub struct Ghost;"
        } else {
            "struct Ghost {}"
        };

        let found = read(&[new_file(path, &[line])]);

        assert_eq!(all(&found), [], "{path}");
        assert!(!found.added_words.contains("Ghost"), "{path}");
        assert_eq!(found.partial, None, "{path}");
    }
}

#[test]
fn everything_after_an_added_cfg_test_in_a_rust_patch_is_test_code() {
    let found = read(&[adds(
        "src/shelf.rs",
        &[
            "pub struct Shelf;",
            "#[cfg(test)]",
            "mod tests {",
            "}",
            "pub struct Ghost;",
        ],
    )]);

    assert_eq!(all(&found), [("type".to_string(), "Shelf".to_string())]);
}

#[test]
fn lock_files_and_generated_files_are_skipped() {
    let found = read(&[
        new_file("Cargo.lock", &["version = 3"]),
        new_file("web/package-lock.json", &["{}"]),
        file("yarn.lock", FileStatus::Modified, None),
        new_file(
            "src/schema.generated.rs",
            &["// @generated", "pub struct Ghost;"],
        ),
    ]);

    assert_eq!(all(&found), []);
    assert_eq!(found.partial, None);
}

// ---------------------------------------------------------------------------
// L6-7: what could not be read
// ---------------------------------------------------------------------------

#[test]
fn a_changed_file_with_no_patch_makes_the_result_partial() {
    for status in [FileStatus::Added, FileStatus::Modified] {
        let found = read(&[
            adds("src/a.rs", &["pub struct Read;"]),
            file("src/huge.rs", status, None),
        ]);

        assert!(found.partial.is_some());
        assert_eq!(of_kind(&found, "type"), ["Read"], "what was read is kept");
    }
}

#[test]
fn a_removed_file_an_image_or_a_pure_rename_with_no_patch_is_not_partial() {
    let renamed = ChangedFile {
        previous_path: Some("src/before.rs".to_string()),
        ..file("src/after.rs", FileStatus::Renamed, None)
    };

    let found = read(&[
        file("src/gone.rs", FileStatus::Removed, None),
        file("art/logo.png", FileStatus::Modified, None),
        renamed,
    ]);

    assert_eq!(found.partial, None);
}

// ---------------------------------------------------------------------------
// L6-4: added words
// ---------------------------------------------------------------------------

#[test]
fn every_identifier_on_an_added_line_is_an_added_word() {
    let found = read(&[edits(
        "src/shelf.rs",
        &[
            " let context_word = 0;",
            "-let removed_word = 1;",
            "+    pub entries: Vec<Ledger>,",
        ],
    )]);

    for word in ["entries", "Vec", "Ledger"] {
        assert!(
            found.added_words.contains(word),
            "{word}: {:?}",
            found.added_words
        );
    }
    assert!(!found.added_words.contains("context_word"));
    assert!(!found.added_words.contains("removed_word"));
}

#[test]
fn more_than_20000_added_words_are_cut_off_and_make_the_result_partial() {
    let lines: Vec<String> = (0..20_001).map(|i| format!("let word_{i};")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();

    let found = read(&[adds("src/big.rs", &lines)]);

    assert!(found.partial.is_some());
    assert!(found.added_words.len() <= 20_000);
}

// ---------------------------------------------------------------------------
// A host stores what was read
// ---------------------------------------------------------------------------

#[test]
fn what_was_read_survives_being_stored_and_read_back() {
    let found = read(&[
        new_file("App/Shelf.swift", &["    Text(\"Save the whole shelf\")"]),
        file("src/huge.rs", FileStatus::Modified, None),
    ]);

    let stored = serde_json::to_value(&found).unwrap();
    let back: PrNames = serde_json::from_value(stored.clone()).unwrap();

    assert_eq!(serde_json::to_value(&back).unwrap(), stored);
    assert_eq!(of_kind(&back, "ui_string"), ["Save the whole shelf"]);
    assert!(back.partial.is_some());
}
