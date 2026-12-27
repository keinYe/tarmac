//! Usage dashboard state, query windows, aggregation and GPUI view.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui::{AnyElement, App, Context, Render, Window, div, prelude::*, px};
use gpui_component::scroll::ScrollableElement;
use jiff::{Span, civil::Date, tz::TimeZone};
use tarmac_proto::{
    Provider, Request, UsageAmounts, UsageCollectionState, UsageDayPage, UsageProjectFilter,
    UsageProjectPage, UsageSummaryRequest, UsageSummaryResult, UsageTotals,
};

use crate::app::TarmacAppView;
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::{
    icons,
    model::{Brand, base_name},
};
use crate::state::AppState;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time;
use crate::widgets::{
    bars::{capsule_bar, segmented_bar},
    chrome::{inset_group, pill_badge, text_tooltip},
};

/// Minimum heatmap cell size; cells grow so the year fills the card width.
const CELL: f32 = 10.0;
/// Chart card padding plus its 1px border, on each side.
const HEAT_CARD_INSET: f32 = 19.0;
const HEAT_LABEL_WIDTH: f32 = 25.0;
const HEAT_LABEL_GAP: f32 = 5.0;
/// Text on the two strongest heat levels, which are bright green in both themes.
const HEAT_INK: u32 = 0x06280f;
const BAR_HEIGHT: f32 = 126.0;
/// Below this window width the cards wrap and the rankings stack.
const NARROW_WIDTH: f32 = 1_200.0;
const TREND_BARS: usize = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardView {
    Year,
    Month,
    Week,
    Day,
    Last7,
    Last30,
}

impl DashboardView {
    const ALL: [Self; 6] = [
        Self::Year,
        Self::Month,
        Self::Week,
        Self::Day,
        Self::Last7,
        Self::Last30,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Year => "年",
            Self::Month => "月",
            Self::Week => "周",
            Self::Day => "日",
            Self::Last7 => "近 7 天",
            Self::Last30 => "近 30 天",
        }
    }

    /// Length of a period that ends on the chosen date instead of following the calendar.
    fn rolling_days(self) -> Option<i64> {
        match self {
            Self::Last7 => Some(7),
            Self::Last30 => Some(30),
            Self::Year | Self::Month | Self::Week | Self::Day => None,
        }
    }
}

