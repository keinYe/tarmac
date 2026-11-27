//! The Tarmac desktop App. The GUI arrives with the App milestone; until then it only reports that
//! it is a development build.

fn main() {
    eprintln!(
        "tarmac-app {}: Rust rewrite in progress, no GUI yet",
        env!("CARGO_PKG_VERSION")
    );
    std::process::exit(2);
}
