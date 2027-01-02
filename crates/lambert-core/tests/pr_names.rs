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

/// Whether any added word comes from something the test calls a ghost.
fn has_ghost_word(names: &PrNames) -> bool {
    names
        .added_words
        .iter()
        .any(|w| w.to_lowercase().contains("ghost"))
}

/// The one name of a patch whose test code was left out and the rest read.
fn only_the_registry() -> Vec<(String, String)> {
    vec![("type".to_string(), "OfferRegistry".to_string())]
}

#[test]
fn an_added_cfg_test_skips_only_the_item_it_is_on_and_what_follows_is_read() {
    let items: &[(&str, &[&str])] = &[
        (
            "a module kept in another file",
            &["#[cfg(test)]", "mod ghost_tests;"],
        ),
        (
            "the attribute on the item's line",
            &["#[cfg(test)] mod ghost_tests;"],
        ),
        ("an import", &["#[cfg(test)]", "use crate::ghost::Ghost;"]),
        (
            "an import of a brace list over several lines",
            &[
                "#[cfg(test)]",
                "use crate::{",
                "    ghost::Ghost,",
                "    ghost::GhostTwo,",
                "};",
            ],
        ),
        (
            "a constant",
            &["#[cfg(test)]", "const GHOST: [u8; 2] = [1, 2];"],
        ),
        (
            "a constant over several lines",
            &[
                "#[cfg(test)]",
                "const GHOST: [u8; 2] = [",
                "    1,",
                "    2,",
                "];",
            ],
        ),
        (
            "a struct",
            &[
                "#[cfg(test)]",
                "pub struct Ghost {",
                "    ghost_field: u8,",
                "}",
            ],
        ),
        (
            "a function whose signature is over several lines",
            &[
                "#[cfg(test)]",
                "pub fn ghost_helper(",
                "    ghost_input: [u8; 2],",
                ") {",
                "    ghost_call();",
                "}",
            ],
        ),
        (
            "a module",
            &[
                "#[cfg(test)]",
                "mod tests {",
                "    use super::*;",
                "",
                "    fn ghost_case() {",
                "        ghost_call();",
                "    }",
                "}",
            ],
        ),
        (
            "an item under several attributes",
            &[
                "#[cfg(test)]",
                "#[allow(dead_code)]",
                "#[derive(Debug)]",
                "pub struct Ghost;",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, item) in items {
        let mut lines = item.to_vec();
        lines.push("pub struct OfferRegistry;");

        let found = read(&[adds("src/shelf.rs", &lines)]);

        if all(&found) != only_the_registry() || has_ghost_word(&found) || found.partial.is_some() {
            wrong.push((*what, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_declaration_in_a_later_hunk_than_an_added_cfg_test_item_is_read() {
    let patch = "@@ -1,0 +1,2 @@\n+#[cfg(test)]\n+mod tests;\n\
                 @@ -20,0 +23,1 @@\n+pub struct OfferRegistry;";

    let found = read(&[file(
        "src/shelf.rs",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(all(&found), only_the_registry());
    assert_eq!(found.partial, None);
}

#[test]
fn braces_in_strings_chars_and_comments_do_not_move_the_end_of_a_test_item() {
    let found = read(&[adds(
        "src/shelf.rs",
        &[
            "#[cfg(test)]",
            "mod tests {",
            "    const CLOSE: &str = \"}\";",
            "    const OPEN: char = '{';",
            "    const QUOTE: char = '\"';",
            "    // a stray } brace {",
            "    /* { */",
            "    const RAW: &str = r#\"}}} \"quoted\" {\"#;",
            "    fn ghost_case<'a>(ghost: &'a str) {}",
            "}",
            "pub struct OfferRegistry;",
        ],
    )]);

    assert_eq!(all(&found), only_the_registry());
    assert!(!has_ghost_word(&found), "{:?}", found.added_words);
    assert_eq!(found.partial, None);
}

#[test]
fn unchanged_lines_count_when_finding_where_a_test_item_ends() {
    let patches: &[(&str, &[&str])] = &[
        (
            "the item was there already",
            &["+#[cfg(test)]", " mod tests;", "+pub struct OfferRegistry;"],
        ),
        (
            "the closing brace was there already",
            &[
                "+#[cfg(test)]",
                "+mod tests {",
                "+    fn ghost_case() {}",
                " }",
                "+pub struct OfferRegistry;",
            ],
        ),
        (
            "a removed brace ends nothing",
            &[
                "+#[cfg(test)]",
                "+mod tests {",
                "-}",
                "+    fn ghost_case() {}",
                "+}",
                "+pub struct OfferRegistry;",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, lines) in patches {
        let found = read(&[edits("src/shelf.rs", lines)]);

        if all(&found) != only_the_registry() || has_ghost_word(&found) || found.partial.is_some() {
            wrong.push((*what, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_test_item_whose_end_is_not_in_the_hunk_makes_the_result_partial() {
    let cut_off: &[(&str, &[&str])] = &[
        (
            "a module left open",
            &["#[cfg(test)]", "mod tests {", "    fn ghost_case() {}"],
        ),
        ("only the attribute", &["#[cfg(test)]"]),
        (
            "an import left open",
            &["#[cfg(test)]", "use crate::{", "    ghost::Ghost,"],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, item) in cut_off {
        let mut lines = vec!["pub struct OfferRegistry;"];
        lines.extend_from_slice(item);

        let found = read(&[adds("src/shelf.rs", &lines)]);

        if all(&found) != only_the_registry() || found.partial.is_none() {
            wrong.push((*what, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_test_item_left_open_by_one_hunk_does_not_hide_the_next_hunk() {
    let patch = "@@ -1,0 +1,3 @@\n+#[cfg(test)]\n+mod tests {\n+    fn ghost_case() {}\n\
                 @@ -40,0 +44,1 @@\n+pub struct OfferRegistry;";

    let found = read(&[file(
        "src/shelf.rs",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(all(&found), only_the_registry());
    assert!(found.partial.is_some());
}

#[test]
fn a_cfg_test_for_the_whole_file_makes_all_of_it_test_code() {
    let patch = "@@ -0,0 +1,3 @@\n+#![cfg(test)]\n+mod ghost_helpers;\n+pub struct Ghost;\n\
                 @@ -20,0 +24,1 @@\n+pub struct LaterGhost;";

    let found = read(&[file(
        "src/support.rs",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(all(&found), []);
    assert!(!has_ghost_word(&found), "{:?}", found.added_words);
    assert_eq!(found.partial, None);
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

// ---------------------------------------------------------------------------
// Texts that no user sees
// ---------------------------------------------------------------------------

/// The UI strings read from one Swift hunk of these lines, sorted.
fn ui_strings(lines: &[&str]) -> Vec<String> {
    of_kind(&read(&[edits("App/Offers.swift", lines)]), "ui_string")
}

#[test]
fn a_text_given_to_an_assertion_a_print_or_a_logger_is_not_a_ui_string() {
    let lines = [
        "+    fatalError(\"Could not load the offer\")",
        "+    fatalError(\"init(coder:) has not been implemented\")",
        "+    precondition(ready, \"The offer must be loaded\")",
        "+    preconditionFailure(\"The offer was never loaded\")",
        "+    assert(count > 0, \"There must be an offer\")",
        "+    assertionFailure(\"This should never happen here\")",
        "+    print(\"Loaded the offer list\")",
        "+    NSLog(\"Loaded the offer list\")",
        "+    os_log(\"Loaded the offer list\", log: .default)",
        "+    logger.info(\"Loaded the offer list\")",
        "+    logger.error(\"Loaded \\(count) offers for this user\")",
        "+    Self.log.error(\"Could not load the offer\")",
        "+    Logger(subsystem: \"x\", category: \"y\").debug(\"Loaded the offer list\")",
    ];
    let read_as_ui: Vec<&str> = lines
        .iter()
        .filter(|line| !ui_strings(&[line]).is_empty())
        .copied()
        .collect();
    assert!(read_as_ui.is_empty(), "{read_as_ui:#?}");
}

#[test]
fn such_a_text_on_its_own_line_of_a_call_over_several_lines_is_not_a_ui_string() {
    let calls: &[&[&str]] = &[
        &[
            "+    fatalError(",
            "+        \"Could not load the offer\"",
            "+    )",
        ],
        &[
            "+    assert(",
            "+        offers.count > 0,",
            "+        \"There must be an offer\"",
            "+    )",
        ],
        &[
            "+    logger.info(",
            "+        \"Loaded the offer list\"",
            "+    )",
        ],
        &[
            "+    Logger(subsystem: \"x\", category: \"y\").debug(",
            "+        \"Loaded the offer list\"",
            "+    )",
        ],
        &[
            "     logger.info(",
            "+        \"Loaded the offer list\"",
            "     )",
        ],
    ];
    let read_as_ui: Vec<&&[&str]> = calls.iter().filter(|c| !ui_strings(c).is_empty()).collect();
    assert!(read_as_ui.is_empty(), "{read_as_ui:#?}");
}

#[test]
fn a_ui_text_on_the_same_line_as_a_logged_one_is_still_read() {
    for line in [
        "+    print(\"Opened the offer screen\"); Text(\"Save the whole offer\")",
        "+    Button(\"Save the whole offer\") { logger.info(\"Tapped the save button\") }",
    ] {
        assert_eq!(ui_strings(&[line]), ["Save the whole offer"], "{line}");
    }
}

#[test]
fn a_ui_text_on_a_line_after_a_logging_call_is_still_read() {
    let patches: &[&[&str]] = &[
        &[
            "+    logger.info(\"Loaded the offer (see the log)\")",
            "+    Text(\"Save the whole offer\")",
        ],
        &[
            "+    fatalError(",
            "+        \"done\"",
            "+    )",
            "+    Text(\"Save the whole offer\")",
        ],
        &[
            "+    print(offers)",
            "+    Text(",
            "+        \"Save the whole offer\"",
            "+    )",
        ],
    ];
    for lines in patches {
        assert_eq!(ui_strings(lines), ["Save the whole offer"], "{lines:?}");
    }
}

#[test]
fn a_text_shown_by_a_dialog_is_a_ui_string_though_the_call_is_named_error() {
    for lines in [
        vec!["+    dialog.error(\"Could not save the offer\")"],
        vec![
            "+    dialog.error(",
            "+        \"Could not save the offer\"",
            "+    )",
        ],
    ] {
        assert_eq!(
            ui_strings(&lines),
            ["Could not save the offer"],
            "{lines:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Environment variables every program reads
// ---------------------------------------------------------------------------

/// The settings read from one added Rust line per variable.
fn env_settings(read_by: &str, variables: &[&str]) -> Vec<String> {
    let lines: Vec<String> = variables
        .iter()
        .map(|v| format!("    let value = std::env::{read_by}(\"{v}\");"))
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    of_kind(&read(&[adds("src/prefs.rs", &lines)]), "setting")
}

#[test]
fn reading_a_variable_the_system_or_the_toolchain_sets_is_not_a_setting() {
    let ambient = [
        "HOME",
        "PATH",
        "USER",
        "SHELL",
        "TZ",
        "TMPDIR",
        "LANG",
        "CI",
        "RUST_LOG",
        "CARGO_MANIFEST_DIR",
        "CARGO_PKG_VERSION",
        "XDG_CONFIG_HOME",
        "XDG_RUNTIME_DIR",
    ];
    for read_by in ["var", "var_os"] {
        assert_eq!(
            env_settings(read_by, &ambient),
            Vec::<String>::new(),
            "{read_by}"
        );
    }
}

#[test]
fn reading_any_other_variable_is_a_setting_even_when_its_name_is_close_to_one_of_those() {
    let own = [
        "CARGOSHIP_URL",
        "CI_TOKEN",
        "HOMEPAGE_URL",
        "LANGUAGE_PACK",
        "SHELF_PATH",
        "USERNAME",
    ];

    assert_eq!(env_settings("var", &own), own);
}

// ---------------------------------------------------------------------------
// Hunks that start or end inside a string
// ---------------------------------------------------------------------------

#[test]
fn a_declaration_after_the_closing_line_of_a_string_opened_above_the_hunk_is_read() {
    let patches: &[(&str, &[&str])] = &[
        ("App/Offers.swift", &[" \"\"\"", "+struct OfferRegistry {}"]),
        (
            "App/Offers.swift",
            &[
                " and these are its last words.",
                "     \"\"\"",
                "+struct OfferRegistry {}",
            ],
        ),
        ("src/offers.rs", &[" \"#;", "+pub struct OfferRegistry;"]),
        (
            "src/offers.rs",
            &[
                " and these are its last words",
                " \"#;",
                "+pub struct OfferRegistry;",
            ],
        ),
        ("src/offers.rs", &[" \";", "+pub struct OfferRegistry;"]),
        (
            "src/offers.rs",
            &[
                " and these are its last words",
                " \";",
                "+pub struct OfferRegistry;",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (path, lines) in patches {
        let found = read(&[edits(path, lines)]);

        if all(&found) != only_the_registry() {
            wrong.push((*path, *lines, all(&found)));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The names of a hunk that adds the registry type and its label function.
fn registry_and_label() -> Vec<(String, String)> {
    vec![
        ("function".to_string(), "default_label".to_string()),
        ("type".to_string(), "OfferRegistry".to_string()),
    ]
}

/// What follows a closing delimiter when a type and a function are added after
/// it, the function holding a quoted text.
const ADDED_AFTER_THE_STRING: [&str; 5] = [
    "+pub struct OfferRegistry;",
    "+",
    "+pub fn default_label() -> &'static str {",
    "+    \"offers\"",
    "+}",
];

#[test]
fn a_lone_closing_delimiter_closes_a_string_though_unchanged_code_follows_it() {
    let patch = "@@ -40,3 +40,8 @@\n     \"#\n }\n \n+pub struct OfferRegistry;\n+\n\
                 +pub fn default_label() -> &'static str {\n+    \"offers\"\n+}";

    let found = read(&[file(
        "src/offers.rs",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(all(&found), registry_and_label(), "{:?}", found.partial);
    assert_eq!(found.partial, None);
}

#[test]
fn a_lone_closing_delimiter_of_any_shape_closes_a_string_opened_above_the_hunk() {
    let befores: &[&[&str]] = &[
        &["     \"#,", "     )", " }"],
        &["     \"#", " }"],
        &["     \");", " }"],
        &["     \"", " }"],
        &[" and these are its last words", " \"#;", " }"],
    ];
    let mut wrong = Vec::new();
    for before in befores {
        let mut lines = before.to_vec();
        lines.extend(ADDED_AFTER_THE_STRING);

        let found = read(&[edits("src/offers.rs", &lines)]);

        if all(&found) != registry_and_label() || found.partial.is_some() {
            wrong.push((*before, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_added_line_that_declares_nothing_may_stand_between_a_closing_delimiter_and_a_type() {
    let patches: &[(&str, &str, &str, &str)] = &[
        (
            "src/offers.rs",
            " \"#;",
            "+use crate::shelf::Shelf;",
            "+pub struct OfferRegistry;",
        ),
        (
            "src/offers.rs",
            " \"#;",
            "+impl Shelf {}",
            "+pub struct OfferRegistry;",
        ),
        (
            "App/Offers.swift",
            " \"\"\"",
            "+import Foundation",
            "+struct OfferRegistry {}",
        ),
    ];
    let mut wrong = Vec::new();
    for (path, closing, between, declared) in patches {
        let found = read(&[edits(path, &[closing, between, declared])]);

        if all(&found) != only_the_registry() || found.partial.is_some() {
            wrong.push((*path, *between, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_multi_line_string_that_opens_inside_the_hunk_still_hides_its_text() {
    let openings: &[&[&str]] = &[
        &[" const SAMPLE: &str = r#\"", "+pub struct Ghost;", " \"#;"],
        &[
            " const SAMPLE: &str =",
            "     \"",
            "+pub struct Ghost;",
            "     \";",
        ],
        &["     log(", "     \"", "+pub struct Ghost;", "     \");"],
    ];
    let mut wrong = Vec::new();
    for opening in openings {
        let mut lines = opening.to_vec();
        lines.push("+pub struct OfferRegistry;");

        let found = read(&[edits("src/offers.rs", &lines)]);

        if all(&found) != only_the_registry() || found.partial.is_some() {
            wrong.push((*opening, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_lone_delimiter_that_could_open_or_close_a_string_makes_the_result_partial() {
    let mut wrong = Vec::new();
    for before in [
        " first, second,",
        " the total is the sum of (",
        " the label =",
    ] {
        let mut lines = vec![before, "     \"#", " }"];
        lines.extend(ADDED_AFTER_THE_STRING);

        let found = read(&[edits("src/offers.rs", &lines)]);

        if found.partial.is_none() {
            wrong.push((before, all(&found)));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_bare_quote_taken_to_open_a_string_that_does_not_end_on_its_own_line_is_partial() {
    for before in [" the total is (", " where id ="] {
        let mut lines = vec![before, " \"", " }"];
        lines.extend(ADDED_AFTER_THE_STRING);

        let found = read(&[edits("src/offers.rs", &lines)]);

        assert!(found.partial.is_some(), "{before}: {:?}", all(&found));
    }
}

#[test]
fn a_bare_quote_after_an_opening_bracket_opens_a_string() {
    for before in [
        " const LINES: &[&str] = &[",
        "         _ =>",
        " fn help() -> &'static str {",
    ] {
        let found = read(&[edits(
            "src/offers.rs",
            &[
                before,
                "     \"",
                "+pub struct Ghost;",
                "     \",",
                "+pub struct OfferRegistry;",
                "+const LABEL: &str = \"offers\";",
            ],
        )]);

        assert_eq!(all(&found), only_the_registry(), "{before}");
        assert_eq!(found.partial, None, "{before}");
    }
}

#[test]
fn a_lone_triple_quote_after_a_line_ending_in_equals_or_a_parenthesis_opens_a_string() {
    for opener in [" let sample =", "     Text("] {
        let found = read(&[edits(
            "App/Offers.swift",
            &[
                opener,
                " \"\"\"",
                "+struct Ghost {}",
                " \"\"\"",
                "+struct OfferRegistry {}",
            ],
        )]);

        assert_eq!(all(&found), only_the_registry(), "{opener}");
        assert_eq!(found.partial, None, "{opener}");
    }
}

#[test]
fn a_string_still_open_at_the_end_of_a_hunk_makes_the_result_partial() {
    let open: &[(&str, &[&str])] = &[
        (
            "App/Offers.swift",
            &["+let sample = \"\"\"", "+struct Ghost {}"],
        ),
        (
            "src/offers.rs",
            &["+const SAMPLE: &str = r#\"", "+pub struct Ghost;"],
        ),
        (
            "src/offers.rs",
            &[
                "+const SAMPLE: &str = \"first line \\",
                "+pub struct Ghost;",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (path, lines) in open {
        let found = read(&[edits(path, lines)]);

        if !all(&found).is_empty() || found.partial.is_none() {
            wrong.push((*path, *lines, all(&found), found.partial));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_string_left_open_by_one_hunk_is_partial_though_a_later_hunk_reads_well() {
    let patch = "@@ -1,0 +1,2 @@\n+let sample = \"\"\"\n+struct Ghost {}\n\
                 @@ -40,0 +43,1 @@\n+struct OfferRegistry {}";

    let found = read(&[file(
        "App/Offers.swift",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(all(&found), only_the_registry());
    assert!(found.partial.is_some());
}

// ---------------------------------------------------------------------------
// TOML hunks that do not show which table they are in
// ---------------------------------------------------------------------------

/// A `.toml` file with one hunk of these lines whose new side starts at `start`.
fn toml_at(start: usize, after_header: &str, lines: &[&str]) -> ChangedFile {
    let old = lines.iter().filter(|l| !l.starts_with('+')).count();
    let new = lines.iter().filter(|l| !l.starts_with('-')).count();
    let patch = format!(
        "@@ -{start},{old} +{start},{new} @@{after_header}\n{}",
        lines.join("\n")
    );
    file("config/jobs.toml", FileStatus::Modified, Some(patch))
}

#[test]
fn a_toml_key_in_a_hunk_below_the_top_with_no_table_header_in_view_is_not_a_setting() {
    let hunks: &[(&str, &[&str])] = &[
        ("", &[" batch_size = 10", "+drain_seconds = 5"]),
        (" batch_size = 10", &["+drain_seconds = 5"]),
        (
            "",
            &[" batch_size = 10", "+drain_seconds = 5", " ", " [server]"],
        ),
    ];
    for (after_header, lines) in hunks {
        let found = read(&[toml_at(40, after_header, lines)]);

        assert_eq!(all(&found), [], "{after_header:?} {lines:?}");
        assert!(found.partial.is_some(), "{after_header:?} {lines:?}");
    }
}

#[test]
fn only_the_hunk_at_the_top_of_a_toml_file_gives_settings() {
    let patch = "@@ -1,1 +1,2 @@\n batch_size = 10\n+drain_seconds = 5\n\
                 @@ -40,1 +41,2 @@\n port = 80\n+poll_limit = 3";

    let found = read(&[file(
        "config/jobs.toml",
        FileStatus::Modified,
        Some(patch.to_string()),
    )]);

    assert_eq!(of_kind(&found, "setting"), ["drain_seconds"]);
}