/// What the chart measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartMetric {
    Tokens,
    Cost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostFilter {
    All,
    Local,
    Remote(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectFilter {
    All,
    Unknown,
    UnknownHost(String),
    Project { host_id: String, path: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMenu {
    Host,
    Project,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostQueryState {
    Loading,
    Ready,
    Empty,
    Connecting,
    Offline,
    Unsupported,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAvailability {
    Ready,
    Connecting,
    Offline,
    Unsupported,
}

#[derive(Debug, Clone, Default)]
struct ProjectList {
    items: Vec<String>,
    next_after: Option<String>,
    ticket: Option<u64>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UsageQuery {
    pub host_id: String,
    pub ticket: u64,
    pub request: Request,
}

#[derive(Debug, Clone)]
pub struct DashboardState {
    pub view: DashboardView,
    pub metric: ChartMetric,
    pub date: Date,
    /// The local date of the last refresh; no period starts after it.
    today: Date,
    follow_today: bool,
    pub zone: TimeZone,
    pub zone_available: bool,
    pub host_filter: HostFilter,
    pub project_filter: ProjectFilter,
    pub provider_filter: Option<Provider>,
    pub open_filter: Option<FilterMenu>,
    pub host_status: HashMap<String, HostQueryState>,
    pub day_status: HashMap<String, HostQueryState>,
    pub summaries: HashMap<String, UsageSummaryResult>,
    pub day_pages: HashMap<String, UsageDayPage>,
    project_lists: BTreeMap<String, ProjectList>,
    summary_tickets: HashMap<String, u64>,
    day_tickets: HashMap<String, u64>,
    append_day_page: HashSet<String>,
    next_ticket: u64,
}

impl Default for DashboardState {
    fn default() -> Self {
        let (zone, zone_available) = time::system_time_zone();
        let date = jiff::Timestamp::now()
            .to_zoned_datetime(zone.clone())
            .date();
        Self {
            view: DashboardView::Year,
            metric: ChartMetric::Tokens,
            date,
            today: date,
            follow_today: true,
            zone,
            zone_available,
            host_filter: HostFilter::All,
            project_filter: ProjectFilter::All,
            provider_filter: None,
            open_filter: None,
            host_status: HashMap::new(),
            day_status: HashMap::new(),
            summaries: HashMap::new(),
            day_pages: HashMap::new(),
            project_lists: BTreeMap::new(),
            summary_tickets: HashMap::new(),
            day_tickets: HashMap::new(),
            append_day_page: HashSet::new(),
            next_ticket: 1,
        }
    }
}

impl DashboardState {
    pub fn refresh_today(&mut self, now: jiff::Timestamp) {
        self.today = now.to_zoned_datetime(self.zone.clone()).date();
        if self.follow_today {
            self.date = self.today;
        }
    }

    /// The rolling periods always open on the one that ends today.
    pub fn set_view(&mut self, view: DashboardView) {
        self.view = view;
        if view.rolling_days().is_some() {
            self.date = self.today;
            self.follow_today = true;
        }
    }

    pub fn select_date(&mut self, date: Date) {
        self.date = date;
        self.follow_today = false;
    }

    pub fn date_range(&self) -> Result<(Date, Vec<Date>, Vec<i64>), String> {
        let dates = self.dates()?;
        let first = dates[0];
        let boundaries = if self.view == DashboardView::Year {
            time::rolling_year_boundaries(self.date, &self.zone)
        } else {
            time::civil_day_boundaries(first, dates.len(), &self.zone)
        }
        .map_err(|err| err.to_string())?;
        Ok((first, dates, boundaries))
    }

    /// The days of the period, never empty.
    fn dates(&self) -> Result<Vec<Date>, String> {
        let days_back = |days: i64| {
            self.date
                .checked_add(Span::new().days(-days))
                .map_err(|err| err.to_string())
        };
        let first = match self.view {
            DashboardView::Year => {
                let prior_year = self.date.year() - 1;
                Date::new(prior_year, self.date.month(), self.date.day())
                    .or_else(|_| Date::new(prior_year, self.date.month(), self.date.day().min(28)))
                    .and_then(|date| date.tomorrow())
                    .map_err(|err| err.to_string())?
            }
            DashboardView::Month => self.date.first_of_month(),
            DashboardView::Week => {
                days_back(i64::from(self.date.weekday().to_monday_zero_offset()))?
            }
            DashboardView::Day => self.date,
            DashboardView::Last7 => days_back(6)?,
            DashboardView::Last30 => days_back(29)?,
        };
        let count = match self.view {
            DashboardView::Year => {
                first
                    .until(self.date)
                    .map_err(|err| err.to_string())?
                    .get_days() as usize
                    + 1
            }
            DashboardView::Month => self.date.days_in_month() as usize,
            DashboardView::Week | DashboardView::Last7 => 7,
            DashboardView::Last30 => 30,
            DashboardView::Day => 1,
        };
        (0..count)
            .map(|offset| {
                first
                    .checked_add(Span::new().days(offset as i64))
                    .map_err(|err| err.to_string())
            })
            .collect()
    }

    pub fn date_label(&self) -> String {
        match self.dates() {
            Ok(dates) if dates.len() > 1 => {
                format!("{} 至 {}", dates[0], dates[dates.len() - 1])
            }
            _ => self.date.to_string(),
        }
    }

    pub fn request_summary(&mut self, targets: &[(String, HostAvailability)]) -> Vec<UsageQuery> {
        let (_, _, boundaries) = match self.date_range() {
            Ok(range) => range,
            Err(err) => {
                self.host_status =
                    HashMap::from([(LOCAL_HOST.to_owned(), HostQueryState::Failed(err))]);
                return Vec::new();
            }
        };
        self.summaries.clear();
        self.day_pages.clear();
        self.summary_tickets.clear();
        self.day_tickets.clear();
        self.append_day_page.clear();
        self.host_status.clear();
        self.day_status.clear();
        let mut queries = Vec::new();
        for (host_id, availability) in targets {
            if !self.includes_host(host_id) {
                continue;
            }
            if let ProjectFilter::Project {
                host_id: project_host,
                ..
            } = &self.project_filter
                && project_host != host_id
            {
                continue;
            }
            if let ProjectFilter::UnknownHost(project_host) = &self.project_filter
                && project_host != host_id
            {
                continue;
            }
            if self.view == DashboardView::Day {
                let status = match availability {
                    HostAvailability::Ready => HostQueryState::Loading,
                    HostAvailability::Connecting => HostQueryState::Connecting,
                    HostAvailability::Offline => HostQueryState::Offline,
                    HostAvailability::Unsupported => HostQueryState::Unsupported,
                };
                self.day_status.insert(host_id.clone(), status);
            }
            match availability {
                HostAvailability::Ready => {
                    self.host_status
                        .insert(host_id.clone(), HostQueryState::Loading);
                    let ticket = self.ticket();
                    self.summary_tickets.insert(host_id.clone(), ticket);
                    queries.push(UsageQuery {
                        host_id: host_id.clone(),
                        ticket,
                        request: Request::UsageSummary {
                            request: UsageSummaryRequest {
                                boundaries_utc_ms: boundaries.clone(),
                                project_path: self.protocol_project_filter(),
                                provider: self.provider_filter,
                            },
                        },
                    });
                    if self.view == DashboardView::Day {
                        let ticket = self.ticket();
                        self.day_tickets.insert(host_id.clone(), ticket);
                        queries.push(UsageQuery {
                            host_id: host_id.clone(),
                            ticket,
                            request: Request::UsageDay {
                                request: tarmac_proto::UsageDayRequest {
                                    start_utc_ms: boundaries[0],
                                    end_utc_ms: *boundaries.last().unwrap_or(&boundaries[0]),
                                    project_path: self.protocol_project_filter(),
                                    provider: self.provider_filter,
                                    after: None,
                                },
                            },
                        });
                    }
                }
                HostAvailability::Connecting => {
                    self.host_status
                        .insert(host_id.clone(), HostQueryState::Connecting);
                }
                HostAvailability::Offline => {
                    self.host_status
                        .insert(host_id.clone(), HostQueryState::Offline);
                }
                HostAvailability::Unsupported => {
                    self.host_status
                        .insert(host_id.clone(), HostQueryState::Unsupported);
                }
            }
        }
        queries
    }

    pub fn load_more_day(&mut self, host_id: &str) -> Option<UsageQuery> {
        let page = self.day_pages.get(host_id)?;
        let after = page.next_after.clone()?;
        let (_, _, boundaries) = self.date_range().ok()?;
        let ticket = self.ticket();
        self.day_tickets.insert(host_id.to_owned(), ticket);
        self.append_day_page.insert(host_id.to_owned());
        Some(UsageQuery {
            host_id: host_id.to_owned(),
            ticket,
            request: Request::UsageDay {
                request: tarmac_proto::UsageDayRequest {
                    start_utc_ms: boundaries[0],
                    end_utc_ms: *boundaries.last()?,
                    project_path: self.protocol_project_filter(),
                    provider: self.provider_filter,
                    after: Some(after),
                },
            },
        })
    }

    pub fn on_summary_result(
        &mut self,
        host_id: String,
        ticket: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if self.summary_tickets.get(&host_id) != Some(&ticket) {
            return;
        }
        match result.and_then(|value| {
            serde_json::from_value::<UsageSummaryResult>(value).map_err(|err| err.to_string())
        }) {
            Ok(summary) => {
                let status = if summary.collection_state != UsageCollectionState::Ready {
                    HostQueryState::Ready
                } else if summary.totals.usage.total_tokens == 0
                    && summary.unknown_date.usage.total_tokens == 0
                {
                    HostQueryState::Empty
                } else {
                    HostQueryState::Ready
                };
                self.summaries.insert(host_id.clone(), summary);
                self.host_status.insert(host_id, status);
            }
            Err(err) => {
                self.host_status
                    .insert(host_id, HostQueryState::Failed(err));
            }
        }
    }

    pub fn request_projects(&mut self, targets: &[(String, HostAvailability)]) -> Vec<UsageQuery> {
        self.project_lists.clear();
        let mut queries = Vec::new();
        for (host_id, availability) in targets {
            if self.includes_host(host_id) && *availability == HostAvailability::Ready {
                self.project_lists
                    .insert(host_id.clone(), ProjectList::default());
                if let Some(query) = self.load_project_page(host_id) {
                    queries.push(query);
                }
            }
        }
        queries
    }

    pub fn load_project_page(&mut self, host_id: &str) -> Option<UsageQuery> {
        let list = self.project_lists.get(host_id)?;
        if list.ticket.is_some()
            || (!list.items.is_empty() && list.next_after.is_none() && list.error.is_none())
        {
            return None;
        }
        let after = list.next_after.clone();
        let ticket = self.ticket();
        let list = self.project_lists.get_mut(host_id)?;
        list.ticket = Some(ticket);
        list.error = None;
        Some(UsageQuery {
            host_id: host_id.to_owned(),
            ticket,
            request: Request::UsageProjects { after },
        })
    }

    pub fn on_usage_result(
        &mut self,
        host_id: String,
        ticket: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if let Some(list) = self.project_lists.get_mut(&host_id)
            && list.ticket == Some(ticket)
        {
            list.ticket = None;
            match result.and_then(|value| {
                serde_json::from_value::<UsageProjectPage>(value).map_err(|err| err.to_string())
            }) {
                Ok(page) => {
                    list.items.extend(page.items);
                    list.next_after = page.next_after;
                }
                Err(error) => list.error = Some(error),
            }
        } else if self.summary_tickets.get(&host_id) == Some(&ticket) {
            self.on_summary_result(host_id, ticket, result);
        } else {
            self.on_day_result(host_id, ticket, result);
        }
    }

    pub fn on_day_result(
        &mut self,
        host_id: String,
        ticket: u64,
        result: Result<serde_json::Value, String>,
    ) {
        if self.day_tickets.get(&host_id) != Some(&ticket) {
            return;
        }
        match result.and_then(|value| {
            serde_json::from_value::<UsageDayPage>(value).map_err(|err| err.to_string())
        }) {
            Ok(mut page) => {
                if self.append_day_page.remove(&host_id) {
                    let prior =
                        self.day_pages
                            .entry(host_id.clone())
                            .or_insert_with(|| UsageDayPage {
                                items: Vec::new(),
                                next_after: None,
                            });
                    prior.items.append(&mut page.items);
                    prior.next_after = page.next_after;
                } else {
                    self.day_pages.insert(host_id.clone(), page);
                }
                let status = self
                    .day_pages
                    .get(&host_id)
                    .map_or(HostQueryState::Empty, |page| {
                        if page.items.is_empty() && page.next_after.is_none() {
                            HostQueryState::Empty
                        } else {
                            HostQueryState::Ready
                        }
                    });
                self.day_status.insert(host_id, status);
            }
            Err(err) => {
                self.day_status.insert(host_id, HostQueryState::Failed(err));
            }
        }
    }

    pub fn visible_total(&self) -> UsageTotals {
        self.summaries
            .values()
            .fold(UsageTotals::default(), |mut total, summary| {
                add_totals(&mut total, summary.totals);
                total
            })
    }

    pub fn unknown_total(&self) -> UsageTotals {
        self.summaries
            .values()
            .fold(UsageTotals::default(), |mut total, summary| {
                add_totals(&mut total, summary.unknown_date);
                total
            })
    }

    pub fn partial_total(&self) -> UsageTotals {
        self.summaries
            .values()
            .fold(UsageTotals::default(), |mut total, summary| {
                add_amounts(&mut total.usage, summary.totals.partial);
                total
            })
    }

    pub fn observed_total(&self) -> UsageTotals {
        self.summaries
            .values()
            .fold(UsageTotals::default(), |mut total, summary| {
                add_amounts(&mut total.usage, summary.totals.observed_date);
                total.record_count = total
                    .record_count
                    .saturating_add(summary.totals.record_count);
                total
            })
    }

    pub fn day_totals(&self) -> Vec<UsageTotals> {
        let count = self.dates().map_or(0, |dates| dates.len());
        (0..count)
            .map(|index| {
                self.summaries
                    .values()
                    .fold(UsageTotals::default(), |mut total, summary| {
                        if let Some(day) = summary.days.get(index) {
                            add_totals(&mut total, *day);
                        }
                        total
                    })
            })
            .collect()
    }

    fn includes_host(&self, host_id: &str) -> bool {
        match &self.host_filter {
            HostFilter::All => true,
            HostFilter::Local => host_id == LOCAL_HOST,
            HostFilter::Remote(selected) => host_id == selected,
        }
    }

    fn protocol_project_filter(&self) -> UsageProjectFilter {
        match &self.project_filter {
            ProjectFilter::All => UsageProjectFilter::All,
            ProjectFilter::Unknown | ProjectFilter::UnknownHost(_) => UsageProjectFilter::Unknown,
            ProjectFilter::Project { path, .. } => UsageProjectFilter::Path(path.clone()),
        }
    }

    fn ticket(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1).max(1);
        ticket
    }

    /// Moves to the neighbouring period, stopping at the one that contains today.
    pub fn shift_period(&mut self, direction: i64) {
        let span = match self.view {
            DashboardView::Year => Span::new().years(direction),
            DashboardView::Month => Span::new().months(direction),
            DashboardView::Week => Span::new().weeks(direction),
            DashboardView::Day => Span::new().days(direction),
            DashboardView::Last7 => Span::new().days(direction * 7),
            DashboardView::Last30 => Span::new().days(direction * 30),
        };
        if let Ok(date) = self.date.checked_add(span) {
            self.date = date.min(self.today);
            self.follow_today = self.date == self.today;
        }
    }

    pub fn has_next_period(&self) -> bool {
        self.dates()
            .is_ok_and(|dates| dates[dates.len() - 1] < self.today)
    }

    fn loading(&self) -> bool {
        self.host_status
            .values()
            .any(|status| *status == HostQueryState::Loading)
    }

    /// Why there is nothing to draw, once every query has been answered.
    fn empty_reason(&self) -> Option<&'static str> {
        if self.loading() {
            None
        } else if self.summaries.is_empty() {
            Some("暂时没有可用的统计结果")
        } else if self.visible_total().usage.total_tokens == 0 {
            Some("当前筛选没有用量记录")
        } else {
            None
        }
    }

    /// Whether every host that answered is too old to report models and cost.
    fn models_unsupported(&self) -> bool {
        !self.summaries.is_empty()
            && self
                .summaries
                .values()
                .all(|summary| summary.by_model.is_none())
    }

    /// The chosen metric, or tokens where no host can report cost.
    fn shown_metric(&self) -> ChartMetric {
        if self.models_unsupported() {
            ChartMetric::Tokens
        } else {
            self.metric
        }
    }

    /// Hosts whose usage is missing from the cost and from the model ranking.
    fn hosts_without_models(&self) -> Vec<&str> {
        let mut hosts: Vec<_> = self
            .summaries
            .iter()
            .filter(|(_, summary)| {
                summary.by_model.is_none() && summary.totals.usage.total_tokens > 0
            })
            .map(|(host, _)| host.as_str())
            .collect();
        hosts.sort_unstable();
        hosts
    }

    fn uncounted(&self) -> Uncounted {
        let mut uncounted = Uncounted::default();
        for summary in self.summaries.values() {
            let total = summary.totals.usage.total_tokens;
            let Some(models) = &summary.by_model else {
                uncounted.unsupported = uncounted.unsupported.saturating_add(total);
                continue;
            };
            let unknown = models
                .iter()
                .filter(|item| item.model.is_none())
                .fold(0u64, |sum, item| {
                    sum.saturating_add(item.totals.usage.total_tokens)
                });
            let priced = summary.totals.cost.map_or(0, |cost| cost.priced_tokens);
            uncounted.unknown_model = uncounted.unknown_model.saturating_add(unknown);
            uncounted.unpriced = uncounted
                .unpriced
                .saturating_add(total.saturating_sub(priced).saturating_sub(unknown));
        }
        uncounted
    }

    /// Oldest and newest price check among the hosts that report cost.
    fn prices_as_of(&self) -> Option<(&str, &str)> {
        let dates = || {
            self.summaries
                .values()
                .filter_map(|summary| summary.prices_as_of.as_deref())
        };
        Some((dates().min()?, dates().max()?))
    }

    fn model_ranks(&self) -> Vec<(RankKey, UsageTotals)> {
        let mut models = BTreeMap::<String, UsageTotals>::new();
        let mut unknown = UsageTotals::default();
        let mut rest = UsageTotals::default();
        for summary in self.summaries.values() {
            for item in summary.by_model.iter().flatten() {
                let total = match &item.model {
                    Some(model) => models.entry(model.clone()).or_default(),
                    None => &mut unknown,
                };
                add_totals(total, item.totals);
            }
            add_totals(&mut rest, summary.other_models.unwrap_or_default());
        }
        let mut ranks = rank(
            models
                .into_iter()
                .map(|(model, totals)| (RankKey::Model(model), totals)),
            rest,
        );
        if unknown.usage.total_tokens > 0 {
            ranks.push((RankKey::UnknownModel, unknown));
        }
        ranks
    }

    fn project_ranks(&self) -> Vec<(RankKey, UsageTotals)> {
        let mut projects = BTreeMap::<(String, Option<String>), UsageTotals>::new();
        let mut rest = UsageTotals::default();
        for (host, summary) in &self.summaries {
            for item in &summary.by_project {
                let key = (host.clone(), item.project_path.clone());
                add_totals(projects.entry(key).or_default(), item.totals);
            }
            add_totals(&mut rest, summary.other_projects);
        }
        rank(
            projects
                .into_iter()
                .map(|((host, path), totals)| (RankKey::Project { host, path }, totals)),
            rest,
        )
    }

    fn agent_ranks(&self) -> Vec<(RankKey, UsageTotals)> {
        rank(
            PROVIDERS.into_iter().map(|provider| {
                let mut totals = UsageTotals::default();
                for item in self.summaries.values().flat_map(|item| &item.by_agent) {
                    if item.provider == provider {
                        add_totals(&mut totals, item.totals);
                    }
                }
                (RankKey::Agent(provider), totals)
            }),
            UsageTotals::default(),
        )
    }
}

const PROVIDERS: [Provider; 4] = [
    Provider::Claude,
    Provider::Codex,
    Provider::Kimi,
    Provider::Agy,
];

/// Rows of a ranking card before the remainder is summed up.
const RANK_ROWS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RankKey {
    Model(String),
    UnknownModel,
    Project { host: String, path: Option<String> },
    Agent(Provider),
    Other,
}

/// Tokens the cost leaves out, by reason.
#[derive(Debug, Default, PartialEq, Eq)]
struct Uncounted {
    unpriced: u64,
    unknown_model: u64,
    unsupported: u64,
}

/// Sorts by tokens, largest first, and sums everything past `RANK_ROWS` into `rest`.
fn rank(
    items: impl Iterator<Item = (RankKey, UsageTotals)>,
    mut rest: UsageTotals,
) -> Vec<(RankKey, UsageTotals)> {
    let mut items: Vec<_> = items
        .filter(|(_, totals)| totals.usage.total_tokens > 0)
        .collect();
    items.sort_by_key(|(_, totals)| std::cmp::Reverse(totals.usage.total_tokens));
    for (_, totals) in items.drain(RANK_ROWS.min(items.len())..) {
        add_totals(&mut rest, totals);
    }
    if rest.usage.total_tokens > 0 {
        items.push((RankKey::Other, rest));
    }
    items
}

fn add_amounts(target: &mut UsageAmounts, source: UsageAmounts) {
    target.input_tokens = target.input_tokens.saturating_add(source.input_tokens);
    target.output_tokens = target.output_tokens.saturating_add(source.output_tokens);
    target.cache_read_tokens = target
        .cache_read_tokens
        .saturating_add(source.cache_read_tokens);
    target.cache_write_tokens = target
        .cache_write_tokens
        .saturating_add(source.cache_write_tokens);
    target.total_tokens = target.total_tokens.saturating_add(source.total_tokens);
}

fn add_totals(target: &mut UsageTotals, source: UsageTotals) {
    add_amounts(&mut target.usage, source.usage);
    add_amounts(&mut target.observed_date, source.observed_date);
    add_amounts(&mut target.partial, source.partial);
    target.record_count = target.record_count.saturating_add(source.record_count);
    if let Some(cost) = source.cost {
        let sum = target.cost.get_or_insert_default();
        sum.micro_usd = sum.micro_usd.saturating_add(cost.micro_usd);
        sum.priced_tokens = sum.priced_tokens.saturating_add(cost.priced_tokens);
    }
}

/// New input, cache reads, cache writes and output, which add up to the total.
/// Input already includes cache reads and writes (section 16), as in the titlebar.
fn token_mix(usage: UsageAmounts) -> [u64; 4] {
    let cached = usage
        .cache_read_tokens
        .saturating_add(usage.cache_write_tokens);
    [
        usage.input_tokens.saturating_sub(cached),
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.output_tokens,
    ]
}

pub fn render(
    dashboard: &DashboardState,
    state: &AppState,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let viewport_width = window.viewport_size().width.as_f32();
    let narrow = viewport_width < NARROW_WIDTH;
    let page_padding = if narrow { 14.0 } else { 24.0 };
    let content_width = viewport_width - 2.0 * page_padding;

    div()
        .id("usage-dashboard")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .gap(px(14.0))
        .p(px(page_padding))
        .bg(palette.win_bg)
        .text_color(palette.text_primary)
        .child(render_header(dashboard, state, &palette, cx))
        .when_some(dashboard.open_filter, |el, menu| {
            el.child(render_filter_options(menu, dashboard, state, &palette, cx))
        })
        .children(render_status(dashboard, state, &palette))
        .child(render_cards(dashboard, narrow, &palette))
        .child(render_mix(dashboard, &palette))
        .child(render_chart(dashboard, state, content_width, &palette, cx))
        .child(render_rankings(dashboard, state, narrow, &palette))
        .child(render_notes(dashboard, state, &palette))
        .into_any_element()
}

fn render_header(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let title = div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div()
                .text_size(px(22.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("Agent Token 用量统计"),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(format!(
                    "{} · {}",
                    dashboard.date_label(),
                    zone_label(dashboard)
                )),
        );

    let mut views = segment_track(9.0, palette);
    for view in DashboardView::ALL {
        views = views.child(
            segment(
                format!("usage-view-{}", view.label()),
                view.label(),
                dashboard.view == view,
                true,
                palette,
            )
            .h(px(26.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .text_size(px(12.0))
            .focusable()
            .on_click(
                cx.listener(move |this, _, window, cx| this.dashboard_set_view(view, window, cx)),
            ),
        );
    }

    let mut period = div().flex().flex_row().gap(px(2.0));
    for (id, glyph, tip, direction, enabled) in [
        ("usage-period-prev", "‹", "上一周期", -1, true),
        (
            "usage-period-next",
            "›",
            "下一周期",
            1,
            dashboard.has_next_period(),
        ),
    ] {
        let hover_bg = palette.fill_hover;
        period = period.child(
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .w(px(26.0))
                .h(px(28.0))
                .rounded(px(7.0))
                .text_size(px(15.0))
                .text_color(if enabled {
                    palette.text_secondary
                } else {
                    palette.text_quaternary
                })
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .focusable()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dashboard_shift_period(direction, window, cx)
                        }))
                })
                .tooltip(text_tooltip(
                    if enabled {
                        tip
                    } else {
                        "当前周期已包含今天"
                    },
                    palette,
                ))
                .child(glyph),
        );
    }

    let mut controls = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(views)
        .child(period);
    for (id, label, picked, menu) in [
        (
            "usage-filter-host",
            format!("主机：{}", selected_host_label(dashboard, state)),
            dashboard.host_filter != HostFilter::All,
            FilterMenu::Host,
        ),
        (
            "usage-filter-project",
            format!("项目：{}", selected_project_label(dashboard, state)),
            dashboard.project_filter != ProjectFilter::All,
            FilterMenu::Project,
        ),
        (
            "usage-filter-agent",
            format!(
                "Agent：{}",
                dashboard.provider_filter.map_or("全部", provider_label)
            ),
            dashboard.provider_filter.is_some(),
            FilterMenu::Agent,
        ),
    ] {
        controls = controls.child(
            control_button(
                id,
                label,
                palette,
                cx.listener(move |this, _, _, cx| this.dashboard_toggle_filter(menu, cx)),
            )
            .max_w(px(260.0))
            .when(picked, |el| {
                el.bg(palette.sys_blue_soft).text_color(palette.sys_blue)
            })
            .when(picked || dashboard.open_filter == Some(menu), |el| {
                el.border_color(with_alpha(palette.sys_blue, 0.45))
            }),
        );
    }
    controls = controls.child(control_button(
        "usage-refresh",
        if dashboard.loading() {
            "载入中…"
        } else {
            "刷新"
        },
        palette,
        cx.listener(|this, _, _, cx| this.dashboard_refresh(cx)),
    ));

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(title)
        .child(controls)
        .into_any_element()
}

fn segment_track(radius: f32, palette: &ThemePalette) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .p(px(2.0))
        .rounded(px(radius))
        .bg(palette.pill_bg)
        .border_1()
        .border_color(palette.hairline)
}

fn segment(
    id: impl Into<gpui::SharedString>,
    label: &'static str,
    active: bool,
    enabled: bool,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let hover_fg = palette.text_primary;
    div()
        .id(id.into())
        .flex()
        .items_center()
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(match (enabled, active) {
            (false, _) => palette.text_quaternary,
            (true, true) => palette.text_primary,
            (true, false) => palette.text_secondary,
        })
        .border_1()
        .border_color(gpui::transparent_black())
        .when(active, |el| {
            el.bg(palette.surface_1)
                .border_color(palette.hairline_strong)
        })
        .when(enabled, |el| {
            el.cursor_pointer().hover(move |s| s.text_color(hover_fg))
        })
        .when(!enabled, |el| el.cursor_not_allowed())
        .child(label)
}

/// The four headline figures.
fn render_cards(dashboard: &DashboardState, narrow: bool, palette: &ThemePalette) -> AnyElement {
    let totals = dashboard.visible_total();
    let total = totals.usage.total_tokens;
    let ready = !dashboard.summaries.is_empty();
    let dates = dashboard.dates().unwrap_or_default();
    let mut elapsed = dashboard.day_totals();
    elapsed.truncate(
        dates
            .iter()
            .filter(|date| **date <= dashboard.today)
            .count(),
    );
    let bar = |share: f64, color: gpui::Hsla| {
        Some(capsule_bar(
            None,
            6.0,
            share * 100.0,
            color,
            palette.ring_track,
        ))
    };
    let none = || "—".to_owned();

    let queried = dashboard.host_status.len();
    let answered = dashboard.summaries.len();
    let tokens = card(
        "tokens",
        "总 Token",
        if ready { format_tokens(total) } else { none() },
        None,
        (elapsed.len() > 1 && total > 0).then(|| render_trend(&elapsed, palette)),
        if answered == queried {
            format!("{answered} 台主机已就绪")
        } else {
            format!("{answered} / {queried} 台主机已就绪")
        },
        palette,
    );

    let priced = totals.cost.map_or(0, |cost| cost.priced_tokens);
    let (value, visual, note) = if !ready {
        (none(), None, "非订阅账单".to_owned())
    } else if dashboard.models_unsupported() {
        (none(), None, "所选主机的版本不支持按模型统计".to_owned())
    } else if total == 0 {
        (format_cost(0), None, "非订阅账单".to_owned())
    } else {
        (
            cost_label(&totals).unwrap_or_else(none),
            bar(priced as f64 / total as f64, palette.sys_indigo),
            format!("覆盖 {} Token · 非订阅账单", format_share(priced, total)),
        )
    };
    let cost = card("cost", "API 等值", value, None, visual, note, palette);

    let records = grouped(totals.record_count);
    let activity = if dashboard.view == DashboardView::Day {
        card(
            "activity",
            "记录数",
            if ready { records } else { none() },
            None,
            None,
            "当日参与统计的用量记录".to_owned(),
            palette,
        )
    } else {
        let active = elapsed
            .iter()
            .filter(|day| day.usage.total_tokens > 0)
            .count();
        card(
            "activity",
            "活跃天数",
            if ready { active.to_string() } else { none() },
            ready.then(|| format!("/ {}", elapsed.len())),
            ready
                .then(|| {
                    bar(
                        active as f64 / elapsed.len().max(1) as f64,
                        palette.sys_green,
                    )
                })
                .flatten(),
            if ready {
                format!(
                    "{records} 条记录 · 活跃日均 {}",
                    format_tokens(total.checked_div(active as u64).unwrap_or(0))
                )
            } else {
                "有用量的天数 / 已过去的天数".to_owned()
            },
            palette,
        )
    };

    let hit = (totals.usage.input_tokens > 0)
        .then(|| totals.usage.cache_read_tokens as f64 / totals.usage.input_tokens as f64);
    let cache = card(
        "cache",
        "缓存命中率",
        hit.map_or_else(none, |hit| format!("{:.1}", hit * 100.0)),
        hit.map(|_| "%".to_owned()),
        hit.and_then(|hit| bar(hit, palette.sys_mint)),
        "缓存读取 / 总输入".to_owned(),
        palette,
    );

    let row = |cards: [AnyElement; 2]| {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .gap(px(14.0))
            .children(cards)
    };
    div()
        .flex()
        .flex_shrink_0()
        .gap(px(14.0))
        .map(|el| if narrow { el.flex_col() } else { el.flex_row() })
        .child(row([tokens, cost]))
        .child(row([activity, cache]))
        .into_any_element()
}

fn card(
    id: &'static str,
    label: &'static str,
    value: String,
    unit: Option<String>,
    visual: Option<AnyElement>,
    note: String,
    palette: &ThemePalette,
) -> AnyElement {
    inset_group(palette)
        .flex_1()
        .min_w_0()
        .px(px(16.0))
        .py(px(14.0))
        .child(card_title(label, palette))
        .child(
            div()
                .flex()
                .flex_row()
                .items_baseline()
                .gap(px(5.0))
                .mt(px(5.0))
                .text_size(px(28.0))
                .line_height(px(34.0))
                .font_weight(gpui::FontWeight::BOLD)
                .whitespace_nowrap()
                .child(value)
                .when_some(unit, |el, unit| {
                    el.child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.text_tertiary)
                            .child(unit),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(px(22.0))
                .mt(px(7.0))
                .children(visual),
        )
        .child(
            div()
                .id(format!("usage-card-{id}"))
                .mt(px(7.0))
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .truncate()
                .tooltip(text_tooltip(note.clone(), palette))
                .child(note),
        )
        .into_any_element()
}

fn card_title(label: impl Into<gpui::SharedString>, palette: &ThemePalette) -> gpui::Div {
    div()
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(palette.text_secondary)
        .child(label.into())
}

/// Tokens over time. Long periods are summed into equal spans that end on the last day, so a
/// span that would be cut short at the start is left out.
fn trend(days: &[UsageTotals]) -> Vec<u64> {
    let span = days.len().div_ceil(TREND_BARS).max(1);
    let mut bars: Vec<_> = days
        .rchunks_exact(span)
        .map(|days| {
            days.iter()
                .fold(0u64, |sum, day| sum.saturating_add(day.usage.total_tokens))
        })
        .collect();
    bars.reverse();
    bars
}

fn render_trend(days: &[UsageTotals], palette: &ThemePalette) -> AnyElement {
    let bars = trend(days);
    let max = bars.iter().copied().max().unwrap_or(0).max(1);
    div()
        .flex()
        .flex_row()
        .items_end()
        .w_full()
        .h_full()
        .gap(px(2.0))
        .children(bars.into_iter().map(|value| {
            div()
                .flex_1()
                .max_w(px(14.0))
                .h(px((22.0 * value as f32 / max as f32).max(1.5)))
                .rounded_t(px(2.0))
                .bg(with_alpha(palette.sys_blue, 0.75))
        }))
        .into_any_element()
}

fn render_mix(dashboard: &DashboardState, palette: &ThemePalette) -> AnyElement {
    let usage = dashboard.visible_total().usage;
    let colors = [
        palette.sys_blue,
        palette.sys_mint,
        palette.sys_purple,
        palette.sys_orange,
    ];
    let mix = token_mix(usage);
    let ready = !dashboard.summaries.is_empty();
    let amount = |tokens: u64| {
        if ready {
            format_tokens(tokens)
        } else {
            "—".to_owned()
        }
    };
    let mut legend = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_x(px(22.0))
        .gap_y(px(6.0))
        .text_size(px(11.5))
        .text_color(palette.text_secondary);
    for ((label, value), color) in ["新输入", "缓存读取", "缓存写入", "输出"]
        .into_iter()
        .zip(mix)
        .zip(colors)
    {
        legend = legend.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(div().w(px(8.0)).h(px(8.0)).rounded(px(2.5)).bg(color))
                .child(label)
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(amount(value)),
                )
                .when(ready, |el| {
                    el.child(format_share(value, usage.total_tokens))
                }),
        );
    }
    inset_group(palette)
        .px(px(18.0))
        .py(px(16.0))
        .gap(px(11.0))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .child(card_title("Token 构成", palette))
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(11.5))
                        .text_color(palette.text_tertiary)
                        .child(amount(usage.total_tokens)),
                ),
        )
        .child(segmented_bar(
            None,
            10.0,
            &[
                (mix[0], colors[0]),
                (mix[1], colors[1]),
                (mix[2], colors[2]),
                (mix[3], colors[3]),
            ],
            palette.ring_track,
        ))
        .child(legend)
        .into_any_element()
}

