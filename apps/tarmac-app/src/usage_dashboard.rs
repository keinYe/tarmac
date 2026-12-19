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
use crate::sidebar::{icons, model::Brand};
use crate::state::AppState;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time;
use crate::titlebar::model::token_usage_model;
use crate::widgets::{
    bars::{capsule_bar, segmented_bar},
    chrome::{inset_group, pill_badge},
    quota_color,
    ring::{concentric_rings, progress_ring},
};

/// Minimum heatmap cell size; cells grow so the year fills the card width.
const CELL: f32 = 10.0;
/// Heatmap card padding plus its 1px border, on each side.
const HEAT_CARD_INSET: f32 = 15.0;
const HEAT_LABEL_WIDTH: f32 = 25.0;
const HEAT_LABEL_GAP: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardView {
    Year,
    Month,
    Week,
    Day,
}

impl DashboardView {
    fn label(self) -> &'static str {
        match self {
            Self::Year => "年",
            Self::Month => "月",
            Self::Week => "周",
            Self::Day => "日",
        }
    }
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
    pub date: Date,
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
            date,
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
        if self.follow_today {
            self.date = now.to_zoned_datetime(self.zone.clone()).date();
        }
    }

    pub fn select_date(&mut self, date: Date) {
        self.date = date;
        self.follow_today = false;
    }

    pub fn date_range(&self) -> Result<(Date, Vec<Date>, Vec<i64>), String> {
        let first = match self.view {
            DashboardView::Year => {
                let prior_year = self.date.year() - 1;
                Date::new(prior_year, self.date.month(), self.date.day())
                    .or_else(|_| Date::new(prior_year, self.date.month(), self.date.day().min(28)))
                    .and_then(|date| date.tomorrow())
                    .map_err(|err| err.to_string())?
            }
            DashboardView::Month => self.date.first_of_month(),
            DashboardView::Week => self
                .date
                .checked_add(
                    Span::new().days(-i64::from(self.date.weekday().to_monday_zero_offset())),
                )
                .map_err(|err| err.to_string())?,
            DashboardView::Day => self.date,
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
            DashboardView::Week => 7,
            DashboardView::Day => 1,
        };
        let dates: Vec<_> = (0..count)
            .map(|offset| {
                first
                    .checked_add(Span::new().days(offset as i64))
                    .map_err(|err| err.to_string())
            })
            .collect::<Result<_, _>>()?;
        let boundaries = if self.view == DashboardView::Year {
            time::rolling_year_boundaries(self.date, &self.zone)
        } else {
            time::civil_day_boundaries(first, count, &self.zone)
        }
        .map_err(|err| err.to_string())?;
        Ok((first, dates, boundaries))
    }

    pub fn date_label(&self) -> String {
        match self.date_range() {
            Ok((first, dates, _)) => {
                let last = dates.last().copied().unwrap_or(self.date);
                if first == last {
                    first.to_string()
                } else {
                    format!("{} 至 {}", first, last)
                }
            }
            Err(_) => self.date.to_string(),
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
        let count = self.date_range().map_or(0, |(_, dates, _)| dates.len());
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

    pub fn shift_period(&mut self, direction: i64) {
        let span = match self.view {
            DashboardView::Year => Span::new().years(direction),
            DashboardView::Month => Span::new().months(direction),
            DashboardView::Week => Span::new().weeks(direction),
            DashboardView::Day => Span::new().days(direction),
        };
        if let Ok(date) = self.date.checked_add(span) {
            self.select_date(date);
        } else if self.view == DashboardView::Year {
            let year = self.date.year() + direction as i16;
            if let Ok(date) = Date::new(year, self.date.month(), self.date.day().min(28)) {
                self.select_date(date);
            }
        }
    }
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
}

/// Computes `(cache_hit_percent, output_share_percent, non_cached_input)` from aggregate totals.
fn usage_ratios(usage: UsageAmounts) -> (f64, f64, u64) {
    let cache_hit = if usage.input_tokens > 0 {
        ((usage.cache_read_tokens as f64 / usage.input_tokens as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let output_share = if usage.total_tokens > 0 {
        ((usage.output_tokens as f64 / usage.total_tokens as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    // Input already includes cache reads and writes (section 16), as in the titlebar.
    let non_cached = usage.input_tokens.saturating_sub(
        usage
            .cache_read_tokens
            .saturating_add(usage.cache_write_tokens),
    );
    (cache_hit, output_share, non_cached)
}

pub fn render(
    dashboard: &DashboardState,
    state: &AppState,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let viewport_width = window.viewport_size().width.as_f32();
    let narrow = viewport_width < 1_200.0;
    let page_padding = if narrow { 14.0 } else { 24.0 };
    let totals = dashboard.visible_total();
    let daily = dashboard.day_totals();
    let range_label = dashboard.date_label();
    let summary_count = dashboard.summaries.len();
    let queried_count = dashboard.summary_tickets.len();
    let is_loading = dashboard
        .host_status
        .values()
        .any(|status| matches!(status, HostQueryState::Loading));

    let mut views = div()
        .flex()
        .flex_row()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(9.0))
        .bg(palette.pill_bg)
        .border_1()
        .border_color(palette.hairline);
    for view in [
        DashboardView::Year,
        DashboardView::Month,
        DashboardView::Week,
        DashboardView::Day,
    ] {
        let active = dashboard.view == view;
        views =
            views.child(
                div()
                    .id(SharedStringId::view(view))
                    .px(px(12.0))
                    .py(px(5.5))
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .when(active, |el| {
                        el.bg(palette.surface_1)
                            .border_1()
                            .border_color(palette.hairline_strong)
                    })
                    .text_color(if active {
                        palette.text_primary
                    } else {
                        palette.text_secondary
                    })
                    .focusable()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dashboard_set_view(view, window, cx)
                    }))
                    .child(view.label()),
            );
    }
    let period_nav = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(control_button(
            "usage-period-prev",
            "‹",
            &palette,
            cx.listener(|this, _, window, cx| this.dashboard_shift_period(-1, window, cx)),
        ))
        .child(
            div()
                .px(px(10.0))
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(range_label.clone()),
        )
        .child(control_button(
            "usage-period-next",
            "›",
            &palette,
            cx.listener(|this, _, window, cx| this.dashboard_shift_period(1, window, cx)),
        ))
        .child(control_button(
            "usage-refresh",
            if is_loading { "载入中…" } else { "刷新" },
            &palette,
            cx.listener(|this, _, _, cx| this.dashboard_refresh(cx)),
        ));

    let mut toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .flex_wrap();
    toolbar = toolbar
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(views)
                .child(period_nav),
        )
        .child(render_filters(dashboard, state, &palette, cx));

    let status = render_status(dashboard, state, &palette);
    let bento_top = render_bento_top(
        totals,
        summary_count,
        queried_count,
        state,
        narrow,
        &palette,
    );
    let stacked = narrow || dashboard.view == DashboardView::Year;
    let primary = if dashboard.view == DashboardView::Day {
        render_day_details(dashboard, state, &palette, cx)
    } else {
        let main_chart = render_calendar(
            dashboard,
            &daily,
            narrow,
            viewport_width - 2.0 * page_padding,
            &palette,
            cx,
        );
        let selected_summary = render_selected_summary(dashboard, &daily, stacked, &palette, cx);
        if stacked {
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(main_chart)
                .child(selected_summary)
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .gap(px(12.0))
                .child(main_chart)
                .child(selected_summary)
                .into_any_element()
        }
    };
    let lower = render_breakdowns(dashboard, state, narrow, &palette);

    div()
        .id("usage-dashboard")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .gap(px(16.0))
        .p(px(page_padding))
        .bg(palette.win_bg)
        .text_color(palette.text_primary)
        .child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(px(24.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary)
                                .child("用量统计"),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(palette.text_secondary)
                                .child(range_label.clone()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_tertiary)
                        .child(zone_label(dashboard)),
                ),
        )
        .child(toolbar)
        .child(status)
        .child(bento_top)
        .child(primary)
        .child(lower)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .justify_between()
                .gap(px(10.0))
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child(format!(
                    "日期未知：{} tokens",
                    format_tokens(dashboard.unknown_total().usage.total_tokens)
                ))
                .when(dashboard.partial_total().usage.total_tokens > 0, |el| {
                    el.child(format!(
                        "部分来源：{} tokens",
                        format_tokens(dashboard.partial_total().usage.total_tokens)
                    ))
                })
                .when(dashboard.observed_total().usage.total_tokens > 0, |el| {
                    el.child(format!(
                        "按观测时间归档：{} tokens",
                        format_tokens(dashboard.observed_total().usage.total_tokens)
                    ))
                })
                .when(queried_count > 0 && summary_count == 0, |el| {
                    el.child("尚无可用统计结果")
                }),
        )
        .into_any_element()
}

