//! Remote host support: SSH configuration, russh first-time onboarding, system `ssh` +
//! `tarmac bridge` tunnels, single-file auto-push, and clipboard/drag-drop image uploads.

pub mod bridge;
pub mod config;
pub mod first_connect;
pub mod hosts;
pub mod push;
pub mod ssh_alias;
#[cfg(test)]
pub mod test_server;
pub mod upload;
