//! The daemon token (docs/app-rust-spec.md section 4.1): 32 random bytes as 64 lowercase hex
//! characters. Writing and reading the file is `tarmac-sys`'s job.

use crate::limits::is_lower_hex;

/// Token file in the data directory.
pub const TOKEN_FILE: &str = "daemon.token";

/// A new random token.
pub fn new_token() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// 64 lowercase hex characters.
pub fn valid_token(token: &str) -> bool {
    token.len() == 64 && is_lower_hex(token)
}

/// The token in a token file's contents, or `None` when the contents do not qualify.
pub fn parse_token_file(contents: &str) -> Option<&str> {
    let token = contents.trim();
    valid_token(token).then_some(token)
}

/// What the token file holds: the token and a newline.
pub fn token_file_contents(token: &str) -> String {
    format!("{token}\n")
}

/// Compares in time that depends only on the lengths.
pub fn same_token(expected: &str, actual: &str) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    let difference = expected
        .bytes()
        .zip(actual.bytes())
        .fold(0u8, |acc, (a, b)| std::hint::black_box(acc | (a ^ b)));
    difference == 0
}
