//! Multi-lane topological DAG commit graph layout algorithm for read-only Git history.
//!
//! Pure geometry/topology logic with no GPUI runtime dependency so linear, branch/merge, octopus
//! merge, and single-lane current-branch histories are unit-tested deterministically.

use tarmac_proto::GitCommitSummary;

/// A curved or diagonal edge connecting two lanes in a single commit row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphEdge {
    pub from_lane: usize,
    pub to_lane: usize,
    pub color_idx: usize,
}

/// Topological drawing instructions for one row of the commit graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    pub commit_lane: usize,
    pub color_idx: usize,
    /// Total lane columns needed to render this row without clipping.
    pub lane_count: usize,
    /// Active `(lane, color_idx)` rails entering from the top edge (`y = 0 -> y = mid`).
    pub incoming_rails: Vec<(usize, usize)>,
    /// Active `(lane, color_idx)` rails continuing straight through (`y = 0 -> y = height`).
    pub pass_through_rails: Vec<(usize, usize)>,
    /// Active `(lane, color_idx)` rails leaving toward the bottom edge (`y = mid -> y = height`).
    pub outgoing_rails: Vec<(usize, usize)>,
    /// Curved merge-in edges from incoming duplicate lanes into `commit_lane` (`y = 0 -> mid`).
    pub edges_from_top: Vec<GraphEdge>,
    /// Curved branch-out / merge-parent edges from `commit_lane` down (`y = mid -> height`).
    pub edges_to_bottom: Vec<GraphEdge>,
    /// Whether this commit has a rail connecting straight up into its node.
    pub connect_up: bool,
    /// Whether this commit continues straight down on its own lane.
    pub connect_down: bool,
}

