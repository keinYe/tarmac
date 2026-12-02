//! Tarmac platform layer (docs/app-rust-spec.md section 1). The only crate that branches on the
//! target platform: processes, system sampling, default shell, shell-rc, local transports and
//! project file access.
//!
//! Every public item has the same signature on Linux, macOS and Windows; platform differences
//! stay inside this crate. The Windows and macOS branches are verified on real machines only.

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("tarmac-sys supports Linux, macOS and Windows");

pub mod env;
mod error;
pub mod files;
pub mod fonts;
pub mod lease;
pub mod notify;
pub mod process;
pub mod project;
pub mod shell;
pub mod shell_rc;
pub mod system;
pub mod transport;
#[cfg(unix)]
mod unix;
#[cfg(any(windows, test))]
mod winpath;

pub use error::Error;

#[cfg(test)]
mod test_support;
