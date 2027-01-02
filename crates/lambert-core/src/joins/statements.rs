//! Reading who is said to do the work of a link.
//!
//! A **link statement** is a line in which another node is the subject of a
//! connecting word, and something is named in code: "the hook `Bar.onTap`,
//! which `shell` supplies", "side-bar connects `onTap` to `showMenu`".
//!
//! All the words and rules are in this file:
//!
//! - **A reference** is a node's full id, or its last part when only one node
//!   of the plan has that last part. One plain word (`shell`) counts only in
//!   backticks, as it may be just a word, and never after "a" or "an".
//! - **A connecting word** is one of [`VERBS`], in any tense, used as a verb:
//!   "the wire format" and "a server setting" connect nothing. Its subject is
//!   the reference just before it, with nothing but [`BETWEEN`] words in the
//!   way, the reference before "which" or "that", or the one after "by".
//! - **A code name** is a name some node of the plan declares, or a word with
//!   `.`, `::`, `()` or a capital inside it. Names are compared by their last
//!   part.
//! - **The names of a statement** are those after the connecting word, in the
//!   same clause and at most [`MAX_WORDS_TO_NAME`] plain words on, and, for
//!   "which" and the passive, the nearest ones before it.
//! - A clause with a [`NEGATIONS`] word, or that starts with "if", says nothing.
//!
//! A sentence these rules do not follow is missed rather than guessed at.
//!
//! That is right for finding a link and wrong for closing one: a task's line
//! that leaves the work to another node, and is not read so, hides the link.
//! [`Vocabulary::hands_off`] therefore reads loosely. Any word that may be
//! another node, before any form of a connecting verb or after its "by", is
//! enough.

use std::collections::{BTreeSet, HashMap, HashSet};

/// The forms of a connecting verb, and the word that must follow it. The past
/// form is also the passive.
struct Verb {
    bare: &'static str,
    third: &'static str,
    ing: &'static str,
    past: &'static str,
    particle: Option<&'static str>,
    /// Two names after it are two things, not the two ends of one link.
    apart: bool,
}

impl Verb {
    fn has_form(&self, word: &Word) -> bool {
        is_one_of(word, &[self.bare, self.third, self.ing, self.past])
    }
}