fn render_filter_options(
    menu: FilterMenu,
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut row = div().flex().flex_row().flex_wrap().gap(px(5.0));
    match menu {
        FilterMenu::Host => {
            row = row.child(filter_option(
                "usage-host-all",
                "全部主机",
                palette,
                cx.listener(|this, _, window, cx| {
                    this.dashboard_set_host(HostFilter::All, window, cx)
                }),
            ));
            row = row.child(filter_option(
                "usage-host-local",
                "本机",
                palette,
                cx.listener(|this, _, window, cx| {
                    this.dashboard_set_host(HostFilter::Local, window, cx)
                }),
            ));
            for (index, host) in state.hosts.iter().enumerate() {
                let host_id = host.config.id.clone();
                let label = format!(
                    "{}{}",
                    host.config.name,
                    if host.state == crate::remote::hosts::HostState::Connected {
                        ""
                    } else {
                        "（离线）"
                    }
                );
                let selection = HostFilter::Remote(host_id);
                row = row.child(filter_option(
                    format!("usage-host-remote-{index}"),
                    label,
                    palette,
                    cx.listener(move |this, _, window, cx| {
                        this.dashboard_set_host(selection.clone(), window, cx)
                    }),
                ));
            }
        }
        FilterMenu::Project => {
            row = row.child(filter_option(
                "usage-project-all",
                "全部项目",
                palette,
                cx.listener(|this, _, window, cx| {
                    this.dashboard_set_project(ProjectFilter::All, window, cx)
                }),
            ));
            row = row.child(filter_option(
                "usage-project-unknown",
                "未知项目",
                palette,
                cx.listener(|this, _, window, cx| {
                    this.dashboard_set_project(ProjectFilter::Unknown, window, cx)
                }),
            ));
            for (host, list) in &dashboard.project_lists {
                let name = host_label(state, host);
                if dashboard.summaries.get(host).is_some_and(|summary| {
                    summary
                        .by_project
                        .iter()
                        .any(|item| item.project_path.is_none())
                }) {
                    let filter = ProjectFilter::UnknownHost(host.clone());
                    row = row.child(filter_option(
                        format!("usage-project-unknown-{host}"),
                        format!("{name} · 未知项目"),
                        palette,
                        cx.listener(move |this, _, window, cx| {
                            this.dashboard_set_project(filter.clone(), window, cx)
                        }),
                    ));
                }
                for (index, path) in list.items.iter().enumerate() {
                    let filter = ProjectFilter::Project {
                        host_id: host.clone(),
                        path: path.clone(),
                    };
                    row = row.child(filter_option(
                        format!("usage-project-option-{host}-{index}"),
                        format!("{name} · {path}"),
                        palette,
                        cx.listener(move |this, _, window, cx| {
                            this.dashboard_set_project(filter.clone(), window, cx)
                        }),
                    ));
                }
                if list.next_after.is_some() || list.error.is_some() || list.ticket.is_some() {
                    let label = if list.ticket.is_some() {
                        "正在加载项目…"
                    } else if list.error.is_some() {
                        "项目读取失败，重试"
                    } else {
                        "加载更多项目"
                    };
                    let host_id = host.clone();
                    row = row.child(filter_option(
                        format!("usage-project-more-{host}"),
                        format!("{name} · {label}"),
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.dashboard_load_more_projects(&host_id, cx)
                        }),
                    ));
                }
            }
            if dashboard
                .project_lists
                .values()
                .all(|list| list.items.is_empty() && list.ticket.is_none() && list.error.is_none())
            {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_tertiary)
                        .child("当前没有可选的项目"),
                );
            }
        }
        FilterMenu::Agent => {
            row = row.child(filter_option(
                "usage-agent-all",
                "全部 Agent",
                palette,
                cx.listener(|this, _, window, cx| this.dashboard_set_provider(None, window, cx)),
            ));
            for provider in PROVIDERS {
                let provider_filter = Some(provider);
                row = row.child(filter_option(
                    format!("usage-agent-{}", provider_label(provider)),
                    provider_label(provider),
                    palette,
                    cx.listener(move |this, _, window, cx| {
                        this.dashboard_set_provider(provider_filter, window, cx)
                    }),
                ));
            }
        }
    }
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(5.0))
        .p(px(8.0))
        .rounded(px(10.0))
        .bg(palette.popover_bg)
        .border_1()
        .border_color(palette.popover_border)
        .child(row)
        .into_any_element()
}

