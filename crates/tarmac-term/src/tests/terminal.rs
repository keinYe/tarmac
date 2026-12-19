//! Ports of packages/daemon/src/terminal.test.ts, terminal-state.test.ts, framer-recovery.test.ts,
//! replay.test.ts and apps/desktop/src/query-guard.test.ts that still apply to structured
//! snapshots.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use vte::ansi::{Color, NamedColor};

use super::support::{compare, restored, state};
use crate::{Mode, OutputChunker, OutputLog, Record, Subscriber, Terminal};

fn authoritative(cols: u16, rows: u16) -> Terminal {
    Terminal::new(Mode::Authoritative, cols, rows).unwrap()
}

/// terminal-state.test.ts `checkContinuation`: state right after restoring, and after both
/// continue with the same bytes.
fn check_continuation(prefix: &str, suffix: &str) {
    let mut live = authoritative(40, 12);
    live.advance(prefix.as_bytes());
    let mut mirror = restored(&live);
    compare("immediately after restoring", &live, &mirror).unwrap();
    live.advance(suffix.as_bytes());
    mirror.advance(suffix.as_bytes());
    compare("after continuing the byte stream", &live, &mirror).unwrap();
}

#[test]
fn restored_scroll_margins_keep_later_line_feeds_inside_the_region() {
    check_continuation("one\r\ntwo\r\nthree\r\nfour\x1b[2;3r\x1b[3;1H", "\nNEW");
}

#[test]
fn restored_origin_mode_preserves_cursor_and_margins() {
    check_continuation("\x1b[3;8r\x1b[?6h\x1b[2;2Hcontent", "\x1b[6;1H\nNEXT");
}

#[test]
fn restored_custom_tab_stops_preserve_later_tabs() {
    check_continuation("\x1b[3g\x1b[1;5H\x1bH\x1b[1;1H", "\tX");
}

#[test]
fn restored_dec_saved_cursor_restores_position_and_attributes() {
    check_continuation("\x1b[2;3H\x1b[31m\x1b7\x1b[0m\x1b[4;8H", "\x1b8X");
}

#[test]
fn restored_sco_saved_cursor_preserves_a_later_csi_u() {
    check_continuation("\x1b[2;3H\x1b[s\x1b[4;8H", "\x1b[uX");
}

#[test]
fn restored_g0_special_graphics_still_translates_following_bytes() {
    check_continuation("\x1b(0lqk", "q");
}

/// Regression (alacritty ref recordings tmux_git_log, vim_24bitcolors_bce, vttest_scroll,
/// vttest_origin_mode_1/2): scrolling a region moves the vi mode cursor along with the content
/// even outside vi mode, so it is terminal state, not UI state, and restoring must keep it.
#[test]
fn restored_vi_mode_cursor_moved_by_region_scrolls_matches_the_original() {
    let mut live = authoritative(40, 12);
    live.advance(b"\x1b[1;5r\x1b[2T");
    assert_eq!(live.term().vi_mode_cursor.point.line.0, 2);
    check_continuation("\x1b[1;5r\x1b[2T", "\x1b[3Tx\x1b[r\x1b[?1049h\x1b[S");
}

#[test]
fn restored_g1_designation_and_shift_out_preserve_special_graphics() {
    check_continuation("\x1b)0\x0elqk", "q\x0fASCII");
}

