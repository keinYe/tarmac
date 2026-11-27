//! Test helpers shared by every module of this crate.

use std::path::PathBuf;

/// A fresh directory under the repository's `.tmp/rust-rewrite/g3/agents/`, never the system
/// temporary directory; removed when dropped.
pub(crate) fn temp_dir() -> tempfile::TempDir {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/rust-rewrite/g3/agents");
    std::fs::create_dir_all(&root).expect("create test root");
    let root = std::fs::canonicalize(root).expect("canonical test root");
    tempfile::Builder::new()
        .prefix("t-")
        .tempdir_in(root)
        .expect("create test directory")
}
