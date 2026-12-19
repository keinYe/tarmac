//! Independent read-only Git History window (`docs/app-rust-spec.md` §14.3 & §15).
//!
//! Left pane: multi-lane DAG commit graph + branch/HEAD/tag pills + commit summary list.
//! Right pane: selected commit metadata, `+added / -removed` diffstat bar, file filter chips,
//! grouped read-only unified diffs and "insert reference into active session".
//! Strictly read-only: no stage, commit, checkout, rebase, or worktree write operations.

pub mod graph;
pub mod model;
pub mod view;
pub mod window;