/// Top Apple Bento row: left Hero Token card (concentric cache/output ring + total + Storage
/// segmented bar + 4-cell breakdown grid) and right Live Session Quota dual-ring card.
fn render_bento_top(
    totals: UsageTotals,
    summary_count: usize,
    queried_count: usize,
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) -> AnyElement {
    let (cache_hit, output_share, non_cached) = usage_ratios(totals.usage);

    let segs = [
        (non_cached, palette.sys_blue),
        (totals.usage.cache_read_tokens, palette.sys_mint),
        (totals.usage.cache_write_tokens, palette.sys_purple),
        (totals.usage.output_tokens, palette.sys_orange),
    ];

    let hero_ring = div()
        .relative()
        .w(px(94.0))
        .h(px(94.0))
        .flex_shrink_0()
        .child(concentric_rings(
            94.0,
            7.5,
            (Some(cache_hit), palette.sys_mint),
            Some((Some(output_share), palette.sys_blue)),
            palette.ring_track,
        ))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(15.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(palette.text_primary)
                        .child(format!("{:.0}%", cache_hit)),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(palette.text_tertiary)
                        .child("缓存命中"),
                ),
        );

    let mini_cell = |index: usize, label: &'static str, value: u64, dot: gpui::Hsla| {
        div()
            .id(format!("usage-metric-{index}"))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(108.0))
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(9.0))
            .bg(palette.surface_2)
            .border_1()
            .border_color(palette.hairline)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(2.5)).bg(dot))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(palette.text_secondary)
                            .child(label),
                    ),
            )
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(14.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(format_tokens(value)),
            )
    };

    let host_summary = if queried_count > 0 {
        format!(
            "{} 条记录 · {summary_count}/{queried_count} 台主机已就绪",
            grouped(totals.record_count)
        )
    } else {
        format!("{} 条记录", grouped(totals.record_count))
    };

    let hero_card = inset_group(palette)
        .when(!narrow, |el| el.flex_grow(1.55).flex_basis(px(460.0)))
        .p(px(16.0))
        .gap(px(14.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("区间总用量与 Token 构成"),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.sys_green)
                        .child(format!("缓存命中率 {:.1}%", cache_hit)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .child(hero_ring)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.0))
                        .child(
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(28.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(palette.text_primary)
                                .child(format_tokens(totals.usage.total_tokens)),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(palette.text_secondary)
                                .child(host_summary),
                        )
                        .child(div().pt(px(6.0)).child(segmented_bar(
                            None,
                            9.0,
                            &segs,
                            palette.ring_track,
                        ))),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(mini_cell(
                    0,
                    "输入(含缓存)",
                    totals.usage.input_tokens,
                    palette.sys_blue,
                ))
                .child(mini_cell(
                    1,
                    "缓存读取",
                    totals.usage.cache_read_tokens,
                    palette.sys_mint,
                ))
                .child(mini_cell(
                    2,
                    "缓存写入",
                    totals.usage.cache_write_tokens,
                    palette.sys_purple,
                ))
                .child(mini_cell(
                    3,
                    "输出",
                    totals.usage.output_tokens,
                    palette.sys_orange,
                )),
        );

    // Right Bento card: Live Session Account Quota Dual-Ring Card
    let selected_host = state.selected_host_id();
    let utc_offset = if selected_host == LOCAL_HOST {
        state.curr_system.as_ref().and_then(|s| s.utc_offset)
    } else {
        state
            .remote_system
            .get(selected_host)
            .and_then(|(_, c)| c.as_ref())
            .and_then(|s| s.utc_offset)
    }
    .unwrap_or(0);
    let live_usage = token_usage_model(state.selected_session(), time::now_ms(), utc_offset);
    let active_subtitle = state
        .selected_session()
        .and_then(|s| {
            s.foreground
                .as_ref()
                .and_then(|fg| fg.provider)
                .or_else(|| s.agent.as_ref().map(|a| a.provider))
        })
        .map(|p| {
            format!(
                "{} · {}",
                provider_label(p),
                host_label(state, selected_host)
            )
        })
        .unwrap_or_else(|| "当前活动会话".to_owned());

    let quota_body = match live_usage.as_ref().filter(|u| !u.windows.is_empty()) {
        Some(u) => {
            let outer_pct = u.windows[0].used_percent as f64;
            let outer = (Some(outer_pct), quota_color(outer_pct, palette));
            let inner = u.windows.get(1).map(|w| {
                let p = w.used_percent as f64;
                (Some(p), quota_color(p, palette))
            });
            let mut bars = div().flex().flex_col().flex_1().min_w_0().gap(px(12.0));
            for w in u.windows.iter().take(2) {
                let pct = w.used_percent as f64;
                let col = quota_color(pct, palette);
                bars = bars.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_secondary)
                                        .child(w.period.clone()),
                                )
                                .child(
                                    div()
                                        .font_family(theme::FONT_MONO)
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(col)
                                        .child(format!("{}%", w.used_percent)),
                                ),
                        )
                        .child(capsule_bar(None, 5.5, pct, col, palette.ring_track))
                        .when(!w.reset.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(palette.text_tertiary)
                                    .child(format!("复位：{}", w.reset)),
                            )
                        }),
                );
            }
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .flex_1()
                .child(concentric_rings(
                    104.0,
                    8.5,
                    outer,
                    inner,
                    palette.ring_track,
                ))
                .child(bars)
        }
        None => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(14.0))
            .flex_1()
            .child(progress_ring(
                84.0,
                7.0,
                None,
                palette.text_tertiary,
                palette.ring_track,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .child("当前会话未上报账户配额"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(palette.text_tertiary)
                            .child("切换到已接入配额回报的 Agent 会话后自动显示 5h / 7d 实时配额圆环。"),
                    ),
            ),
    };

    let quota_card = inset_group(palette)
        .when(!narrow, |el| el.flex_grow(1.0).flex_basis(px(300.0)))
        .p(px(16.0))
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("实时账户配额圆环"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_tertiary)
                        .child(active_subtitle),
                ),
        )
        .child(quota_body);

    if narrow {
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(hero_card)
            .child(quota_card)
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_row()
            .gap(px(12.0))
            .child(hero_card)
            .child(quota_card)
            .into_any_element()
    }
}