const fn verb([bare, third, ing]: [&'static str; 3], past: &'static str) -> Verb {
    Verb {
        bare,
        third,
        ing,
        past,
        particle: None,
        apart: false,
    }
}

static VERBS: [Verb; 7] = [
    Verb {
        apart: true,
        ..verb(["supply", "supplies", "supplying"], "supplied")
    },
    Verb {
        apart: true,
        ..verb(["provide", "provides", "providing"], "provided")
    },
    verb(["connect", "connects", "connecting"], "connected"),
    verb(["wire", "wires", "wiring"], "wired"),
    verb(["set", "sets", "setting"], "set"),
    Verb {
        particle: Some("in"),
        apart: true,
        ..verb(["fill", "fills", "filling"], "filled")
    },
    Verb {
        particle: Some("up"),
        ..verb(["hook", "hooks", "hooking"], "hooked")
    },
];

/// Words that may stand between a subject and its connecting word.
const BETWEEN: [&str; 24] = [
    "will", "shall", "must", "should", "also", "then", "now", "later", "already", "itself", "to",
    "has", "have", "had", "is", "are", "was", "were", "be", "been", "being", "do", "does", "did",
];
/// Out of [`BETWEEN`], those that make a bare form a verb: "to wire".
const BEFORE_BARE: [&str; 8] = ["will", "shall", "must", "should", "to", "do", "does", "did"];
/// Out of [`BETWEEN`], those that make an "-ing" form a verb: "is wiring".
const BEFORE_ING: [&str; 7] = ["is", "are", "was", "were", "be", "been", "being"];
/// Words that make the next one a noun.
const DETERMINERS: [&str; 14] = [
    "a", "an", "the", "its", "their", "our", "your", "this", "these", "those", "each", "every",
    "any", "another",
];
/// Out of [`BETWEEN`], those that say one thing came before: "`x` is supplied".
const ONE_THING: [&str; 3] = ["is", "was", "has"];
/// Words that make the next node no subject: "a tap on a row from `panel` sets".
const PREPOSITIONS: [&str; 11] = [
    "of", "from", "in", "on", "to", "with", "for", "by", "at", "into", "via",
];
/// Words that start a clause, so that a "not" before them is not about it.
const CLAUSE_STARTS: [&str; 15] = [
    "which", "that", "who", "and", "but", "so", "because", "when", "whenever", "while", "where",
    "once", "until", "after", "before",
];
/// Out of [`CLAUSE_STARTS`], those whose clause may have the same subject as the
/// one before: "`panel` draws the rows and connects `x`".
const SAME_SUBJECT: [&str; 2] = ["and", "but"];
const ARTICLES: [&str; 3] = ["a", "an", "the"];
const LINKING: [&str; 2] = ["and", "or"];
/// Words that only say what kind of node a reference is.
const KINDS: [&str; 4] = ["goal", "task", "node", "the"];
const RELATIVE: [&str; 3] = ["which", "that", "who"];
const NEGATIONS: [&str; 9] = [
    "not", "never", "no", "cannot", "nor", "neither", "without", "nothing", "nobody",
];
/// Words that end the part of a clause that says what is connected.
const ENDS: [&str; 24] = [
    "so", "because", "when", "whenever", "while", "where", "which", "that", "if", "once", "until",
    "unless", "after", "before", "but", "then", "for", "in", "on", "using", "via", "by", "as",
    "instead",
];
/// Words with a capital inside that are not code.
const NOT_CODE: [&str; 8] = [
    "GitHub",
    "GitLab",
    "JavaScript",
    "TypeScript",
    "iOS",
    "macOS",
    "iPad",
    "iPhone",
];
/// Endings that make a dotted word a file name.
const FILE_ENDINGS: [&str; 20] = [
    "rs", "swift", "py", "ts", "tsx", "js", "jsx", "go", "rb", "php", "java", "kt", "md", "json",
    "jsonl", "toml", "yml", "yaml", "html", "css",
];
/// How many plain words may stand between a name and the "which" about it.
const MAX_WORDS_AFTER_NAME: usize = 2;
/// How many words after "by" may hold who it is: "by its sibling `panel`".
const WORDS_AFTER_BY: usize = 3;
/// How many plain words may stand between a connecting word and its names.
const MAX_WORDS_TO_NAME: usize = 6;

/// What a plan's lines are read against.
pub(super) struct Vocabulary {
    root_id: String,
    /// Every full id, by its last part.
    ids: HashMap<String, Vec<String>>,
    /// The last part of every name a node declares.
    declared: HashSet<String>,
}

/// One thing a line says: `subject` connects `names`, or, `negated`, does not.
#[derive(Debug, PartialEq)]
pub(super) struct Said {
    pub subject: String,
    pub names: BTreeSet<String>,
    /// Each name is a thing of its own, so each may have its own maker.
    pub apart: bool,
    pub negated: bool,
}

impl Vocabulary {
    pub fn new<'a>(
        root_id: &str,
        ids: impl Iterator<Item = &'a str>,
        declared: impl Iterator<Item = &'a str>,
    ) -> Self {
        let mut by_last_part: HashMap<String, Vec<String>> = HashMap::new();
        for id in ids {
            by_last_part
                .entry(last_part(id).to_string())
                .or_default()
                .push(id.to_string());
        }
        Vocabulary {
            root_id: root_id.to_string(),
            ids: by_last_part,
            declared: declared.map(name_of).filter(|n| !n.is_empty()).collect(),
        }
    }

    /// The node `text` refers to: a full id, or a last part only one node has.
    fn node_called(&self, text: &str) -> Option<&str> {
        let nodes = self.ids.get(last_part(text))?;
        let only = match nodes.as_slice() {
            [only] if last_part(text) == text => Some(only),
            _ => None,
        };
        let full = nodes.iter().find(|id| *id == text);
        full.or(only).map(String::as_str)
    }

    fn reference(&self, token: Option<&Token>) -> Option<&str> {
        let word = token?.word()?;
        if !word.ticked && word.text.chars().all(char::is_lowercase) {
            return None;
        }
        self.node_called(&word.text)
    }

    /// The reference that ends just before `end`, and where its words start.
    fn reference_before(&self, tokens: &[Token], end: usize) -> Option<(usize, &str)> {
        let at = skip_back(tokens, end, &KINDS).checked_sub(1)?;
        let subject = self.reference(tokens.get(at))?;
        let start = skip_back(tokens, at, &KINDS);
        // "A server" is any server.
        let is_any = word_before(tokens, start).is_some_and(|w| is_one_of(w, &["a", "an"]));
        (!is_any).then_some((start, subject))
    }

    /// The last part of `word`, when it is a code name.
    fn code_name(&self, word: &Word) -> Option<String> {
        let name = last_part(&word.text);
        (self.looks_like_code(word) || self.declared.contains(name)).then(|| name.to_string())
    }

    fn looks_like_code(&self, word: &Word) -> bool {
        let text = word.text.as_str();
        if text.contains(['/', '-', '\'']) || !text.starts_with(is_name_start) {
            return false;
        }
        if word.call || text.contains("::") {
            return true;
        }
        if text.contains('.') {
            let is_id = self.node_called(text).is_some()
                || text
                    .strip_prefix(self.root_id.as_str())
                    .is_some_and(|rest| rest.starts_with('.'));
            let last = last_part(text);
            return !is_id
                && last.len() > 1
                && !FILE_ENDINGS.contains(&last)
                && text.split('.').all(|part| part.starts_with(is_name_start));
        }
        let capitals = text.chars().filter(|c| c.is_uppercase()).count();
        let small = text.chars().filter(|c| c.is_lowercase()).count();
        let plural_of_capitals = small == 1 && text.ends_with('s');
        text.chars().skip(1).any(char::is_uppercase)
            && capitals > 0
            && small > 0
            && !plural_of_capitals
            && !NOT_CODE.contains(&text)
    }

    /// Everything `text` says about who connects what.
    pub fn said(&self, text: &str) -> Vec<Said> {
        let tokens = tokens(text);
        (0..tokens.len())
            .filter_map(|at| self.said_at(&tokens, at))
            .collect()
    }

    /// Whether `text` leaves connecting something to a node other than those
    /// `is_own` holds for. Read loosely: see the top of this file.
    pub fn hands_off(&self, text: &str, is_own: impl Fn(&str) -> bool) -> bool {
        let tokens = tokens(text);
        let is_other = |at: usize| {
            let word = tokens[at].word();
            word.is_some_and(|w| self.may_be_another(w, &is_own))
        };
        (0..tokens.len()).any(|at| {
            self.is_joined_to_another(&tokens[at], &is_own)
                || (is_any_form(&tokens, at)
                    && (is_done_before(&tokens, at, &is_other)
                        || is_done_by(&tokens, at, &is_other)))
        })
    }

    /// Whether `word` may be a node, written in any way, and is not one of those
    /// `is_own` holds for. Outside backticks a capital may only start a sentence.
    fn may_be_another(&self, word: &Word, is_own: &impl Fn(&str) -> bool) -> bool {
        let text = if word.ticked {
            word.text.clone()
        } else {
            word.text.to_lowercase()
        };
        let mut nodes = self
            .ids
            .get(last_part(&text))
            .into_iter()
            .flatten()
            .filter(|id| {
                id.strip_suffix(text.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
            })
            .peekable();
        nodes.peek().is_some() && !nodes.any(|id| is_own(id))
    }

    /// "The panel-supplied `x`".
    fn is_joined_to_another(&self, token: &Token, is_own: &impl Fn(&str) -> bool) -> bool {
        let word = token.word().filter(|w| !w.ticked);
        let Some((node, verb)) = word.and_then(|w| w.text.rsplit_once('-')) else {
            return false;
        };
        let part = |text: &str| Word {
            text: text.to_string(),
            ticked: false,
            call: false,
        };
        self.may_be_another(&part(node), is_own) && VERBS.iter().any(|v| v.has_form(&part(verb)))
    }

    /// Whether `text` refers to a node other than `id`.
    pub fn refers_to_another(&self, text: &str, id: &str) -> bool {
        tokens(text)
            .iter()
            .any(|t| self.reference(Some(t)).is_some_and(|r| r != id))
    }

    /// The last part of every word in `text` that is written as code: in
    /// backticks, or looking like it.
    pub fn names_in(&self, text: &str) -> BTreeSet<String> {
        tokens(text)
            .iter()
            .filter_map(Token::word)
            .filter(|w| !w.text.contains(['/', '-']))
            // A node may be called what a name is called; backticks tell.
            .filter(|w| {
                let is_name = w.ticked && !w.text.contains('.');
                is_name || self.node_called(&w.text).is_none()
            })
            .filter(|w| w.ticked || self.looks_like_code(w))
            .map(|w| last_part(&w.text).to_string())
            .collect()
    }

    fn said_at(&self, tokens: &[Token], at: usize) -> Option<Said> {
        let (verb, next, past) = connecting(tokens, at)?;
        let (subject, names) = past
            .then(|| self.passive(tokens, at, next))
            .flatten()
            .or_else(|| self.active(tokens, at, next))?;
        if names.is_empty() {
            return None;
        }
        let clause = clause_before(tokens, at);
        if clause.iter().any(|w| is_one_of(w, &["if", "whether"])) {
            return None;
        }
        Some(Said {
            subject: subject.to_string(),
            names,
            apart: verb.apart,
            negated: clause.iter().any(|w| is_negation(w))
                || tokens
                    .get(next)
                    .and_then(Token::word)
                    .is_some_and(is_negation),
        })
    }

    /// "shell supplies `x`", "`x`, which shell supplies", "shell, which
    /// supplies `x`".
    fn active(&self, tokens: &[Token], at: usize, next: usize) -> Option<(&str, BTreeSet<String>)> {
        let mut names = self.names_after(tokens, next);
        let mut i = skip_back(tokens, at, &BETWEEN);
        if i > 0 && is_relative(&tokens[i - 1]) {
            i -= 1;
            if i > 0 && tokens[i - 1] == Token::Comma {
                i -= 1;
            }
            let (_, subject) = self.reference_before(tokens, i)?;
            return Some((subject, names));
        }
        let (start, subject) = self.reference_before(tokens, i)?;
        // "Waits for `shell` to supply `x`" is about the shell all the same.
        let is_part_of_another =
            word_before(tokens, start).is_some_and(|w| is_one_of(w, &PREPOSITIONS));
        if is_part_of_another && !is_led_by(tokens, at, &["to"]) {
            return None;
        }
        // "`x`, which shell connects to `y`" is about both; "so that shell
        // supplies `x`" is not about what came before.
        let about_what_came_before = word_before(tokens, start).is_some_and(|w| {
            is_one_of(w, &["which"]) || (is_one_of(w, &["that"]) && names.is_empty())
        });
        if about_what_came_before {
            names.extend(self.names_before(tokens, start - 1, usize::MAX));
        }
        Some((subject, names))
    }

    /// "`x` is supplied by shell", "`x` is connected to `y` by shell".
    fn passive(
        &self,
        tokens: &[Token],
        at: usize,
        next: usize,
    ) -> Option<(&str, BTreeSet<String>)> {
        let by = (next..tokens.len())
            .take_while(|&i| {
                tokens[i].word().is_some_and(|w| {
                    is_one_of(w, &["by"])
                        || (!is_one_of(w, &ENDS) && connecting(tokens, i).is_none())
                })
            })
            .find(|&i| tokens[i].word().is_some_and(|w| is_one_of(w, &["by"])))?;
        let subject = (by + 1..tokens.len())
            .find(|&i| !tokens[i].word().is_some_and(|w| is_one_of(w, &KINDS)))
            .and_then(|i| self.reference(tokens.get(i)))?;
        let most = if is_led_by(tokens, at, &ONE_THING) {
            1
        } else {
            usize::MAX
        };
        let mut names = self.names_before(tokens, at, most);
        names.extend(self.names_after(tokens, next));
        Some((subject, names))
    }

    /// The names from `from` to the end of what the clause connects.
    fn names_after(&self, tokens: &[Token], from: usize) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut plain = 0;
        for (i, token) in tokens.iter().enumerate().skip(from) {
            let word = match token {
                Token::Stop => break,
                // A comma goes on only inside a list of names.
                Token::Comma if self.list_goes_on(tokens, i + 1) => continue,
                Token::Comma => break,
                Token::Word(word) => word,
            };
            if is_one_of(word, &LINKING) {
                // "Supplies and wires `x`" says both of `x`.
                let is_verb_next = i + 1 < tokens.len() && connecting(tokens, i + 1).is_some();
                if self.list_goes_on(tokens, i + 1) || (names.is_empty() && is_verb_next) {
                    continue;
                }
                break;
            }
            let is_linked = word_before(tokens, i).is_some_and(|w| is_one_of(w, &LINKING));
            if is_one_of(word, &ENDS) || (connecting(tokens, i).is_some() && !is_linked) {
                break;
            }
            if let Some(name) = self.code_name(word) {
                names.insert(name);
            } else if plain == MAX_WORDS_TO_NAME {
                break;
            } else {
                plain += 1;
            }
        }
        names
    }

    /// Whether a list of names goes on at `at`, with "`x`", "the `x`" or "the
    /// hook `x`". "Reads `x`" starts something else.
    fn list_goes_on(&self, tokens: &[Token], at: usize) -> bool {
        let words: Vec<&Word> = tokens[at..]
            .iter()
            .map_while(Token::word)
            .skip_while(|w| is_one_of(w, &LINKING))
            .take(3)
            .collect();
        let is_name = |i: usize| words.get(i).is_some_and(|w| self.code_name(w).is_some());
        let has_article = words.first().is_some_and(|w| is_one_of(w, &ARTICLES));
        is_name(0) || (has_article && (is_name(1) || is_name(2)))
    }

    /// The nearest name before `end`, with those listed along with it, up to
    /// `most`.
    fn names_before(&self, tokens: &[Token], end: usize, most: usize) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut plain = 0;
        for token in tokens[..end].iter().rev() {
            let word = match token {
                Token::Stop => break,
                Token::Comma => continue,
                Token::Word(word) => word,
            };
            if names.len() == most {
                break;
            }
            if let Some(name) = self.code_name(word) {
                names.insert(name);
            } else if names.is_empty() {
                let counts = !is_one_of(word, &BETWEEN) && !is_one_of(word, &RELATIVE);
                plain += usize::from(counts && !is_negation(word));
                if plain > MAX_WORDS_AFTER_NAME {
                    break;
                }
            } else if !is_one_of(word, &LINKING) {
                break;
            }
        }
        names
    }
}

