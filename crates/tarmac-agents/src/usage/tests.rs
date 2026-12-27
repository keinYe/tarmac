use std::fs::{self, OpenOptions};
use std::io::Write;

use super::*;
use crate::test_support::temp_dir;

fn lines(tail: &mut JsonlTail) -> (Polled, Vec<String>) {
    let mut seen = Vec::new();
    let mut restarted = false;
    let polled = tail
        .poll(
            || restarted = true,
            |line| seen.push(String::from_utf8_lossy(line).into_owned()),
        )
        .unwrap();
    assert_eq!(polled.restarted, restarted);
    (polled, seen)
}

#[test]
fn appended_lines_arrive_once_and_partial_lines_wait_for_their_newline() {
    let dir = temp_dir();
    let file = dir.path().join("record.jsonl");
    fs::write(&file, "a\nb").unwrap();
    let mut tail = JsonlTail::new(&file).unwrap();
    let (polled, seen) = lines(&mut tail);
    assert_eq!(seen, ["a"]);
    assert!(polled.caught_up);
    OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"c\nd\n")
        .unwrap();
    let (polled, seen) = lines(&mut tail);
    assert!(!polled.restarted);
    assert_eq!(seen, ["bc", "d"]);
    assert_eq!(lines(&mut tail).1, Vec::<String>::new());
}

#[test]
fn a_replaced_or_truncated_record_starts_over() {
    let dir = temp_dir();
    let file = dir.path().join("record.jsonl");
    fs::write(&file, "one\ntwo\n").unwrap();
    let mut tail = JsonlTail::new(&file).unwrap();
    lines(&mut tail);
    fs::write(&file, "x\n").unwrap();
    let (polled, seen) = lines(&mut tail);
    assert!(polled.restarted);
    assert_eq!(seen, ["x"]);
    let replacement = dir.path().join("replacement.jsonl");
    fs::write(&replacement, "new\n").unwrap();
    fs::rename(&replacement, &file).unwrap();
    let (polled, seen) = lines(&mut tail);
    assert!(polled.restarted);
    assert_eq!(seen, ["new"]);
}

#[test]
fn one_poll_reads_a_bounded_amount_and_catches_up_later() {
    let dir = temp_dir();
    let file = dir.path().join("big.jsonl");
    let row = format!("{}\n", "x".repeat(1023));
    fs::write(&file, row.repeat(6 * 1024)).unwrap(); // 6 MiB
    let mut tail = JsonlTail::new(&file).unwrap();
    let (first, seen) = lines(&mut tail);
    assert!(!first.caught_up);
    assert_eq!(seen.len(), 4 * 1024);
    let (second, seen) = lines(&mut tail);
    assert!(second.caught_up);
    assert_eq!(seen.len(), 2 * 1024);
}

#[test]
fn overlong_lines_are_skipped_wherever_their_newline_falls() {
    let dir = temp_dir();
    let file = dir.path().join("long.jsonl");
    let read_all = |tail: &mut JsonlTail| {
        let mut seen = Vec::new();
        loop {
            let (polled, lines) = lines(tail);
            seen.extend(lines.into_iter().map(|line| line.len()));
            if polled.caught_up {
                break seen;
            }
        }
    };
    // Up to the limit, one more, one that ends in the chunk where it passes the limit, and one
    // that spans several polls.
    for (length, kept) in [
        (LINE_BYTES, true),
        (LINE_BYTES + 1, false),
        (LINE_BYTES + CHUNK_BYTES as usize / 2, false),
        (LINE_BYTES * 2 + 5, false),
    ] {
        let mut text = b"ab\n".to_vec();
        text.resize(text.len() + length, b'x');
        text.extend_from_slice(b"\ncde\n");
        fs::write(&file, &text).unwrap();
        let mut tail = JsonlTail::new(&file).unwrap();
        let expected = if kept { vec![2, length, 3] } else { vec![2, 3] };
        assert_eq!(read_all(&mut tail), expected, "{length}");
    }

    // The line is still growing: nothing is kept in memory, and what follows it arrives.
    fs::write(&file, vec![b'x'; LINE_BYTES + 1]).unwrap();
    let mut tail = JsonlTail::new(&file).unwrap();
    assert!(read_all(&mut tail).is_empty());
    assert!(tail.pending.is_empty());
    OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"xx\nab\n")
        .unwrap();
    assert_eq!(read_all(&mut tail), [2]);
}

#[test]
fn relative_paths_and_missing_files_are_errors() {
    let dir = temp_dir();
    assert!(matches!(
        JsonlTail::new(Path::new("relative.jsonl")),
        Err(UsageError::RelativePath)
    ));
    let mut missing = JsonlTail::new(&dir.path().join("missing.jsonl")).unwrap();
    assert!(matches!(
        missing.poll(|| {}, |_| {}),
        Err(UsageError::Io(_))
    ));
    let mut directory = JsonlTail::new(dir.path()).unwrap();
    assert!(directory.poll(|| {}, |_| {}).is_err());
}

#[test]
fn counts_are_safe_non_negative_integers() {
    use serde_json::json;
    assert_eq!(count(Some(&json!(5))).unwrap(), 5);
    for bad in [
        json!(-1),
        json!(1.5),
        json!("1"),
        json!(9_007_199_254_740_992u64),
    ] {
        assert!(count(Some(&bad)).is_err(), "{bad}");
    }
    assert!(count(None).is_err());
    assert!(add((1 << 53) - 2, 1).is_ok());
    assert!(add((1 << 53) - 1, 1).is_err());
}