fn render_filters(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let host_label = selected_host_label(dashboard, state);
    let project_label = selected_project_label(dashboard, state);
    let agent_label = dashboard
        .provider_filter
        .map_or("全部 Agent", provider_label);
    let mut filters = div().flex().flex_row().gap(px(7.0)).flex_wrap();
    for (id, label, menu) in [
        ("usage-filter-host", host_label.as_str(), FilterMenu::Host),
        (
            "usage-filter-project",
            project_label.as_str(),
            FilterMenu::Project,
        ),
        ("usage-filter-agent", agent_label, FilterMenu::Agent),
    ] {
        let active = dashboard.open_filter == Some(menu);
        filters = filters.child(
            control_button(
                id,
                label,
                palette,
                cx.listener(move |this, _, _, cx| this.dashboard_toggle_filter(menu, cx)),
            )
            .when(active, |el| el.border_color(palette.sys_blue)),
        );
    }
    if let Some(menu) = dashboard.open_filter {
        filters = filters.child(render_filter_options(menu, dashboard, state, palette, cx));
    }
    filters.into_any_element()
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
            for provider in [
                Provider::Claude,
                Provider::Codex,
                Provider::Kimi,
                Provider::Agy,
            ] {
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
        .gap(px(5.0))
        .p(px(8.0))
        .rounded(px(10.0))
        .bg(palette.popover_bg)
        .border_1()
        .border_color(palette.popover_border)
        .child(row)
        .into_any_element()
}

fn render_status(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
) -> AnyElement {
    let mut items = div().flex().flex_row().flex_wrap().gap(px(6.0));
    for (host_id, status) in &dashboard.host_status {
        let label = match status {
            HostQueryState::Loading => "查询中".to_owned(),
            HostQueryState::Ready => dashboard.summaries.get(host_id).map_or_else(
                || "已连接".to_owned(),
                |summary| match summary.collection_state {
                    UsageCollectionState::Ready => "数据已就绪".to_owned(),
                    UsageCollectionState::Backfilling => "历史回填中".to_owned(),
                    UsageCollectionState::Degraded => "采集有缺口".to_owned(),
                },
            ),
            HostQueryState::Empty => "暂无用量".to_owned(),
            HostQueryState::Connecting => "连接中，暂缺数据".to_owned(),
            HostQueryState::Offline => "离线，统计不完整".to_owned(),
            HostQueryState::Unsupported => "主机版本不支持统计".to_owned(),
            HostQueryState::Failed(error) => format!("查询失败：{error}"),
        };
        let (fg, bg) = match status {
            HostQueryState::Failed(_) | HostQueryState::Offline | HostQueryState::Unsupported => {
                (palette.sys_orange, palette.sys_orange_soft)
            }
            HostQueryState::Loading | HostQueryState::Connecting => {
                (palette.text_secondary, palette.pill_bg)
            }
            _ => (palette.sys_blue, palette.sys_blue_soft),
        };
        items = items.child(pill_badge(
            format!("{}：{}", host_label(state, host_id), label),
            fg,
            bg,
        ));
    }
    if dashboard.view == DashboardView::Day {
        for (host_id, status) in &dashboard.day_status {
            let label = match status {
                HostQueryState::Loading => "日明细读取中".to_owned(),
                HostQueryState::Ready => "日明细已读取".to_owned(),
                HostQueryState::Empty => "当日无明细".to_owned(),
                HostQueryState::Connecting => "连接中，日明细暂缺".to_owned(),
                HostQueryState::Offline => "离线，日明细暂缺".to_owned(),
                HostQueryState::Unsupported => "主机版本不支持日明细".to_owned(),
                HostQueryState::Failed(error) => format!("日明细查询失败：{error}"),
            };
            let (fg, bg) = match status {
                HostQueryState::Failed(_)
                | HostQueryState::Offline
                | HostQueryState::Unsupported => (palette.sys_orange, palette.sys_orange_soft),
                HostQueryState::Loading | HostQueryState::Connecting => {
                    (palette.text_secondary, palette.pill_bg)
                }
                _ => (palette.sys_blue, palette.sys_blue_soft),
            };
            items = items.child(pill_badge(
                format!("{}：{label}", host_label(state, host_id)),
                fg,
                bg,
            ));
        }
    }
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(items)
        .into_any_element()
}

fn render_calendar(
    dashboard: &DashboardState,
    daily: &[UsageTotals],
    narrow: bool,
    width: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let (first, dates, _) =
        dashboard
            .date_range()
            .unwrap_or((dashboard.date, vec![dashboard.date], vec![0, 1]));
    match dashboard.view {
        DashboardView::Year => {
            render_heatmap(first, &dates, daily, dashboard, narrow, width, palette, cx)
        }
        DashboardView::Month => render_month(first, &dates, daily, dashboard, narrow, palette, cx),
        DashboardView::Week => render_week(first, &dates, daily, dashboard, narrow, palette, cx),
        DashboardView::Day => render_month(first, &dates, daily, dashboard, narrow, palette, cx),
    }
}

/// Cell size and gap that spread `columns` week columns across a dashboard
/// content area `width` px wide, never smaller than `CELL`.
fn heatmap_cell_size(width: f32, columns: usize) -> (f32, f32) {
    let available = width - 2.0 * HEAT_CARD_INSET - HEAT_LABEL_WIDTH - HEAT_LABEL_GAP;
    let pitch = available / columns.max(1) as f32;
    let gap = (pitch * 0.18).round().clamp(2.0, 6.0);
    let cell = (pitch - gap).floor().max(CELL);
    (cell, gap)
}

#[allow(clippy::too_many_arguments)]
fn render_heatmap(
    first: Date,
    dates: &[Date],
    daily: &[UsageTotals],
    dashboard: &DashboardState,
    narrow: bool,
    width: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let offset = usize::from(first.weekday().to_monday_zero_offset() as u8);
    let count = (offset + dates.len()).div_ceil(7);
    let (cell, gap) = heatmap_cell_size(width, count);
    let max = daily
        .iter()
        .map(|day| day.usage.total_tokens)
        .max()
        .unwrap_or(0);
    let day_at = |column: usize, row: usize| {
        let index = (column * 7 + row).checked_sub(offset)?;
        dates.get(index).map(|date| (index, *date))
    };
    let mut grid = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(HEAT_CARD_INSET - 1.0))
        .rounded(px(12.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline);
    grid = grid.child(
        div()
            .flex()
            .flex_row()
            .gap(px(HEAT_LABEL_GAP))
            .text_size(px(if narrow { 8.0 } else { 9.0 }))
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
                            .find(|(_, date)| date.day() == 1)
                            .map_or_else(String::new, |(_, date)| format!("{}月", date.month()));
                        div()
                            .w(px(cell))
                            .flex_shrink_0()
                            .child(div().w(px(26.0)).child(month))
                    })),
            ),
    );
    let mut columns = div().flex().flex_row().gap(px(gap));
    for column in 0..count {
        let mut cells = div().flex().flex_col().flex_shrink_0().gap(px(gap));
        for row in 0..7 {
            cells = cells.child(match day_at(column, row) {
                Some((index, date)) => {
                    let amount = daily.get(index).map_or(0, |item| item.usage.total_tokens);
                    day_cell(date, amount, max, dashboard.date == date, cell, palette, cx)
                        .into_any_element()
                }
                None => div().w(px(cell)).h(px(cell)).into_any_element(),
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
    grid = grid.child(
        div()
            .flex()
            .flex_row()
            .gap(px(HEAT_LABEL_GAP))
            .child(row_labels)
            .child(columns),
    );
    grid = grid.child(
        div()
            .flex()
            .flex_row()
            .justify_end()
            .items_center()
            .gap(px(4.0))
            .text_size(px(9.0))
            .text_color(palette.text_tertiary)
            .child("少")
            .children(
                palette
                    .heat
                    .map(|level| div().w(px(10.0)).h(px(10.0)).rounded(px(2.5)).bg(level)),
            )
            .child("多"),
    );
    div()
        .flex_1()
        .min_w_0()
        .overflow_x_scrollbar()
        .child(grid)
        .into_any_element()
}

fn render_month(
    first: Date,
    dates: &[Date],
    daily: &[UsageTotals],
    dashboard: &DashboardState,
    narrow: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let offset = usize::from(first.weekday().to_monday_zero_offset() as u8);
    let total = (offset + dates.len()).div_ceil(7) * 7;
    let max = daily
        .iter()
        .map(|day| day.usage.total_tokens)
        .max()
        .unwrap_or(0);
    let mut outer = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline)
        .when(!narrow, |el| el.flex_1().min_w_0());
    outer = outer.child(
        div().flex().flex_row().gap(px(5.0)).children(
            ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
                .into_iter()
                .map(|day| {
                    div()
                        .flex_1()
                        .text_center()
                        .text_size(px(10.0))
                        .text_color(palette.text_tertiary)
                        .child(day)
                }),
        ),
    );
    for row in 0..total.div_ceil(7) {
        let mut week = div().flex().flex_row().gap(px(5.0));
        for col in 0..7 {
            let index = row * 7 + col;
            let day_index = index.checked_sub(offset);
            if let Some(day_index) = day_index.filter(|index| *index < dates.len()) {
                let date = dates[day_index];
                let amount = daily
                    .get(day_index)
                    .map_or(0, |item| item.usage.total_tokens);
                week = week.child(month_day_cell(
                    date,
                    amount,
                    max,
                    dashboard.date == date,
                    palette,
                    cx,
                ));
            } else {
                week = week.child(div().flex_1().h(px(54.0)));
            }
        }
        outer = outer.child(week);
    }
    outer.into_any_element()
}

fn month_day_cell(
    date: Date,
    amount: u64,
    max: u64,
    selected: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Stateful<gpui::Div> {
    let tooltip = format!("{}：{} tokens", date, amount);
    let tip_pal = *palette;
    div()
        .id(format!("usage-month-day-{date}"))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .h(px(54.0))
        .justify_between()
        .p(px(5.0))
        .rounded(px(7.0))
        .cursor_pointer()
        .bg(heat_color(amount, max, palette))
        .when(selected, |el| el.border_1().border_color(palette.sys_blue))
        .focusable()
        .tooltip(move |_, app: &mut App| app.new(|_| UsageTooltip(tooltip.clone(), tip_pal)).into())
        .on_click(
            cx.listener(move |this, _, window, cx| this.dashboard_select_date(date, window, cx)),
        )
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(date.day().to_string()),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(palette.text_secondary)
                .child(format_tokens(amount)),
        )
}

fn render_week(
    first: Date,
    dates: &[Date],
    daily: &[UsageTotals],
    dashboard: &DashboardState,
    narrow: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let max = daily
        .iter()
        .map(|day| day.usage.total_tokens)
        .max()
        .unwrap_or(0)
        .max(1);
    let mut chart = div()
        .flex()
        .flex_row()
        .items_end()
        .gap(px(8.0))
        .h(px(220.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline)
        .when(!narrow, |el| el.flex_1().min_w_0());
    for (index, date) in dates.iter().copied().enumerate() {
        let amount = daily.get(index).map_or(0, |item| item.usage.total_tokens);
        let height = if amount == 0 {
            3.0
        } else {
            18.0 + 128.0 * (amount as f64 / max as f64).sqrt() as f32
        };
        chart = chart.child(
            div()
                .id(format!("usage-week-day-{index}"))
                .flex()
                .flex_col()
                .flex_1()
                .items_center()
                .justify_end()
                .gap(px(6.0))
                .cursor_pointer()
                .focusable()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.dashboard_select_date(date, window, cx)
                }))
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(palette.text_tertiary)
                        .child(format_tokens(amount)),
                )
                .child(div().w_full().h(px(height)).rounded(px(6.0)).bg(
                    if date == dashboard.date {
                        palette.sys_blue
                    } else {
                        with_alpha(palette.sys_blue, 0.36)
                    },
                ))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(palette.text_secondary)
                        .child(format!("{} {}", weekday_label(date), date.day())),
                ),
        );
    }
    let _ = first;
    chart.into_any_element()
}