/// Hosts that need attention; the ones that simply answered are counted in the first card.
fn render_status(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
) -> Option<AnyElement> {
    let warning = (palette.sys_orange, palette.sys_orange_soft);
    let info = (palette.text_secondary, palette.pill_bg);
    let mut pills = Vec::new();
    for (host_id, status) in &dashboard.host_status {
        let day = dashboard.day_status.get(host_id);
        let (label, (fg, bg)) = match (status, day) {
            (HostQueryState::Loading, _) => continue,
            (
                HostQueryState::Ready | HostQueryState::Empty,
                Some(HostQueryState::Failed(error)),
            ) => (format!("日明细查询失败：{}", query_error(error)), warning),
            (HostQueryState::Ready | HostQueryState::Empty, _) => {
                match dashboard.summaries.get(host_id).map(|s| s.collection_state) {
                    Some(UsageCollectionState::Backfilling) => ("历史回填中".to_owned(), info),
                    Some(UsageCollectionState::Degraded) => ("采集有缺口".to_owned(), warning),
                    Some(UsageCollectionState::Ready) | None => continue,
                }
            }
            (HostQueryState::Connecting, _) => ("连接中，暂缺数据".to_owned(), info),
            (HostQueryState::Offline, _) => ("离线，统计不完整".to_owned(), warning),
            (HostQueryState::Unsupported, _) => ("主机版本不支持统计".to_owned(), warning),
            (HostQueryState::Failed(error), _) => {
                (format!("查询失败：{}", query_error(error)), warning)
            }
        };
        pills.push((format!("{}：{label}", host_label(state, host_id)), fg, bg));
    }
    pills.sort_by(|a, b| a.0.cmp(&b.0));
    (!pills.is_empty()).then(|| {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_shrink_0()
            .gap(px(6.0))
            .children(
                pills
                    .into_iter()
                    .map(|(text, fg, bg)| pill_badge(text, fg, bg)),
            )
            .into_any_element()
    })
}

/// The daemon answers with this code until its database is open, which takes longest on the
/// first start after an upgrade.
fn query_error(error: &str) -> &str {
    if error == tarmac_proto::USAGE_STORE_UNAVAILABLE {
        "用量库尚未就绪或无法读取，请稍后刷新"
    } else {
        error
    }
}

/// The days of the period as one metric.
struct Chart {
    dates: Vec<Date>,
    days: Vec<UsageTotals>,
    metric: ChartMetric,
    today: Date,
    max: u64,
}

impl Chart {
    fn new(dashboard: &DashboardState) -> Self {
        let metric = dashboard.shown_metric();
        let days = dashboard.day_totals();
        Self {
            dates: dashboard.dates().unwrap_or_default(),
            max: days
                .iter()
                .map(|day| day_value(day, metric))
                .max()
                .unwrap_or(0),
            days,
            metric,
            today: dashboard.today,
        }
    }

    fn day(&self, index: usize) -> UsageTotals {
        self.days.get(index).copied().unwrap_or_default()
    }

    fn future(&self, index: usize) -> bool {
        self.dates[index] > self.today
    }

    /// 0 for a day without a value, then 1 to 4.
    fn heat(&self, index: usize) -> usize {
        let value = day_value(&self.day(index), self.metric);
        if value == 0 || self.max == 0 {
            return 0;
        }
        match value as f64 / self.max as f64 {
            ratio if ratio < 0.2 => 1,
            ratio if ratio < 0.45 => 2,
            ratio if ratio < 0.75 => 3,
            _ => 4,
        }
    }

    fn label(&self, index: usize) -> String {
        let day = self.day(index);
        if self.future(index) || day.usage.total_tokens == 0 {
            return "–".to_owned();
        }
        match self.metric {
            ChartMetric::Tokens => format_tokens(day.usage.total_tokens),
            ChartMetric::Cost => cost_label(&day).unwrap_or_else(|| UNCOUNTED.to_owned()),
        }
    }

    fn tooltip(&self, index: usize) -> String {
        let day = self.day(index);
        let total = day.usage.total_tokens;
        let value = if self.future(index) {
            "未到".to_owned()
        } else if total == 0 {
            "没有用量".to_owned()
        } else {
            match self.metric {
                ChartMetric::Tokens => format!("{} Token", grouped(total)),
                ChartMetric::Cost => cost_with_coverage(&day),
            }
        };
        format!("{} · {value}", self.dates[index])
    }
}

const UNCOUNTED: &str = "未计入";

fn day_value(day: &UsageTotals, metric: ChartMetric) -> u64 {
    match metric {
        ChartMetric::Tokens => day.usage.total_tokens,
        ChartMetric::Cost => day.cost.map_or(0, |cost| cost.micro_usd),
    }
}

fn render_chart(
    dashboard: &DashboardState,
    state: &AppState,
    width: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let chart = Chart::new(dashboard);
    let is_day = dashboard.view == DashboardView::Day;
    let totals = dashboard.visible_total();
    let nothing_priced = !is_day
        && chart.metric == ChartMetric::Cost
        && totals.usage.total_tokens > 0
        && cost_label(&totals).is_none();
    let empty = dashboard
        .empty_reason()
        .or(nothing_priced.then_some("这些用量都没有计入金额，可切换到 Token 查看"));
    let period = match dashboard.view {
        DashboardView::Year => "近一年每日",
        DashboardView::Month => "当月每日",
        DashboardView::Week => "当周每日",
        DashboardView::Day => "当日明细",
        DashboardView::Last7 => "近 7 天每日",
        DashboardView::Last30 => "近 30 天每日",
    };
    let title = match (is_day, chart.metric) {
        (true, _) => period.to_owned(),
        (false, ChartMetric::Tokens) => format!("{period} Token"),
        (false, ChartMetric::Cost) => format!("{period} API 等值"),
    };
    let mut metrics = segment_track(7.0, palette);
    for (metric, label) in [(ChartMetric::Tokens, "Token"), (ChartMetric::Cost, "金额")] {
        let enabled = metric == ChartMetric::Tokens || !dashboard.models_unsupported();
        metrics = metrics.child(
            segment(
                format!("usage-metric-{label}"),
                label,
                chart.metric == metric,
                enabled,
                palette,
            )
            .h(px(20.0))
            .px(px(10.0))
            .rounded(px(5.0))
            .text_size(px(11.0))
            .when(enabled, |el| {
                el.focusable().on_click(
                    cx.listener(move |this, _, _, cx| this.dashboard_set_metric(metric, cx)),
                )
            })
            .when(!enabled, |el| {
                el.tooltip(text_tooltip("所选主机的版本不支持按模型统计", palette))
            }),
        );
    }
    let has_scale = matches!(dashboard.view, DashboardView::Year | DashboardView::Month);
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .min_h(px(26.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(card_title(title, palette))
                .when(!is_day, |el| el.child(metrics)),
        )
        .when(has_scale && empty.is_none(), |el| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(palette.text_tertiary)
                    .child("少")
                    .children(
                        palette
                            .heat
                            .map(|level| div().w(px(10.0)).h(px(10.0)).rounded(px(2.5)).bg(level)),
                    )
                    .child("多"),
            )
        });
    let body = match (empty, dashboard.view) {
        (Some(reason), _) => empty_note(reason, palette),
        (None, DashboardView::Year) => render_heatmap(&chart, width, palette, cx),
        (None, DashboardView::Month) => render_month(&chart, palette, cx),
        (None, DashboardView::Day) => render_day_details(dashboard, state, palette, cx),
        (None, DashboardView::Week | DashboardView::Last7 | DashboardView::Last30) => {
            render_bars(&chart, palette, cx)
        }
    };
    inset_group(palette)
        .p(px(HEAT_CARD_INSET - 1.0))
        .gap(px(12.0))
        .child(header)
        .child(body)
        .into_any_element()
}