/// Lays out an ordered topological commit list into per-row lane rails and Bezier edges.
///
/// When `single_lane` is true ("仅当前分支" mode), all commits collapse onto lane 0 with a single
/// straight vertical rail.
pub fn layout_graph(commits: &[GitCommitSummary], single_lane: bool) -> Vec<GraphRow> {
    if commits.is_empty() {
        return Vec::new();
    }
    if single_lane {
        let len = commits.len();
        return (0..len)
            .map(|idx| GraphRow {
                commit_lane: 0,
                color_idx: 0,
                lane_count: 1,
                incoming_rails: if idx > 0 { vec![(0, 0)] } else { Vec::new() },
                pass_through_rails: Vec::new(),
                outgoing_rails: if idx + 1 < len {
                    vec![(0, 0)]
                } else {
                    Vec::new()
                },
                edges_from_top: Vec::new(),
                edges_to_bottom: Vec::new(),
                connect_up: idx > 0,
                connect_down: idx + 1 < len,
            })
            .collect();
    }

    // Active lanes: each occupied slot tracks `(expected_next_commit_hash, color_idx)`.
    let mut lanes: Vec<Option<(String, usize)>> = Vec::new();
    let mut next_color: usize = 0;
    let mut alloc_color = || {
        let c = next_color;
        next_color = next_color.wrapping_add(1);
        c
    };

    let mut rows = Vec::with_capacity(commits.len());

    for commit in commits {
        let incoming_rails: Vec<(usize, usize)> = lanes
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| slot.as_ref().map(|(_, col)| (idx, *col)))
            .collect();

        // Find all active lanes waiting for this commit.
        let matching: Vec<usize> = lanes
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| {
                slot.as_ref()
                    .and_then(|(h, _)| (h == &commit.hash).then_some(idx))
            })
            .collect();

        let (commit_lane, color_idx, connect_up) = if let Some(&first_lane) = matching.first() {
            let col = lanes[first_lane].as_ref().map_or(0, |(_, c)| *c);
            (first_lane, col, true)
        } else {
            let col = alloc_color();
            let lane = if let Some(free) = lanes.iter().position(Option::is_none) {
                lanes[free] = Some((commit.hash.clone(), col));
                free
            } else {
                lanes.push(Some((commit.hash.clone(), col)));
                lanes.len() - 1
            };
            (lane, col, false)
        };

        // Any secondary lanes that also pointed to this commit converge from top into commit_lane.
        let mut edges_from_top = Vec::new();
        for &dup_lane in matching.iter().skip(1) {
            if let Some((_, dup_col)) = lanes[dup_lane].take() {
                edges_from_top.push(GraphEdge {
                    from_lane: dup_lane,
                    to_lane: commit_lane,
                    color_idx: dup_col,
                });
            }
        }

        // Lanes that are neither `commit_lane` nor converging duplicates pass straight through.
        let pass_through_rails: Vec<(usize, usize)> = lanes
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| {
                if idx == commit_lane {
                    return None;
                }
                slot.as_ref().map(|(_, col)| (idx, *col))
            })
            .collect();

        // Clear commit_lane temporarily while assigning parents.
        lanes[commit_lane] = None;

        let mut connect_down = false;
        let mut edges_to_bottom = Vec::new();

        for (p_idx, parent_hash) in commit.parents.iter().enumerate() {
            let existing = lanes.iter().enumerate().find_map(|(idx, slot)| {
                slot.as_ref()
                    .and_then(|(h, c)| (h == parent_hash).then_some((idx, *c)))
            });

            if p_idx == 0 {
                if let Some((target_lane, target_col)) = existing {
                    // First parent already occupies another lane: curve into it.
                    edges_to_bottom.push(GraphEdge {
                        from_lane: commit_lane,
                        to_lane: target_lane,
                        color_idx: target_col,
                    });
                } else {
                    // Continue straight down on the commit's own lane.
                    lanes[commit_lane] = Some((parent_hash.clone(), color_idx));
                    connect_down = true;
                }
            } else if let Some((target_lane, target_col)) = existing {
                edges_to_bottom.push(GraphEdge {
                    from_lane: commit_lane,
                    to_lane: target_lane,
                    color_idx: target_col,
                });
            } else {
                // Fork a new lane for the merged-in parent (or octopus parent).
                let branch_col = alloc_color();
                let target_lane = if let Some(free) = lanes.iter().position(Option::is_none) {
                    lanes[free] = Some((parent_hash.clone(), branch_col));
                    free
                } else {
                    lanes.push(Some((parent_hash.clone(), branch_col)));
                    lanes.len() - 1
                };
                edges_to_bottom.push(GraphEdge {
                    from_lane: commit_lane,
                    to_lane: target_lane,
                    color_idx: branch_col,
                });
            }
        }

        // Trim trailing vacant slots so graph width stays compact.
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }

        let outgoing_rails: Vec<(usize, usize)> = lanes
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| slot.as_ref().map(|(_, col)| (idx, *col)))
            .collect();

        let max_used = incoming_rails
            .iter()
            .map(|(l, _)| *l)
            .chain(outgoing_rails.iter().map(|(l, _)| *l))
            .chain(edges_from_top.iter().flat_map(|e| [e.from_lane, e.to_lane]))
            .chain(
                edges_to_bottom
                    .iter()
                    .flat_map(|e| [e.from_lane, e.to_lane]),
            )
            .chain(std::iter::once(commit_lane))
            .max()
            .unwrap_or(0);

        rows.push(GraphRow {
            commit_lane,
            color_idx,
            lane_count: max_used + 1,
            incoming_rails,
            pass_through_rails,
            outgoing_rails,
            edges_from_top,
            edges_to_bottom,
            connect_up,
            connect_down,
        });
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(hash: &str, parents: &[&str]) -> GitCommitSummary {
        GitCommitSummary {
            hash: hash.to_owned(),
            parents: parents.iter().map(|s| (*s).to_owned()).collect(),
            refs: Vec::new(),
            author: "Jane Doe".to_owned(),
            timestamp_sec: 1_700_000_000,
            subject: format!("commit {hash}"),
            on_current: true,
        }
    }

    #[test]
    fn empty_and_linear_histories_stay_on_single_lane() {
        assert!(layout_graph(&[], false).is_empty());

        let linear = vec![
            commit("c3", &["c2"]),
            commit("c2", &["c1"]),
            commit("c1", &[]),
        ];
        let rows = layout_graph(&linear, false);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.commit_lane == 0 && r.lane_count == 1));
        assert!(!rows[0].connect_up && rows[0].connect_down);
        assert!(rows[1].connect_up && rows[1].connect_down);
        assert!(rows[2].connect_up && !rows[2].connect_down);
        assert!(
            rows.iter()
                .all(|r| r.edges_from_top.is_empty() && r.edges_to_bottom.is_empty())
        );
    }

    #[test]
    fn fork_and_merge_diamond_creates_two_lanes_and_reconverges() {
        // m merges a (lane 0) and b (lane 1); both derive from base.
        let diamond = vec![
            commit("m", &["a", "b"]),
            commit("b", &["base"]),
            commit("a", &["base"]),
            commit("base", &[]),
        ];
        let rows = layout_graph(&diamond, false);
        assert_eq!(rows.len(), 4);
        // Merge commit sits on lane 0, spawns a merge edge to lane 1 for parent b.
        assert_eq!(rows[0].commit_lane, 0);
        assert!(rows[0].connect_down);
        assert_eq!(rows[0].edges_to_bottom.len(), 1);
        assert_eq!(rows[0].edges_to_bottom[0].from_lane, 0);
        assert_eq!(rows[0].edges_to_bottom[0].to_lane, 1);
        // Commit b sits on lane 1 while lane 0 passes straight through waiting for a.
        assert_eq!(rows[1].commit_lane, 1);
        assert!(rows[1].pass_through_rails.iter().any(|(l, _)| *l == 0));
        // Commit a sits on lane 0 and merges into lane 1 (already expecting base).
        assert_eq!(rows[2].commit_lane, 0);
        assert_eq!(rows[2].edges_to_bottom.len(), 1);
        assert_eq!(rows[2].edges_to_bottom[0].to_lane, 1);
        // Base is reached cleanly.
        assert!(rows[3].connect_up);
        assert!(!rows[3].connect_down);
    }

    #[test]
    fn octopus_merge_allocates_multiple_lanes_and_single_lane_mode_collapses() {
        let octopus = vec![
            commit("oct", &["p1", "p2", "p3"]),
            commit("p3", &["root"]),
            commit("p2", &["root"]),
            commit("p1", &["root"]),
            commit("root", &[]),
        ];
        let multi = layout_graph(&octopus, false);
        assert_eq!(multi[0].edges_to_bottom.len(), 2);
        assert!(multi[0].lane_count >= 3);

        // Single-lane ("仅当前分支") collapses everything cleanly onto lane 0.
        let single = layout_graph(&octopus, true);
        assert!(
            single
                .iter()
                .all(|r| r.commit_lane == 0 && r.lane_count == 1 && r.edges_to_bottom.is_empty())
        );
    }
}
