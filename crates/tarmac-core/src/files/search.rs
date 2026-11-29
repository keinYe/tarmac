//! Project-wide text search (section 14.3 `fs-search`): ignore rules apply, `.git/` and binary
//! files are skipped, at most [`SEARCH_MAX_HITS`] hits are sent in batches of
//! [`SEARCH_BATCH_HITS`], and the walk stops as soon as the search is cancelled.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use tarmac_proto::{
    FS_OPEN_MAX_BYTES, SEARCH_BATCH_HITS, SEARCH_LINE_CHARS, SEARCH_MAX_HITS, SearchHit,
    ServerEvent, ServerFrame,
};
use tarmac_sys::project::ProjectRoot;

use super::ops::relative;
use crate::peer::PeerHandle;

pub struct SearchRequest {
    pub search_id: String,
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
}

/// Escapes regex syntax so that a plain-text query matches literally.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn clip(line: &str) -> String {
    line.chars().take(SEARCH_LINE_CHARS).collect()
}

/// Runs one search and reports to `peer`; returns early (without `fs-search-done`) once
/// `cancel` is set, since the client no longer waits for it.
pub fn run(
    peer: &Arc<PeerHandle>,
    root: &ProjectRoot,
    request: &SearchRequest,
    cancel: &AtomicBool,
) {
    let send = |event: ServerEvent| peer.send(&ServerFrame::Event(event));
    let done = |total: usize, truncated: bool, error: Option<String>| {
        send(ServerEvent::FsSearchDone {
            search_id: request.search_id.clone(),
            total: u32::try_from(total).unwrap_or(u32::MAX),
            truncated,
            error,
        });
    };
    if request.query.is_empty() {
        done(0, false, None);
        return;
    }
    let pattern = if request.regex {
        request.query.clone()
    } else {
        escape(&request.query)
    };
    let matcher = match RegexMatcherBuilder::new()
        .case_insensitive(!request.case_sensitive)
        .build(&pattern)
    {
        Ok(matcher) => matcher,
        Err(error) => {
            done(0, false, Some(error.to_string()));
            return;
        }
    };
    let mut searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(0))
        .line_number(true)
        .build();
    let mut batch: Vec<SearchHit> = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    let flush = |batch: &mut Vec<SearchHit>| {
        if !batch.is_empty() {
            send(ServerEvent::FsSearchHits {
                search_id: request.search_id.clone(),
                hits: std::mem::take(batch),
            });
        }
    };
    let walker = ignore::WalkBuilder::new(root.path())
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker.filter_map(Result::ok) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if entry
            .metadata()
            .is_ok_and(|meta| meta.len() > FS_OPEN_MAX_BYTES)
        {
            continue;
        }
        let Some(rel) = relative(root.path(), entry.path()) else {
            continue;
        };
        let _ = searcher.search_path(
            &matcher,
            entry.path(),
            Lossy(|line_number, line| {
                let text = line.trim_end_matches(['\n', '\r']);
                let mut full = false;
                let _ = matcher.find_iter(text.as_bytes(), |found| {
                    if found.start() == found.end() {
                        return true;
                    }
                    if total >= SEARCH_MAX_HITS {
                        full = true;
                        return false;
                    }
                    batch.push(SearchHit {
                        path: rel.clone(),
                        line: u32::try_from(line_number).unwrap_or(u32::MAX),
                        col: u32::try_from(found.start() + 1).unwrap_or(u32::MAX),
                        len: u32::try_from(found.end() - found.start()).unwrap_or(u32::MAX),
                        text: clip(text),
                    });
                    total += 1;
                    if batch.len() >= SEARCH_BATCH_HITS {
                        flush(&mut batch);
                    }
                    true
                });
                if full {
                    truncated = true;
                }
                Ok(!full && !cancel.load(Ordering::Acquire))
            }),
        );
        if truncated {
            break;
        }
    }
    if cancel.load(Ordering::Acquire) {
        return;
    }
    flush(&mut batch);
    done(total, truncated, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_queries_match_literally() {
        assert_eq!(escape("a.b*(c)"), r"a\.b\*\(c\)");
        let matcher = RegexMatcherBuilder::new()
            .build(&escape("retr(y|ies)"))
            .unwrap();
        assert!(matcher.is_match(b"retr(y|ies)").unwrap());
        assert!(!matcher.is_match(b"retry").unwrap());
    }

    #[test]
    fn long_lines_are_clipped_by_characters() {
        let line = "中".repeat(SEARCH_LINE_CHARS + 10);
        assert_eq!(clip(&line).chars().count(), SEARCH_LINE_CHARS);
    }
}
