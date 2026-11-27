//! The `tarmac` single binary: daemon host, hooks, statusLine forwarder, ctl, SSH bridge, and
//! config/shell-rc installer (docs/app-rust-spec.md section 9).

mod bridge;
mod config_cmd;
mod ctl;
mod daemon;
mod hook;

use std::process;

const USAGE: &str = "usage: tarmac daemon [--data-dir <dir>] | ctl <list|screen|text|key|create|close> [...] | bridge [--data-dir <dir>] | hook <claude|codex|kimi|agy> | statusline <claude|agy> --forward <command> | config <snippet|plan|install|uninstall> [...] | shell-rc <plan|install|uninstall> [...] | --version";

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|first| first == "cli") {
        args.remove(0);
    }

    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        process::exit(1);
    };

    if matches!(cmd, "--version" | "-V") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let rest = &args[1..];
    match cmd {
        "ctl" => {
            let code = ctl::run(rest);
            process::exit(code);
        }
        "hook" => {
            hook::run_hook_cmd(rest);
        }
        "statusline" => {
            let code = hook::run_statusline_cmd(rest);
            process::exit(code);
        }
        "daemon" => {
            if let Err(err) = daemon::run(rest) {
                eprintln!("{err}");
                process::exit(1);
            }
        }
        "bridge" => {
            if let Err(err) = bridge::run(rest) {
                eprintln!("{err}");
                process::exit(1);
            }
        }
        "config" => {
            if let Err(err) = config_cmd::run_config(rest) {
                eprintln!("{err}");
                process::exit(1);
            }
        }
        "shell-rc" => {
            if let Err(err) = config_cmd::run_shell_rc(rest) {
                eprintln!("{err}");
                process::exit(1);
            }
        }
        _ => {
            eprintln!("{USAGE}");
            process::exit(1);
        }
    }
}
