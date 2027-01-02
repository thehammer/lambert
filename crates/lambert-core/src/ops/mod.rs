//! The tool-operation core: the one entry point a host calls for any of the 17
//! `lambert.*` tools.
//!
//! A host's handler is: availability check, then the write guard when
//! [`is_write`], then [`call`]. Each operation family lives in its own module
//! and replaces only its own arm in [`call`].

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::engine::{Engine, EngineError, View};
use crate::scan::NodeFile;
use crate::sources::LinkSources;
use crate::tree::Lookup;

mod descriptors;

// ops: read (L5d)
mod read;

// ops: lineage (L5e)
mod lineage;

// ops: node_create (L6a)
mod create;

// ops: node_update (L6b)
mod update;

// ops: node_link (L6c)
mod link;

// ops: resolve (L7)
mod resolve;

// ops: backfill (L8c)
mod backfill;

// ops: job_plan (L4)
mod job_plan;

// ops: joins (L5)
mod joins;

pub use descriptors::{descriptors, OpDescriptor};

/// The 17 tool names, in the PRD's order; later tools are added last.
pub const NAMES: [&str; 17] = [
    "lambert.list",
    "lambert.get",
    "lambert.node_create",
    "lambert.node_update",
    "lambert.node_link",
    "lambert.node_unlink",
    "lambert.register",
    "lambert.backfill",
    "lambert.frame",
    "lambert.conflicts",
    "lambert.resolve",
    "lambert.lineage",
    "lambert.session_log",
    "lambert.summarize_lineage",
    "lambert.job_plan",
    "lambert.joins",
    "lambert.join_settle",
];

/// A tool failure: a stable `code`, a human `detail` and any extra keys.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: &'static str,
    pub detail: String,
    pub extra: Map<String, Value>,
}

impl ToolError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        ToolError {
            code,
            detail: detail.into(),
            extra: Map::new(),
        }
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.extra.insert(key.to_string(), value.into());
        self
    }

    /// `{ "error": code, "detail": detail, ...extra }`.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("error".into(), Value::String(self.code.to_string()));
        out.insert("detail".into(), Value::String(self.detail.clone()));
        for (key, value) in &self.extra {
            out.insert(key.clone(), value.clone());
        }
        Value::Object(out)
    }
}

impl From<EngineError> for ToolError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::WriteConflict { path } => ToolError::new(
                "write_conflict",
                format!("{} changed on disk; re-read and retry", path.display()),
            ),
            EngineError::Io(detail) => ToolError::new("io_error", detail),
        }
    }
}

/// Who is calling and when.
#[derive(Debug, Clone, Copy)]
pub struct OpContext<'a> {
    pub by: &'a str,
    pub now: DateTime<Utc>,
}

/// Whether a call writes, so the host can guard it. `backfill` writes only
/// with `apply` or `undo`; without either it proposes and is read-only.
pub fn is_write(name: &str, args: &Value) -> bool {
    match name {
        "lambert.node_create"
        | "lambert.node_update"
        | "lambert.node_link"
        | "lambert.node_unlink"
        | "lambert.resolve"
        | "lambert.frame"
        | "lambert.job_plan"
        | "lambert.join_settle" => true,
        "lambert.backfill" => args.get("apply").is_some() || args.get("undo").is_some(),
        _ => false,
    }
}

/// Whether the tool needs the host's framer and answers asynchronously.
pub fn is_async(name: &str) -> bool {
    matches!(name, "lambert.frame" | "lambert.summarize_lineage")
}

/// The node `node_id` names in `view`, or the lookup's failure.
pub fn target<'a>(view: &'a View, node_id: &str) -> Result<&'a NodeFile, ToolError> {
    match view.tree().find(node_id) {
        Lookup::Found(node) => Ok(node),
        Lookup::Duplicate(paths) => {
            let shown: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            Err(ToolError::new(
                "duplicate_node_id",
                format!("{node_id} is claimed by {}", shown.join(" and ")),
            )
            .with("paths", shown))
        }
        Lookup::NotFound { closest } => match closest {
            Some(closest) => Err(ToolError::new(
                "not_found",
                format!("no node {node_id}; did you mean {closest}?"),
            )
            .with("closest", closest)),
            None => Err(ToolError::new("not_found", format!("no node {node_id}"))),
        },
    }
}

