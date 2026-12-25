//! `lambert.backfill`: propose, apply or undo the backfill of PRDs.
//!
//! A pure router over [`crate::backfill`]. The arguments pick the mode:
//! `{}` proposes (read-only), `{ apply: true, overrides?, open_phrases? }`
//! applies and `{ undo: <backfill_id> }` undoes. Mixed modes are
//! `invalid_args`, and every refusal happens before anything is read or
//! written. Results are the engine's result types, serialised unchanged.

use serde_json::{Map, Value};

use super::{OpContext, ToolError};
use crate::backfill::{self, Overrides};
use crate::engine::Engine;
use crate::sources::LinkSources;

pub(super) fn backfill(
    engine: &Engine,
    sources: &dyn LinkSources,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let args = args
        .as_object()
        .expect("arguments are checked as an object");
    match Mode::parse(args)? {
        Mode::Propose { open_phrases } => {
            let view = engine.read_view(sources)?;
            let result = backfill::propose(&view, sources, engine.root(), &open_phrases);
            Ok(serde_json::to_value(result).expect("a propose result serialises"))
        }
        Mode::Apply {
            overrides,
            open_phrases,
        } => {
            let result =
                backfill::apply(engine, sources, &overrides, &open_phrases, ctx.by, ctx.now)?;
            Ok(serde_json::to_value(result).expect("an apply result serialises"))
        }
        Mode::Undo { id } => {
            let result = backfill::undo(engine, &id, ctx.by, ctx.now)?;
            Ok(serde_json::to_value(result).expect("an undo result serialises"))
        }
    }
}

enum Mode {
    Propose {
        open_phrases: Vec<String>,
    },
    Apply {
        overrides: Overrides,
        open_phrases: Vec<String>,
    },
    Undo {
        id: String,
    },
}

impl Mode {
    /// The mode the arguments name, or why they name none. The descriptor has
    /// already checked each key's type.
    fn parse(args: &Map<String, Value>) -> Result<Mode, ToolError> {
        let apply = args.get("apply").and_then(Value::as_bool);
        let undo = args.get("undo").and_then(Value::as_str);
        let overrides = args.get("overrides").and_then(Value::as_object);

        if apply.is_some() && undo.is_some() {
            return Err(invalid("`apply` and `undo` cannot be combined", "undo"));
        }
        if let Some(id) = undo {
            for key in ["overrides", "open_phrases"] {
                if args.contains_key(key) {
                    return Err(invalid(&format!("`undo` takes no `{key}`"), key));
                }
            }
            return Ok(Mode::Undo { id: id.to_string() });
        }
        if overrides.is_some() && apply != Some(true) {
            return Err(invalid("`overrides` need `apply: true`", "overrides"));
        }
        let phrases = phrases(args);
        if apply != Some(true) {
            return Ok(Mode::Propose {
                open_phrases: phrases,
            });
        }
        Ok(Mode::Apply {
            overrides: overrides_of(overrides)?,
            open_phrases: phrases,
        })
    }
}

fn phrases(args: &Map<String, Value>) -> Vec<String> {
    args.get("open_phrases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// `{ node_id: { field: value } }`; each node's corrections must be an object.
fn overrides_of(raw: Option<&Map<String, Value>>) -> Result<Overrides, ToolError> {
    let mut out = Overrides::new();
    for (id, fields) in raw.into_iter().flatten() {
        let Some(fields) = fields.as_object() else {
            return Err(invalid(
                &format!("the overrides for `{id}` must be an object of fields"),
                "overrides",
            ));
        };
        out.insert(id.clone(), fields.clone());
    }
    Ok(out)
}

fn invalid(detail: &str, key: &str) -> ToolError {
    ToolError::new("invalid_args", detail).with("key", key)
}