fn day_cell(
    date: Date,
    amount: u64,
    max: u64,
    selected: bool,
    cell: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Stateful<gpui::Div> {
    let tooltip = format!("{}：{} tokens", date, amount);
    let tip_pal = *palette;
    div()
        .id(format!("usage-day-{}", date))
        .w(px(cell))
        .h(px(cell))
        .rounded(px(2.5))
        .cursor_pointer()
        .bg(heat_color(amount, max, palette))
        .when(selected, |el| el.border_1().border_color(palette.sys_blue))
        .focusable()
        .tooltip(move |_, app: &mut App| app.new(|_| UsageTooltip(tooltip.clone(), tip_pal)).into())
        .on_click(
            cx.listener(move |this, _, window, cx| this.dashboard_select_date(date, window, cx)),
        )
}

fn heat_color(amount: u64, max: u64, palette: &ThemePalette) -> gpui::Hsla {
    if amount == 0 || max == 0 {
        return palette.heat[0];
    }
    let ratio = amount as f64 / max as f64;
    if ratio < 0.2 {
        palette.heat[1]
    } else if ratio < 0.45 {
        palette.heat[2]
    } else if ratio < 0.75 {
        palette.heat[3]
    } else {
        palette.heat[4]
    }
}

fn render_selected_summary(
    dashboard: &DashboardState,
    daily: &[UsageTotals],
    stacked: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let index = dashboard
        .date_range()
        .ok()
        .and_then(|(_, dates, _)| dates.iter().position(|date| *date == dashboard.date));
    let totals = index
        .and_then(|index| daily.get(index).copied())
        .unwrap_or_default();
    let mut card = div()
        .flex()
        .flex_col()
        .when(!stacked, |el| el.flex_1())
        .min_w(px(210.0))
        .gap(px(10.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(dashboard.date.to_string())
                .child(weekday_label(dashboard.date)),
        )
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(22.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.sys_blue)
                .child(format!(
                    "{} tokens",
                    format_tokens(totals.usage.total_tokens)
                )),
        );
    for (label, value) in [
        ("输入 · 含缓存", totals.usage.input_tokens),
        ("输出", totals.usage.output_tokens),
        ("缓存读取", totals.usage.cache_read_tokens),
        ("缓存写入", totals.usage.cache_write_tokens),
    ] {
        card = card.child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .text_size(px(11.5))
                .text_color(palette.text_secondary)
                .child(label)
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_color(palette.text_primary)
                        .child(format_tokens(value)),
                ),
        );
    }
    card = card.child(control_button(
        "usage-open-day",
        "查看当天明细 →",
        palette,
        cx.listener(|this, _, window, cx| this.dashboard_set_view(DashboardView::Day, window, cx)),
    ));
    card.into_any_element()
}

