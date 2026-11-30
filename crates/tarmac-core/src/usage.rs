//! Daemon-owned usage collection and read-only access to committed history.

mod collector;
mod store;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tarmac_agents::usage::history::{RecordTime, UsageCounts};
use tarmac_proto::Provider;

pub(crate) use collector::UsageCollector;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionState {
    Ready,
    Backfilling,
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStatus {
    pub store_available: bool,
    pub state: CollectionState,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
pub enum UsageDate {
    #[default]
    All,
    Range {
        start_ms: i64,
        end_ms: i64,
    },
    Unknown,
}

#[derive(Debug, Default, Clone, Copy)]
pub enum ProjectFilter<'a> {
    #[default]
    All,
    Path(&'a str),
    Unknown,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UsageFilter<'a> {
    pub date: UsageDate,
    pub project: ProjectFilter<'a>,
    pub provider: Option<Provider>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUsage {
    pub provider: Provider,
    pub project_path: Option<String>,
    pub time: RecordTime,
    pub partial: bool,
    pub counts: UsageCounts,
}

#[derive(Clone)]
pub struct UsageStats {
    path: PathBuf,
    status: Arc<Mutex<UsageStatus>>,
}

impl UsageStats {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(store::FILE_NAME),
            status: Arc::new(Mutex::new(UsageStatus {
                store_available: false,
                state: CollectionState::Backfilling,
                error: None,
            })),
        }
    }

    pub fn status(&self) -> UsageStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stream matching rows from a single committed snapshot. Use a blocking worker when
    /// calling from an async runtime. Discard results if reading the snapshot fails.
    pub fn visit(
        &self,
        filter: UsageFilter<'_>,
        emit: impl FnMut(StoredUsage),
    ) -> Result<(), String> {
        let status = self.status();
        if !status.store_available {
            return Err(status
                .error
                .unwrap_or_else(|| "用量数据库尚未就绪".to_owned()));
        }
        store::visit(&self.path, filter, emit)
    }

    pub fn summary(
        &self,
        boundaries: &[i64],
        project: tarmac_proto::UsageProjectFilter,
        provider: Option<Provider>,
    ) -> Result<tarmac_proto::UsageSummaryResult, String> {
        if matches!(&project, tarmac_proto::UsageProjectFilter::Invalid) {
            return Err(tarmac_proto::USAGE_BAD_REQUEST.to_owned());
        }
        if !(2..=367).contains(&boundaries.len())
            || boundaries
                .windows(2)
                .any(|pair| pair[0] > pair[1] || pair[1].saturating_sub(pair[0]) > 172_800_000)
        {
            return Err("USAGE_BAD_REQUEST".to_owned());
        }
        let mut days = vec![tarmac_proto::UsageTotals::default(); boundaries.len() - 1];
        let mut unknown_date = tarmac_proto::UsageTotals::default();
        let mut agents = Vec::<(tarmac_proto::Provider, tarmac_proto::UsageTotals)>::new();
        let mut projects = std::collections::BTreeMap::new();
        let mut overflowed = false;
        let project_filter = match &project {
            tarmac_proto::UsageProjectFilter::All => ProjectFilter::All,
            tarmac_proto::UsageProjectFilter::Unknown => ProjectFilter::Unknown,
            tarmac_proto::UsageProjectFilter::Path(path) => ProjectFilter::Path(path.as_str()),
            tarmac_proto::UsageProjectFilter::Invalid => unreachable!(),
        };
        self.visit(
            UsageFilter {
                date: UsageDate::Range {
                    start_ms: boundaries[0],
                    end_ms: *boundaries.last().unwrap(),
                },
                project: project_filter,
                provider,
            },
            |row| {
                let target = match row.time {
                    RecordTime::Event(at) | RecordTime::Observed(at) => {
                        let index = boundaries
                            .partition_point(|boundary| *boundary <= at)
                            .saturating_sub(1);
                        if index >= days.len() || at >= boundaries[index + 1] {
                            return;
                        }
                        &mut days[index]
                    }
                    RecordTime::Unknown => return,
                };
                overflowed |= !add_totals(target, &row);
                let agent = agents
                    .iter_mut()
                    .find(|(provider, _)| *provider == row.provider);
                if let Some((_, total)) = agent {
                    overflowed |= !add_totals(total, &row);
                } else {
                    let mut total = tarmac_proto::UsageTotals::default();
                    overflowed |= !add_totals(&mut total, &row);
                    agents.push((row.provider, total));
                }
                overflowed |= !add_totals(
                    projects
                        .entry(row.project_path.clone())
                        .or_insert_with(tarmac_proto::UsageTotals::default),
                    &row,
                );
            },
        )?;
        self.visit(
            UsageFilter {
                date: UsageDate::Unknown,
                project: project_filter,
                provider,
            },
            |row| overflowed |= !add_totals(&mut unknown_date, &row),
        )?;
        if overflowed {
            return Err(tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned());
        }
        agents.sort_by_key(|(provider, _)| provider_order(*provider));
        let by_agent = agents
            .into_iter()
            .map(|(provider, totals)| tarmac_proto::UsageAgentTotal { provider, totals })
            .collect();
        let mut by_project: Vec<_> = projects
            .into_iter()
            .map(|(project_path, totals)| tarmac_proto::UsageProjectTotal {
                project_path,
                totals,
            })
            .collect();
        by_project.sort_by(|a, b| {
            b.totals
                .usage
                .total_tokens
                .cmp(&a.totals.usage.total_tokens)
                .then_with(|| a.project_path.cmp(&b.project_path))
        });
        let mut other_projects = tarmac_proto::UsageTotals::default();
        if by_project.len() > 100 {
            for item in by_project.drain(100..) {
                if !merge_totals(&mut other_projects, item.totals) {
                    return Err(tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned());
                }
            }
        }
        let mut totals = tarmac_proto::UsageTotals::default();
        for day in &days {
            if !merge_totals(&mut totals, *day) {
                return Err(tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned());
            }
        }
        let mut result = tarmac_proto::UsageSummaryResult {
            totals,
            days,
            by_agent,
            by_project,
            unknown_date,
            other_projects,
            collection_state: match self.status().state {
                CollectionState::Ready => tarmac_proto::UsageCollectionState::Ready,
                CollectionState::Backfilling => tarmac_proto::UsageCollectionState::Backfilling,
                CollectionState::Degraded => tarmac_proto::UsageCollectionState::Degraded,
            },
        };
        while serde_json::to_vec(&result).is_ok_and(|bytes| bytes.len() > 1024 * 1024) {
            let Some(item) = result.by_project.pop() else {
                return Err("USAGE_BAD_REQUEST".to_owned());
            };
            if !merge_totals(&mut result.other_projects, item.totals) {
                return Err(tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned());
            }
        }
        Ok(result)
    }

    pub fn projects(&self, after: Option<&str>) -> Result<tarmac_proto::UsageProjectPage, String> {
        let mut projects = std::collections::BTreeSet::new();
        self.visit(UsageFilter::default(), |row| {
            if let Some(path) = row.project_path {
                projects.insert(path);
            }
        })?;
        let candidates: Vec<_> = projects
            .into_iter()
            .filter(|path| after.is_none_or(|cursor| path.as_str() > cursor))
            .take(101)
            .collect();
        let mut count = candidates.len().min(100);
        loop {
            if count == 0 && !candidates.is_empty() {
                return Err("USAGE_BAD_REQUEST".to_owned());
            }
            let next_after = (count < candidates.len()).then(|| candidates[count - 1].clone());
            let page = tarmac_proto::UsageProjectPage {
                items: candidates[..count].to_vec(),
                next_after,
            };
            if serde_json::to_vec(&page).is_ok_and(|bytes| bytes.len() <= 1024 * 1024) {
                return Ok(page);
            }
            count -= 1;
        }
    }

    pub fn day(
        &self,
        request: tarmac_proto::UsageDayRequest,
    ) -> Result<tarmac_proto::UsageDayPage, String> {
        if request.start_utc_ms >= request.end_utc_ms
            || request.end_utc_ms.saturating_sub(request.start_utc_ms) > 172_800_000
            || matches!(
                &request.project_path,
                tarmac_proto::UsageProjectFilter::Invalid
            )
        {
            return Err("USAGE_BAD_REQUEST".to_owned());
        }
        let mut groups = Vec::<(Option<String>, Provider, tarmac_proto::UsageTotals)>::new();
        let mut overflowed = false;
        self.visit(
            UsageFilter {
                date: UsageDate::Range {
                    start_ms: request.start_utc_ms,
                    end_ms: request.end_utc_ms,
                },
                project: match &request.project_path {
                    tarmac_proto::UsageProjectFilter::All => ProjectFilter::All,
                    tarmac_proto::UsageProjectFilter::Unknown => ProjectFilter::Unknown,
                    tarmac_proto::UsageProjectFilter::Path(path) => {
                        ProjectFilter::Path(path.as_str())
                    }
                    tarmac_proto::UsageProjectFilter::Invalid => unreachable!(),
                },
                provider: request.provider,
            },
            |row| {
                if let Some((_, _, totals)) = groups.iter_mut().find(|(project, provider, _)| {
                    *project == row.project_path && *provider == row.provider
                }) {
                    overflowed |= !add_totals(totals, &row);
                } else {
                    let mut totals = tarmac_proto::UsageTotals::default();
                    overflowed |= !add_totals(&mut totals, &row);
                    groups.push((row.project_path, row.provider, totals));
                }
            },
        )?;
        if overflowed {
            return Err(tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned());
        }
        groups.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| provider_order(a.1).cmp(&provider_order(b.1)))
        });
        if let Some(cursor) = request.after {
            groups.retain(|(project, provider, _)| {
                (project.as_deref().unwrap_or(""), provider_order(*provider))
                    > (
                        cursor.project_path.as_deref().unwrap_or(""),
                        provider_order(cursor.provider),
                    )
            });
        }
        let candidates: Vec<_> = groups
            .into_iter()
            .take(101)
            .map(
                |(project_path, provider, totals)| tarmac_proto::UsageDayItem {
                    project_path,
                    provider,
                    totals,
                },
            )
            .collect();
        let mut count = candidates.len().min(100);
        loop {
            if count == 0 && !candidates.is_empty() {
                return Err("USAGE_BAD_REQUEST".to_owned());
            }
            let next_after = (count < candidates.len()).then(|| {
                let item = &candidates[count - 1];
                tarmac_proto::UsageGroupCursor {
                    project_path: item.project_path.clone(),
                    provider: item.provider,
                }
            });
            let page = tarmac_proto::UsageDayPage {
                items: candidates[..count].to_vec(),
                next_after,
            };
            if serde_json::to_vec(&page).is_ok_and(|bytes| bytes.len() <= 1024 * 1024) {
                return Ok(page);
            }
            count -= 1;
        }
    }
}

