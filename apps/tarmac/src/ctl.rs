use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tarmac_proto::{
    Client, ClientError, CtlCode, CtlOutput, DAEMON_INITIALIZING, DAEMON_SHUTTING_DOWN,
    FOREGROUND_REJECTED, INVALID_REMOTE_REQUEST, PROTOCOL_VERSION, Platform, REMOTE_SCREEN_LINES,
    REMOTE_TEXT_BYTES, RemoteCreated, RemoteKey, RemoteScreen, RemoteSession, Request,
    STALE_SESSION, UNKNOWN_REQUEST_TYPE, default_data_dir, endpoint_path, result_as,
    token_required, valid_origin,
};
use tarmac_sys::env::{current_user, home_dir};
use tarmac_sys::files::read_token;
use tarmac_sys::transport::connect_blocking;

#[derive(Debug)]
struct CtlErr {
    code: CtlCode,
    message: String,
}

impl CtlErr {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: CtlCode::Invalid,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: CtlCode::Unavailable,
            message: message.into(),
        }
    }
}

struct Parsed {
    flags: HashMap<String, Vec<String>>,
    switches: Vec<String>,
    trailing: Vec<String>,
}

fn parse(args: &[String], allowed: &[&str], switches: &[&str]) -> Result<Parsed, CtlErr> {
    let mut flags: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_switches = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            return Ok(Parsed {
                flags,
                switches: seen_switches,
                trailing: args[i + 1..].to_vec(),
            });
        }
        if switches.contains(&arg.as_str()) {
            seen_switches.push(arg.clone());
            i += 1;
            continue;
        }
        if !allowed.contains(&arg.as_str()) {
            let label = if arg.starts_with("--") {
                arg.as_str()
            } else {
                "(positional)"
            };
            return Err(CtlErr::invalid(format!("unexpected argument {label}")));
        }
        i += 1;
        let value = args
            .get(i)
            .ok_or_else(|| CtlErr::invalid(format!("{arg} needs a value")))?;
        flags.entry(arg.clone()).or_default().push(value.clone());
        i += 1;
    }
    Ok(Parsed {
        flags,
        switches: seen_switches,
        trailing: Vec::new(),
    })
}

fn single<'a>(parsed: &'a Parsed, name: &str) -> Result<Option<&'a str>, CtlErr> {
    let Some(values) = parsed.flags.get(name) else {
        return Ok(None);
    };
    if values.len() > 1 {
        return Err(CtlErr::invalid(format!("{name} given more than once")));
    }
    Ok(values.first().map(String::as_str))
}

fn required<'a>(parsed: &'a Parsed, name: &str) -> Result<&'a str, CtlErr> {
    match single(parsed, name)? {
        Some(val) if !val.is_empty() => Ok(val),
        _ => Err(CtlErr::invalid(format!("{name} is required"))),
    }
}

fn identity(parsed: &Parsed) -> Result<(String, String), CtlErr> {
    let session = required(parsed, "--session")?.to_owned();
    let instance = required(parsed, "--instance")?.to_owned();
    Ok((session, instance))
}

fn expect_pid(parsed: &Parsed) -> Result<u32, CtlErr> {
    let raw = required(parsed, "--expect-pid")?;
    let parsed_num: u32 = raw
        .parse()
        .map_err(|_| CtlErr::invalid("--expect-pid must be a process id"))?;
    if parsed_num <= 1 {
        return Err(CtlErr::invalid("--expect-pid must be a process id"));
    }
    Ok(parsed_num)
}

