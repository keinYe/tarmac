//! Platform desktop notifications (docs/app-rust-spec.md section 11).
//!
//! All OS-specific dispatch stays here so `tarmac-app` stays free of `target_os` checks and
//! `unsafe` code. Delivery failures degrade quietly and never block the caller.

/// Parameters of one desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationRequest {
    pub session_id: String,
    pub title: String,
    pub body: String,
    pub urgent: bool,
}

/// Dispatches a desktop notification asynchronously on a dedicated background thread.
///
/// When the platform notifies us that the user clicked/activated the notification, `on_click` is
/// invoked on that background thread with `req.session_id`. Best-effort failures log to stderr and
/// never block or panic.
pub fn send_notification<F>(req: NotificationRequest, on_click: F)
where
    F: FnOnce(String) + Send + 'static,
{
    std::thread::Builder::new()
        .name("tarmac-notify".to_owned())
        .spawn(move || {
            if let Err(err) = dispatch_blocking(&req, on_click) {
                eprintln!("[tarmac-notify] {err}");
            }
        })
        .ok();
}

#[cfg(target_os = "linux")]
fn dispatch_blocking<F>(req: &NotificationRequest, on_click: F) -> Result<(), String>
where
    F: FnOnce(String),
{
    use std::process::{Command, Stdio};

    let urgency = if req.urgent { "critical" } else { "normal" };
    let mut cmd = Command::new("notify-send");
    cmd.arg("-a")
        .arg("Tarmac")
        .arg("-u")
        .arg(urgency)
        .arg("-A")
        .arg("default=打开会话")
        .arg("--")
        .arg(&req.title)
        .arg(&req.body)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|e| format!("failed to launch notify-send: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "notify-send exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let choice = String::from_utf8_lossy(&output.stdout);
    if choice.trim() == "default" {
        on_click(req.session_id.clone());
    }
    Ok(())
}

#[cfg(windows)]
fn dispatch_blocking<F>(req: &NotificationRequest, on_click: F) -> Result<(), String>
where
    F: FnOnce(String),
{
    use std::process::Stdio;

    use crate::process::background_command;

    // Pass untrusted text exclusively via environment variables so PowerShell never interpolates
    // arbitrary terminal or project titles into a command string.
    let script = r#"
$ErrorActionPreference = 'Stop'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null
$appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$escapedTitle = [System.Security.SecurityElement]::Escape($env:TARMAC_NOTIFY_TITLE)
$escapedBody = [System.Security.SecurityElement]::Escape($env:TARMAC_NOTIFY_BODY)
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$escapedTitle</text><text>$escapedBody</text></binding></visual></toast>")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
$script:activated = $false
$done = [System.Threading.ManualResetEventSlim]::new($false)
$null = $toast.add_Activated({ $script:activated = $true; $done.Set() })
$null = $toast.add_Dismissed({ $done.Set() })
$null = $toast.add_Failed({ $done.Set() })
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
$null = $done.Wait(60000)
if ($script:activated) { Write-Output 'default' }
"#;
    let mut cmd = background_command("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("TARMAC_NOTIFY_TITLE", &req.title)
        .env("TARMAC_NOTIFY_BODY", &req.body)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("failed to launch powershell toast: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "windows toast exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let choice = String::from_utf8_lossy(&output.stdout);
    if choice.trim() == "default" {
        on_click(req.session_id.clone());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn dispatch_blocking<F>(req: &NotificationRequest, _on_click: F) -> Result<(), String>
where
    F: FnOnce(String),
{
    use std::process::{Command, Stdio};

    let script = r#"on run argv
  display notification (item 2 of argv) with title (item 1 of argv)
end run"#;
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg(&req.title)
        .arg(&req.body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to launch osascript: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "osascript exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(all(not(target_os = "linux"), not(windows), not(target_os = "macos")))]
fn dispatch_blocking<F>(_req: &NotificationRequest, _on_click: F) -> Result<(), String>
where
    F: FnOnce(String),
{
    Err("desktop notifications unsupported on this target".to_owned())
}
