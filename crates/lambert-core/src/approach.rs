//! The one reader and the one writer of an approach's keys.
//!
//! [`read`] takes the tool argument apart and [`to_yaml`] writes the front
//! matter block. The tools that read differ in what they accept; [`ReadOptions`]
//! names each difference. Reading a stored file is [`crate::validate`]'s job.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Map, Value};

use crate::clock::rfc3339_central;
use crate::editor::YamlOut;
use crate::schema::{Approach, Interfaces, Pick, Stamp};

const KEYS: [&str; 6] = [
    "summary",
    "commits_to",
    "touches",
    "interfaces",
    "constraints_read",
    "estimated_lines",
];
const INTERFACE_KEYS: [&str; 3] = ["changes", "uses", "creates"];

/// How one caller reads an approach.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReadOptions {
    /// Refuse a key that is not part of what the caller commits.
    pub only_known_keys: bool,
    /// Read `committed_at`.
    pub committed_at: bool,
    /// Read `pick_reason`; a pick without `at` gets this time.
    pub picks_at: Option<Stamp>,
    /// Every list item is one non-empty line, trimmed.
    pub one_line_items: bool,
    /// A `null` value is the same as leaving the key out.
    pub null_is_absent: bool,
}

/// Why an approach could not be read: the key (dotted, empty for the approach
/// itself) and what is wrong with it.
#[derive(Debug)]
pub(crate) struct ReadError {
    pub field: String,
    pub detail: String,
}

/// An approach as a caller gave it. `None` is a key that was left out, which
/// each caller fills in its own way.
#[derive(Debug, Clone, Default)]
pub(crate) struct ApproachArg {
    /// `None` also when it is not a string.
    pub summary: Option<String>,
    pub commits_to: Vec<String>,
    pub touches: Vec<String>,
    pub changes: Vec<String>,
    pub uses: Vec<String>,
    pub creates: Option<Vec<String>>,
    pub constraints_read: Option<Vec<String>>,
    pub committed_at: Option<Stamp>,
    pub pick_reason: Vec<Pick>,
    pub estimated_lines: Option<u32>,
}

impl ApproachArg {
    /// The approach to store. What was left out is empty.
    pub fn into_approach(self, constraints_read: Vec<String>, committed_at: Stamp) -> Approach {
        Approach {
            summary: self.summary.unwrap_or_default(),
            commits_to: self.commits_to,
            touches: self.touches,
            interfaces: Interfaces {
                changes: self.changes,
                uses: self.uses,
                creates: self.creates.unwrap_or_default(),
            },
            constraints_read,
            committed_at,
            pick_reason: self.pick_reason,
            estimated_lines: self.estimated_lines.unwrap_or(0),
        }
    }
}

/// `now` as a stored stamp: the RFC 3339 time in Central.
pub(crate) fn stamp_now(now: DateTime<Utc>) -> Stamp {
    Stamp::At(
        DateTime::parse_from_rfc3339(&rfc3339_central(now)).expect("rfc3339_central is RFC 3339"),
    )
}

/// `YYYY-MM-DD` or an RFC 3339 time.
fn parse_stamp(s: &str) -> Option<Stamp> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map(Stamp::Date)
        .ok()
        .or_else(|| DateTime::parse_from_rfc3339(s).ok().map(Stamp::At))
}

fn fail<T>(field: impl Into<String>, detail: impl Into<String>) -> Result<T, ReadError> {
    Err(ReadError {
        field: field.into(),
        detail: detail.into(),
    })
}

/// Read the JSON of a tool's `approach` argument.
pub(crate) fn read(value: &Value, options: ReadOptions) -> Result<ApproachArg, ReadError> {
    let Some(map) = value.as_object() else {
        return fail("", "must be an object");
    };
    let reader = Reader { options };
    if options.only_known_keys {
        if let Some(key) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return fail(
                key,
                format!(
                    "is not part of what is committed; use one of {}",
                    KEYS.join(", ")
                ),
            );
        }
    }
    let empty = Map::new();
    let interfaces = match reader.get(map, "interfaces") {
        None => &empty,
        Some(Value::Object(i)) => i,
        Some(_) => return fail("interfaces", "must be an object"),
    };
    if options.only_known_keys {
        if let Some(key) = interfaces
            .keys()
            .find(|k| !INTERFACE_KEYS.contains(&k.as_str()))
        {
            return fail(
                format!("interfaces.{key}"),
                "is not changes, uses or creates",
            );
        }
    }
    let committed_at = match reader.get(map, "committed_at") {
        Some(v) if options.committed_at => Some(stamp(v, "committed_at")?),
        _ => None,
    };
    let estimated_lines = match reader.get(map, "estimated_lines") {
        None => None,
        Some(v) => match v.as_u64() {
            // Saturate: a huge estimate must not wrap to a small one.
            Some(n) => Some(u32::try_from(n).unwrap_or(u32::MAX)),
            None => return fail("estimated_lines", "must be a whole number, 0 or more"),
        },
    };
    Ok(ApproachArg {
        summary: map
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string),
        commits_to: reader
            .list(map, "commits_to", "commits_to")?
            .unwrap_or_default(),
        touches: reader.list(map, "touches", "touches")?.unwrap_or_default(),
        changes: reader
            .list(interfaces, "changes", "interfaces.changes")?
            .unwrap_or_default(),
        uses: reader
            .list(interfaces, "uses", "interfaces.uses")?
            .unwrap_or_default(),
        creates: reader.list(interfaces, "creates", "interfaces.creates")?,
        constraints_read: reader.list(map, "constraints_read", "constraints_read")?,
        committed_at,
        pick_reason: reader.picks(map)?,
        estimated_lines,
    })
}