/// terminal.test.ts: 10 MiB of output and 30 reconnects with resizes preserve cells, colors,
/// wrapping, cursor and modes. `lines` per round: 5200 in the full run (10 MiB).
fn reconnects_with_resize(lines: usize) -> usize {
    let mut live = authoritative(80, 24);
    let mut log = OutputLog::new();
    let mut total = 0;
    for round in 0..30 {
        let line = format!(
            "line-{round} 中文\x1b[1;38;2;1;2;3m colored\x1b[0m abcdefghijklmnopqrstuvwxyz\r\n"
        );
        let data = line.repeat(lines).into_bytes();
        total += data.len();
        live.advance(&data);
        log.push_output(data);
        let cols = if round % 2 == 1 { 80 } else { 100 };
        live.resize(cols, 24).unwrap();
        log.push_resize(cols, 24);
        let mirror = restored(&live);
        compare(&format!("round {round}"), &live, &mirror).unwrap();
    }
    assert_eq!(log.last_seq(), 60);
    let start = std::time::Instant::now();
    let snapshot = live.snapshot();
    let encoded = start.elapsed();
    Terminal::restore(&snapshot, Mode::NonAuthoritative).unwrap();
    println!(
        "snapshot of {}x{} with {} history lines: {} bytes, encoded in {encoded:.1?}, restored in {:.1?}",
        live.cols(),
        live.rows(),
        live.term().grid().history_size(),
        snapshot.len(),
        start.elapsed() - encoded
    );
    total
}

#[test]
fn reconnects_with_resize_preserve_the_complete_state() {
    reconnects_with_resize(40);
}

#[test]
#[ignore = "10 MiB, run in release"]
fn ten_mib_and_thirty_reconnects_with_resize_preserve_the_complete_state() {
    let total = reconnects_with_resize(5200);
    assert!(total >= 10 * 1024 * 1024, "only {total} bytes");
}

/// terminal.test.ts: split UTF-8, CSI, OSC and DCS cross snapshot boundaries without duplicating
/// data or replies. alacritty does not answer DECRQSS (`DCS $ q`), so only the DSR is answered.
#[test]
fn split_sequences_cross_snapshot_boundaries_without_duplicating_data_or_answers() {
    let chunks: [&[u8]; 6] = [
        b"before\x1b[3",
        "1m红色\x1b]0;part".as_bytes(),
        b"ial\x07\x1bP$q",
        b"m\x1b\\\x1b[6n\x1b[?2004h\x1b[?1004h\x1b[?1006h\x1b[?1000h\x1b[?1h",
        &"中".as_bytes()[..2],
        &"中".as_bytes()[2..],
    ];
    let mut live = authoritative(80, 24);
    let mut chunker = OutputChunker::new();
    let mut log = OutputLog::new();
    let mut replies = Vec::new();
    for chunk in chunks {
        if let Some(record) = chunker.push(chunk) {
            replies.extend(live.advance(&record));
            log.push_output(record);
        }
        let mirror = restored(&live);
        compare("after a chunk", &live, &mirror).unwrap();
    }
    let emitted: Vec<u8> = Subscriber::new(0)
        .pull(&log)
        .unwrap()
        .into_iter()
        .flat_map(|(_, record)| match record {
            Record::Output(data) => data.clone(),
            Record::Resize { .. } => Vec::new(),
        })
        .collect();
    assert_eq!(emitted, chunks.concat());
    assert_eq!(
        replies, b"\x1b[1;11R",
        "only the authoritative terminal answers, once"
    );
    assert!(chunker.pending().is_empty());
    assert_eq!(live.title(), Some("partial"));
}

/// terminal.test.ts: alternate screen and normal history survive reconnect.
#[test]
fn alternate_screen_and_normal_history_survive_reconnect() {
    let mut live = authoritative(80, 24);
    live.advance(
        format!(
            "{}\x1b[?1049halt-screen\x1b[4;9Hcursor",
            "normal\r\n".repeat(40)
        )
        .as_bytes(),
    );
    let mut mirror = restored(&live);
    compare("on the alternate screen", &live, &mirror).unwrap();
    assert!(mirror.term_mode().contains(TermMode::ALT_SCREEN));
    live.advance(b"\x1b[?1049l");
    mirror.advance(b"\x1b[?1049l");
    compare("back on the normal screen", &live, &mirror).unwrap();
    assert_eq!(
        mirror
            .screen_text(2000, true)
            .text
            .matches("normal")
            .count(),
        40
    );
}