fn provider_order(provider: Provider) -> u8 {
    match provider {
        Provider::Claude => 0,
        Provider::Codex => 1,
        Provider::Kimi => 2,
        Provider::Agy => 3,
    }
}

fn add_totals(total: &mut tarmac_proto::UsageTotals, row: &StoredUsage) -> bool {
    let Some(usage) = usage_amounts(row.counts) else {
        return false;
    };
    let mut next = *total;
    if !merge_usage(&mut next.usage, usage) {
        return false;
    }
    let Some(record_count) = safe_add(next.record_count, 1) else {
        return false;
    };
    next.record_count = record_count;
    if matches!(row.time, RecordTime::Observed(_)) && !merge_usage(&mut next.observed_date, usage) {
        return false;
    }
    if row.partial && !merge_usage(&mut next.partial, usage) {
        return false;
    }
    *total = next;
    true
}

fn merge_totals(target: &mut tarmac_proto::UsageTotals, value: tarmac_proto::UsageTotals) -> bool {
    let mut next = *target;
    let Some(record_count) = safe_add(next.record_count, value.record_count) else {
        return false;
    };
    if !merge_usage(&mut next.usage, value.usage)
        || !merge_usage(&mut next.observed_date, value.observed_date)
        || !merge_usage(&mut next.partial, value.partial)
    {
        return false;
    }
    next.record_count = record_count;
    *target = next;
    true
}

