//! Ported from v3 `codex-rollout.test.ts`, plus the ambiguity cases the correlation must refuse.
//! Synthetic rows modelled on Codex 0.169/0.170 rollouts; not recordings.
// The file-system index tests use POSIX paths and run on unix only; their helpers are then unused.
#![cfg_attr(not(unix), allow(unused))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tarmac_proto::Activity;

use super::*;
use crate::codex::time::{civil_date, format_iso};
use crate::test_support::temp_dir;

#[cfg(windows)]
const CWD: &str = "C:\\project";
#[cfg(not(windows))]
const CWD: &str = "/project";

fn home() -> PathBuf {
    PathBuf::from("/codex-home")
}

fn merge(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

fn meta(id: &str, at: i64, extra: Value) -> String {
    let payload = merge(
        json!({"id": id, "timestamp": format_iso(at), "cwd": CWD, "originator": "codex-tui", "source": "vscode"}),
        extra,
    );
    json!({"timestamp": format_iso(at), "type": "session_meta", "payload": payload}).to_string()
}

fn turn(kind: &str, at: i64, id: &str, trigger: &str) -> String {
    let mut payload = json!({"type": kind, "turn_id": id});
    if kind == "task_started" {
        payload["turn_attribution"] = json!({"turn_trigger": trigger});
    }
    json!({"timestamp": format_iso(at), "type": "event_msg", "payload": payload}).to_string()
}

/// Codex 0.170 shape: typed input carries `retained_source`; injected context does not.
fn user_message(at: i64, text: &str, message_id: Option<&str>, extra: Value) -> String {
    let metadata = match message_id {
        Some(id) => json!({"retained_source": merge(
            json!({"id": {"message_id": id, "role": "user"}, "complete": true}),
            extra,
        )}),
        None => json!({"client_authored": false}),
    };
    json!({
        "timestamp": format_iso(at), "type": "response_item", "metadata": metadata,
        "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]},
    })
    .to_string()
}

fn file(name: &str, created_at: i64, turns: Vec<RolloutTurn>) -> RolloutFile {
    file_in(name, created_at, turns, CWD)
}

fn file_in(name: &str, created_at: i64, turns: Vec<RolloutTurn>, cwd: &str) -> RolloutFile {
    RolloutFile {
        home: home(),
        file: PathBuf::from(format!("/f/{name}")),
        id: name.into(),
        cwd: cwd.into(),
        created_at,
        turns,
        prompts: Vec::new(),
    }
}

fn run(key: &str, started_at: i64, enters: &[i64], pid: u32) -> RolloutRun {
    RolloutRun {
        key: key.into(),
        home: home(),
        pid,
        cwd: CWD.into(),
        started_at,
        enters: enters.to_vec(),
    }
}

fn started(at: i64, id: &str) -> RolloutTurn {
    RolloutTurn {
        id: Some(id.into()),
        kind: TurnKind::Started,
        at,
        user: true,
    }
}

fn ended(kind: TurnKind, at: i64, id: &str) -> RolloutTurn {
    RolloutTurn {
        id: Some(id.into()),
        kind,
        at,
        user: true,
    }
}

fn bind(
    runs: &[RolloutRun],
    files: &[RolloutFile],
    previous: &HashMap<String, RolloutBinding>,
    now: i64,
) -> HashMap<String, RolloutBinding> {
    bind_rollouts(runs, files, previous, now)
}

fn bound(map: &HashMap<String, RolloutBinding>) -> BTreeMap<String, String> {
    map.iter()
        .map(|(key, binding)| (key.clone(), binding.file.display().to_string()))
        .collect()
}

fn expect(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, file)| (key.to_string(), file.to_string()))
        .collect()
}

fn none() -> HashMap<String, RolloutBinding> {
    HashMap::new()
}