fn empty_note(text: &'static str, palette: &ThemePalette) -> AnyElement {
    div()
        .flex()
        .justify_center()
        .py(px(18.0))
        .text_size(px(11.5))
        .text_color(palette.text_tertiary)
        .child(text)
        .into_any_element()
}

/// Cell size and gap that spread `columns` week columns across a dashboard
/// content area `width` px wide, never smaller than `CELL`.
fn heatmap_cell_size(width: f32, columns: usize) -> (f32, f32) {
    let available = width - 2.0 * HEAT_CARD_INSET - HEAT_LABEL_WIDTH - HEAT_LABEL_GAP;
    let columns = columns.max(1) as f32;
    let gap = (available / columns * 0.18).round().clamp(2.0, 6.0);
    let cell = ((available + gap) / columns - gap).floor().max(CELL);
    (cell, gap)
}

fn render_heatmap(
    chart: &Chart,
    width: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let offset = weekday_offset(&chart.dates);
    let count = (offset + chart.dates.len()).div_ceil(7);
    let (cell, gap) = heatmap_cell_size(width, count);
    let day_at = |column: usize, row: usize| {
        (column * 7 + row)
            .checked_sub(offset)
            .filter(|index| *index < chart.dates.len())
    };
    let months = div()
        .flex()
        .flex_row()
        .gap(px(HEAT_LABEL_GAP))
        .text_size(px(9.0))
        .text_color(palette.text_tertiary)
        .child(div().w(px(HEAT_LABEL_WIDTH)).flex_shrink_0())
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(gap))
                .children((0..count).map(|column| {
                    let month = (0..7)
                        .filter_map(|row| day_at(column, row))
                        .map(|index| chart.dates[index])
                        .find(|date| date.day() == 1)
                        .map_or_else(String::new, |date| format!("{}月", date.month()));
                    div()
                        .w(px(cell))
                        .flex_shrink_0()
                        .child(div().w(px(26.0)).child(month))
                })),
        );
    let mut columns = div().flex().flex_row().gap(px(gap));
    for column in 0..count {
        let mut cells = div().flex().flex_col().flex_shrink_0().gap(px(gap));
        for row in 0..7 {
            let base = div().w(px(cell)).h(px(cell));
            cells = cells.child(match day_at(column, row) {
                Some(index) => {
                    let date = chart.dates[index];
                    base.id(format!("usage-day-{date}"))
                        .rounded(px(2.5))
                        .cursor_pointer()
                        .bg(palette.heat[chart.heat(index)])
                        .when(date == chart.today, |el| {
                            el.border_1().border_color(palette.sys_blue)
                        })
                        .focusable()
                        .tooltip(text_tooltip(chart.tooltip(index), palette))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dashboard_select_date(date, window, cx)
                        }))
                        .into_any_element()
                }
                None => base.into_any_element(),
            });
        }
        columns = columns.child(cells);
    }
    let row_labels = div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(gap))
        .w(px(HEAT_LABEL_WIDTH))
        .text_size(px(9.0))
        .text_color(palette.text_tertiary)
        .children(
            ["周一", "", "周三", "", "周五", "", "周日"]
                .map(|label| div().h(px(cell)).flex().items_center().child(label)),
        );
    div()
        .w_full()
        .min_w_0()
        .overflow_x_scrollbar()
        .child(
            div().flex().flex_col().gap(px(6.0)).child(months).child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(HEAT_LABEL_GAP))
                    .child(row_labels)
                    .child(columns),
            ),
        )
        .into_any_element()
}

/// Empty cells before the first day in a grid whose weeks start on Monday.
fn weekday_offset(dates: &[Date]) -> usize {
    dates.first().map_or(0, |first| {
        usize::from(first.weekday().to_monday_zero_offset() as u8)
    })
}

fn render_month(
    chart: &Chart,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut grid = div()
        .grid()
        .grid_cols(7)
        .gap(px(6.0))
        .children(
            ["周一", "周二", "周三", "周四", "周五", "周六", "周日"].map(|day| {
                div()
                    .pl(px(4.0))
                    .text_size(px(10.5))
                    .text_color(palette.text_tertiary)
                    .child(day)
            }),
        )
        .children((0..weekday_offset(&chart.dates)).map(|_| div()));
    for (index, date) in chart.dates.iter().copied().enumerate() {
        let (future, level) = (chart.future(index), chart.heat(index));
        let ink = |plain: gpui::Hsla| {
            if level > 2 {
                theme::color(HEAT_INK)
            } else {
                plain
            }
        };
        grid = grid.child(
            div()
                .id(format!("usage-month-day-{date}"))
                .flex()
                .flex_col()
                .justify_between()
                .h(px(46.0))
                .px(px(7.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(palette.heat[level])
                .text_size(px(10.5))
                .text_color(ink(palette.text_secondary))
                .border_1()
                .border_color(if date == chart.today {
                    palette.sys_blue
                } else {
                    gpui::transparent_black()
                })
                .child(date.day().to_string())
                .when(future, |el| el.opacity(0.4))
                .when(!future, |el| {
                    el.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(ink(palette.text_primary))
                            .truncate()
                            .child(chart.label(index)),
                    )
                    .cursor_pointer()
                    .focusable()
                    .tooltip(text_tooltip(chart.tooltip(index), palette))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dashboard_select_date(date, window, cx)
                    }))
                }),
        );
    }
    grid.into_any_element()
}

/// One column per day, with the height proportional to the value.
fn render_bars(
    chart: &Chart,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let count = chart.dates.len();
    let dense = count > 7;
    let inset = if dense { 1.0 } else { 3.0 };
    let mut row = div()
        .flex()
        .flex_row()
        .items_end()
        .pt(px(6.0))
        .gap(px(if dense { 4.0 } else { 12.0 }));
    for (index, date) in chart.dates.iter().copied().enumerate() {
        let future = chart.future(index);
        let value = day_value(&chart.day(index), chart.metric);
        let ratio = value as f32 / chart.max.max(1) as f32;
        let (top, bottom) = if date == chart.today {
            (0x5ef083, 0x30d158)
        } else {
            (0x32d7c8, 0x0a84ff)
        };
        let label = if !dense {
            format!("{} {}", weekday_label(date), date.day())
        } else if (count - 1 - index).is_multiple_of(5) {
            format!("{}/{}", date.month(), date.day())
        } else {
            String::new()
        };
        row = row.child(
            div()
                .id(format!("usage-bar-{date}"))
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(px(7.0))
                .when(!dense, |el| {
                    el.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .text_color(palette.text_secondary)
                            .whitespace_nowrap()
                            .child(chart.label(index)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .w_full()
                        .max_w(px(44.0))
                        .h(px(BAR_HEIGHT + 2.0 * inset))
                        .p(px(inset))
                        .rounded(px(if dense { 5.0 } else { 10.0 }))
                        .bg(palette.fill_hover)
                        .when(value > 0, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .h(px((BAR_HEIGHT * ratio).max(2.0)))
                                    .rounded(px(if dense { 4.0 } else { 7.0 }))
                                    .bg(gpui::linear_gradient(
                                        180.0,
                                        gpui::linear_color_stop(theme::color(top), 0.0),
                                        gpui::linear_color_stop(theme::color(bottom), 1.0),
                                    )),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .justify_center()
                        .w_full()
                        .h(px(16.0))
                        .text_size(px(11.0))
                        .text_color(palette.text_tertiary)
                        .whitespace_nowrap()
                        .child(label),
                )
                .tooltip(text_tooltip(chart.tooltip(index), palette))
                .when(future, |el| el.opacity(0.4))
                .when(!future, |el| {
                    el.cursor_pointer().focusable().on_click(cx.listener(
                        move |this, _, window, cx| this.dashboard_select_date(date, window, cx),
                    ))
                }),
        );
    }
    row.into_any_element()
}

struct RankRow {
    label: String,
    tooltip: String,
    totals: UsageTotals,
    /// Shown before the tokens; only models have one.
    cost: Option<String>,
    bar_color: gpui::Hsla,
    brand: Option<(Brand, u32)>,
}

fn provider_brand(provider: Provider) -> Brand {
    match provider {
        Provider::Claude => Brand::Claude,
        Provider::Codex => Brand::Codex,
        Provider::Kimi => Brand::Kimi,
        Provider::Agy => Brand::Agy,
    }
}

fn provider_brand_hex(provider: Provider, palette: &ThemePalette) -> u32 {
    match provider {
        Provider::Claude => theme::CLAUDE,
        Provider::Codex => {
            if palette.mode.is_dark() {
                theme::CODEX
            } else {
                0x4b5563
            }
        }
        Provider::Kimi => theme::KIMI,
        Provider::Agy => theme::AGY,
    }
}

fn provider_bar_color(provider: Provider, palette: &ThemePalette) -> gpui::Hsla {
    match provider {
        Provider::Claude => palette.brand_claude,
        Provider::Codex => palette.sys_blue,
        Provider::Kimi => palette.brand_kimi,
        Provider::Agy => palette.brand_agy,
    }
}

fn render_rankings(
    dashboard: &DashboardState,
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) -> AnyElement {
    let projects = dashboard.project_ranks();
    let shared_names = shared_names(projects.iter().filter_map(|(key, _)| match key {
        RankKey::Project { host, path } => Some((host.as_str(), path.as_deref()?)),
        _ => None,
    }));
    let project_colors = [
        palette.sys_blue,
        palette.sys_mint,
        palette.sys_indigo,
        palette.sys_purple,
    ];
    let row = |index: usize, (key, totals): (RankKey, UsageTotals)| {
        let plain = |label: String, tooltip: String, bar_color| RankRow {
            label,
            tooltip,
            totals,
            cost: None,
            bar_color,
            brand: None,
        };
        match key {
            RankKey::Model(model) => RankRow {
                cost: Some(cost_label(&totals).unwrap_or_else(|| "未定价".to_owned())),
                tooltip: format!("{model} · {}", cost_with_coverage(&totals)),
                ..plain(model, String::new(), palette.sys_indigo)
            },
            RankKey::UnknownModel => RankRow {
                cost: Some("—".to_owned()),
                ..plain(
                    "模型未知".to_owned(),
                    "日志没有写明这部分用量的模型，不计入金额".to_owned(),
                    palette.text_tertiary,
                )
            },
            RankKey::Project { host, path } => plain(
                project_label(state, &host, path.as_deref(), &shared_names),
                format!(
                    "{} · {}",
                    host_label(state, &host),
                    path.as_deref().unwrap_or("未知项目")
                ),
                project_colors[index % project_colors.len()],
            ),
            RankKey::Agent(provider) => RankRow {
                brand: Some((
                    provider_brand(provider),
                    provider_brand_hex(provider, palette),
                )),
                ..plain(
                    provider_label(provider).to_owned(),
                    provider_label(provider).to_owned(),
                    provider_bar_color(provider, palette),
                )
            },
            RankKey::Other => plain(
                "其他".to_owned(),
                format!("前 {RANK_ROWS} 项以外的合计"),
                palette.text_tertiary,
            ),
        }
    };
    let rows = |ranks: Vec<(RankKey, UsageTotals)>| -> Vec<_> {
        ranks
            .into_iter()
            .enumerate()
            .map(|(index, item)| row(index, item))
            .collect()
    };

    let empty = dashboard.empty_reason().unwrap_or("正在读取用量…");
    let left_out = dashboard
        .hosts_without_models()
        .iter()
        .map(|host| host_label(state, host))
        .collect::<Vec<_>>()
        .join("、");
    let mut models = rows(dashboard.model_ranks());
    for row in &mut models {
        // The remainder may hold priced and unpriced models alike.
        if row.cost.is_none() {
            row.cost = Some(cost_label(&row.totals).unwrap_or_else(|| "未定价".to_owned()));
        }
    }
    let (model_empty, model_note) = if dashboard.models_unsupported() {
        (
            None,
            Some(
                "所选主机运行的是旧版会话服务，不支持按模型统计。更新并重启会话服务后可用，Token 总量不受影响。"
                    .to_owned(),
            ),
        )
    } else {
        (
            // Usage exists, but only on hosts named in the note.
            (left_out.is_empty() || dashboard.empty_reason().is_some()).then_some(empty),
            (!left_out.is_empty()).then(|| {
                format!(
                    "{left_out} 运行的是旧版会话服务，用量未计入按模型统计和金额。更新并重启会话服务后可用。"
                )
            }),
        )
    };
    div()
        .flex()
        .flex_shrink_0()
        .gap(px(14.0))
        .map(|el| if narrow { el.flex_col() } else { el.flex_row() })
        .child(render_rank_card(
            "model",
            "按模型",
            "API 等值 · Token · 占比",
            models,
            model_empty,
            model_note,
            narrow,
            palette,
        ))
        .child(render_rank_card(
            "project",
            "按项目",
            "Token · 占比",
            rows(projects),
            Some(empty),
            None,
            narrow,
            palette,
        ))
        .child(render_rank_card(
            "agent",
            "按 Agent",
            "Token · 占比",
            rows(dashboard.agent_ranks()),
            Some(empty),
            None,
            narrow,
            palette,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_rank_card(
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    rows: Vec<RankRow>,
    empty: Option<&'static str>,
    note: Option<String>,
    narrow: bool,
    palette: &ThemePalette,
) -> AnyElement {
    let sum = rows.iter().fold(0u64, |sum, row| {
        sum.saturating_add(row.totals.usage.total_tokens)
    });
    let mut card = inset_group(palette)
        .when(!narrow, |el| el.flex_1().min_w_0())
        .gap(px(12.0))
        .px(px(18.0))
        .py(px(16.0))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .child(card_title(title, palette))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_tertiary)
                        .child(subtitle),
                ),
        );
    if rows.is_empty()
        && let Some(reason) = empty
    {
        card = card.child(empty_note(reason, palette));
    }
    for (index, row) in rows.into_iter().enumerate() {
        let tokens = row.totals.usage.total_tokens;
        card = card.child(
            div()
                .id(format!("usage-rank-{id}-{index}"))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .tooltip(text_tooltip(row.tooltip, palette))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(12.0))
                        .when_some(row.brand, |el, (brand, hex)| {
                            el.child(icons::brand_icon(brand, 14.0, hex, false))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(row.label),
                        )
                        .when_some(row.cost, |el, cost| {
                            let priced = cost.contains('$');
                            el.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(if priced {
                                        palette.text_secondary
                                    } else {
                                        palette.text_tertiary
                                    })
                                    .when(priced, |el| el.font_family(theme::FONT_MONO))
                                    .child(cost),
                            )
                        })
                        .child(
                            div()
                                .min_w(px(50.0))
                                .flex_shrink_0()
                                .text_right()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.5))
                                .child(format_tokens(tokens)),
                        )
                        .child(
                            div()
                                .w(px(36.0))
                                .flex_shrink_0()
                                .text_right()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.0))
                                .text_color(palette.text_tertiary)
                                .child(format_share(tokens, sum)),
                        ),
                )
                .child(
                    // A row, so that the bar fills the width instead of the card's height.
                    div().flex().flex_row().child(capsule_bar(
                        None,
                        6.0,
                        tokens as f64 / sum.max(1) as f64 * 100.0,
                        row.bar_color,
                        palette.ring_track,
                    )),
                ),
        );
    }
    card.when_some(note, |el, note| {
        el.child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(palette.sys_orange_soft)
                .text_size(px(11.0))
                .text_color(palette.sys_orange)
                .child(note),
        )
    })
    .into_any_element()
}