/// Runs the tool `name` with `args`.
///
/// Arguments are checked against the tool's descriptor before routing. Each
/// family's slice replaces only its own arm below, and adds its `mod` under
/// its own marker above; keep every marker and the blank lines between blocks.
pub fn call(
    engine: &Engine,
    sources: &dyn LinkSources,
    name: &str,
    args: &Value,
    ctx: OpContext,
) -> Result<Value, ToolError> {
    let _ = (engine, sources, ctx);
    let Some(descriptor) = descriptors().into_iter().find(|d| d.name == name) else {
        return Err(ToolError::new(
            "unknown_tool",
            format!("no tool named {name}"),
        ));
    };
    check_args(&descriptor.input_schema, args)?;

    match name {
        // ops: read (L5d)
        "lambert.list" => read::list(engine, sources, args),
        "lambert.get" => read::get(engine, sources, args),
        "lambert.register" => read::register(engine, sources, args),
        "lambert.conflicts" => read::conflicts_of(engine, sources, args),

        // ops: lineage (L5e)
        "lambert.lineage" => lineage::lineage(engine, sources, args),
        "lambert.session_log" => lineage::session_log(engine, args),

        // ops: node_create (L6a)
        "lambert.node_create" => create::node_create(engine, sources, args, ctx),

        // ops: node_update (L6b)
        "lambert.node_update" => update::node_update(engine, sources, args, ctx),

        // ops: node_link (L6c)
        "lambert.node_link" => link::node_link(engine, sources, args, ctx),
        "lambert.node_unlink" => link::node_unlink(engine, sources, args, ctx),

        // ops: resolve (L7)
        "lambert.resolve" => resolve::resolve(engine, sources, args, ctx),

        // ops: backfill (L8c)
        "lambert.backfill" => backfill::backfill(engine, sources, args, ctx),

        // ops: job_plan (L4)
        "lambert.job_plan" => job_plan::job_plan(engine, sources, args, ctx),

        // ops: joins (L5)
        "lambert.joins" => joins::joins(engine, sources, args),
        "lambert.join_settle" => joins::join_settle(engine, sources, args, ctx),

        // async ops: the host's framer (NF2)
        "lambert.frame" | "lambert.summarize_lineage" => {
            Err(ToolError::new("not_supported", "needs the host's framer"))
        }

        _ => Err(ToolError::new(
            "unknown_tool",
            format!("no tool named {name}"),
        )),
    }
}

/// Checks `args` against a descriptor's object schema: an object, no unknown
/// key, every declared key of its declared JSON type, every required key
/// present.
fn check_args(schema: &Value, args: &Value) -> Result<(), ToolError> {
    let Some(args) = args.as_object() else {
        return Err(ToolError::new(
            "invalid_args",
            "arguments must be an object",
        ));
    };
    let properties = schema["properties"]
        .as_object()
        .expect("schema has properties");
    for (key, value) in args {
        let Some(declared) = properties.get(key) else {
            return Err(
                ToolError::new("invalid_args", format!("unknown argument `{key}`"))
                    .with("key", key.as_str()),
            );
        };
        if !matches_schema(declared, value) {
            return Err(ToolError::new(
                "invalid_args",
                format!("argument `{key}` has the wrong type"),
            )
            .with("key", key.as_str()));
        }
    }
    for required in schema["required"].as_array().into_iter().flatten() {
        let key = required.as_str().expect("required keys are strings");
        if !args.contains_key(key) {
            return Err(ToolError::new(
                "invalid_args",
                format!("missing required argument `{key}`"),
            )
            .with("key", key));
        }
    }
    Ok(())
}

/// The slice of JSON Schema the descriptors use: `type`, `anyOf`, `const`,
/// `minimum`, `items`, `properties`, `required` and `additionalProperties`.
fn matches_schema(schema: &Value, value: &Value) -> bool {
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        return options.iter().any(|s| matches_schema(s, value));
    }
    if let Some(expected) = schema.get("const") {
        return expected == value;
    }
    let type_ok = match schema.get("type") {
        Some(Value::String(t)) => type_matches(t, value),
        Some(Value::Array(ts)) => ts
            .iter()
            .any(|t| t.as_str().is_some_and(|t| type_matches(t, value))),
        _ => true,
    };
    if !type_ok {
        return false;
    }
    if let (Some(min), Some(n)) = (
        schema.get("minimum").and_then(Value::as_i64),
        value.as_i64(),
    ) {
        if n < min {
            return false;
        }
    }
    if let (Some(items), Some(arr)) = (schema.get("items"), value.as_array()) {
        if !arr.iter().all(|v| matches_schema(items, v)) {
            return false;
        }
    }
    if let (Some(props), Some(obj)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
        for (key, v) in obj {
            match props.get(key) {
                Some(s) if !matches_schema(s, v) => return false,
                None if closed => return false,
                _ => {}
            }
        }
        for required in schema["required"].as_array().into_iter().flatten() {
            if required.as_str().is_some_and(|k| !obj.contains_key(k)) {
                return false;
            }
        }
    }
    true
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// The refusal of an `after` entry a node may not name.
fn refused_after(id: &str) -> ToolError {
    ToolError::new(
        "invalid_args",
        format!(
            "after: {id} cannot be waited for; `after` may name a sibling, or a task elsewhere \
             under the same root (not the node itself, an ancestor or a descendant)"
        ),
    )
    .with("key", "after")
    .with("problem", "after_not_sibling")
}
