//! The default shell of a new terminal and its arguments, chosen together: a Windows shell has
//! no login flag.

/// A program and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    pub command: String,
    pub args: Vec<String>,
}

/// The default shell of this machine: `$SHELL -l` (or `/bin/sh -l`) on POSIX; on Windows
/// PowerShell 7 from `PATH`, the bundled Windows PowerShell, any `powershell.exe` on `PATH`, and
/// finally `%ComSpec%`.
pub fn default_shell() -> ShellCommand {
    let env = |name: &str| std::env::var(name).ok();
    #[cfg(windows)]
    {
        windows_shell(env, |file| std::path::Path::new(file).exists())
    }
    #[cfg(not(windows))]
    {
        posix_shell(env)
    }
}

#[cfg(any(not(windows), test))]
fn posix_shell(env: impl Fn(&str) -> Option<String>) -> ShellCommand {
    let command = env("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned());
    ShellCommand {
        command,
        args: vec!["-l".to_owned()],
    }
}

/// PowerShell writes Unicode to the console, but decodes native programs' piped output with the
/// OEM code page unless told otherwise; agents and git print UTF-8.
#[cfg(any(windows, test))]
const POWERSHELL_UTF8: &str = "[Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)";

#[cfg(any(windows, test))]
fn windows_shell(
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&str) -> bool,
) -> ShellCommand {
    use crate::winpath;
    let path = env("PATH").or_else(|| env("Path")).unwrap_or_default();
    let on_path = |name: &str| {
        path.split(';')
            .filter(|directory| !directory.is_empty() && winpath::is_absolute(directory))
            .map(|directory| winpath::join(directory, name))
            .find(|file| exists(file))
    };
    let system = env("SystemRoot")
        .or_else(|| env("SYSTEMROOT"))
        .unwrap_or_else(|| "C:\\Windows".to_owned());
    let bundled = winpath::join(&system, "System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let powershell = on_path("pwsh.exe")
        .or_else(|| exists(&bundled).then_some(bundled))
        .or_else(|| on_path("powershell.exe"));
    if let Some(command) = powershell {
        let args = ["-NoLogo", "-NoExit", "-Command", POWERSHELL_UTF8]
            .map(str::to_owned)
            .to_vec();
        return ShellCommand { command, args };
    }
    let command = env("ComSpec")
        .or_else(|| env("COMSPEC"))
        .unwrap_or_else(|| winpath::join(&system, "System32\\cmd.exe"));
    ShellCommand {
        command,
        args: Vec::new(),
    }
}

/// Quotes `text` as one argument of a command an agent's configuration runs through its shell:
/// POSIX `sh` single quotes; on Windows double quotes, which cmd.exe and PowerShell both hand to
/// the program, read back by the C runtime's rules. `None` when it cannot be quoted there: empty,
/// a newline or NUL, or on Windows a double quote.
pub fn quote_config_arg(text: &str) -> Option<String> {
    #[cfg(windows)]
    {
        quote_windows(text)
    }
    #[cfg(not(windows))]
    {
        quote_posix(text)
    }
}

/// The text of one whole argument quoted by [`quote_config_arg`]; `None` for anything else.
pub fn unquote_config_arg(quoted: &str) -> Option<String> {
    #[cfg(windows)]
    {
        unquote_windows(quoted)
    }
    #[cfg(not(windows))]
    {
        unquote_posix(quoted)
    }
}

fn quotable(text: &str) -> bool {
    !text.is_empty() && !text.contains(['\n', '\r', '\0'])
}

#[cfg(any(not(windows), test))]
fn quote_posix(text: &str) -> Option<String> {
    quotable(text).then(|| format!("'{}'", text.replace('\'', r"'\''")))
}

/// Single-quoted runs joined by `\'`, exactly as [`quote_posix`] writes them.
#[cfg(any(not(windows), test))]
fn unquote_posix(quoted: &str) -> Option<String> {
    let mut text = String::new();
    let mut rest = quoted;
    loop {
        let (run, after) = rest.strip_prefix('\'')?.split_once('\'')?;
        text.push_str(run);
        if after.is_empty() {
            return quotable(&text).then_some(text);
        }
        text.push('\'');
        rest = after.strip_prefix(r"\'")?;
    }
}

/// Backslashes are literal except before a double quote, so a trailing run is doubled to keep
/// the closing quote.
#[cfg(any(windows, test))]
fn quote_windows(text: &str) -> Option<String> {
    if !quotable(text) || text.contains('"') {
        return None;
    }
    let trailing = text.len() - text.trim_end_matches('\\').len();
    Some(format!("\"{text}{}\"", "\\".repeat(trailing)))
}

#[cfg(any(windows, test))]
fn unquote_windows(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let trailing = inner.len() - inner.trim_end_matches('\\').len();
    if inner.contains('"') || trailing % 2 != 0 {
        return None;
    }
    let text = &inner[..inner.len() - trailing / 2];
    quotable(text).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn config_args_round_trip_through_each_platforms_quoting() {
        for text in [
            "python3 ~/.gemini/antigravity-cli/statusline.py",
            "echo 'it''s' \"x\" $HOME",
            "'",
            "a'",
            "'a",
            "C:\\tools\\",
            "C:\\tools\\\\",
        ] {
            let posix = quote_posix(text).unwrap();
            assert_eq!(unquote_posix(&posix).as_deref(), Some(text), "{posix}");
        }
        assert_eq!(quote_posix("it's").unwrap(), r"'it'\''s'");

        for text in [
            "node C:\\Users\\me\\status.js --flag",
            "C:\\tools\\",
            "C:\\tools\\\\",
            "echo 'single' %PATH% $x",
        ] {
            let windows = quote_windows(text).unwrap();
            assert_eq!(
                unquote_windows(&windows).as_deref(),
                Some(text),
                "{windows}"
            );
        }
        assert_eq!(quote_windows("C:\\tools\\").unwrap(), r#""C:\tools\\""#);
        assert_eq!(quote_windows("say \"hi\""), None);

        for text in ["", "a\nb", "a\rb", "a\0b"] {
            assert_eq!(quote_posix(text), None, "{text:?}");
            assert_eq!(quote_windows(text), None, "{text:?}");
        }
        for quoted in ["", "'a", "a'", "'a' 'b'", "'a'\\'", "''", "'a'x"] {
            assert_eq!(unquote_posix(quoted), None, "{quoted}");
        }
        for quoted in ["", "\"a", "a\"", "\"a\"b\"", r#""a\""#, "\"\""] {
            assert_eq!(unquote_windows(quoted), None, "{quoted}");
        }
        let native = quote_config_arg("echo ok").unwrap();
        assert_eq!(unquote_config_arg(&native).as_deref(), Some("echo ok"));
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn posix_default_shell_is_a_login_shell() {
        assert_eq!(
            posix_shell(env_of(&[("SHELL", "/bin/zsh")])),
            ShellCommand {
                command: "/bin/zsh".into(),
                args: vec!["-l".into()]
            }
        );
        assert_eq!(
            posix_shell(env_of(&[])),
            ShellCommand {
                command: "/bin/sh".into(),
                args: vec!["-l".into()]
            }
        );
        assert_eq!(posix_shell(env_of(&[("SHELL", "")])).command, "/bin/sh");
    }

    #[test]
    fn windows_default_shell_prefers_pwsh_then_bundled_powershell_then_comspec() {
        let pwsh = "C:\\Program Files\\PowerShell\\7\\pwsh.exe";
        let bundled = "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe";
        let env = [
            (
                "Path",
                "relative;C:\\Program Files\\PowerShell\\7;C:\\Windows\\System32",
            ),
            ("SystemRoot", "C:\\Windows"),
        ];
        let with_pwsh = windows_shell(env_of(&env), |file| file == pwsh || file == bundled);
        assert_eq!(with_pwsh.command, pwsh);
        assert_eq!(with_pwsh.args[..3], ["-NoLogo", "-NoExit", "-Command"]);
        assert!(with_pwsh.args[3].contains("OutputEncoding"));
        assert!(!with_pwsh.args.iter().any(|arg| arg == "-l"));
        assert_eq!(
            windows_shell(env_of(&env), |file| file == bundled).command,
            bundled
        );

        let mut with_comspec = env.to_vec();
        with_comspec.push(("ComSpec", "C:\\Windows\\System32\\cmd.exe"));
        assert_eq!(
            windows_shell(env_of(&with_comspec), |_| false),
            ShellCommand {
                command: "C:\\Windows\\System32\\cmd.exe".into(),
                args: vec![]
            }
        );
        // Without ComSpec, cmd.exe under SystemRoot.
        assert_eq!(
            windows_shell(env_of(&[("SystemRoot", "D:\\Win")]), |_| false).command,
            "D:\\Win\\System32\\cmd.exe"
        );
        // A relative PATH entry is never searched, even when a file would match there.
        assert_eq!(
            windows_shell(env_of(&[("PATH", "tools")]), |file| file
                .ends_with("pwsh.exe"))
            .command,
            "C:\\Windows\\System32\\cmd.exe"
        );
    }

    #[test]
    fn default_shell_of_this_machine_has_a_command() {
        assert!(!default_shell().command.is_empty());
    }
}