#[test]
fn session_meta_accepts_top_level_tui_threads_and_rejects_subagents_forks_and_other_originators() {
    let parse = |line: &str| parse_rollout_meta(line, &home(), Path::new("/f/x"));
    let found = parse(&meta("a", 1000, json!({}))).expect("top-level thread");
    assert_eq!(
        (found.id.as_str(), found.cwd.as_str(), found.created_at),
        ("a", CWD, 1000)
    );
    for rejected in [
        json!({"source": {"subagent": {"other": "guardian"}}}),
        json!({"source": {"subagent": null}}),
        json!({"parent_thread_id": "a"}),
        json!({"parent_thread_id": null}),
        json!({"forked_from_id": "a"}),
        json!({"originator": "codex_exec"}),
        json!({"cwd": "relative"}),
        json!({"id": ""}),
        json!({"timestamp": "yesterday"}),
    ] {
        assert_eq!(
            parse(&meta("x", 1000, rejected.clone())),
            None,
            "{rejected}"
        );
    }
    assert_eq!(parse("{bad"), None);
    assert_eq!(parse("[]"), None);
    assert_eq!(parse(&turn("task_started", 1000, "u1", "user")), None);
}

#[test]
fn turn_rows_keep_ids_and_mark_non_user_triggers() {
    assert_eq!(
        parse_rollout_turn(&turn("task_started", 5000, "u1", "user")),
        Some(started(5000, "u1"))
    );
    assert_eq!(
        parse_rollout_turn(&turn("task_started", 5000, "s1", "system")).map(|t| t.user),
        Some(false)
    );
    assert_eq!(
        parse_rollout_turn(&turn("task_complete", 6000, "u1", "user")).map(|t| t.kind),
        Some(TurnKind::Complete)
    );
    assert_eq!(
        parse_rollout_turn(&turn("turn_aborted", 6000, "u1", "user")).map(|t| t.kind),
        Some(TurnKind::Aborted)
    );
    assert_eq!(
        parse_rollout_turn(
            &json!({"type": "event_msg", "payload": {"type": "token_count"}}).to_string()
        ),
        None
    );
    // No recorded trigger counts as the user's; a null trigger does not; an id is optional.
    let row = |payload: Value| {
        parse_rollout_turn(
            &json!({"timestamp": format_iso(5000), "type": "event_msg", "payload": payload})
                .to_string(),
        )
    };
    assert_eq!(
        row(json!({"type": "task_started", "turn_id": "u1"})).map(|t| t.user),
        Some(true)
    );
    assert_eq!(
        row(json!({"type": "task_started", "turn_attribution": {"turn_trigger": null}}))
            .map(|t| (t.user, t.id)),
        Some((false, None))
    );
    assert_eq!(
        row(json!({"type": "task_complete", "turn_id": ""})).map(|t| t.id),
        Some(None)
    );
    let undated = json!({"type": "event_msg", "payload": {"type": "task_started"}}).to_string();
    assert_eq!(parse_rollout_turn(&undated), None);
    assert_eq!(parse_rollout_turn("{\"event_msg\" \"task_started\""), None);
}

#[test]
fn user_prompts_need_retained_source_and_a_message_id_and_skip_injected_partial_and_empty_messages()
{
    assert_eq!(
        parse_rollout_prompt(&user_message(5000, "看下项目进度", Some("m1"), json!({}))),
        Some(RolloutPrompt {
            id: "m1".into(),
            at: 5000,
            text: "看下项目进度".into()
        })
    );
    assert_eq!(
        parse_rollout_prompt(&user_message(
            5000,
            "# AGENTS.md instructions for /project",
            None,
            json!({})
        )),
        None
    );
    assert_eq!(
        parse_rollout_prompt(&user_message(
            5000,
            "draft",
            Some("m2"),
            json!({"complete": false})
        )),
        None
    );
    assert_eq!(
        parse_rollout_prompt(&user_message(5000, "  \n ", Some("m3"), json!({}))),
        None
    );
    let mut assistant: Value =
        serde_json::from_str(&user_message(5000, "reply", Some("m4"), json!({}))).unwrap();
    assistant["payload"]["role"] = json!("assistant");
    assert_eq!(parse_rollout_prompt(&assistant.to_string()), None);
    let mut parts: Value =
        serde_json::from_str(&user_message(5000, "first", Some("m5"), json!({}))).unwrap();
    let content = parts["payload"]["content"].as_array_mut().unwrap();
    content.push(json!({"type": "input_image", "image_url": "data:"}));
    content.push(json!({"type": "input_text", "text": "second"}));
    assert_eq!(
        parse_rollout_prompt(&parts.to_string()).map(|p| p.text),
        Some("first\nsecond".into())
    );
    assert_eq!(
        parse_rollout_prompt("{\"type\":\"response_item\",\"retained_source\":"),
        None
    );
    let oversized = "x".repeat(tarmac_proto::HOOK_BYTES + 1);
    assert_eq!(
        parse_rollout_prompt(&user_message(5000, &oversized, Some("m6"), json!({}))),
        None
    );
}

