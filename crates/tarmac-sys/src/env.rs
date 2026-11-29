//! Process environment, user identity, hostname and shutdown signals.

use std::path::PathBuf;

/// Current user's home directory, matching v3 `os.homedir()`.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
                let path = std::env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;
                let mut combined = PathBuf::from(drive);
                combined.push(path);
                Some(combined)
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Current user name as `tarmac-proto` expects for Windows pipe naming.
pub fn current_user() -> String {
    #[cfg(windows)]
    {
        std::env::var("USERNAME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "user".to_owned())
    }
    #[cfg(not(windows))]
    {
        std::env::var("USER")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("LOGNAME").ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
    }
}

/// Machine host name (v3 `os.hostname()`).
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        crate::unix::hostname()
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "localhost".to_owned())
    }
}

/// Resolves when the process receives Ctrl-C (`SIGINT`) or, on Unix, `SIGTERM`.
pub async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut ctrl_c = pin!(tokio::signal::ctrl_c());
        let mut term = pin!(async {
            match sigterm.as_mut() {
                Some(stream) => {
                    let _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        });
        poll_fn(|cx| {
            if ctrl_c.as_mut().poll(cx).is_ready() || term.as_mut().poll(cx).is_ready() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Platform convention for custom titlebar dragging, double-clicking and window controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarStyle {
    /// Linux (X11/Wayland): client-drawn buttons driven by click handlers, drag via
    /// `start_window_move`, double-click via `zoom_window`.
    LinuxClient,
    /// Windows: drag area & control buttons use `WindowControlArea` hit-testing so Windows
    /// handles drag, Snap Layouts, maximize/restore toggle, and `WM_CLOSE` natively.
    WindowsHitTest,
    /// macOS: system traffic lights on the left, drag via `start_window_move`, double-click
    /// via `titlebar_double_click`.
    MacOsTrafficLights,
}

/// Returns the titlebar interaction strategy for the current target platform.
pub const fn titlebar_style() -> TitlebarStyle {
    #[cfg(windows)]
    {
        TitlebarStyle::WindowsHitTest
    }
    #[cfg(target_os = "macos")]
    {
        TitlebarStyle::MacOsTrafficLights
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        TitlebarStyle::LinuxClient
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titlebar_style_matches_target_platform() {
        #[cfg(windows)]
        assert_eq!(titlebar_style(), TitlebarStyle::WindowsHitTest);
        #[cfg(target_os = "macos")]
        assert_eq!(titlebar_style(), TitlebarStyle::MacOsTrafficLights);
        #[cfg(not(any(windows, target_os = "macos")))]
        assert_eq!(titlebar_style(), TitlebarStyle::LinuxClient);
    }
}
