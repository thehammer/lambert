//! Lambert core: the pure library under the planning system.
//!
//! Everything in Lambert is a **node**, and every node is a markdown file whose
//! YAML front matter is the node. The files are the only store of record: an
//! operator may edit front matter by hand, tools see the change at their next
//! call, and a tool write never disturbs a body or loses a hand edit.
//!
//! This crate holds the node schema and validation ([`schema`], [`validate`]),
//! a lossless front-matter editor ([`editor`]), conflict-safe single- and
//! multi-file writes ([`write`]), the log of tool writes ([`history`]), a
//! Chicago-date clock ([`clock`]), the settings the host fills ([`config`]) and
//! the transcript event store with its lineage chain and summaries ([`events`]),
//! the scan of node files with its parse cache ([`scan`]) and the trivial gate
//! a node must pass to be a task ([`gate`]), and the tree index with its
//! structural problems, lookup and `framer_mode` inheritance ([`tree`]), and the
//! conflict graph among a goal's children with its resolutions ([`conflicts`]),
//! the joins of a whole plan, where tasks rely on each other, with their answers and
//! the files too many tasks touch ([`joins`]),
//! and the edits a resolution makes, planned without touching disk ([`resolve`]),
//! the names a pull request adds ([`pr_names`]), their comparison with the plan
//! and each other, which only warns ([`built`]), and that comparison run over a
//! finished plan from saved files ([`replay`]),
//! the host boundary for job and PR facts ([`sources`]) and the links derived
//! from them ([`links`]), and the computed status, progress, first-try and
//! activity of every node with its edge-triggered write-back plan ([`status`]),
//! the JSON shapes of the board's list row, node answer and list envelope ([`render`]),
//! the board's attention reasons, list filters and ordering ([`board`]),
//! and the engine every tool operation goes through: the read view with its
//! status write-back, and the one write flow ([`engine`]),
//! the framer's step contract and in-memory draft tree ([`framer`]),
//! and the tool-operation core: error type, descriptors, write classification and
//! dispatch of the 17 `lambert.*` tools ([`ops`]),
//! and the backfill that proposes front matter for PRDs that have none ([`backfill`]).
//!
//! The crate knows nothing about its host. The host passes every directory and
//! every external fact through the types and traits defined here.

mod approach;
pub mod backfill;
pub mod board;
pub mod built;
pub mod clock;
pub mod config;
pub mod conflicts;
pub mod editor;
pub mod engine;
pub mod events;
pub mod framer;
pub mod gate;
pub mod history;
pub mod joins;
pub mod links;
pub mod ops;
pub mod pr_names;
pub mod render;
pub mod replay;
pub mod resolve;
pub mod runs;
pub mod scan;
pub mod schema;
pub mod sources;
pub mod status;
pub mod tree;
pub mod validate;
pub mod write;