fn stamp(value: &Value, field: &str) -> Result<Stamp, ReadError> {
    let Some(s) = value.as_str() else {
        return fail(field, "is a timestamp that is not a string");
    };
    match parse_stamp(s) {
        Some(stamp) => Ok(stamp),
        None => fail(
            field,
            format!("`{s}` is neither a date nor an RFC 3339 time"),
        ),
    }
}

struct Reader {
    options: ReadOptions,
}

impl Reader {
    fn get<'a>(&self, map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
        map.get(key)
            .filter(|v| !(self.options.null_is_absent && v.is_null()))
    }

    fn list(
        &self,
        map: &Map<String, Value>,
        key: &str,
        field: &str,
    ) -> Result<Option<Vec<String>>, ReadError> {
        let Some(value) = self.get(map, key) else {
            return Ok(None);
        };
        let Some(items) = value.as_array() else {
            return fail(field, "must be a list of strings");
        };
        let item = |v: &Value| {
            let Some(s) = v.as_str() else {
                return fail(field, "must be a list of strings");
            };
            if !self.options.one_line_items {
                return Ok(s.to_string());
            }
            match s.trim() {
                line if !line.is_empty() && !line.contains('\n') => Ok(line.to_string()),
                _ => fail(field, "must be one non-empty line"),
            }
        };
        items.iter().map(item).collect::<Result<_, _>>().map(Some)
    }

    fn picks(&self, map: &Map<String, Value>) -> Result<Vec<Pick>, ReadError> {
        let (Some(now), Some(value)) = (self.options.picks_at, self.get(map, "pick_reason")) else {
            return Ok(Vec::new());
        };
        let Some(items) = value.as_array() else {
            return fail("pick_reason", "must be a list");
        };
        items
            .iter()
            .map(|p| {
                let Some(p) = p.as_object() else {
                    return fail("pick_reason", "holds objects");
                };
                let text = |key: &str| match p.get(key).and_then(Value::as_str) {
                    Some(s) => Ok(s.to_string()),
                    None => fail(format!("pick_reason.{key}"), "must be a string"),
                };
                Ok(Pick {
                    question: text("question")?,
                    chose: text("chose")?,
                    rejected: self
                        .list(p, "rejected", "pick_reason.rejected")?
                        .unwrap_or_default(),
                    reason: text("reason")?,
                    at: match self.get(p, "at") {
                        None => now,
                        Some(v) => stamp(v, "pick_reason.at")?,
                    },
                })
            })
            .collect()
    }
}

/// The approach's front matter block. `estimated_lines`, `creates` and
/// `pick_reason` are left out when there is nothing to say.
pub(crate) fn to_yaml(a: &Approach) -> YamlOut {
    let mut interfaces = vec![
        ("changes".to_string(), YamlOut::strs(&a.interfaces.changes)),
        ("uses".to_string(), YamlOut::strs(&a.interfaces.uses)),
    ];
    if !a.interfaces.creates.is_empty() {
        interfaces.push(("creates".to_string(), YamlOut::strs(&a.interfaces.creates)));
    }
    let mut block = vec![
        ("summary".to_string(), YamlOut::str(&a.summary)),
        ("commits_to".to_string(), YamlOut::strs(&a.commits_to)),
        ("touches".to_string(), YamlOut::strs(&a.touches)),
        ("interfaces".to_string(), YamlOut::Map(interfaces)),
        (
            "constraints_read".to_string(),
            YamlOut::strs(&a.constraints_read),
        ),
        ("committed_at".to_string(), stamp_yaml(&a.committed_at)),
    ];
    if a.estimated_lines > 0 {
        block.push((
            "estimated_lines".to_string(),
            YamlOut::Int(a.estimated_lines.into()),
        ));
    }
    if !a.pick_reason.is_empty() {
        let picks = a
            .pick_reason
            .iter()
            .map(|p| {
                YamlOut::Map(vec![
                    ("question".to_string(), YamlOut::str(&p.question)),
                    ("chose".to_string(), YamlOut::str(&p.chose)),
                    ("rejected".to_string(), YamlOut::strs(&p.rejected)),
                    ("reason".to_string(), YamlOut::str(&p.reason)),
                    ("at".to_string(), stamp_yaml(&p.at)),
                ])
            })
            .collect();
        block.push(("pick_reason".to_string(), YamlOut::List(picks)));
    }
    YamlOut::Map(block)
}

/// A stamp as front matter writes it: a bare date, or an RFC 3339 string.
pub(crate) fn stamp_yaml(stamp: &Stamp) -> YamlOut {
    match stamp {
        Stamp::Date(d) => YamlOut::Date(*d),
        Stamp::At(at) => YamlOut::Str(at.to_rfc3339()),
    }
}
