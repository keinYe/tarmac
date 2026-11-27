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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
