//! The transcript event store.
//!
//! The framer emits typed events as it runs; they are the provenance of every
//! node. A node's `lineage` block points at the event where it was spawned, and
//! the log gives any planning element a causal chain back to its run.
//!
//! - [`schema`]: [`Event`](schema::Event), [`EventType`](schema::EventType),
//!   [`EventRef`](schema::EventRef).
//! - [`store`]: [`EventStore`](store::EventStore), an append-only log with one
//!   JSON-lines file per session, compaction, and the lineage chain walk.
//! - [`summarize`]: [`SummaryStore`](summarize::SummaryStore), the
//!   [`Summarizer`](summarize::Summarizer) trait and the summarisation flow.
//!
//! The store is synchronous; hosts call it from a blocking thread. The crate
//! ships no real summarizer: the host implements the trait.

pub mod schema;
pub mod store;
pub mod summarize;