#[test]
fn start_evidence_binds_only_after_its_window_closes_and_only_when_unique() {
    let runs = [run("a", 10_000, &[], 1)];
    let own = file("own", 11_000, vec![]);
    assert_eq!(
        bound(&bind(
            &runs,
            std::slice::from_ref(&own),
            &none(),
            10_000 + START_AFTER_MS
        )),
        expect(&[])
    );
    assert_eq!(
        bound(&bind(
            &runs,
            std::slice::from_ref(&own),
            &none(),
            10_001 + START_AFTER_MS
        )),
        expect(&[("a", "/f/own")])
    );
    // A terminal outside Tarmac started Codex in the same directory meanwhile.
    assert_eq!(
        bound(&bind(
            &runs,
            &[own.clone(), file("external", 12_000, vec![])],
            &none(),
            90_000
        )),
        expect(&[])
    );
    // Other directories and files created before the process are not candidates.
    assert_eq!(
        bound(&bind(
            &runs,
            &[
                own.clone(),
                file_in("elsewhere", 11_000, vec![], "/other"),
                file("old", 7000, vec![])
            ],
            &none(),
            90_000
        )),
        expect(&[("a", "/f/own")])
    );
    // Two Tarmac runs whose windows both contain the file cannot split start evidence.
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[], 1), run("b", 10_500, &[], 2)],
            std::slice::from_ref(&own),
            &none(),
            90_000
        )),
        expect(&[])
    );
    // A run that started too late for the file to be its own is no rival.
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[], 1), run("b", 20_000, &[], 2)],
            &[own],
            &none(),
            90_000
        )),
        expect(&[("a", "/f/own")])
    );
}

#[test]
fn start_evidence_window_edges_are_inclusive_and_files_outside_never_bind() {
    let runs = [run("a", 10_000, &[], 1)];
    let at = |created_at: i64| {
        bound(&bind(
            &runs,
            &[file("f", created_at, vec![])],
            &none(),
            200_000,
        ))
    };
    assert_eq!(at(10_000 - START_BEFORE_MS), expect(&[("a", "/f/f")]));
    assert_eq!(at(10_000 + START_AFTER_MS), expect(&[("a", "/f/f")]));
    assert_eq!(at(10_000 - START_BEFORE_MS - 1), expect(&[]), "too early");
    assert_eq!(at(10_000 + START_AFTER_MS + 1), expect(&[]), "too late");
}

#[test]
fn start_evidence_ignores_other_homes_and_rivals_that_are_already_bound() {
    let mut elsewhere = file("other-home", 11_000, vec![]);
    elsewhere.home = PathBuf::from("/other-home");
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[], 1)],
            &[elsewhere],
            &none(),
            90_000
        )),
        expect(&[])
    );
    // b already holds its own file, so its start window is no competition for a's file.
    let b_file = file("b-file", 9_000, vec![]);
    let previous = HashMap::from([(
        "b".to_string(),
        RolloutBinding {
            file: b_file.file.clone(),
            id: b_file.id.clone(),
            from: 8_000,
            pid: 2,
        },
    )]);
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[], 1), run("b", 10_500, &[], 2)],
            &[file("own", 11_000, vec![]), b_file],
            &previous,
            90_000
        )),
        expect(&[("a", "/f/own"), ("b", "/f/b-file")])
    );
}

