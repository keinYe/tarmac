//! The `tarmac` single binary. Subcommands arrive with the core milestone; until then it only
//! reports that it is a development build.

fn main() {
    eprintln!(
        "tarmac {}: Rust rewrite in progress, no commands yet",
        env!("CARGO_PKG_VERSION")
    );
    std::process::exit(2);
}
