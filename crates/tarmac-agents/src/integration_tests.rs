//! G3 checkpoint 6: the four adapters together. Recognition conflicts in the registry, install →
//! uninstall round trips in isolated directories, and upgrade plans for entries an older Tarmac
//! installed. Synthetic processes and files only.

use std::fs;
use std::path::Path;

use tarmac_proto::Provider;
use tarmac_sys::process::ProcessEntry;

use crate::config::{Operation, Plan};
use crate::test_support::temp_dir;
use crate::{AgentEnv, agent, agents, identify};

/// The provider as hook commands name it (`tarmac hook <name>`).
fn name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Kimi => "kimi",
        Provider::Agy => "agy",
    }
}

fn process(command: &str, argv: Option<&[&str]>, executable: Option<&str>) -> ProcessEntry {
    ProcessEntry {
        pid: 100,
        ppid: 1,
        pgid: 100,
        tpgid: 100,
        state: 'S',
        command: command.into(),
        argv: argv.map(|argv| argv.iter().map(|arg| (*arg).to_owned()).collect()),
        executable: executable.map(str::to_owned),
        started_at: None,
    }
}

#[test]
fn every_process_is_claimed_by_at_most_the_expected_adapter() {
    use Provider::*;
    let cases: Vec<(ProcessEntry, Option<Provider>)> = vec![
        (process("claude", None, None), Some(Claude)),
        (
            process(
                "node",
                Some(&[
                    "node",
                    "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                ]),
                None,
            ),
            Some(Claude),
        ),
        (process("codex", None, None), Some(Codex)),
        (process("codex-ds", None, None), Some(Codex)),
        (
            process(
                "node",
                Some(&["node", "/usr/lib/node_modules/@openai/codex/bin/codex.js"]),
                None,
            ),
            Some(Codex),
        ),
        (process("kimi", None, None), Some(Kimi)),
        (
            process("kimi-code", None, Some("/home/me/.local/bin/kimi-code")),
            Some(Kimi),
        ),
        (
            process("python3", Some(&["python3", "-m", "kimi_cli"]), None),
            Some(Kimi),
        ),
        (
            process(
                "node",
                Some(&[
                    "node",
                    "/usr/lib/node_modules/@moonshot-ai/kimi-code/dist/main.mjs",
                ]),
                None,
            ),
            Some(Kimi),
        ),
        (process("agy", None, None), Some(Agy)),
        // A native Kimi binary whose title looks like another agent stays Kimi (v3 order).
        (
            process("claude", None, Some("/home/me/.local/bin/kimi")),
            Some(Kimi),
        ),
        (
            process("codex", None, Some("/home/me/.local/bin/kimi")),
            Some(Kimi),
        ),
        // Not agents: shells, plain Node, an agent name only inside a shell command, lookalikes.
        (process("bash", Some(&["bash"]), None), None),
        (process("node", Some(&["node", "server.js"]), None), None),
        (process("sh", Some(&["sh", "-c", "claude"]), None), None),
        (
            process(
                "node",
                Some(&["node", "-e", "require('@openai/codex/bin/codex.js')"]),
                None,
            ),
            None,
        ),
        (process("claude-helper", None, None), None),
        (process("agy-tool", None, None), None),
    ];
    for (entry, expected) in cases {
        let found = identify(&entry).map(|who| who.provider);
        assert_eq!(found, expected, "{entry:?}");
        let claims: Vec<Provider> = agents()
            .into_iter()
            .filter(|a| a.identify(&entry).is_some())
            .map(|a| a.provider())
            .collect();
        // Only a renamed Kimi binary may be claimed twice; the registry order resolves it.
        if entry
            .executable
            .as_deref()
            .is_some_and(|exe| exe.ends_with("/kimi"))
        {
            assert!(claims.contains(&Kimi), "{entry:?}");
        } else {
            assert!(claims.len() <= 1, "{entry:?} claimed by {claims:?}");
        }
    }
    let profile = identify(&process("codex-ds", None, None)).and_then(|who| who.profile);
    assert_eq!(profile.as_deref(), Some("deepseek"));
}

/// Each adapter with its config file name and a user file to start from (in the format Tarmac
/// writes, so the round trip can be compared byte for byte).
fn fixtures() -> Vec<(Provider, &'static str, String)> {
    let json = |text: &str| {
        crate::config::json_hooks::render(&crate::config::json_hooks::parse(text).unwrap())
    };
    vec![
        (
            Provider::Claude,
            "settings.json",
            json(r#"{"theme":"dark","hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]},"model":"m"}"#),
        ),
        (
            Provider::Codex,
            "hooks.json",
            json(r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#),
        ),
        (
            Provider::Agy,
            "hooks.json",
            json(r#"{"mine":{"Stop":[{"type":"command","command":"echo bye"}]},"other":1}"#),
        ),
        (
            Provider::Kimi,
            "config.toml",
            "# user settings\nmodel = \"k2\"\n\n[[hooks]]\nevent = \"Stop\"\ncommand = \"notify-send done\"\n".into(),
        ),
    ]
}

fn plan(provider: Provider, directory: &Path, operation: Operation, command: Option<&str>) -> Plan {
    agent(provider)
        .hooks()
        .expect("hooks")
        .plan(directory, operation, command)
        .expect("plan")
}

fn apply(provider: Provider, plan: &Plan, backups: &Path) {
    agent(provider)
        .hooks()
        .expect("hooks")
        .apply(plan, backups)
        .expect("apply");
}

#[test]
fn install_then_uninstall_restores_each_agents_file_byte_for_byte() {
    for (provider, file, original) in fixtures() {
        let dir = temp_dir();
        let config = dir.path().join("config");
        let backups = dir.path().join("hook-config-backups");
        fs::create_dir(&config).unwrap();
        fs::write(config.join(file), &original).unwrap();
        let command = format!("'/opt/tarmac/tarmac' hook {}", name(provider));

        let install = plan(provider, &config, Operation::Install, Some(&command));
        assert!(!install.changes.is_empty(), "{provider:?}");
        assert_eq!(
            fs::read_to_string(config.join(file)).unwrap(),
            original,
            "planning never writes"
        );
        apply(provider, &install, &backups);
        let installed = fs::read_to_string(config.join(file)).unwrap();
        assert_ne!(installed, original, "{provider:?}");
        assert!(installed.contains("# tarmac-app"), "{provider:?}");

        let uninstall = plan(provider, &config, Operation::Uninstall, None);
        apply(provider, &uninstall, &backups);
        assert_eq!(
            fs::read_to_string(config.join(file)).unwrap(),
            original,
            "{provider:?} round trip"
        );
        assert!(
            plan(provider, &config, Operation::Uninstall, None)
                .changes
                .is_empty(),
            "{provider:?}"
        );
    }
}

#[test]
fn entries_of_an_older_tarmac_are_recognized_and_upgraded_to_the_fixed_command() {
    let legacy_forms = [
        "ELECTRON_RUN_AS_NODE=1 '/home/me/.local/opt/tarmac/Tarmac' '/home/me/.local/opt/tarmac/resources/app/dist/cli.cjs' hook",
        r"'C:\Users\Jane Doe\AppData\Local\Tarmac\resources\app\dist\native\tarmac-native.exe' cli hook",
    ];
    for (provider, file, original) in fixtures() {
        for legacy in legacy_forms {
            let dir = temp_dir();
            let config = dir.path().join("config");
            let backups = dir.path().join("backups");
            fs::create_dir(&config).unwrap();
            fs::write(config.join(file), &original).unwrap();
            let old = format!("{legacy} {}", name(provider));
            apply(
                provider,
                &plan(provider, &config, Operation::Install, Some(&old)),
                &backups,
            );

            let new = format!(
                "'/home/me/.local/opt/tarmac/tarmac' hook {}",
                name(provider)
            );
            let upgrade = plan(provider, &config, Operation::Install, Some(&new));
            let marked_old = format!("{old} # tarmac-app");
            assert_eq!(
                upgrade.replaced_commands(),
                [marked_old.as_str()],
                "{provider:?}"
            );
            apply(provider, &upgrade, &backups);
            let text = fs::read_to_string(config.join(file)).unwrap();
            let escaped = serde_json::to_string(&marked_old).unwrap();
            assert!(
                !text.contains(&marked_old) && !text.contains(escaped.trim_matches('"')),
                "{provider:?}: old entries are gone"
            );
            // Once current, a fresh install plan replaces nothing.
            let current = plan(provider, &config, Operation::Install, Some(&new));
            assert!(current.replaced_commands().is_empty(), "{provider:?}");
            // The user's own entries survived the upgrade; uninstall restores the original file.
            apply(
                provider,
                &plan(provider, &config, Operation::Uninstall, None),
                &backups,
            );
            assert_eq!(
                fs::read_to_string(config.join(file)).unwrap(),
                original,
                "{provider:?}"
            );
        }
    }
}

#[test]
fn capabilities_match_the_v3_feature_set() {
    let env = AgentEnv::new("/home/me", "/home/me/project");
    for agent in agents() {
        let provider = agent.provider();
        assert!(
            agent.hooks().is_some(),
            "{provider:?} offers hook installation"
        );
        assert!(agent.hooks().unwrap().directory(&env).is_absolute());
        assert_eq!(
            agent.forwards_status_line(),
            matches!(provider, Provider::Claude | Provider::Agy),
            "{provider:?}"
        );
        assert_eq!(
            agent.reports_permission(),
            provider != Provider::Agy,
            "{provider:?}"
        );
        match provider {
            Provider::Claude => assert_eq!(
                agent.resume_command("session", None),
                Some(vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "session".to_owned()
                ])
            ),
            Provider::Codex => assert_eq!(
                agent.resume_command("session", Some("work")),
                Some(vec![
                    "codex".to_owned(),
                    "-p".to_owned(),
                    "work".to_owned(),
                    "resume".to_owned(),
                    "session".to_owned()
                ])
            ),
            Provider::Kimi | Provider::Agy => {
                assert!(agent.resume_command("session", None).is_none());
            }
        }
        assert!(agent.resume_command("", None).is_none());
        assert!(agent.resume_command("--inject", None).is_none());
        assert!(agent.resume_command("bad id", None).is_none());
    }
    let screen = [
        "Would you like to run the following command?",
        "› 1. Yes, proceed (y)",
        "  2. No (esc)",
    ];
    assert!(
        agents()
            .into_iter()
            .filter(|a| a.approval_on_screen(&screen))
            .all(|a| a.provider() == Provider::Codex)
    );
}