struct RankRow {
    label: String,
    value: u64,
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

fn render_breakdowns(
    dashboard: &DashboardState,
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) -> AnyElement {
    let mut project_totals = BTreeMap::<(String, String), u64>::new();
    let mut agent_totals = HashMap::<Provider, u64>::new();
    for (host, summary) in &dashboard.summaries {
        for project in &summary.by_project {
            let path = project
                .project_path
                .as_deref()
                .unwrap_or("未知路径")
                .to_owned();
            let total = project_totals
                .entry((host_label(state, host), path))
                .or_default();
            *total = total.saturating_add(project.totals.usage.total_tokens);
        }
        for agent in &summary.by_agent {
            let total = agent_totals.entry(agent.provider).or_default();
            *total = total.saturating_add(agent.totals.usage.total_tokens);
        }
    }
    let project_card = render_rank_card(
        "按项目用量分布",
        "占比进度条",
        project_totals
            .into_iter()
            .map(|((host, path), total)| RankRow {
                label: format!("{host} · {path}"),
                value: total,
                bar_color: palette.sys_blue,
                brand: None,
            })
            .collect(),
        palette,
    );
    let agent_card = render_rank_card(
        "按 Agent 用量分布",
        "按品牌区分",
        agent_totals
            .into_iter()
            .map(|(provider, total)| RankRow {
                label: provider_label(provider).to_owned(),
                value: total,
                bar_color: provider_bar_color(provider, palette),
                brand: Some((
                    provider_brand(provider),
                    provider_brand_hex(provider, palette),
                )),
            })
            .collect(),
        palette,
    );
    if narrow {
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(project_card)
            .child(agent_card)
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_row()
            .gap(px(10.0))
            .child(project_card)
            .child(agent_card)
            .into_any_element()
    }
}

fn render_rank_card(
    title: &'static str,
    subtitle: &'static str,
    mut items: Vec<RankRow>,
    palette: &ThemePalette,
) -> AnyElement {
    items.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.label.cmp(&b.label)));
    let top = items.len().min(6);
    let max = items.first().map_or(1, |row| row.value.max(1));
    let sum = items
        .iter()
        .fold(0u64, |sum, row| sum.saturating_add(row.value));
    let mut card = inset_group(palette)
        .flex_1()
        .min_w_0()
        .gap(px(9.0))
        .p(px(14.0))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(subtitle),
                ),
        );
    if items.is_empty() {
        card = card.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.text_tertiary)
                .child("暂无分布数据"),
        );
    }
    for row in items.into_iter().take(top) {
        let rel_pct = row.value as f64 / max as f64 * 100.0;
        let share_pct = if sum == 0 {
            0
        } else {
            (row.value as f64 / sum as f64 * 100.0).round() as u64
        };
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(11.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .flex_1()
                                .min_w_0()
                                .when_some(row.brand, |el, (brand, hex)| {
                                    el.child(icons::brand_icon(brand, 14.0, hex, false))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .text_color(palette.text_primary)
                                        .child(row.label),
                                ),
                        )
                        .child(
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(10.5))
                                .text_color(palette.text_secondary)
                                .child(format!("{} · {}%", format_tokens(row.value), share_pct)),
                        ),
                )
                .child(capsule_bar(
                    None,
                    5.5,
                    rel_pct,
                    row.bar_color,
                    palette.ring_track,
                )),
        );
    }
    card.into_any_element()
}