/// The last part of a declared name, without a parameter list.
pub(super) fn name_of(declared: &str) -> String {
    last_part(without_call(declared)).to_string()
}

/// A declared name as written, without a parameter list.
pub(super) fn without_call(declared: &str) -> &str {
    declared.split('(').next().unwrap_or_default().trim()
}

fn last_part(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_one_of(word: &Word, words: &[&str]) -> bool {
    !word.ticked && words.iter().any(|w| word.text.eq_ignore_ascii_case(w))
}

fn is_negation(word: &Word) -> bool {
    is_one_of(word, &NEGATIONS) || (!word.ticked && word.text.ends_with("n't"))
}

fn is_relative(token: &Token) -> bool {
    token.word().is_some_and(|w| is_one_of(w, &RELATIVE))
}

fn word_before(tokens: &[Token], at: usize) -> Option<&Word> {
    tokens.get(at.checked_sub(1)?)?.word()
}

/// Where the run of `words` and negations that ends just before `end` starts.
fn skip_back(tokens: &[Token], end: usize, words: &[&str]) -> usize {
    let run = tokens[..end]
        .iter()
        .rev()
        .map_while(Token::word)
        .take_while(|w| is_one_of(w, words) || is_negation(w));
    end - run.count()
}

/// Whether one of `words`, or a word like "doesn't", is among the words that
/// stand between the one at `at` and its subject.
fn is_led_by(tokens: &[Token], at: usize, words: &[&str]) -> bool {
    tokens[skip_back(tokens, at, &BETWEEN)..at]
        .iter()
        .filter_map(Token::word)
        .any(|w| is_one_of(w, words) || w.text.ends_with("n't"))
}

fn verb_at(tokens: &[Token], at: usize) -> Option<&'static Verb> {
    let word = tokens[at].word()?;
    VERBS.iter().find(|v| v.has_form(word))
}