fn render_day_details(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut items: Vec<_> = dashboard
        .day_pages
        .iter()
        .flat_map(|(host, page)| page.items.iter().map(move |item| (host.as_str(), item)))
        .filter(|(_, item)| item.totals.usage.total_tokens > 0)
        .collect();
    items.sort_by(|(host_a, a), (host_b, b)| {
        (b.totals
            .usage
            .total_tokens
            .cmp(&a.totals.usage.total_tokens))
        .then_with(|| host_a.cmp(host_b))
        .then_with(|| a.project_path.cmp(&b.project_path))
        .then_with(|| provider_label(a.provider).cmp(provider_label(b.provider)))
    });
    let mut table = div().flex().flex_col();
    if items.is_empty() {
        let loading = dashboard
            .day_status
            .values()
            .any(|status| *status == HostQueryState::Loading);
        let failed = dashboard
            .day_status
            .values()
            .any(|status| matches!(status, HostQueryState::Failed(_)));
        table = table.child(empty_note(
            if loading {
                "正在读取日明细…"
            } else if failed {
                "日明细读取失败"
            } else {
                "这一天没有可显示的明细"
            },
            palette,
        ));
    } else {
        table = table.child(
            table_row(
                ["项目", "Agent", "Token", "API 等值"].map(|label| div().child(label)),
                palette,
            )
            .text_size(px(11.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(palette.text_tertiary),
        );
    }
    let shared_names = shared_names(
        items
            .iter()
            .filter_map(|(host, item)| Some((*host, item.project_path.as_deref()?))),
    );
    let count = items.len();
    for (index, (host, item)) in items.into_iter().enumerate() {
        let path = item.project_path.as_deref();
        let cost = cost_label(&item.totals);
        let has_cost = cost.is_some();
        let cost = cost.unwrap_or_else(|| {
            if item.totals.cost.is_some() {
                UNCOUNTED.to_owned()
            } else {
                "不支持".to_owned()
            }
        });
        table = table.child(
            table_row(
                [
                    div()
                        .truncate()
                        .child(project_label(state, host, path, &shared_names)),
                    div().child(provider_label(item.provider)),
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_color(palette.text_primary)
                        .child(format_tokens(item.totals.usage.total_tokens)),
                    div()
                        .map(|el| {
                            if has_cost {
                                el.font_family(theme::FONT_MONO)
                                    .text_color(palette.text_primary)
                            } else {
                                el.text_color(palette.text_tertiary)
                            }
                        })
                        .child(cost),
                ],
                palette,
            )
            .when(index + 1 == count, |el| el.border_b_0())
            .id(format!("usage-detail-row-{index}"))
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .tooltip(text_tooltip(
                format!(
                    "{} · {}",
                    host_label(state, host),
                    path.unwrap_or("未知项目")
                ),
                palette,
            )),
        );
    }
    let mut more = Vec::new();
    for (host, page) in &dashboard.day_pages {
        if page.next_after.is_some() {
            let host_id = host.clone();
            more.push(control_button(
                format!("usage-day-more-{host}"),
                format!("{}：加载更多明细", host_label(state, host)),
                palette,
                cx.listener(move |this, _, _, cx| this.dashboard_load_more(&host_id, cx)),
            ));
        }
    }
    table
        .when(!more.is_empty(), |el| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .pt(px(8.0))
                    .children(more),
            )
        })
        .into_any_element()
}

fn table_row(cells: [gpui::Div; 4], palette: &ThemePalette) -> gpui::Div {
    let [project, agent, tokens, cost] = cells;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(8.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(palette.hairline)
        .child(project.flex_1().min_w_0())
        .child(agent.w_1_4().flex_shrink_0())
        .child(tokens.w(px(110.0)).flex_shrink_0().text_right())
        .child(cost.w(px(110.0)).flex_shrink_0().text_right())
}

/// How the figures were worked out and what they leave out.
fn render_notes(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
) -> AnyElement {
    let listed = |items: &[(String, u64)]| {
        items
            .iter()
            .filter(|(_, tokens)| *tokens > 0)
            .map(|(label, tokens)| format!("{label} {}", format_tokens(*tokens)))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let checked = match dashboard.prices_as_of() {
        Some((oldest, newest)) if oldest == newest => format!("单价核对于 {newest}。"),
        Some((oldest, newest)) => {
            format!("各主机的单价核对日期不同，为 {oldest} 至 {newest}。")
        }
        None => String::new(),
    };
    let uncounted = dashboard.uncounted();
    let unsupported = dashboard
        .hosts_without_models()
        .iter()
        .map(|host| host_label(state, host))
        .collect::<Vec<_>>()
        .join("、");
    let uncounted = listed(&[
        ("未定价".to_owned(), uncounted.unpriced),
        ("模型未知".to_owned(), uncounted.unknown_model),
        (
            format!("主机不支持（{unsupported}）"),
            uncounted.unsupported,
        ),
    ]);
    let other = listed(&[
        (
            "日期未知（不计入所选区间）".to_owned(),
            dashboard.unknown_total().usage.total_tokens,
        ),
        (
            "部分来源".to_owned(),
            dashboard.partial_total().usage.total_tokens,
        ),
        (
            "按观测时间归档".to_owned(),
            dashboard.observed_total().usage.total_tokens,
        ),
    ]);
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(3.0))
        .text_size(px(11.0))
        .text_color(palette.text_tertiary)
        .child(format!(
            "API 等值按公开单价折算，不是订阅账单，也不含联网搜索等附加费用。{checked}"
        ))
        .child("Claude 子代理的用量未采集，Token 与金额都不含这部分。")
        .when(!uncounted.is_empty(), |el| {
            el.child(format!("未计入金额：{uncounted}"))
        })
        .when(!other.is_empty(), |el| el.child(other))
        .into_any_element()
}

/// Directory names that two projects on one host share.
fn shared_names<'a>(
    projects: impl Iterator<Item = (&'a str, &'a str)>,
) -> HashSet<(String, String)> {
    let mut first = HashMap::<(String, String), &str>::new();
    let mut shared = HashSet::new();
    for (host, path) in projects {
        let name = (host.to_owned(), base_name(path));
        if *first.entry(name.clone()).or_insert(path) != path {
            shared.insert(name);
        }
    }
    shared
}

fn project_label(
    state: &AppState,
    host: &str,
    path: Option<&str>,
    shared_names: &HashSet<(String, String)>,
) -> String {
    let name = path.map_or_else(
        || "未知项目".to_owned(),
        |path| {
            let name = base_name(path);
            if shared_names.contains(&(host.to_owned(), name.clone())) {
                path.to_owned()
            } else {
                name
            }
        },
    );
    format!("{} · {name}", host_label(state, host))
}

/// `None` when no part of the usage has a price.
fn cost_label(totals: &UsageTotals) -> Option<String> {
    totals
        .cost
        .filter(|cost| cost.priced_tokens > 0)
        .map(|cost| format_cost(cost.micro_usd))
}

fn cost_with_coverage(totals: &UsageTotals) -> String {
    let total = totals.usage.total_tokens;
    let priced = totals.cost.map_or(0, |cost| cost.priced_tokens);
    match cost_label(totals) {
        Some(cost) if priced < total => {
            format!("{cost}（覆盖 {} Token）", format_share(priced, total))
        }
        Some(cost) => cost,
        None => format!("{} Token 未计入金额", format_tokens(total)),
    }
}

fn format_cost(micro_usd: u64) -> String {
    let cents = micro_usd.saturating_add(5_000) / 10_000;
    if cents == 0 && micro_usd > 0 {
        return "<$0.01".to_owned();
    }
    format!("${}.{:02}", grouped(cents / 100), cents % 100)
}

/// A part that is not nothing or not everything never rounds to 0% or 100%.
fn format_share(part: u64, whole: u64) -> String {
    if part == 0 || whole == 0 {
        return "0%".to_owned();
    }
    let percent = part as f64 / whole as f64 * 100.0;
    if percent < 0.1 {
        "<0.1%".to_owned()
    } else if percent < 9.95 {
        format!("{percent:.1}%")
    } else if part < whole && percent >= 99.5 {
        format!("{:.1}%", percent.min(99.9))
    } else {
        format!("{percent:.0}%")
    }
}

fn control_button<F>(
    id: impl Into<gpui::SharedString>,
    label: impl Into<String>,
    palette: &ThemePalette,
    on_click: F,
) -> gpui::Stateful<gpui::Div>
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    let label = label.into();
    let tooltip = label.clone();
    let tip_pal = *palette;
    let hover_bg = palette.fill_hover;
    div()
        .id(id.into())
        .px(px(10.0))
        .py(px(5.5))
        .rounded(px(7.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline_strong)
        .text_size(px(11.5))
        .text_color(palette.text_primary)
        .max_w(px(460.0))
        .overflow_hidden()
        .text_ellipsis()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .focusable()
        .on_click(on_click)
        .tooltip(move |_, app: &mut App| {
            let tooltip = tooltip.clone();
            app.new(|_| UsageTooltip(tooltip, tip_pal)).into()
        })
        .child(label)
}

fn filter_option<F>(
    id: impl Into<gpui::SharedString>,
    label: impl Into<String>,
    palette: &ThemePalette,
    on_click: F,
) -> gpui::Stateful<gpui::Div>
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    let label = label.into();
    let tooltip = label.clone();
    let tip_pal = *palette;
    let hover_bg = palette.fill_hover;
    div()
        .id(id.into())
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .bg(palette.surface_2)
        .border_1()
        .border_color(palette.hairline)
        .text_size(px(11.0))
        .text_color(palette.text_primary)
        .max_w(px(520.0))
        .overflow_hidden()
        .text_ellipsis()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .focusable()
        .on_click(on_click)
        .tooltip(move |_, app: &mut App| {
            let tooltip = tooltip.clone();
            app.new(|_| UsageTooltip(tooltip, tip_pal)).into()
        })
        .child(label)
}