fn render_day_details(
    dashboard: &DashboardState,
    state: &AppState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut rows = Vec::new();
    for (host, page) in &dashboard.day_pages {
        for item in &page.items {
            rows.push((
                host_label(state, host),
                item.project_path
                    .as_deref()
                    .unwrap_or("未知路径")
                    .to_owned(),
                provider_label(item.provider).to_owned(),
                item.totals,
            ));
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.3.usage.total_tokens));
    let mut card = inset_group(palette)
        .min_w_0()
        .gap(px(7.0))
        .p(px(14.0))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(format!("{} · 用量明细", dashboard.date)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child("主机 · 项目 · Agent · Token"),
                ),
        );
    if rows.is_empty() {
        let loading = dashboard
            .day_status
            .values()
            .any(|status| *status == HostQueryState::Loading);
        let failure = dashboard
            .day_status
            .values()
            .find_map(|status| match status {
                HostQueryState::Failed(error) => Some(error.as_str()),
                _ => None,
            });
        let label = if let Some(error) = failure {
            format!("日明细读取失败：{error}")
        } else if loading {
            "正在读取日明细…".to_owned()
        } else {
            "这一天没有可显示的明细".to_owned()
        };
        card = card.child(
            div()
                .py(px(12.0))
                .text_size(px(11.5))
                .text_color(palette.text_tertiary)
                .child(label),
        );
    }
    for (index, (host, project, provider, totals)) in rows.into_iter().enumerate() {
        card = card.child(
            div()
                .id(format!("usage-detail-row-{index}"))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(palette.hairline)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(palette.text_primary)
                                .text_ellipsis()
                                .child(project),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(palette.text_tertiary)
                                .child(format!("{host} · {provider}")),
                        ),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(11.5))
                        .text_color(palette.text_primary)
                        .child(format_tokens(totals.usage.total_tokens)),
                ),
        );
    }
    for (host, page) in &dashboard.day_pages {
        if page.next_after.is_some() {
            let host_id = host.clone();
            card = card.child(control_button(
                format!("usage-day-more-{host}"),
                format!("{}：加载更多明细", host_label(state, host)),
                palette,
                cx.listener(move |this, _, _, cx| this.dashboard_load_more(&host_id, cx)),
            ));
        }
    }
    card.into_any_element()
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
        HostFilter::All => "全部主机".to_owned(),
        HostFilter::Local => "本机".to_owned(),
        HostFilter::Remote(id) => host_label(state, id),
    }
}

fn selected_project_label(dashboard: &DashboardState, state: &AppState) -> String {
    match &dashboard.project_filter {
        ProjectFilter::All => "全部项目".to_owned(),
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

struct SharedStringId;

impl SharedStringId {
    fn view(view: DashboardView) -> String {
        format!("usage-view-{}", view.label())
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
    fn usage_ratios_computes_cache_hit_output_share_and_non_cached_input() {
        let (hit, out_share, non_cached) = usage_ratios(UsageAmounts {
            input_tokens: 1000,
            output_tokens: 250,
            cache_read_tokens: 750,
            cache_write_tokens: 50,
            total_tokens: 1250,
        });
        assert!((hit - 75.0).abs() < 1e-6);
        assert!((out_share - 20.0).abs() < 1e-6);
        // New input, cache reads, cache writes and output add up to the total.
        assert_eq!(non_cached, 200);
        assert_eq!(non_cached + 750 + 50 + 250, 1250);

        let (z_hit, z_out, z_nc) = usage_ratios(UsageAmounts::default());
        assert_eq!((z_hit, z_out, z_nc), (0.0, 0.0, 0));
    }
}