/// The words after `at`, to the end of the sentence.
fn words_after(tokens: &[Token], at: usize) -> impl Iterator<Item = (usize, &Word)> {
    let rest = tokens.iter().enumerate().skip(at + 1);
    rest.take_while(|(_, t)| **t != Token::Stop)
        .filter_map(|(i, t)| Some((i, t.word()?)))
}

/// Whether any form of a connecting verb is at `at`, used as a verb or not. The
/// second word of one may come later: "fills `x` in".
fn is_any_form(tokens: &[Token], at: usize) -> bool {
    verb_at(tokens, at).is_some_and(|verb| {
        verb.particle
            .is_none_or(|p| words_after(tokens, at).any(|(_, w)| is_one_of(w, &[p])))
    })
}

/// Whether one that `is_other` holds for may be the subject of the verb at `at`:
/// it is before it in the same clause, or is the subject of the clause before,
/// if that one goes on: "the panel, once built, connects `x`".
fn is_done_before(tokens: &[Token], at: usize, is_other: &impl Fn(usize) -> bool) -> bool {
    let mut after_and = false;
    let mut commas = 0;
    for i in (0..at).rev() {
        let word = match &tokens[i] {
            Token::Stop => return false,
            Token::Comma => {
                // "Panel, which connects `x`" goes straight on.
                commas += usize::from(!is_relative(&tokens[i + 1]));
                continue;
            }
            Token::Word(word) => word,
        };
        if is_other(i) {
            if is_still_subject(tokens, i, commas, after_and) {
                return true;
            }
        } else if is_one_of(word, &SAME_SUBJECT) {
            after_and = true;
        } else if commas == 0 && is_one_of(word, &CLAUSE_STARTS) && !is_one_of(word, &RELATIVE) {
            // "Opens demo.panel once it connects `x`" has another subject.
            return false;
        }
    }
    false
}