#[test]
fn submit_evidence_disambiguates_same_directory_runs_and_external_terminals() {
    let f1 = file("f1", 10_500, vec![started(30_200, "t1")]);
    let f2 = file("f2", 20_500, vec![started(40_300, "t2")]);
    let external = file("external", 21_000, vec![started(36_000, "t3")]);
    let runs = [
        run("a", 10_000, &[30_000], 1),
        run("b", 20_000, &[40_000], 2),
    ];
    assert_eq!(
        bound(&bind(&runs, &[f1.clone(), f2, external], &none(), 41_000)),
        expect(&[("a", "/f/f1"), ("b", "/f/f2")])
    );
    // Both PTYs pressed Enter in the same window: one start cannot be attributed.
    let both = [
        run("a", 10_000, &[30_000], 1),
        run("b", 20_000, &[30_100], 2),
    ];
    assert_eq!(
        bound(&bind(&both, std::slice::from_ref(&f1), &none(), 31_000)),
        expect(&[])
    );
    // Two files started after one Enter are ambiguous as well.
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[30_000], 1)],
            &[f1, file("x", 25_000, vec![started(30_400, "x1")])],
            &none(),
            31_000
        )),
        expect(&[])
    );
    // A start outside the window or triggered by the system is not evidence.
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[30_000], 1)],
            &[file("late", 25_000, vec![started(36_000, "l1")])],
            &none(),
            37_000
        )),
        expect(&[])
    );
    let system = RolloutTurn {
        user: false,
        ..started(30_200, "s1")
    };
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[30_000], 1)],
            &[file("sys", 25_000, vec![system])],
            &none(),
            31_000
        )),
        expect(&[])
    );
}

#[test]
fn submit_evidence_window_is_inclusive_and_never_reaches_before_the_enter() {
    let at = |start: i64| {
        bound(&bind(
            &[run("a", 10_000, &[30_000], 1)],
            &[file("f", 25_000, vec![started(start, "u1")])],
            &none(),
            40_000,
        ))
    };
    assert_eq!(at(30_000), expect(&[("a", "/f/f")]));
    assert_eq!(at(30_000 + SUBMIT_WINDOW_MS), expect(&[("a", "/f/f")]));
    assert_eq!(
        at(30_000 + SUBMIT_WINDOW_MS + 1),
        expect(&[]),
        "after the window"
    );
    assert_eq!(at(29_999), expect(&[]), "before the Enter");
}

#[test]
fn several_enters_bind_only_when_one_window_names_a_single_file() {
    // Two Enters, two files starting inside both windows: every window is ambiguous.
    let files = [
        file("f1", 25_000, vec![started(30_200, "a1")]),
        file("f2", 25_000, vec![started(30_300, "b1")]),
    ];
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[30_000, 30_100], 1)],
            &files,
            &none(),
            31_000
        )),
        expect(&[])
    );
    // Another PTY's Enter in the same window is competition even when this PTY pressed twice.
    assert_eq!(
        bound(&bind(
            &[
                run("a", 10_000, &[30_000, 30_050], 1),
                run("b", 20_000, &[30_100], 2)
            ],
            &[file("f", 25_000, vec![started(30_200, "u1")])],
            &none(),
            31_000
        )),
        expect(&[])
    );
    // An Enter in another directory, or one after the start, does not compete.
    let mut elsewhere = run("b", 20_000, &[30_100], 2);
    elsewhere.cwd = "/other".into();
    assert_eq!(
        bound(&bind(
            &[
                run("a", 10_000, &[30_000], 1),
                elsewhere,
                run("c", 20_000, &[30_300], 3)
            ],
            &[file("f", 25_000, vec![started(30_200, "u1")])],
            &none(),
            31_000
        )),
        expect(&[("a", "/f/f")])
    );
}

