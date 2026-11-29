//! Quick open (docs/app-rust-spec.md section 15.2): fuzzy matching of a query against project
//! paths. The characters must appear in order but need not be adjacent; matches in the file
//! name, right after a separator and next to each other rank higher.

/// One ranked path and the char indexes of its matched characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    pub path: String,
    pub positions: Vec<usize>,
}

/// Results shown at most.
pub const MAX_RESULTS: usize = 50;

fn is_separator(c: char) -> bool {
    matches!(c, '/' | '_' | '-' | '.' | ' ')
}

/// Score of `query` against `path`, with the char indexes it matched; `None` when the query
/// characters do not all appear in order. Case is ignored.
pub fn fuzzy_score(query: &str, path: &str) -> Option<(i64, Vec<usize>)> {
    let query: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let chars: Vec<char> = path.chars().collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let name_start = chars.iter().rposition(|c| *c == '/').map_or(0, |at| at + 1);

    // Prefer matching inside the file name: try it first, then the whole path.
    let attempt = |from: usize| -> Option<Vec<usize>> {
        let mut positions = Vec::with_capacity(query.len());
        let mut at = from;
        for q in &query {
            let found = (at..lower.len()).find(|i| lower[*i] == *q)?;
            positions.push(found);
            at = found + 1;
        }
        Some(positions)
    };
    let positions = attempt(name_start).or_else(|| attempt(0))?;

    let mut score: i64 = 0;
    for (k, &at) in positions.iter().enumerate() {
        score += 10;
        if at >= name_start {
            score += 8;
        }
        if at == 0
            || is_separator(chars[at - 1])
            || (chars[at].is_uppercase() && !chars[at - 1].is_uppercase())
        {
            score += 12;
        }
        if k > 0 {
            let gap = at - positions[k - 1] - 1;
            if gap == 0 {
                score += 15;
            } else {
                score -= gap.min(20) as i64;
            }
        }
    }
    if positions.first() == Some(&name_start) {
        score += 20;
    }
    score -= (chars.len() as i64) / 4;
    Some((score, positions))
}

/// Paths matching `query`, best first; `recent` (most recent first) gets a bonus and, for an
/// empty query, is the whole result.
pub fn rank(query: &str, paths: &[String], recent: &[String]) -> Vec<Ranked> {
    if query.trim().is_empty() {
        return recent
            .iter()
            .filter(|path| paths.is_empty() || paths.contains(path))
            .take(MAX_RESULTS)
            .map(|path| Ranked {
                path: path.clone(),
                positions: Vec::new(),
            })
            .collect();
    }
    let mut scored: Vec<(i64, &String, Vec<usize>)> = paths
        .iter()
        .filter_map(|path| {
            let (mut score, positions) = fuzzy_score(query, path)?;
            if let Some(rank) = recent.iter().position(|r| r == path) {
                score += 30 - (rank as i64).min(29);
            }
            Some((score, path, positions))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    });
    scored
        .into_iter()
        .take(MAX_RESULTS)
        .map(|(_, path, positions)| Ranked {
            path: path.clone(),
            positions,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn characters_match_in_order_without_being_adjacent() {
        let (_, positions) = fuzzy_score("snrs", "src/sensor.rs").unwrap();
        assert_eq!(positions.len(), 4);
        let chars: Vec<char> = "src/sensor.rs".chars().collect();
        let matched: String = positions.iter().map(|i| chars[*i]).collect();
        assert_eq!(matched, "snrs");
        assert!(fuzzy_score("xyz", "src/sensor.rs").is_none());
        assert!(
            fuzzy_score("SENSOR", "src/sensor.rs").is_some(),
            "case is ignored"
        );
        assert_eq!(fuzzy_score("", "a"), Some((0, Vec::new())));
    }

    #[test]
    fn file_name_and_adjacent_matches_rank_first() {
        let all = paths(&[
            "docs/sensor-notes.md",
            "src/sensor.rs",
            "src/storage/engine.rs",
            "assets/screen/nav.rs",
        ]);
        let ranked = rank("sensor", &all, &[]);
        let order: Vec<&str> = ranked.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(order[0], "src/sensor.rs");
        assert_eq!(order[1], "docs/sensor-notes.md");
        assert!(rank("engine", &all, &[])[0].path.ends_with("engine.rs"));
    }

    #[test]
    fn recent_files_come_first_and_alone_for_an_empty_query() {
        let all = paths(&["a/main.rs", "b/main.rs", "c/other.rs"]);
        let recent = paths(&["b/main.rs", "gone.rs"]);
        let empty: Vec<String> = rank("", &all, &recent)
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            empty,
            ["b/main.rs"],
            "recent files no longer indexed are dropped"
        );
        assert_eq!(rank("main", &all, &recent)[0].path, "b/main.rs");
    }

    #[test]
    fn results_are_capped() {
        let many: Vec<String> = (0..500).map(|i| format!("dir/file{i}.txt")).collect();
        assert_eq!(rank("file", &many, &[]).len(), MAX_RESULTS);
    }

    /// `cargo test --release -p tarmac-app rank_ten_thousand -- --ignored --nocapture`
    #[test]
    #[ignore = "timing; run in release"]
    fn rank_ten_thousand_paths_timing() {
        let paths: Vec<String> = (0..10_000)
            .map(|i| format!("src/module{}/sub{}/file_{i}.rs", i % 37, i % 11))
            .collect();
        for query in ["f", "file", "mod3sub", "file_9999.rs", "zzz"] {
            let start = std::time::Instant::now();
            let ranked = rank(query, &paths, &[]);
            println!(
                "{query:>14}: {:?} ({} results)",
                start.elapsed(),
                ranked.len()
            );
        }
    }
}