/// Whether the node at `i` may be the subject of a verb further on, with
/// `commas` between them, and with an "and" or a "but" if `after_and`.
fn is_still_subject(tokens: &[Token], i: usize, commas: usize, after_and: bool) -> bool {
    // "The panel connects `x`".
    if commas == 0 && !after_and {
        return true;
    }
    let start = skip_back(tokens, i, &KINDS);
    let before = start.checked_sub(1).map(|b| &tokens[b]);
    if matches!(before, None | Some(Token::Stop)) {
        return true;
    }
    if commas == 0 {
        // "... while the panel draws the rows and connects `x`".
        before
            .and_then(Token::word)
            .is_some_and(|w| is_one_of(w, &CLAUSE_STARTS))
    } else {
        // "The other goal (demo.panel) connects `x`".
        let is_aside =
            commas == 1 && before == Some(&Token::Comma) && tokens[i + 1] == Token::Comma;
        is_aside && !after_and
    }
}

/// Whether the verb at `at` is in its past form, with one that `is_other` holds
/// for after its "by".
fn is_done_by(tokens: &[Token], at: usize, is_other: &impl Fn(usize) -> bool) -> bool {
    let is_past = verb_at(tokens, at)
        .zip(tokens[at].word())
        .is_some_and(|(verb, word)| is_one_of(word, &[verb.past]));
    is_past
        && words_after(tokens, at)
            .filter(|(_, w)| is_one_of(w, &["by"]))
            .any(|(by, _)| {
                words_after(tokens, by)
                    .take(WORDS_AFTER_BY)
                    .any(|(i, _)| is_other(i))
            })
}

/// The connecting word that starts at `at`: its verb, where what follows it
/// starts, and whether it is in its past form.
fn connecting(tokens: &[Token], at: usize) -> Option<(&'static Verb, usize, bool)> {
    let verb = verb_at(tokens, at)?;
    let next = match verb.particle {
        None => at + 1,
        Some(p) => {
            let particle = tokens.get(at + 1)?.word()?;
            is_one_of(particle, &[p]).then_some(at + 2)?
        }
    };
    // "Must set" has the bare form, "must be set" the past one.
    let is_bare = is_led_by(tokens, at, &BEFORE_BARE) && !is_led_by(tokens, at, &BEFORE_ING);
    let past = !is_bare
        && tokens[at]
            .word()
            .is_some_and(|w| is_one_of(w, &[verb.past]));
    is_used_as_verb(tokens, at, verb).then_some((verb, next, past))
}