fn usage_amounts(counts: UsageCounts) -> Option<tarmac_proto::UsageAmounts> {
    let input_tokens = safe_add(0, counts.input)?;
    let output_tokens = safe_add(0, counts.output)?;
    let cache_read_tokens = safe_add(0, counts.cache_read)?;
    let cache_write_tokens = safe_add(0, counts.cache_write)?;
    Some(tarmac_proto::UsageAmounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens: safe_add(input_tokens, output_tokens)?,
    })
}

fn merge_usage(target: &mut tarmac_proto::UsageAmounts, value: tarmac_proto::UsageAmounts) -> bool {
    let Some(input_tokens) = safe_add(target.input_tokens, value.input_tokens) else {
        return false;
    };
    let Some(output_tokens) = safe_add(target.output_tokens, value.output_tokens) else {
        return false;
    };
    let Some(cache_read_tokens) = safe_add(target.cache_read_tokens, value.cache_read_tokens)
    else {
        return false;
    };
    let Some(cache_write_tokens) = safe_add(target.cache_write_tokens, value.cache_write_tokens)
    else {
        return false;
    };
    let Some(total_tokens) = safe_add(target.total_tokens, value.total_tokens) else {
        return false;
    };
    *target = tarmac_proto::UsageAmounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens,
    };
    true
}

fn safe_add(left: u64, right: u64) -> Option<u64> {
    left.checked_add(right)
        .filter(|sum| *sum <= 9_007_199_254_740_991)
}

#[cfg(test)]
mod tests {
    use super::safe_add;

    #[test]
    fn aggregate_counts_reject_values_outside_json_safe_integer_range() {
        let max = 9_007_199_254_740_991;
        assert_eq!(safe_add(max - 1, 1), Some(max));
        assert_eq!(safe_add(max, 1), None);
        assert_eq!(safe_add(u64::MAX, 1), None);
    }
}
