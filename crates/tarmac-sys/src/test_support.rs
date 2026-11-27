use std::path::PathBuf;

/// A fresh directory under the workspace's `.tmp/`, never the system temporary directory.
pub(crate) fn temp_dir() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/rust-rewrite/g2/sys");
    std::fs::create_dir_all(&base).expect("create test base directory");
    let base = base.canonicalize().expect("resolve test base directory");
    tempfile::Builder::new()
        .prefix("t-")
        .tempdir_in(base)
        .expect("create test directory")
}