/// Whether the form of `verb` at `at` is a verb there, and not a noun as in "a
/// set" and "the wire format", or half of one as in "a server setting".
fn is_used_as_verb(tokens: &[Token], at: usize, verb: &Verb) -> bool {
    let is_form = |form: &str| tokens[at].word().is_some_and(|w| is_one_of(w, &[form]));
    let before = word_before(tokens, at);
    if before.is_some_and(|w| is_one_of(w, &DETERMINERS)) {
        false
    } else if is_form(verb.past) || is_form(verb.third) {
        true
    } else if is_form(verb.ing) {
        is_led_by(tokens, at, &BEFORE_ING)
    } else {
        // In "to supply and wire" the second goes with the first.
        let goes_with_another = at > 1
            && before.is_some_and(|w| is_one_of(w, &LINKING))
            && connecting(tokens, at - 2).is_some();
        is_led_by(tokens, at, &BEFORE_BARE) || goes_with_another
    }
}

/// The words of the clause that ends just before `at`, latest first.
fn clause_before(tokens: &[Token], at: usize) -> Vec<&Word> {
    tokens[..at]
        .iter()
        .rev()
        .map_while(Token::word)
        .take_while(|w| !is_one_of(w, &CLAUSE_STARTS))
        .collect()
}

// ---------------------------------------------------------------------------
// Words
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Word {
    text: String,
    /// Written in backticks.
    ticked: bool,
    /// Written with parentheses after it.
    call: bool,
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(Word),
    Comma,
    /// The end of a sentence or of a part of one.
    Stop,
}

impl Token {
    fn word(&self) -> Option<&Word> {
        match self {
            Token::Word(w) => Some(w),
            _ => None,
        }
    }
}

fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut ticked = false;
    let mut word = String::new();
    for c in text.chars() {
        let c = if c == '\u{2019}' { '\'' } else { c };
        // `onTap(row: Row, at: Int)` is one name.
        let in_signature = ticked
            && c != '`'
            && word.find('(').is_some_and(|i| i > 0)
            && word.matches('(').count() > word.matches(')').count();
        if in_signature || c.is_alphanumeric() || "_.:/-'()".contains(c) {
            word.push(c);
            continue;
        }
        push_word(&mut out, &std::mem::take(&mut word), ticked);
        match c {
            '`' => ticked = !ticked,
            ',' => out.push(Token::Comma),
            ';' | '!' | '?' | '\u{2014}' | '\u{2013}' => out.push(Token::Stop),
            _ => {}
        }
    }
    push_word(&mut out, &word, ticked);
    out
}