fn selected_host_label(dashboard: &DashboardState, state: &AppState) -> String {
    match &dashboard.host_filter {
        HostFilter::All => "全部".to_owned(),
        HostFilter::Local => "本机".to_owned(),
        HostFilter::Remote(id) => host_label(state, id),
    }
}

fn selected_project_label(dashboard: &DashboardState, state: &AppState) -> String {
    match &dashboard.project_filter {
        ProjectFilter::All => "全部".to_owned(),
        ProjectFilter::Unknown => "未知项目".to_owned(),
        ProjectFilter::UnknownHost(host_id) => {
            format!("{} · 未知项目", host_label(state, host_id))
        }
        ProjectFilter::Project { host_id, path } => {
            format!("{} · {}", host_label(state, host_id), path)
        }
    }
}

fn host_label(state: &AppState, host_id: &str) -> String {
    if host_id == LOCAL_HOST {
        "本机".to_owned()
    } else {
        state.host_view(host_id).map_or_else(
            || host_id.to_owned(),
            |host| {
                let duplicate_name = state
                    .hosts
                    .iter()
                    .filter(|candidate| candidate.config.name == host.config.name)
                    .count()
                    > 1;
                if duplicate_name {
                    format!("{} ({})", host.config.name, host.config.id)
                } else {
                    host.config.name.clone()
                }
            },
        )
    }
}

fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
        Provider::Kimi => "Kimi",
        Provider::Agy => "Antigravity",
    }
}

fn weekday_label(date: Date) -> &'static str {
    match date.weekday().to_monday_zero_offset() {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    }
}

fn format_tokens(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.2}B", value as f64 / 1_000_000_000.0)
    } else if value >= 1_000_000 {
        format!("{:.2}M", value as f64 / 1_000_000.0)
    } else if value >= 100_000 {
        format!("{:.1}K", value as f64 / 1_000.0)
    } else {
        grouped(value)
    }
}

fn grouped(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, digit) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn zone_label(dashboard: &DashboardState) -> String {
    if dashboard.zone_available {
        format!(
            "本机时区：{}",
            dashboard.zone.iana_name().unwrap_or("本地时区")
        )
    } else {
        "本机时区不可用 · 使用 UTC".to_owned()
    }
}

struct UsageTooltip(String, ThemePalette);