/// terminal.test.ts: the replay base barrier fixes the target before later output. A snapshot
/// covers exactly the records parsed before it; the subscriber continues after its `seq`.
#[test]
fn a_snapshot_covers_the_records_before_it_and_the_subscriber_continues_after_it() {
    let mut live = authoritative(80, 24);
    let mut log = OutputLog::new();
    live.advance(b"a");
    log.push_output(b"a".to_vec());
    let (seq, snapshot) = (log.last_seq(), live.snapshot());
    live.advance(b"b");
    log.push_output(b"b".to_vec());
    assert_eq!(seq, 1);
    let mut mirror = Terminal::restore(&snapshot, Mode::NonAuthoritative).unwrap();
    assert_eq!(mirror.screen_text(1, true).text.lines().next(), Some("a"));
    let mut sub = Subscriber::new(seq);
    let records = sub.pull(&log).unwrap();
    assert_eq!(records.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [2]);
    for (_, record) in records {
        if let Record::Output(data) = record {
            assert!(mirror.advance(data).is_empty());
        }
    }
    assert_eq!(state(&mirror), state(&live));
}

/// framer-recovery.test.ts: a C1 CSI at a snapshot boundary. alacritty, unlike xterm.js, does
/// not treat UTF-8 encoded C1 introducers (U+009B) as CSI, so the text stays plain; what
/// matters is that the restored terminal agrees with one that never reconnected.
#[test]
fn utf8_c1_csi_at_a_snapshot_boundary_matches_an_unsplit_terminal() {
    let mut live = authoritative(20, 4);
    let mut baseline = authoritative(20, 4);
    let mut chunker = OutputChunker::new();
    live.advance(&chunker.push("\u{9b}31".as_bytes()).unwrap());
    let mut mirror = restored(&live);
    let record = chunker.push(b"mRED").unwrap();
    live.advance(&record);
    mirror.advance(&record);
    baseline.advance("\u{9b}31mRED".as_bytes());
    compare("restored vs live", &live, &mirror).unwrap();
    compare("live vs unsplit", &live, &baseline).unwrap();
    assert_eq!(
        live.screen_text(0, true).text.lines().next(),
        Some("31mRED")
    );
}