/// Push what a run of word characters holds: the word, and the punctuation
/// around it.
fn push_word(out: &mut Vec<Token>, run: &str, ticked: bool) {
    let inner = run.trim_start_matches(['(', ')', '\'', '.', ':', '-', '/']);
    let before = &run[..run.len() - inner.len()];
    if before.contains(['.', ':']) || (inner.is_empty() && before.contains('-')) {
        out.push(Token::Stop);
    } else if before.contains(['(', ')']) {
        out.push(Token::Comma);
    }
    let (name, rest, call) = match inner.split_once('(') {
        Some((name, rest)) => (name, rest, true),
        None => (inner, "", false),
    };
    let text = name.trim_end_matches([')', '\'', '.', ':', '-', '/']);
    let after = &name[text.len()..];
    let text = text.strip_suffix("'s").unwrap_or(text);
    if !text.is_empty() {
        out.push(Token::Word(Word {
            text: text.to_string(),
            ticked,
            call,
        }));
    }
    if after.contains(['.', ':']) || rest.ends_with(['.', ':']) {
        out.push(Token::Stop);
    } else if after.contains(')') {
        out.push(Token::Comma);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<(String, Vec<String>, bool)> {
        let ids = [
            "demo",
            "demo.panel",
            "demo.shell",
            "demo.shell.menu",
            "demo.side-bar",
            "demo.api",
            "demo.server",
            "demo.codec",
        ];
        Vocabulary::new("demo", ids.into_iter(), ["banner"].into_iter())
            .said(text)
            .into_iter()
            .map(|s| (s.subject, s.names.into_iter().collect(), s.negated))
            .collect()
    }

    #[track_caller]
    fn says(text: &str, subject: &str, names: &[&str]) {
        let names = names.iter().map(|n| n.to_string()).collect();
        assert_eq!(read(text), [(subject.to_string(), names, false)], "{text}");
    }

    #[test]
    fn the_subject_is_the_node_before_the_verb_or_after_by() {
        says("`shell` supplies `onTap`", "demo.shell", &["onTap"]);
        says(
            "expects goal `shell` to supply `onTap`.",
            "demo.shell",
            &["onTap"],
        );
        says(
            "the `panel` goal wires up `onTap`",
            "demo.panel",
            &["onTap"],
        );
        says(
            "calls the hook `onTap` (which the side-bar fills in)",
            "demo.side-bar",
            &["onTap"],
        );
        says(
            "goal `shell`, which supplies `onTap`, is later",
            "demo.shell",
            &["onTap"],
        );
        says(
            "`onTap` is connected to `showMenu` by demo.shell.menu",
            "demo.shell.menu",
            &["onTap", "showMenu"],
        );
        says("`onTap`, supplied by the `shell`", "demo.shell", &["onTap"]);
    }

    #[test]
    fn only_the_names_the_verb_is_about_are_taken() {
        says(
            "Renders `PanelView` and calls `Bar.onTap()`, which `shell` supplies",
            "demo.shell",
            &["onTap"],
        );
        says(
            "`shell` supplies `onTap` so `PanelView` can open",
            "demo.shell",
            &["onTap"],
        );
        says(
            "Opens `PanelView` so that `shell` supplies `onTap`",
            "demo.shell",
            &["onTap"],
        );
        says(
            "`shell` connects `onTap`, `onHold` and `onDrag` to `showMenu`. `PanelView` is new.",
            "demo.shell",
            &["onDrag", "onHold", "onTap", "showMenu"],
        );
    }

    #[test]
    fn two_clauses_are_two_statements() {
        assert_eq!(
            read("`shell` supplies `onTap` and goal `panel` wires it to `showMenu`"),
            [
                ("demo.shell".to_string(), vec!["onTap".to_string()], false),
                (
                    "demo.panel".to_string(),
                    vec!["showMenu".to_string()],
                    false
                ),
            ]
        );
    }

    #[test]
    fn a_negated_clause_is_marked_and_a_conditional_one_says_nothing() {
        for text in [
            "`shell` does not connect `onTap`",
            "`shell` doesn't connect `onTap`",
            "`onTap` is not supplied by `shell`",
            "`shell` never sets `onTap`",
            "`shell` supplies no `onTap` hook",
        ] {
            assert!(read(text).iter().all(|s| s.2), "{text}");
            assert_eq!(read(text).len(), 1, "{text}");
        }
        assert!(read("if `shell` supplies `onTap`, use it").is_empty());
    }

    #[test]
    fn plain_sentences_say_nothing() {
        for text in [
            "`shell` supplies the token from GitHub",
            "`shell` provides two APIs",
            "`shell` provides the list in state.json",
            "the settings of `shell` hold `onTap`",
            "a set of hooks for the `shell`: `onTap`",
            "uses `onTap` from `shell`",
            "supplies `onTap` to `shell`",
            "`shell` comes first, e.g. it sets the tone",
            "`shell` supplies demo.panel with its data",
            "the hook `onTap` lives in `panel`; `shell` supplies the rest",
        ] {
            assert_eq!(read(text), [], "{text}");
        }
    }

    #[track_caller]
    fn nothing(text: &str) {
        assert_eq!(read(text), [], "{text}");
    }

    #[test]
    fn a_node_called_by_one_plain_word_is_a_reference_only_in_backticks() {
        for text in [
            "goal shell supplies `onTap`",
            "the panel goal wires up `onTap`",
            "`onTap` is supplied by the shell",
            "api supplies `onTap`",
            "demo supplies `onTap`",
        ] {
            nothing(text);
        }
        says("goal `shell` supplies `onTap`", "demo.shell", &["onTap"]);
        says("`demo` supplies `onTap`", "demo", &["onTap"]);
    }

    #[test]
    fn a_full_dotted_id_or_a_last_part_that_is_not_one_plain_word_needs_no_backticks() {
        says("demo.shell supplies `onTap`", "demo.shell", &["onTap"]);
        says("side-bar supplies `onTap`", "demo.side-bar", &["onTap"]);
    }

    #[test]
    fn a_connecting_word_straight_after_a_determiner_is_a_noun() {
        for text in [
            "The set `onTap` is read by `shell`",
            "Its set `onTap` is read by `shell`",
            "Each set `onTap` is read by `shell`",
            "A supplied `onTap` is read by `shell`",
        ] {
            nothing(text);
        }
    }

    #[test]
    fn a_node_word_after_a_or_an_is_not_the_node() {
        for text in [
            "`onTap` is supplied by a `server`",
            "a `server` supplies `maxRetries`",
            "an `api` provides `User.name`",
        ] {
            nothing(text);
        }
    }

    #[test]
    fn an_ing_form_is_a_verb_only_after_a_form_of_be() {
        says("`shell` is supplying `onTap`", "demo.shell", &["onTap"]);
        says("`shell` will be wiring `onTap`", "demo.shell", &["onTap"]);
        nothing("`server` setting `maxRetries`");
        nothing("The `server` setting `maxRetries` is a number");
    }

    #[test]
    fn a_bare_form_is_a_verb_only_after_an_auxiliary_or_to() {
        says("`shell` will wire `onTap`", "demo.shell", &["onTap"]);
        says("`shell` must connect `onTap`", "demo.shell", &["onTap"]);
        says(
            "expects `shell` to supply `onTap`",
            "demo.shell",
            &["onTap"],
        );
        nothing("The `codec` wire format `Codec.encode`");
        nothing("`server` connect timeout `maxRetries`");
    }

    #[test]
    fn the_code_name_comes_within_six_plain_words_of_the_connecting_word() {
        says(
            "`shell` supplies the row the user last tapped `onTap`",
            "demo.shell",
            &["onTap"],
        );
        nothing("`shell` supplies the row the user has last tapped `onTap`");
    }

    #[test]
    fn names_do_not_count_towards_the_six_words_so_a_long_list_stays_whole() {
        says(
            "`shell` connects `onTap`, `onHold`, `onDrag`, `onDrop`, `onPinch`, `onSwipe`, \
             `onScroll` and `onHover` to `showMenu`",
            "demo.shell",
            &[
                "onDrag", "onDrop", "onHold", "onHover", "onPinch", "onScroll", "onSwipe", "onTap",
                "showMenu",
            ],
        );
    }

    #[test]
    fn and_or_or_goes_on_only_to_another_name_or_to_one_with_an_article_and_a_word() {
        for text in [
            "`shell` supplies `onTap` and `onHold`",
            "`shell` supplies `onTap` and the callback `onHold`",
            "`shell` supplies `onTap` or the callback `onHold`",
        ] {
            says(text, "demo.shell", &["onHold", "onTap"]);
        }
        for text in [
            "`shell` supplies `onTap` and reads `User.name`",
            "`shell` supplies `onTap` or opens `PanelView`",
            "`shell` supplies `onTap` and the long callback `onHold`",
        ] {
            says(text, "demo.shell", &["onTap"]);
        }
        nothing("`shell` sets a header and reads `User.name`");
    }

    #[test]
    fn a_node_after_a_preposition_is_not_the_subject_unless_it_is_to_do_it() {
        nothing("A tap on a row from `panel` sets `Store.selected`");
        nothing("The header of demo.api sets `User.name`");
        says(
            "waits for `shell` to supply `onTap`",
            "demo.shell",
            &["onTap"],
        );
        says(
            "takes it from `shell`, which supplies `onTap`",
            "demo.shell",
            &["onTap"],
        );
    }

    #[test]
    fn is_supplied_by_is_about_the_one_name_before_it_and_are_supplied_by_about_all() {
        says(
            "Draws `PanelView` and `onTap` is supplied by `shell`",
            "demo.shell",
            &["onTap"],
        );
        says(
            "`onHold` and `onTap` are supplied by `shell`",
            "demo.shell",
            &["onHold", "onTap"],
        );
    }

    #[test]
    fn must_set_is_not_the_passive_when_a_by_follows() {
        says(
            "`shell` must set `onTap` used by `panel`",
            "demo.shell",
            &["onTap"],
        );
        says("`onTap` must be set by `panel`", "demo.panel", &["onTap"]);
    }

    #[test]
    fn a_not_in_one_clause_is_not_about_the_next() {
        says(
            "Rows do not respond until `shell` supplies `onTap`",
            "demo.shell",
            &["onTap"],
        );
    }

    #[test]
    fn a_name_with_its_parameters_is_one_name() {
        says(
            "Rows call `onTap(row: Row)`, which `shell` supplies",
            "demo.shell",
            &["onTap"],
        );
        says(
            "`shell` connects `onTap(row, at: Point(x, y))` to `showMenu`",
            "demo.shell",
            &["onTap", "showMenu"],
        );
    }

    /// As a line of `demo.shell.menu`, in a plan where `store` is two nodes.
    fn is_handed_off(text: &str) -> bool {
        let ids = [
            "demo",
            "demo.panel",
            "demo.panel.store",
            "demo.shell",
            "demo.shell.store",
            "demo.shell.menu",
            "demo.side-bar",
            "demo.side-bar.shell",
        ];
        Vocabulary::new("demo", ids.into_iter(), std::iter::empty()).hands_off(text, |id| {
            ["demo", "demo.shell", "demo.shell.menu"].contains(&id)
        })
    }

    #[test]
    fn another_node_before_any_form_of_the_verb_or_after_its_by_takes_the_work() {
        for text in [
            "panel fills `onTap` in",
            "side-bar hooks `onTap` up",
            "The side-bar-supplied `onTap` is called",
            "panel.store supplies `onTap`",
            "either store connects `onTap`",
            "demo.panel, which supplies `onTap`, comes first",
            "`onTap` is supplied, once it lands, by the sibling panel",
            "`onTap` is called once the panel has connected it",
            "if panel supplies `onTap`, use it",
            "demo.panel comes first, then connects `onTap`",
        ] {
            assert!(is_handed_off(text), "{text}");
        }
    }

    #[test]
    fn another_node_that_is_not_the_one_connecting_takes_no_work() {
        for text in [
            "Connects `onTap` by calling the panel",
            "Connects `onTap`. The panel draws it",
            "Opens the panel once it connects `onTap`",
            "`onTap` is connected when the panel opens",
            "Reads the list of the panel, the rows, and connects `onTap`",
            "Draws `Panel` and connects `onTap`",
            "`PanelView` connects `onTap`",
            "The panel hooks `onTap` and `onHold` fire",
            "goal shell connects `onTap`",
            "demo connects `onTap`",
        ] {
            assert!(!is_handed_off(text), "{text}");
        }
    }

    #[test]
    fn sentences_about_headers_settings_and_formats_say_nothing() {
        for text in [
            "The api sets a header and reads `User.name`",
            "The `api` sets a header and reads `User.name`",
            "Adds a server setting `maxRetries`",
            "Adds a `server` setting `maxRetries`",
            "Uses the wire format from `codec.rs`",
            "Uses the `codec` wire format from `codec.rs`",
            "The api supplies one small list of all the rows `onTap`",
            "The `api` supplies one small list of all the rows `onTap`",
        ] {
            nothing(text);
        }
    }
}