fn read_text_stdin() -> Result<String, CtlErr> {
    let mut stdin = std::io::stdin().lock();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = stdin
            .read(&mut chunk)
            .map_err(|_| CtlErr::invalid("failed reading stdin"))?;
        if n == 0 {
            break;
        }
        if buf.len() + n > REMOTE_TEXT_BYTES {
            return Err(CtlErr::invalid("text exceeds 1 MiB"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if buf.is_empty() {
        return Err(CtlErr::invalid("text is empty"));
    }
    String::from_utf8(buf).map_err(|_| CtlErr::invalid("text is not UTF-8"))
}

struct Prepared {
    request: Request,
    timeout: Duration,
    data_dir: Option<String>,
    kind: OutputKind,
}

enum OutputKind {
    List,
    Screen,
    Created,
    Done,
}

fn prepare(args: &[String]) -> Result<Prepared, CtlErr> {
    let (leading_dir, rest_after_leading) =
        if args.first().map(String::as_str) == Some("--data-dir") {
            let dir = args
                .get(1)
                .ok_or_else(|| CtlErr::invalid("--data-dir needs a value"))?;
            (Some(dir.clone()), &args[2..])
        } else {
            (None, args)
        };
    let Some((sub, rest)) = rest_after_leading.split_first() else {
        return Err(CtlErr::invalid(
            "subcommand must be list, screen, text, key, create or close",
        ));
    };
    let common = ["--data-dir"];
    let merge_dir = |from_flags: Option<&str>| -> Result<Option<String>, CtlErr> {
        match (&leading_dir, from_flags) {
            (Some(_), Some(_)) => Err(CtlErr::invalid("--data-dir given more than once")),
            (Some(a), None) => Ok(Some(a.clone())),
            (None, Some(b)) => Ok(Some(b.to_owned())),
            (None, None) => Ok(None),
        }
    };
    match sub.as_str() {
        "list" => {
            let parsed = parse(rest, &common, &[])?;
            Ok(Prepared {
                request: Request::RemoteList,
                timeout: Duration::from_secs(5),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::List,
            })
        }
        "screen" => {
            let parsed = parse(
                rest,
                &["--data-dir", "--session", "--instance", "--lines"],
                &["--no-join"],
            )?;
            let lines = match single(&parsed, "--lines")? {
                Some(raw) => raw.parse::<u32>().map_err(|_| {
                    CtlErr::invalid(format!("--lines must be 1-{REMOTE_SCREEN_LINES}"))
                })?,
                None => 30,
            };
            if !(1..=REMOTE_SCREEN_LINES).contains(&lines) {
                return Err(CtlErr::invalid(format!(
                    "--lines must be 1-{REMOTE_SCREEN_LINES}"
                )));
            }
            let (session_id, instance_id) = identity(&parsed)?;
            let join = !parsed.switches.iter().any(|s| s == "--no-join");
            Ok(Prepared {
                request: Request::RemoteScreen {
                    session_id,
                    instance_id,
                    lines,
                    join,
                },
                timeout: Duration::from_secs(5),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::Screen,
            })
        }
        "text" => {
            let parsed = parse(
                rest,
                &["--data-dir", "--session", "--instance", "--expect-pid"],
                &[],
            )?;
            let (session_id, instance_id) = identity(&parsed)?;
            let expect_pid = expect_pid(&parsed)?;
            let text = read_text_stdin()?;
            Ok(Prepared {
                request: Request::RemoteText {
                    session_id,
                    instance_id,
                    expect_pid,
                    text,
                },
                timeout: Duration::from_secs(5),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::Done,
            })
        }
        "key" => {
            let parsed = parse(
                rest,
                &[
                    "--data-dir",
                    "--session",
                    "--instance",
                    "--expect-pid",
                    "--key",
                ],
                &[],
            )?;
            let raw_keys = parsed.flags.get("--key").cloned().unwrap_or_default();
            if raw_keys.is_empty() {
                return Err(CtlErr::invalid("--key is required"));
            }
            let mut keys = Vec::with_capacity(raw_keys.len());
            for name in &raw_keys {
                let parsed_key = RemoteKey::parse(name).ok_or_else(|| {
                    CtlErr::invalid("unknown key; allowed: Enter, Up, Down, Escape")
                })?;
                keys.push(parsed_key);
            }
            if keys.len() > 64 {
                return Err(CtlErr::invalid("too many keys (max 64)"));
            }
            let (session_id, instance_id) = identity(&parsed)?;
            let expect_pid = expect_pid(&parsed)?;
            Ok(Prepared {
                request: Request::RemoteKey {
                    session_id,
                    instance_id,
                    expect_pid,
                    keys,
                },
                timeout: Duration::from_secs(5),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::Done,
            })
        }
        "create" => {
            let parsed = parse(rest, &["--data-dir", "--cwd", "--origin"], &[])?;
            let cwd = required(&parsed, "--cwd")?.to_owned();
            if !Path::new(&cwd).is_absolute() {
                return Err(CtlErr::invalid("--cwd must be an absolute directory"));
            }
            let origin = match single(&parsed, "--origin")? {
                Some(o) => {
                    if !valid_origin(o) {
                        return Err(CtlErr::invalid("--origin must match [a-z0-9-]{1,32}"));
                    }
                    Some(o.to_owned())
                }
                None => None,
            };
            let Some((command, args)) = parsed.trailing.split_first() else {
                return Err(CtlErr::invalid("the program follows --"));
            };
            if command.is_empty() {
                return Err(CtlErr::invalid("the program follows --"));
            }
            Ok(Prepared {
                request: Request::RemoteCreate {
                    cwd,
                    command: command.clone(),
                    args: args.to_vec(),
                    origin,
                },
                timeout: Duration::from_secs(8),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::Created,
            })
        }
        "close" => {
            let parsed = parse(
                rest,
                &["--data-dir", "--session", "--instance", "--expect-pid"],
                &[],
            )?;
            let (session_id, instance_id) = identity(&parsed)?;
            let expect_pid = expect_pid(&parsed)?;
            Ok(Prepared {
                request: Request::RemoteClose {
                    session_id,
                    instance_id,
                    expect_pid,
                },
                timeout: Duration::from_secs(5),
                data_dir: merge_dir(single(&parsed, "--data-dir")?)?,
                kind: OutputKind::Done,
            })
        }
        _ => Err(CtlErr::invalid(
            "subcommand must be list, screen, text, key, create or close",
        )),
    }
}

fn map_client_error(err: ClientError) -> CtlErr {
    if let Some(version) = err.legacy_version() {
        return CtlErr {
            code: CtlCode::Failed,
            message: format!(
                "Tarmac daemon speaks legacy protocol v{version}; restart it to use v{PROTOCOL_VERSION}"
            ),
        };
    }
    match err {
        ClientError::Daemon(msg) => match msg.as_str() {
            STALE_SESSION => CtlErr {
                code: CtlCode::Stale,
                message: "session or instance is gone; refresh the list".to_owned(),
            },
            FOREGROUND_REJECTED => CtlErr {
                code: CtlCode::Rejected,
                message: "expected process is not in the foreground".to_owned(),
            },
            INVALID_REMOTE_REQUEST => CtlErr::invalid("daemon rejected the arguments"),
            UNKNOWN_REQUEST_TYPE => CtlErr {
                code: CtlCode::Unsupported,
                message: "Tarmac daemon is too old for ctl; restart the App".to_owned(),
            },
            DAEMON_INITIALIZING | DAEMON_SHUTTING_DOWN => CtlErr::unavailable(msg),
            _ => CtlErr {
                code: CtlCode::Failed,
                message: msg,
            },
        },
        ClientError::Disconnected | ClientError::Timeout | ClientError::Io { .. } => {
            CtlErr::unavailable("Tarmac daemon connection lost")
        }
        other => CtlErr {
            code: CtlCode::Failed,
            message: other.to_string(),
        },
    }
}

fn execute(args: &[String]) -> Result<CtlOutput, CtlErr> {
    let prepared = prepare(args)?;
    let platform = Platform::current();
    // Inherited `TARMAC_*` variables are explicitly ignored by `ctl`.
    let data_dir = match prepared.data_dir {
        Some(dir) => {
            if !Path::new(&dir).is_absolute() {
                return Err(CtlErr::invalid("--data-dir must be absolute"));
            }
            PathBuf::from(dir)
        }
        None => {
            let home = home_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            PathBuf::from(default_data_dir(platform, |k| std::env::var(k).ok(), &home))
        }
    };

    let user = current_user();
    let endpoint = endpoint_path(&data_dir.to_string_lossy(), platform, &user)
        .map_err(|_| CtlErr::unavailable("no daemon endpoint for this data directory"))?;

    let token = if token_required(platform) {
        Some(read_token(&data_dir).ok_or_else(|| {
            CtlErr::unavailable("no daemon endpoint token for this data directory")
        })?)
    } else {
        None
    };

    let stream = connect_blocking(&endpoint, Some(prepared.timeout))
        .map_err(|_| CtlErr::unavailable("Tarmac daemon is not running"))?;
    let mut client = Client::new(stream);

    if let Some(tok) = token {
        client
            .request(Request::Auth { token: tok })
            .map_err(map_client_error)?;
    }

    let value = client.request(prepared.request).map_err(map_client_error)?;

    match prepared.kind {
        OutputKind::List => {
            let sessions: Vec<RemoteSession> = result_as(value).map_err(|e| CtlErr {
                code: CtlCode::Failed,
                message: e.to_string(),
            })?;
            Ok(CtlOutput::Sessions(sessions))
        }
        OutputKind::Screen => {
            let screen: RemoteScreen = result_as(value).map_err(|e| CtlErr {
                code: CtlCode::Failed,
                message: e.to_string(),
            })?;
            Ok(CtlOutput::Screen(screen))
        }
        OutputKind::Created => {
            let created: RemoteCreated = result_as(value).map_err(|e| CtlErr {
                code: CtlCode::Failed,
                message: e.to_string(),
            })?;
            Ok(CtlOutput::Created(created))
        }
        OutputKind::Done => Ok(CtlOutput::Done),
    }
}

pub fn run(args: &[String]) -> i32 {
    let output = match execute(args) {
        Ok(out) => out,
        Err(err) => CtlOutput::Failed {
            code: err.code,
            message: err.message,
        },
    };
    let ok = !matches!(output, CtlOutput::Failed { .. });
    let line = serde_json::to_string(&output)
        .unwrap_or_else(|_| r#"{"ok":false,"code":"failed","message":"encode failed"}"#.to_owned());
    println!("{line}");
    if ok { 0 } else { 1 }
}