/// framer-recovery.test.ts: reconnects across every byte of C1 strings and cancellations
/// preserve the bytes and the terminal interpretation, including title side effects.
#[test]
fn reconnects_at_every_byte_of_strings_and_cancellations_match_an_unsplit_terminal() {
    for sequence in [
        "\u{9d}0;中文\u{9c}AFTER",
        "\u{90}$qdata\u{9c}AFTER",
        "\u{98}ignored\u{9c}AFTER",
        "\u{9e}ignored\u{9c}AFTER",
        "\u{9f}ignored\u{9c}AFTER",
        "\u{9d}0;cancel\x18AFTER",
        "\u{90}$qcancel\x1aAFTER",
        "\u{9d}0;cancel\x1b[32mAFTER",
        "\u{90}$qcancel\u{9b}32mAFTER",
        "\x1b]0;中文\x07AFTER",
        "\x1bP$qdata\x1b\\AFTER",
        "\x1b]0;cancel\x18AFTER",
        "\x1b]0;cancel\x1b[32mAFTER",
    ] {
        let bytes = sequence.as_bytes();
        let mut baseline = authoritative(30, 4);
        baseline.advance(bytes);
        for split in 1..bytes.len() {
            let mut live = authoritative(30, 4);
            let mut chunker = OutputChunker::new();
            let mut log = OutputLog::new();
            if let Some(record) = chunker.push(&bytes[..split]) {
                live.advance(&record);
                log.push_output(record);
            }
            let mut mirror = Terminal::restore(&live.snapshot(), Mode::NonAuthoritative).unwrap();
            if let Some(record) = chunker.push(&bytes[split..]) {
                live.advance(&record);
                assert!(mirror.advance(&record).is_empty());
                log.push_output(record);
            }
            let raw: Vec<u8> = (1..=log.last_seq())
                .flat_map(|seq| match log.get(seq) {
                    Some(Record::Output(data)) => data.clone(),
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(raw, bytes, "raw bytes at {split}: {sequence:?}");
            compare(&format!("live at {split}: {sequence:?}"), &live, &baseline).unwrap();
            compare(
                &format!("restored at {split}: {sequence:?}"),
                &mirror,
                &baseline,
            )
            .unwrap();
        }
    }
}

/// replay.test.ts: reference terminals never answer replayed queries. Restoring produces no
/// answers in either mode, and only `advance` on the authoritative instance answers.
#[test]
fn queries_are_answered_once_by_the_authoritative_terminal_and_never_on_restore() {
    let mut live = authoritative(60, 10);
    let replies = live.advance(b"\x1b[6n\x1b[c");
    assert_eq!(replies, b"\x1b[1;1R\x1b[?6c");
    for mode in [Mode::Authoritative, Mode::NonAuthoritative] {
        let mut mirror = Terminal::restore(&live.snapshot(), mode).unwrap();
        assert!(mirror.advance(b"").is_empty());
        assert!(mirror.flush_sync().is_empty());
    }
}

/// Every query the authoritative terminal answers, and what the old query-guard suppressed.
const QUERIES: &[&str] = &[
    "\x1b[c",
    "\x1b[0c",
    "\x1b[>c",
    "\x1b[=c",
    "\x1b[5n",
    "\x1b[6n",
    "\x1b[?6n",
    "\x1b[>q",
    "\x1b[4$p",
    "\x1b[?7$p",
    "\x1b[?2026$p",
    "\x1b[?u",
    "\x1b[?4m",
    "\x1b[14t",
    "\x1b[18t",
    "\x1b[21t",
    "\x1bP$qm\x1b\\",
    "\x1bP+q544e\x1b\\",
    "\x1b]4;1;?\x07",
    "\x1b]10;?\x07",
    "\x1b]11;?\x1b\\",
    "\x1b]12;?\x07",
    "\x1b]52;c;?\x07",
];

/// query-guard.test.ts: the frontend parser emits no query replies but preserves terminal state.
#[test]
fn non_authoritative_terminal_never_answers_but_keeps_the_same_state() {
    let data = format!(
        "hello\x1b[31m中\x1b[0m\r\n{}\x1b[?2004h\x1b[?1h\x1b[2;3Hworld",
        QUERIES.concat()
    );
    let mut baseline = authoritative(40, 8);
    let mut frontend = Terminal::new(Mode::NonAuthoritative, 40, 8).unwrap();
    let answers = baseline.advance(data.as_bytes());
    assert!(frontend.advance(data.as_bytes()).is_empty());
    compare("frontend vs authoritative", &frontend, &baseline).unwrap();
    // Each query separately, so that every answer path is shown to exist.
    let mut answered = 0;
    for query in QUERIES {
        let mut auth = authoritative(40, 8);
        let mut mirror = Terminal::new(Mode::NonAuthoritative, 40, 8).unwrap();
        answered += usize::from(!auth.advance(query.as_bytes()).is_empty());
        assert!(mirror.advance(query.as_bytes()).is_empty(), "{query:?}");
    }
    assert_eq!(
        answered, 13,
        "DA1 x2, DA2, DSR 5/6, DECRQM x3, CSI 18 t, OSC 4/10/11/12"
    );
    assert!(!answers.is_empty());
}

/// query-guard.test.ts: mixed OSC color operations reach native parsing while answers stay
/// local. The SET parts apply on both instances; only the authoritative one answers, with the
/// colors the program set or the default palette.
#[test]
fn mixed_osc_color_operations_set_colors_on_both_and_only_the_authoritative_answers() {
    let data = "\x1b]4;1;#112233;2;?\x07\x1b]10;#445566;?\x07\x1b]11;?;#778899\x07\x1b]12;?\x07still-rendered";
    let mut auth = authoritative(40, 8);
    let mut mirror = Terminal::new(Mode::NonAuthoritative, 40, 8).unwrap();
    let answers = String::from_utf8(auth.advance(data.as_bytes())).unwrap();
    assert!(mirror.advance(data.as_bytes()).is_empty());
    compare("colors", &auth, &mirror).unwrap();
    assert_eq!(
        answers,
        "\x1b]4;2;rgb:2626/a2a2/6969\x07\x1b]11;rgb:1212/1414/1717\x07\
         \x1b]11;rgb:1212/1414/1717\x07\x1b]12;rgb:7777/8888/9999\x07"
    );
    // OSC 10 ; fg ; bg and OSC 11 ; bg ; cursor: each further parameter is the next color.
    let colors = auth.term().colors();
    let rgb = |index: usize| colors[index].map(|c| (c.r, c.g, c.b));
    assert_eq!(rgb(1), Some((0x11, 0x22, 0x33)));
    assert_eq!(
        rgb(NamedColor::Foreground as usize),
        Some((0x44, 0x55, 0x66))
    );
    assert_eq!(rgb(NamedColor::Background as usize), None);
    assert_eq!(rgb(NamedColor::Cursor as usize), Some((0x77, 0x88, 0x99)));
    assert_eq!(
        auth.screen_text(0, true).text.lines().next(),
        Some("still-rendered")
    );
}

/// OSC 52 is ignored in both directions, as with the old xterm.js terminals.
#[test]
fn osc52_clipboard_is_ignored() {
    let mut auth = authoritative(40, 4);
    assert!(
        auth.advance(b"\x1b]52;c;Y29waWVk\x07\x1b]52;c;?\x07x")
            .is_empty()
    );
    assert_eq!(auth.screen_text(0, true).text.lines().next(), Some("x"));
}

#[test]
fn titles_follow_osc_and_the_title_stack_and_reset_clears_them() {
    let mut term = authoritative(40, 4);
    term.advance(b"\x1b]0;first\x07");
    assert_eq!(term.title(), Some("first"));
    term.advance(b"\x1b[22;0t\x1b]2;second\x07");
    assert_eq!(term.title(), Some("second"));
    assert_eq!(restored(&term).title(), Some("second"));
    term.advance(b"\x1b[23;0t");
    assert_eq!(term.title(), Some("first"));
    // A full reset (RIS) clears the title without a title event.
    term.advance(b"\x1bc");
    assert_eq!(term.title(), None);
    term.advance(b"\x1b]2;after\x07\x1b[2 q");
    assert_eq!(
        term.title(),
        Some("after"),
        "cursor style changes keep the title"
    );
}

#[test]
fn accessors_report_size_cursor_and_modes() {
    let mut term = authoritative(40, 6);
    term.advance(b"\x1b[3;5H\x1b[?2004h\x1b[?1h");
    assert_eq!((term.cols(), term.rows(), term.cursor()), (40, 6, (2, 4)));
    assert!(
        term.term_mode()
            .contains(TermMode::BRACKETED_PASTE | TermMode::APP_CURSOR)
    );
    term.resize(30, 4).unwrap();
    assert_eq!((term.cols(), term.rows()), (30, 4));
    assert!(matches!(
        term.resize(1, 4),
        Err(crate::Error::InvalidSize { cols: 1, rows: 4 })
    ));
    assert!(
        term.resize(501, 4).is_err()
            && term.resize(80, 0).is_err()
            && term.resize(80, 201).is_err()
    );
    assert!(Terminal::new(Mode::Authoritative, 2, 1).is_ok());
    assert!(Terminal::new(Mode::Authoritative, 500, 200).is_ok());
    assert!(Terminal::new(Mode::Authoritative, 80, 0).is_err());
    assert_eq!(
        term.term().grid()[Line(0)][Column(0)].fg,
        Color::Named(NamedColor::Foreground)
    );
}

/// DEC 2026: output inside a synchronized update waits for its end or for the deadline, and
/// the pending update survives a snapshot.
#[test]
fn synchronized_updates_wait_for_their_end_or_deadline_and_survive_snapshots() {
    let mut term = authoritative(20, 4);
    assert!(term.advance(b"\x1b[?2026hinside\x1b[6n").is_empty());
    assert!(term.sync_deadline().is_some());
    assert_eq!(term.screen_text(0, true).text.trim(), "");
    let mut mirror = restored(&term);
    assert!(mirror.sync_deadline().is_some());
    assert_eq!(term.flush_sync(), b"\x1b[1;7R");
    assert_eq!(mirror.flush_sync(), b"\x1b[1;7R");
    assert!(term.sync_deadline().is_none());
    compare("after the deadline", &term, &mirror).unwrap();
    assert!(term.flush_sync().is_empty());
    term.advance(b"\x1b[?2026hmore\x1b[?2026l");
    assert!(term.sync_deadline().is_none());
    assert!(term.screen_text(0, true).text.contains("insidemore"));
}

#[test]
fn theme_sync_answers_osc_color_queries_and_mode_2031() {
    use crate::TerminalTheme;

    let mut term = authoritative(40, 6);
    assert_eq!(term.theme(), TerminalTheme::Dark);

    // Default dark OSC 11 background query.
    let dark_bg = String::from_utf8(term.advance(b"\x1b]11;?\x07")).unwrap();
    assert!(
        dark_bg.contains("1212/1414/1717"),
        "unexpected dark OSC 11: {dark_bg:?}"
    );

    // DECRQM for mode 2031 reports disabled (2) before enabling.
    assert_eq!(term.advance(b"\x1b[?2031$p"), b"\x1b[?2031;2$y");
    // CSI ?996n queries current color scheme: 1 = dark.
    assert_eq!(term.advance(b"\x1b[?996n"), b"\x1b[?997;1n");

    // Switching before enabling Mode 2031 updates OSC answers without emitting unsolicited bytes.
    assert!(term.set_theme(TerminalTheme::Light).is_empty());
    let light_bg = String::from_utf8(term.advance(b"\x1b]11;?\x07")).unwrap();
    assert!(
        light_bg.contains("fafa/fafa/fafa"),
        "unexpected light OSC 11: {light_bg:?}"
    );
    let light_fg = String::from_utf8(term.advance(b"\x1b]10;?\x07")).unwrap();
    assert!(
        light_fg.contains("1c1c/1c1c/1e1e"),
        "unexpected light OSC 10: {light_fg:?}"
    );
    assert_eq!(term.advance(b"\x1b[?996n"), b"\x1b[?997;2n");

    // Enable Mode 2031 across chunk boundaries and verify DECRQM + theme change reports.
    assert!(term.advance(b"\x1b[?1004;20").is_empty());
    assert!(term.advance(b"31h").is_empty());
    assert_eq!(term.advance(b"\x1b[?2031$p"), b"\x1b[?2031;1$y");
    assert_eq!(term.set_theme(TerminalTheme::Dark), b"\x1b[?997;1n");
    assert!(term.set_theme(TerminalTheme::Dark).is_empty());
    assert_eq!(term.set_theme(TerminalTheme::Light), b"\x1b[?997;2n");

    // Disabling Mode 2031 or RIS suppresses reports again.
    assert!(term.advance(b"\x1b[?2031l").is_empty());
    assert_eq!(term.advance(b"\x1b[?2031$p"), b"\x1b[?2031;2$y");
    assert!(term.set_theme(TerminalTheme::Dark).is_empty());

    // Non-authoritative mirror never produces replies.
    let mut mirror = Terminal::new(Mode::NonAuthoritative, 40, 6).unwrap();
    assert!(
        mirror
            .advance(b"\x1b[?2031h\x1b[?996n\x1b]11;?\x07")
            .is_empty()
    );
    assert!(mirror.set_theme(TerminalTheme::Light).is_empty());
}