impl Render for UsageTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(9.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(self.1.popover_bg)
            .border_1()
            .border_color(self.1.popover_border)
            .font_family(theme::FONT_MONO)
            .text_size(px(10.5))
            .text_color(self.1.text_primary)
            .child(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_summary() -> UsageSummaryResult {
        UsageSummaryResult {
            totals: UsageTotals::default(),
            days: vec![UsageTotals::default()],
            by_agent: Vec::new(),
            by_project: Vec::new(),
            unknown_date: UsageTotals::default(),
            other_projects: UsageTotals::default(),
            collection_state: UsageCollectionState::Ready,
            by_model: None,
            other_models: None,
            prices_as_of: None,
        }
    }

    #[test]
    fn heatmap_fills_the_card_without_overflowing() {
        let grid_width = |width: f32, columns: usize| {
            let (cell, gap) = heatmap_cell_size(width, columns);
            columns as f32 * cell + (columns - 1) as f32 * gap
        };
        for width in [952.0, 1_232.0, 1_872.0, 2_512.0] {
            let available = width - 2.0 * HEAT_CARD_INSET - HEAT_LABEL_WIDTH - HEAT_LABEL_GAP;
            for columns in [53, 54] {
                let used = grid_width(width, columns);
                assert!(used <= available, "{width}/{columns}: {used} > {available}");
                assert!(
                    used > available - columns as f32,
                    "{width}/{columns}: {used}"
                );
            }
        }
        // Too narrow to fit: keep readable cells and let the card scroll.
        assert_eq!(heatmap_cell_size(300.0, 53).0, CELL);
    }

    #[test]
    fn refresh_tracks_local_today_until_the_user_selects_a_date() {
        let mut dashboard = DashboardState {
            zone: TimeZone::get("America/Los_Angeles").unwrap(),
            ..DashboardState::default()
        };
        let refresh_at = |time: &str| time.parse::<jiff::Timestamp>().unwrap();
        dashboard.refresh_today(refresh_at("2026-11-30T07:59:00Z"));
        assert_eq!(dashboard.date, Date::new(2026, 11, 29).unwrap());
        dashboard.refresh_today(refresh_at("2026-11-30T08:00:00Z"));
        assert_eq!(dashboard.date, Date::new(2026, 11, 30).unwrap());
        dashboard.shift_period(-1);
        let selected = dashboard.date;
        dashboard.refresh_today(refresh_at("2026-12-01T08:00:00Z"));
        assert_eq!(dashboard.date, selected);
    }

    #[test]
    fn project_pages_are_independent_of_dates_and_preserve_their_host() {
        let mut dashboard = DashboardState {
            provider_filter: Some(Provider::Codex),
            view: DashboardView::Day,
            ..DashboardState::default()
        };
        let targets = [
            (LOCAL_HOST.to_owned(), HostAvailability::Ready),
            ("remote".to_owned(), HostAvailability::Ready),
            ("offline".to_owned(), HostAvailability::Offline),
        ];
        let queries = dashboard.request_projects(&targets);
        assert_eq!(queries.len(), 2);
        assert!(
            queries
                .iter()
                .all(|query| matches!(query.request, Request::UsageProjects { after: None }))
        );
        let respond =
            |dashboard: &mut DashboardState, query: &UsageQuery, item: &str, next: Option<&str>| {
                dashboard.on_usage_result(
                    query.host_id.clone(),
                    query.ticket,
                    Ok(serde_json::to_value(UsageProjectPage {
                        items: vec![item.to_owned()],
                        next_after: next.map(str::to_owned),
                    })
                    .unwrap()),
                );
            };
        respond(&mut dashboard, &queries[0], "/shared", Some("/shared"));
        respond(&mut dashboard, &queries[1], "/shared", None);
        let next = dashboard.load_project_page(LOCAL_HOST).unwrap();
        assert!(
            matches!(&next.request, Request::UsageProjects { after: Some(path) } if path == "/shared")
        );
        respond(&mut dashboard, &next, "/z-old-history", None);
        assert_eq!(
            dashboard.project_lists[LOCAL_HOST].items,
            ["/shared", "/z-old-history"]
        );
        assert_eq!(dashboard.project_lists["remote"].items, ["/shared"]);
        assert!(dashboard.load_project_page(LOCAL_HOST).is_none());

        dashboard.host_filter = HostFilter::Remote("remote".to_owned());
        assert_eq!(dashboard.request_projects(&targets).len(), 1);
        respond(&mut dashboard, &queries[1], "/stale", None);
        assert!(dashboard.project_lists["remote"].items.is_empty());
    }

    #[test]
    fn year_month_week_and_day_windows_have_local_inclusive_dates() {
        let mut dashboard = DashboardState {
            zone: TimeZone::get("America/Los_Angeles").unwrap(),
            date: Date::new(2026, 3, 8).unwrap(),
            ..DashboardState::default()
        };
        let (_, year, year_boundaries) = dashboard.date_range().unwrap();
        assert_eq!(year.len(), 365);
        assert_eq!(year.first(), Some(&Date::new(2025, 3, 9).unwrap()));
        assert_eq!(year.last(), Some(&Date::new(2026, 3, 8).unwrap()));
        assert_eq!(year_boundaries.len(), 366);

        dashboard.view = DashboardView::Month;
        let (_, month, month_boundaries) = dashboard.date_range().unwrap();
        assert_eq!(month.len(), 31);
        assert_eq!(month.first(), Some(&Date::new(2026, 3, 1).unwrap()));
        assert_eq!(month_boundaries.len(), 32);

        dashboard.view = DashboardView::Week;
        let (first, week, _) = dashboard.date_range().unwrap();
        assert_eq!(first, Date::new(2026, 3, 2).unwrap());
        assert_eq!(week.len(), 7);

        dashboard.view = DashboardView::Day;
        let (_, day, boundaries) = dashboard.date_range().unwrap();
        assert_eq!(day, [Date::new(2026, 3, 8).unwrap()]);
        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[1] - boundaries[0], 23 * 60 * 60 * 1000);
    }

    #[test]
    fn stale_results_are_ignored_after_a_new_query_generation() {
        let mut dashboard = DashboardState::default();
        let targets = [(LOCAL_HOST.to_owned(), HostAvailability::Ready)];
        let old = dashboard.request_summary(&targets);
        let old_ticket = old[0].ticket;
        let new = dashboard.request_summary(&targets);
        dashboard.on_summary_result(LOCAL_HOST.to_owned(), old_ticket, Ok(serde_json::json!({})));
        assert!(dashboard.summaries.is_empty());
        assert_eq!(
            dashboard.summary_tickets.get(LOCAL_HOST),
            Some(&new[0].ticket)
        );
    }

    #[test]
    fn stale_day_details_are_ignored_after_date_changes() {
        let mut dashboard = DashboardState {
            view: DashboardView::Day,
            ..DashboardState::default()
        };
        let targets = [(LOCAL_HOST.to_owned(), HostAvailability::Ready)];
        let old = dashboard.request_summary(&targets);
        let old_ticket = old
            .iter()
            .find(|query| matches!(query.request, Request::UsageDay { .. }))
            .unwrap()
            .ticket;

        dashboard.shift_period(1);
        dashboard.request_summary(&targets);
        dashboard.on_day_result(
            LOCAL_HOST.to_owned(),
            old_ticket,
            Ok(serde_json::to_value(UsageDayPage {
                items: Vec::new(),
                next_after: None,
            })
            .unwrap()),
        );

        assert!(!dashboard.day_pages.contains_key(LOCAL_HOST));
    }

    #[test]
    fn summary_completion_keeps_day_query_loading_and_failures_separate() {
        let mut dashboard = DashboardState {
            view: DashboardView::Day,
            ..DashboardState::default()
        };
        let queries =
            dashboard.request_summary(&[(LOCAL_HOST.to_owned(), HostAvailability::Ready)]);
        let summary_ticket = queries
            .iter()
            .find(|query| matches!(query.request, Request::UsageSummary { .. }))
            .unwrap()
            .ticket;
        let day_ticket = queries
            .iter()
            .find(|query| matches!(query.request, Request::UsageDay { .. }))
            .unwrap()
            .ticket;

        dashboard.on_summary_result(
            LOCAL_HOST.to_owned(),
            summary_ticket,
            Ok(serde_json::to_value(empty_summary()).unwrap()),
        );
        assert_eq!(
            dashboard.day_status.get(LOCAL_HOST),
            Some(&HostQueryState::Loading)
        );

        dashboard.on_day_result(LOCAL_HOST.to_owned(), day_ticket, Err("offline".to_owned()));
        assert_eq!(
            dashboard.host_status.get(LOCAL_HOST),
            Some(&HostQueryState::Empty)
        );
        assert_eq!(
            dashboard.day_status.get(LOCAL_HOST),
            Some(&HostQueryState::Failed("offline".to_owned()))
        );
        assert_eq!(query_error("offline"), "offline");
        assert!(query_error(tarmac_proto::USAGE_STORE_UNAVAILABLE).contains("尚未就绪"));
    }

    #[test]
    fn daily_project_query_scopes_same_path_to_its_host_and_agent() {
        let mut dashboard = DashboardState {
            date: Date::new(2026, 3, 8).unwrap(),
            view: DashboardView::Day,
            project_filter: ProjectFilter::Project {
                host_id: "host-a".to_owned(),
                path: "/workspace/app".to_owned(),
            },
            provider_filter: Some(Provider::Codex),
            ..DashboardState::default()
        };
        let targets = [
            (LOCAL_HOST.to_owned(), HostAvailability::Ready),
            ("host-a".to_owned(), HostAvailability::Ready),
            ("host-b".to_owned(), HostAvailability::Ready),
        ];
        let queries = dashboard.request_summary(&targets);
        assert_eq!(queries.len(), 2);
        assert!(queries.iter().all(|query| query.host_id == "host-a"));
        assert!(queries.iter().any(|query| matches!(
            &query.request,
            Request::UsageSummary { request }
                if request.provider == Some(Provider::Codex)
                    && request.project_path == UsageProjectFilter::Path("/workspace/app".to_owned())
                    && request.boundaries_utc_ms.len() == 2
        )));
        assert!(queries.iter().any(|query| matches!(
            &query.request,
            Request::UsageDay { request }
                if request.provider == Some(Provider::Codex)
                    && request.project_path == UsageProjectFilter::Path("/workspace/app".to_owned())
        )));
    }

    #[test]
    fn day_detail_pages_append_without_losing_existing_rows() {
        let mut dashboard = DashboardState {
            view: DashboardView::Day,
            ..DashboardState::default()
        };
        let queries =
            dashboard.request_summary(&[(LOCAL_HOST.to_owned(), HostAvailability::Ready)]);
        let day_ticket = queries
            .iter()
            .find(|query| matches!(query.request, Request::UsageDay { .. }))
            .unwrap()
            .ticket;
        let first_item = tarmac_proto::UsageDayItem {
            project_path: Some("/workspace/alpha".to_owned()),
            provider: Provider::Claude,
            totals: UsageTotals::default(),
        };
        dashboard.on_day_result(
            LOCAL_HOST.to_owned(),
            day_ticket,
            Ok(serde_json::to_value(UsageDayPage {
                items: vec![first_item],
                next_after: Some(tarmac_proto::UsageGroupCursor {
                    project_path: Some("/workspace/alpha".to_owned()),
                    provider: Provider::Claude,
                }),
            })
            .unwrap()),
        );
        let next = dashboard.load_more_day(LOCAL_HOST).unwrap();
        assert!(matches!(
            next.request,
            Request::UsageDay { request } if request.after.is_some()
        ));
        dashboard.on_day_result(
            LOCAL_HOST.to_owned(),
            next.ticket,
            Ok(serde_json::to_value(UsageDayPage {
                items: vec![tarmac_proto::UsageDayItem {
                    project_path: Some("/workspace/beta".to_owned()),
                    provider: Provider::Codex,
                    totals: UsageTotals::default(),
                }],
                next_after: None,
            })
            .unwrap()),
        );
        assert_eq!(dashboard.day_pages[LOCAL_HOST].items.len(), 2);
    }

    #[test]
    fn token_formatting_keeps_exact_values_for_small_counts() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(12_345), "12,345");
        assert_eq!(format_tokens(1_234_567), "1.23M");
    }

    #[test]
    fn the_token_mix_adds_up_to_the_total() {
        let usage = UsageAmounts {
            input_tokens: 1000,
            output_tokens: 250,
            cache_read_tokens: 750,
            cache_write_tokens: 50,
            total_tokens: 1250,
        };
        assert_eq!(token_mix(usage), [200, 750, 50, 250]);
        assert_eq!(token_mix(usage).iter().sum::<u64>(), usage.total_tokens);
        assert_eq!(token_mix(UsageAmounts::default()), [0; 4]);
    }

    #[test]
    fn cost_and_share_labels_never_round_a_part_away() {
        assert_eq!(format_cost(0), "$0.00");
        assert_eq!(format_cost(4_999), "<$0.01");
        assert_eq!(format_cost(5_000), "$0.01");
        assert_eq!(format_cost(1_234_565_000), "$1,234.57");
        assert_eq!(format_share(0, 10), "0%");
        assert_eq!(format_share(0, 0), "0%");
        assert_eq!(format_share(1, 100_000), "<0.1%");
        assert_eq!(format_share(47, 1_000), "4.7%");
        assert_eq!(format_share(3, 4), "75%");
        assert_eq!(format_share(99_999, 100_000), "99.9%");
        assert_eq!(format_share(4, 4), "100%");
    }

    #[test]
    fn rolling_periods_end_today_and_no_period_goes_past_it() {
        let today = Date::new(2026, 12, 19).unwrap();
        let mut dashboard = DashboardState {
            zone: TimeZone::UTC,
            today,
            date: Date::new(2026, 6, 1).unwrap(),
            follow_today: false,
            ..DashboardState::default()
        };
        // Opening a rolling period returns to today, whichever date was shown before.
        for (view, days, first) in [
            (DashboardView::Last7, 7, "2026-12-13"),
            (DashboardView::Last30, 30, "2026-11-20"),
        ] {
            dashboard.set_view(view);
            let (start, dates, boundaries) = dashboard.date_range().unwrap();
            assert_eq!((start.to_string().as_str(), dates.len()), (first, days));
            assert_eq!(dates.last(), Some(&today));
            assert_eq!(boundaries.len(), days + 1);
            assert!(!dashboard.has_next_period());

            dashboard.shift_period(-1);
            let previous = dashboard.dates().unwrap();
            assert_eq!(previous.last().unwrap().tomorrow().unwrap(), start);
            assert!(dashboard.has_next_period() && !dashboard.follow_today);
            dashboard.shift_period(1);
            assert_eq!(dashboard.date, today);
            assert!(dashboard.follow_today);
        }

        // A step that would pass today stops there, so the next one is not offered.
        for view in [
            DashboardView::Year,
            DashboardView::Month,
            DashboardView::Week,
            DashboardView::Day,
        ] {
            dashboard.view = view;
            dashboard.date = Date::new(2026, 12, 18).unwrap();
            dashboard.shift_period(1);
            assert_eq!(dashboard.date, today, "{view:?}");
            assert!(!dashboard.has_next_period(), "{view:?}");
        }
        dashboard.view = DashboardView::Month;
        dashboard.date = Date::new(2026, 11, 30).unwrap();
        assert!(dashboard.has_next_period());
        dashboard.shift_period(1);
        assert_eq!(dashboard.date, today);
    }

    #[test]
    fn the_trend_sums_equal_spans_that_end_on_the_last_day() {
        let days = |count: u64| -> Vec<_> { (1..=count).map(|day| totals(day, None)).collect() };
        assert_eq!(trend(&days(30)), (1..=30).collect::<Vec<_>>());
        let year = trend(&days(365));
        assert_eq!(year.len(), 30);
        assert_eq!(year[29], (354..=365).sum::<u64>());
        assert_eq!(year[0], (6..=17).sum::<u64>());
        assert!(trend(&[]).is_empty());
    }

    fn totals(tokens: u64, cost: Option<(u64, u64)>) -> UsageTotals {
        UsageTotals {
            usage: UsageAmounts {
                input_tokens: tokens,
                total_tokens: tokens,
                ..UsageAmounts::default()
            },
            record_count: 1,
            cost: cost.map(|(micro_usd, priced_tokens)| tarmac_proto::UsageCost {
                micro_usd,
                priced_tokens,
            }),
            ..UsageTotals::default()
        }
    }

    fn model(name: Option<&str>, totals: UsageTotals) -> tarmac_proto::UsageModelTotal {
        tarmac_proto::UsageModelTotal {
            model: name.map(str::to_owned),
            totals,
        }
    }

    /// A dashboard whose queries were answered with `answers`.
    fn answered(answers: &[(&str, UsageSummaryResult)]) -> DashboardState {
        let mut dashboard = DashboardState {
            view: DashboardView::Last7,
            ..DashboardState::default()
        };
        let targets: Vec<_> = answers
            .iter()
            .map(|(host, _)| ((*host).to_owned(), HostAvailability::Ready))
            .collect();
        for (query, (host, summary)) in dashboard.request_summary(&targets).iter().zip(answers) {
            assert_eq!(query.host_id, *host);
            assert_eq!(dashboard.empty_reason(), None);
            dashboard.on_usage_result(
                query.host_id.clone(),
                query.ticket,
                Ok(serde_json::to_value(summary).unwrap()),
            );
        }
        dashboard
    }

    fn current_host() -> UsageSummaryResult {
        let day = totals(1_000, Some((600, 600)));
        UsageSummaryResult {
            totals: day,
            days: [vec![UsageTotals::default(); 6], vec![day]].concat(),
            by_model: Some(vec![
                model(Some("priced"), totals(600, Some((600, 600)))),
                model(None, totals(300, Some((0, 0)))),
                model(Some("unpriced"), totals(100, Some((0, 0)))),
            ]),
            other_models: Some(UsageTotals::default()),
            prices_as_of: Some("2026-12-19".to_owned()),
            ..empty_summary()
        }
    }

    fn old_host() -> UsageSummaryResult {
        UsageSummaryResult {
            totals: totals(500, None),
            days: [vec![totals(500, None)], vec![UsageTotals::default(); 6]].concat(),
            ..empty_summary()
        }
    }

    #[test]
    fn hosts_without_model_statistics_are_named_and_never_counted_as_free() {
        let mut dashboard = answered(&[(LOCAL_HOST, current_host()), ("old", old_host())]);
        dashboard.metric = ChartMetric::Cost;
        let merged = dashboard.visible_total();
        assert_eq!(merged.usage.total_tokens, 1_500);
        assert_eq!(merged.cost.unwrap().priced_tokens, 600);
        assert_eq!(cost_with_coverage(&merged), "<$0.01（覆盖 40% Token）");
        assert_eq!(dashboard.hosts_without_models(), ["old"]);
        assert_eq!(
            dashboard.uncounted(),
            Uncounted {
                unpriced: 100,
                unknown_model: 300,
                unsupported: 500,
            }
        );
        assert_eq!(dashboard.prices_as_of(), Some(("2026-12-19", "2026-12-19")));
        let models: Vec<_> = dashboard
            .model_ranks()
            .into_iter()
            .map(|(key, totals)| (key, totals.usage.total_tokens))
            .collect();
        assert_eq!(
            models,
            [
                (RankKey::Model("priced".to_owned()), 600),
                (RankKey::Model("unpriced".to_owned()), 100),
                (RankKey::UnknownModel, 300),
            ]
        );

        // The day only the old host was used has tokens but no amount.
        let chart = Chart::new(&dashboard);
        assert_eq!(chart.metric, ChartMetric::Cost);
        assert_eq!(chart.label(0), UNCOUNTED);
        assert_eq!(chart.label(1), "–");
        assert_eq!(chart.label(6), "<$0.01");
        assert_eq!((chart.heat(0), chart.heat(6)), (0, 4));

        // Without any host that knows models, the chart shows tokens until one is back.
        let mut dashboard = answered(&[("old", old_host())]);
        dashboard.metric = ChartMetric::Cost;
        assert!(dashboard.models_unsupported());
        assert_eq!(dashboard.shown_metric(), ChartMetric::Tokens);
        assert_eq!(cost_label(&dashboard.visible_total()), None);
        assert!(dashboard.model_ranks().is_empty());
    }

    #[test]
    fn a_ranking_keeps_the_largest_rows_and_sums_the_rest() {
        let mut first = current_host();
        first.by_model = Some(
            (1..=8)
                .map(|n| model(Some(&format!("m{n}")), totals(n * 10, None)))
                .chain([model(None, totals(5, None))])
                .collect(),
        );
        first.other_models = Some(totals(7, None));
        let mut second = current_host();
        second.by_model = Some(vec![model(Some("m1"), totals(100, None))]);
        let ranks = answered(&[(LOCAL_HOST, first), ("other", second)]).model_ranks();
        let ranks: Vec<_> = ranks
            .iter()
            .map(|(key, totals)| {
                let name = match key {
                    RankKey::Model(model) => model.as_str(),
                    RankKey::Other => "rest",
                    RankKey::UnknownModel => "unknown",
                    _ => unreachable!(),
                };
                (name, totals.usage.total_tokens)
            })
            .collect();
        assert_eq!(
            ranks,
            [
                ("m1", 110),
                ("m8", 80),
                ("m7", 70),
                ("m6", 60),
                ("m5", 50),
                ("m4", 40),
                ("rest", 30 + 20 + 7),
                ("unknown", 5),
            ]
        );
    }

    #[test]
    fn nothing_is_called_empty_before_every_host_has_answered() {
        assert_eq!(
            answered(&[(LOCAL_HOST, empty_summary())]).empty_reason(),
            Some("当前筛选没有用量记录")
        );
        assert_eq!(
            answered(&[(LOCAL_HOST, empty_summary()), ("old", old_host())]).empty_reason(),
            None
        );
        let mut dashboard = DashboardState::default();
        dashboard.request_summary(&[(LOCAL_HOST.to_owned(), HostAvailability::Offline)]);
        assert_eq!(dashboard.empty_reason(), Some("暂时没有可用的统计结果"));
        assert!(!dashboard.models_unsupported());
    }

    #[test]
    fn only_projects_with_the_same_name_on_one_host_show_their_path() {
        let shared = shared_names(
            [
                (LOCAL_HOST, "/home/me/app"),
                (LOCAL_HOST, "/srv/app"),
                (LOCAL_HOST, "/home/me/site"),
                (LOCAL_HOST, "/home/me/site"),
                ("remote", "/home/me/app"),
            ]
            .into_iter(),
        );
        assert_eq!(
            shared,
            HashSet::from([(LOCAL_HOST.to_owned(), "app".to_owned())])
        );
    }
}