#[test]
fn resume_new_claimed_files_and_process_changes() {
    let resumed = file(
        "resumed",
        1000,
        vec![
            started(30_300, "r1"),
            ended(TurnKind::Complete, 40_000, "r1"),
        ],
    );
    let first = bind(
        &[run("a", 10_000, &[30_000], 1)],
        std::slice::from_ref(&resumed),
        &none(),
        31_000,
    );
    assert_eq!(bound(&first), expect(&[("a", "/f/resumed")]));
    assert_eq!(first["a"].from, 30_000);
    // /new: a later Enter starts a different file, which replaces the binding.
    let fresh = file("fresh", 50_000, vec![started(60_200, "n1")]);
    let switched = bind(
        &[run("a", 10_000, &[30_000, 60_000], 1)],
        &[resumed.clone(), fresh.clone()],
        &first,
        61_000,
    );
    assert_eq!(bound(&switched), expect(&[("a", "/f/fresh")]));
    // A file bound to one run is never offered to another.
    let other = bind(
        &[
            run("a", 10_000, &[30_000, 60_000], 1),
            run("b", 55_000, &[70_000], 2),
        ],
        &[
            resumed.clone(),
            file(
                "fresh",
                50_000,
                vec![started(60_200, "n1"), started(70_100, "n2")],
            ),
        ],
        &switched,
        71_000,
    );
    assert_eq!(bound(&other), expect(&[("a", "/f/fresh")]));
    // A new process in the same PTY starts without the old binding.
    assert_eq!(
        bound(&bind(
            &[run("a", 80_000, &[], 9)],
            &[resumed, fresh],
            &switched,
            81_000
        )),
        expect(&[])
    );
    // A binding whose file left the candidates (gone, idle, other cwd) is dropped.
    assert_eq!(
        bound(&bind(&[run("a", 10_000, &[], 1)], &[], &first, 81_000)),
        expect(&[])
    );
}

#[test]
fn an_enter_inside_the_bound_threads_open_turn_never_moves_the_binding_to_another_thread() {
    // Reproduces a v3 full-suite failure: an approval-menu Enter landed in the same millisecond
    // as an external terminal's turn start in the same directory.
    let mut own = file("own", 10_500, vec![started(30_000, "u1")]);
    let external = file("external", 10_600, vec![started(31_000, "x1")]);
    let first = bind(
        &[run("a", 10_000, &[30_000], 1)],
        &[own.clone(), file("external", 10_600, vec![])],
        &none(),
        30_500,
    );
    assert_eq!(bound(&first), expect(&[("a", "/f/own")]));
    let menu = bind(
        &[run("a", 10_000, &[30_000, 31_000, 31_001], 1)],
        &[own.clone(), external.clone()],
        &first,
        32_000,
    );
    assert_eq!(bound(&menu), expect(&[("a", "/f/own")]));
    // Once the own turn has completed, an idle Enter may again move it (/new).
    own.turns.push(ended(TurnKind::Complete, 33_000, "u1"));
    let fresh = file("fresh", 33_500, vec![started(34_100, "n1")]);
    assert_eq!(
        bound(&bind(
            &[run("a", 10_000, &[30_000, 34_000], 1)],
            &[own, external, fresh],
            &menu,
            35_000
        )),
        expect(&[("a", "/f/fresh")])
    );
}

#[test]
fn activity_ignores_history_before_the_binding_point_and_pairs_ends_with_their_start() {
    let mut f = file(
        "f",
        0,
        vec![
            started(100, "old"),
            ended(TurnKind::Complete, 200, "old"),
            started(1000, "u1"),
        ],
    );
    assert_eq!(rollout_activity(&f, 500).activity, Activity::Working);
    assert_eq!(
        rollout_activity(&f, 5000),
        RolloutActivity {
            activity: Activity::Running,
            reason: Some("awaiting_activity_evidence"),
            turn_id: None
        }
    );
    f.turns.push(ended(TurnKind::Complete, 1100, "other"));
    assert_eq!(rollout_activity(&f, 500).activity, Activity::Working);
    f.turns.push(ended(TurnKind::Complete, 1200, "u1"));
    assert_eq!(rollout_activity(&f, 500).activity, Activity::Waiting);
    f.turns
        .extend([started(1300, "u2"), ended(TurnKind::Aborted, 1400, "u2")]);
    assert_eq!(
        rollout_activity(&f, 500),
        RolloutActivity {
            activity: Activity::Running,
            reason: Some("turn_interrupted"),
            turn_id: Some("u2".into())
        }
    );
}

