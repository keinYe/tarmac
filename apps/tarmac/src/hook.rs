use std::io::{Read, Write};
use std::path::Path;
use std::process::{self, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tarmac_agents::agent;
use tarmac_core::time::{format_iso, new_uuid_v4, now_ms};
use tarmac_proto::{
    Client, ClientError, HOOK_BYTES, HOOK_TIMEOUT, HookEnvelope, Provider, Request,
};
use tarmac_sys::files::{create_new_private, is_private_owned_dir};
use tarmac_sys::process::{REPORTS_HOOK_PID, hook_ancestor, shell_forward_command};
use tarmac_sys::transport::connect_blocking;

fn parse_provider(raw: &str) -> Option<Provider> {
    match raw {
        "claude" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        "kimi" => Some(Provider::Kimi),
        "agy" => Some(Provider::Agy),
        _ => None,
    }
}

fn read_stdin_bounded(timeout: Duration) -> Result<Vec<u8>, &'static str> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut out = Vec::with_capacity(4096);
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ok(out));
                    return;
                }
                Ok(n) => {
                    if out.len() + n > HOOK_BYTES {
                        let _ = tx.send(Err("invalid-payload"));
                        return;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(_) => {
                    let _ = tx.send(Err("invalid-payload"));
                    return;
                }
            }
        }
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(_) => Err("timeout"),
    }
}

fn record_failure(
    event_id: &str,
    session_id: &str,
    instance_id: &str,
    provider: Provider,
    reason: &str,
) {
    let Ok(dir) = std::env::var("TARMAC_HOOK_FAILURE_DIR") else {
        return;
    };
    let path = Path::new(&dir);
    if !path.is_absolute() || !is_private_owned_dir(path) {
        return;
    }
    if event_id.len() != 36 || !event_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return;
    }
    let marker = path.join(format!("{event_id}.json"));
    let body = serde_json::json!({
        "eventId": event_id,
        "sessionId": session_id,
        "instanceId": instance_id,
        "provider": provider,
        "at": format_iso(now_ms()),
        "reason": reason,
    });
    if let Ok(text) = serde_json::to_string(&body)
        && let Ok(mut file) = create_new_private(&marker)
    {
        let _ = writeln!(file, "{text}");
    }
}

fn deliver_hook(
    socket: &str,
    token: Option<&str>,
    event: HookEnvelope,
    deadline: Instant,
) -> Result<(), &'static str> {
    let mut last_reason = "unavailable";
    for attempt in 0..2 {
        let now = Instant::now();
        if now >= deadline {
            return Err("timeout");
        }
        let remaining = deadline - now;
        let connect_timeout = remaining.min(Duration::from_millis(100));
        let stream = match connect_blocking(socket, Some(connect_timeout)) {
            Ok(s) => s,
            Err(_) => {
                last_reason = "unavailable";
                continue;
            }
        };
        let remaining_after = deadline.saturating_duration_since(Instant::now());
        if remaining_after.is_zero() {
            return Err("timeout");
        }
        let _ = stream.set_read_timeout(Some(remaining_after));
        let mut client = Client::new(stream);
        if let Some(tok) = token
            && !tok.is_empty()
            && let Err(err) = client.request(Request::Auth {
                token: tok.to_owned(),
            })
        {
            last_reason = classify_client_error(&err);
            if last_reason == "rejected" || attempt == 1 {
                return Err(last_reason);
            }
            continue;
        }
        match client.request(Request::Hook {
            event: event.clone(),
        }) {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_reason = classify_client_error(&err);
                if last_reason == "rejected" {
                    return Err(last_reason);
                }
            }
        }
    }
    Err(last_reason)
}

fn classify_client_error(err: &ClientError) -> &'static str {
    match err {
        ClientError::Timeout | ClientError::ShutdownTimeout => "timeout",
        ClientError::Disconnected | ClientError::Io { .. } => "unavailable",
        ClientError::Daemon(msg) if msg.contains("timeout") => "timeout",
        ClientError::Daemon(_) => "rejected",
        _ => "rejected",
    }
}