#[test]
fn the_fixture_rollout_yields_one_prompt_and_one_complete_turn() {
    let text = include_str!("../fixtures/rollout.jsonl");
    let turns: Vec<RolloutTurn> = text.lines().filter_map(parse_rollout_turn).collect();
    assert_eq!(
        turns
            .iter()
            .map(|t| (t.kind, t.id.as_deref()))
            .collect::<Vec<_>>(),
        [
            (TurnKind::Started, Some("turn-1")),
            (TurnKind::Complete, Some("turn-1"))
        ]
    );
    let prompts: Vec<RolloutPrompt> = text.lines().filter_map(parse_rollout_prompt).collect();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].text, "Summarize the build steps");
    #[cfg(unix)]
    {
        let first = text.lines().next().unwrap();
        let meta = parse_rollout_meta(first, &home(), Path::new("/f/fixture")).unwrap();
        assert_eq!(meta.id, "0193a6b2-7c1d-7e8f-9a0b-1c2d3e4f5a6b");
    }
}

#[cfg(unix)]
#[test]
fn open_rollout_paths_are_recognized_by_name_only() {
    let id = "0193a6b2-7c1d-7e8f-9a0b-1c2d3e4f5a6b";
    assert!(is_rollout_path(&format!(
        "/home/user/.codex/sessions/2026/11/15/rollout-2026-11-15T01-00-00-{id}.jsonl"
    )));
    assert!(is_rollout_path(&format!(
        "/x/ROLLOUT-a-{}.JSONL",
        id.to_uppercase()
    )));
    for path in [
        format!("relative/rollout-a-{id}.jsonl"),
        format!("/x/rollout--{id}.jsonl"),
        format!("/x/rollout-a-{}.jsonl", &id[1..]),
        format!("/x/rollout-a-{}g.jsonl", &id[1..]),
        format!("/x/rollout-a-{id}.json"),
        format!("/x/session-a-{id}.jsonl"),
        "/x/rollout-é-ü.jsonl".to_string(),
        "/".to_string(),
    ] {
        assert!(!is_rollout_path(&path), "{path}");
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn day_dir(home: &Path, now: i64) -> PathBuf {
    let (year, month, day) = civil_date(now);
    let directory = home
        .join("sessions")
        .join(year.to_string())
        .join(format!("{month:02}"))
        .join(format!("{day:02}"));
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn write_lines(path: &Path, lines: &[String]) {
    let mut text = lines.join("\n");
    text.push('\n');
    fs::write(path, text).unwrap();
}

fn append(path: &Path, text: &str) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn find<'a>(files: &'a [RolloutFile], id: &str) -> &'a RolloutFile {
    files.iter().find(|f| f.id == id).expect(id)
}

#[cfg(unix)]
#[test]
fn index_reads_metadata_tails_turns_incrementally_and_skips_old_history_of_resumed_files() {
    let dir = temp_dir();
    let now = now_ms();
    let day = day_dir(dir.path(), now);
    let fresh = day.join("rollout-fresh.jsonl");
    let old = day.join("rollout-old.jsonl");
    let guardian = day.join("rollout-guardian.jsonl");
    write_lines(
        &fresh,
        &[
            meta("fresh", now - 1000, json!({})),
            user_message(now - 600, "hello", Some("m1"), json!({})),
            turn("task_started", now - 500, "u1", "user"),
        ],
    );
    write_lines(
        &old,
        &[
            meta("old", now - 3_600_000, json!({})),
            user_message(now - 3_000_100, "history", Some("h0"), json!({})),
            turn("task_started", now - 3_000_000, "h1", "user"),
        ],
    );
    write_lines(
        &guardian,
        &[meta(
            "guardian",
            now,
            json!({"source": {"subagent": {"other": "guardian"}}}),
        )],
    );
    fs::write(day.join("notes.jsonl"), "not a rollout\n").unwrap();
    let mut index = RolloutIndex::new(dir.path());
    let first = index.refresh(now, &HashSet::new());
    let mut ids: Vec<&str> = first.iter().map(|f| f.id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, ["fresh", "old"]);
    assert_eq!(find(&first, "fresh").turns.len(), 1);
    assert_eq!(
        find(&first, "old").turns.len(),
        0,
        "resumed history is not replayed"
    );
    assert_eq!(
        find(&first, "fresh")
            .prompts
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>(),
        ["hello"]
    );
    assert!(
        find(&first, "old").prompts.is_empty(),
        "resumed prompts are not replayed"
    );
    // A compaction rewrite repeats a message id; it is kept once.
    append(
        &fresh,
        &(user_message(now - 600, "hello", Some("m1"), json!({})) + "\n"),
    );
    assert_eq!(
        find(&index.refresh(now + 500, &HashSet::new()), "fresh")
            .prompts
            .len(),
        1
    );
    let half = turn("task_complete", now, "u1", "user");
    append(&fresh, &half[..20]);
    append(&old, &(turn("task_started", now, "r1", "user") + "\n"));
    let next = index.refresh(now + 1000, &HashSet::new());
    assert_eq!(find(&next, "fresh").turns.len(), 1, "partial line waits");
    assert_eq!(find(&next, "old").turns[0].id.as_deref(), Some("r1"));
    append(&fresh, &(half[20..].to_string() + "\n"));
    let next = index.refresh(now + 2000, &HashSet::new());
    assert_eq!(
        find(&next, "fresh")
            .turns
            .iter()
            .map(|t| t.kind)
            .collect::<Vec<_>>(),
        [TurnKind::Started, TurnKind::Complete]
    );
    // A replaced file is read again from its start.
    let replacement = day.join("replacement.tmp");
    write_lines(
        &replacement,
        &[
            meta("fresh", now - 1000, json!({})),
            turn("task_started", now - 400, "u9", "user"),
        ],
    );
    fs::rename(&replacement, &fresh).unwrap();
    let next = index.refresh(now + 3000, &HashSet::new());
    assert_eq!(
        find(&next, "fresh").turns,
        [started(now - 400, "u9")],
        "replacement starts over"
    );
}

#[cfg(unix)]
#[test]
fn a_dormant_resumed_file_keeps_the_first_turn_written_after_resume() {
    // v3 case of 2026-11-19: `codex resume` wrote thread_settings_applied and the user's
    // task_started 8 ms apart into a file idle for minutes; reading from the size at first sight
    // dropped that task_started, so submit evidence never bound the PTY.
    let dir = temp_dir();
    let now = now_ms();
    let resumed = day_dir(dir.path(), now).join("rollout-resumed.jsonl");
    write_lines(
        &resumed,
        &[
            meta("resumed", now - 3_600_000, json!({})),
            turn("task_started", now - 600_000, "h1", "user"),
            turn("task_complete", now - 590_000, "h1", "user"),
        ],
    );
    let idle = SystemTime::now() - Duration::from_secs(300);
    File::options()
        .write(true)
        .open(&resumed)
        .unwrap()
        .set_modified(idle)
        .unwrap();
    let mut index = RolloutIndex::new(dir.path());
    assert!(
        index.refresh(now, &HashSet::new()).is_empty(),
        "idle files are not candidates"
    );
    let settings = json!({"timestamp": format_iso(now + 500), "type": "event_msg",
        "payload": {"type": "thread_settings_applied"}})
    .to_string();
    append(
        &resumed,
        &format!(
            "{settings}\n{}\n",
            turn("task_started", now + 508, "u1", "user")
        ),
    );
    let next = index.refresh(now + 1000, &HashSet::new());
    assert_eq!(
        find(&next, "resumed")
            .turns
            .iter()
            .map(|t| (t.kind, t.id.as_deref()))
            .collect::<Vec<_>>(),
        [(TurnKind::Started, Some("u1"))],
        "old history stays skipped, the new turn is kept"
    );
}

#[cfg(unix)]
#[test]
fn an_idle_file_is_kept_while_bound_and_a_first_line_without_newline_is_no_candidate_yet() {
    let dir = temp_dir();
    let now = now_ms();
    let day = day_dir(dir.path(), now);
    let bound_file = day.join("rollout-bound.jsonl");
    write_lines(&bound_file, &[meta("bound", now - 3_600_000, json!({}))]);
    File::options()
        .write(true)
        .open(&bound_file)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(300))
        .unwrap();
    let mut index = RolloutIndex::new(dir.path());
    let keep = HashSet::from([bound_file.clone()]);
    assert_eq!(
        index
            .refresh(now, &keep)
            .iter()
            .map(|f| f.id.as_str())
            .collect::<Vec<_>>(),
        ["bound"]
    );
    assert!(index.refresh(now, &HashSet::new()).is_empty());
    // Not even the metadata line is complete: the file is not a candidate.
    let partial = day.join("rollout-partial.jsonl");
    fs::write(&partial, &meta("partial", now, json!({}))[..40]).unwrap();
    assert!(
        index
            .refresh(now, &HashSet::new())
            .iter()
            .all(|f| f.id != "partial")
    );
}

#[cfg(unix)]
#[test]
fn the_tracker_binds_on_submit_evidence_shares_refreshes_and_forgets_removed_runs() {
    let dir = temp_dir();
    let now = now_ms();
    let day = day_dir(dir.path(), now);
    let rollout = day.join("rollout-own.jsonl");
    // A resumed thread: created long before the process, so only submit evidence can bind it.
    write_lines(&rollout, &[meta("own", now - 3_600_000, json!({}))]);
    let mut tracker = CodexRolloutTracker::new();
    let report = |tracker: &mut CodexRolloutTracker, enters: &[i64]| {
        tracker.report(RolloutRun {
            key: "pty-1".into(),
            home: dir.path().to_owned(),
            pid: 42,
            cwd: CWD.into(),
            started_at: now - 600_000,
            enters: enters.to_vec(),
        })
    };
    assert!(tracker.resolve("pty-1", now).is_none(), "unknown run");
    report(&mut tracker, &[now]);
    assert!(tracker.resolve("pty-1", now).is_none(), "no turn yet");
    append(
        &rollout,
        &(turn("task_started", now + 100, "u1", "user") + "\n"),
    );
    assert!(
        tracker.resolve("pty-1", now + 500).is_none(),
        "refreshes at most every 900 ms"
    );
    let (binding, file) = tracker.resolve("pty-1", now + 1000).expect("bound");
    assert_eq!(
        (binding.id.as_str(), binding.from, binding.pid),
        ("own", now, 42)
    );
    assert_eq!(
        rollout_activity(file, binding.from).activity,
        Activity::Working
    );
    // A second PTY in the same directory cannot take the bound file.
    tracker.report(RolloutRun {
        key: "pty-2".into(),
        home: dir.path().to_owned(),
        pid: 43,
        cwd: CWD.into(),
        started_at: now - 600_000,
        enters: vec![now],
    });
    assert!(tracker.resolve("pty-2", now + 2000).is_none());
    assert!(tracker.resolve("pty-1", now + 2000).is_some());
    tracker.remove("pty-1");
    assert!(tracker.resolve("pty-1", now + 3000).is_none());
    report(&mut tracker, &[]);
    assert!(
        tracker.resolve("pty-1", now + 4000).is_none(),
        "a removed run starts over"
    );
}