fn send_hook_bytes(provider: Provider, raw_stdin: &[u8], status_line: bool, start: Instant) {
    let deadline = start + HOOK_TIMEOUT;
    let Ok(socket) = std::env::var("TARMAC_SOCKET") else {
        return;
    };
    let Ok(session_id) = std::env::var("TARMAC_SESSION_ID") else {
        return;
    };
    let Ok(instance_id) = std::env::var("TARMAC_INSTANCE_ID") else {
        return;
    };
    if socket.is_empty() || session_id.is_empty() || instance_id.is_empty() {
        return;
    }

    let event_id = new_uuid_v4();
    let payload = match agent(provider).hook_payload(raw_stdin, status_line) {
        Ok(p) => p,
        Err(_) => {
            record_failure(
                &event_id,
                &session_id,
                &instance_id,
                provider,
                "invalid-payload",
            );
            return;
        }
    };

    let (agent_pid, hook_pid) = if REPORTS_HOOK_PID {
        (None, Some(process::id()))
    } else {
        (
            hook_ancestor(|entry| agent(provider).is_hook_ancestor(entry)),
            None,
        )
    };

    let envelope = HookEnvelope {
        event_id: event_id.clone(),
        session_id: session_id.clone(),
        instance_id: instance_id.clone(),
        provider,
        agent_pid,
        hook_pid,
        hook_started_at: Some(now_ms()),
        payload,
    };
    let token = std::env::var("TARMAC_TOKEN").ok();
    if let Err(reason) = deliver_hook(&socket, token.as_deref(), envelope, deadline) {
        record_failure(&event_id, &session_id, &instance_id, provider, reason);
    }
}

pub fn run_hook_cmd(args: &[String]) {
    let start = Instant::now();
    let provider = args.first().and_then(|s| parse_provider(s));
    if let Some(prov) = provider {
        let has_session = std::env::var_os("TARMAC_SOCKET").is_some_and(|v| !v.is_empty())
            && std::env::var_os("TARMAC_SESSION_ID").is_some_and(|v| !v.is_empty())
            && std::env::var_os("TARMAC_INSTANCE_ID").is_some_and(|v| !v.is_empty());
        if has_session {
            match read_stdin_bounded(HOOK_TIMEOUT) {
                Ok(bytes) => send_hook_bytes(prov, &bytes, false, start),
                Err(reason) => {
                    if let (Ok(sid), Ok(iid)) = (
                        std::env::var("TARMAC_SESSION_ID"),
                        std::env::var("TARMAC_INSTANCE_ID"),
                    ) {
                        record_failure(&new_uuid_v4(), &sid, &iid, prov, reason);
                    }
                }
            }
        }
    }
    if provider != Some(Provider::Kimi) {
        println!("{{}}");
    }
    // Exit promptly so any background stdin reader waiting on an unclosed pipe cannot stall exit.
    process::exit(0);
}

pub fn run_statusline_cmd(args: &[String]) -> i32 {
    let Some(prov_str) = args.first().map(String::as_str) else {
        eprintln!("statusline requires <claude|agy> --forward <command>");
        return 1;
    };
    let Some(provider) = parse_provider(prov_str).filter(|p| agent(*p).forwards_status_line())
    else {
        eprintln!("statusline supports claude or agy");
        return 1;
    };

    let mut forward: Option<&str> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--forward" => {
                i += 1;
                let Some(cmd) = args.get(i).map(|c| c.trim()).filter(|c| !c.is_empty()) else {
                    eprintln!("--forward must name the existing statusLine command");
                    return 1;
                };
                forward = Some(cmd);
            }
            // cmd.exe passes the ` # tarmac-app` marker on as arguments.
            "#" => break,
            other => {
                eprintln!("unexpected statusline argument: {other}");
                return 1;
            }
        }
        i += 1;
    }

    let start = Instant::now();
    let input_bytes = read_stdin_bounded(HOOK_TIMEOUT).unwrap_or_default();
    // Without a command to forward, only report; the status line prints nothing.
    let Some(cmd) = forward else {
        if !input_bytes.is_empty() {
            send_hook_bytes(provider, &input_bytes, true, start);
        }
        return 0;
    };

    let mut forward_cmd = shell_forward_command(cmd);
    forward_cmd
        .env_remove("ELECTRON_RUN_AS_NODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut exit_code = 0;
    if let Ok(mut child) = forward_cmd.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&input_bytes);
        }
        let report_handle = (!input_bytes.is_empty()).then(|| {
            let bytes = input_bytes.clone();
            thread::spawn(move || send_hook_bytes(provider, &bytes, true, start))
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code().unwrap_or(1);
                    break;
                }
                Ok(None) if Instant::now() < wait_deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        if let Some(h) = report_handle {
            let _ = h.join();
        }
    } else if !input_bytes.is_empty() {
        send_hook_bytes(provider, &input_bytes, true, start);
    }

    exit_code
}
