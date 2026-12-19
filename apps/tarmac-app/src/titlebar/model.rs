//! Titlebar usage/quota and system stats models (ported from `apps/desktop/src/panels.ts`
//! & `panels.test.ts`).

use tarmac_proto::{
    ContextUsage, Provider, RateLimitSource, RateWindow, SessionInfo, SystemSample, UsageScope,
};
use tarmac_sys::env::TitlebarStyle;

use crate::time::{format_clock, format_datetime};

pub const TITLEBAR_DRAG_THRESHOLD: f32 = 3.0;

pub fn exceeds_drag_threshold(dx: f32, dy: f32) -> bool {
    dx * dx + dy * dy >= TITLEBAR_DRAG_THRESHOLD * TITLEBAR_DRAG_THRESHOLD
}

pub const fn shows_client_window_controls(style: TitlebarStyle, client_decorated: bool) -> bool {
    match style {
        TitlebarStyle::WindowsHitTest => true,
        TitlebarStyle::LinuxClient => client_decorated,
        TitlebarStyle::MacOsTrafficLights => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaWindowView {
    pub period: String,
    pub used_percent: u64,
    pub reset: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextModel {
    pub used_tokens: u64,
    pub limit_tokens: Option<u64>,
    pub used_percent: Option<f64>,
    pub used_label: String,
    pub limit_label: Option<String>,
    pub remain_label: Option<String>,
    pub compact_pill: String,
    pub warn_compact: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenUsageView {
    pub label: String,
    pub detail: String,
    pub available: bool,
    pub compact_total: String,
    pub observed: bool,
    pub total_tokens: u64,
    pub non_cached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cache_hit_percent: Option<f64>,
    pub context: Option<ContextModel>,
    pub windows: Vec<QuotaWindowView>,
    pub rate_source_label: Option<&'static str>,
    pub rate_observed_at: Option<String>,
    pub limits: Option<String>,
    pub limits_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SystemModel {
    pub clock: Option<String>,
    pub cpu: Option<String>,
    pub cpu_percent: Option<u64>,
    pub cpu_tone: Option<Tone>,
    pub mem: String,
    pub mem_percent: u64,
    pub mem_used_gib: f64,
    pub mem_total_gib: f64,
    pub cores: u32,
    pub mem_tone: Option<Tone>,
    pub net: Option<String>,
    pub net_down: Option<String>,
    pub net_up: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsVisibility {
    pub show_context: bool,
    pub show_tokens: bool,
    pub show_quota: bool,
    pub show_cpu: bool,
    pub show_mem: bool,
    pub show_net: bool,
}

/// Width hiding rules matching `style.css` / Apple titlebar progressive hiding.
pub fn visible_stats(width_px: f32) -> StatsVisibility {
    StatsVisibility {
        show_context: width_px > 660.0,
        show_tokens: width_px > 760.0,
        show_quota: width_px > 920.0,
        show_cpu: width_px > 880.0,
        show_mem: width_px > 1000.0,
        show_net: width_px > 1180.0,
    }
}

pub fn build_context_model(ctx: &ContextUsage) -> ContextModel {
    let limit = ctx.limit_tokens.filter(|&l| l > 0);
    let pct = ctx
        .used_percent
        .filter(|p| p.is_finite() && (0.0..=100.0).contains(p))
        .or_else(|| limit.map(|l| ((ctx.used_tokens as f64 / l as f64) * 100.0).clamp(0.0, 100.0)));
    let used_label = format_compact_tokens(ctx.used_tokens);
    let limit_label = limit.map(format_compact_tokens);
    let remain_label = limit.map(|l| format_compact_tokens(l.saturating_sub(ctx.used_tokens)));
    let compact_pill = match pct {
        Some(p) => format!("{}%", p.round() as u64),
        None => used_label.clone(),
    };
    ContextModel {
        used_tokens: ctx.used_tokens,
        limit_tokens: limit,
        used_percent: pct,
        used_label,
        limit_label,
        remain_label,
        compact_pill,
        warn_compact: pct.is_some_and(|p| p >= 85.0),
    }
}

fn load_tone(percent: u64) -> Option<Tone> {
    if percent < 70 {
        None
    } else if percent < 90 {
        Some(Tone::Warn)
    } else {
        Some(Tone::Danger)
    }
}

pub fn format_compact_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let (divisor, suffix) = if n < 1_000_000 {
        (1_000.0, 'K')
    } else if n < 1_000_000_000 {
        (1_000_000.0, 'M')
    } else {
        (1_000_000_000.0, 'B')
    };
    let scaled = (n as f64 / divisor * 10.0).round() / 10.0;
    if (scaled.fract()).abs() < f64::EPSILON {
        format!("{}{suffix}", scaled as u64)
    } else {
        format!("{scaled:.1}{suffix}")
    }
}

pub fn format_grouped(mut n: u64) -> String {
    let mut parts = Vec::new();
    while n >= 1_000 {
        parts.push(format!("{:03}", n % 1_000));
        n /= 1_000;
    }
    parts.push(n.to_string());
    parts.reverse();
    parts.join(",")
}

/// Four-character width rate formatting matching `panels.ts` `formatRate`.
pub fn format_rate(bytes_per_second: f64) -> String {
    let mut value = bytes_per_second.max(0.0) / 1024.0;
    let mut unit = 'K';
    for next in ['M', 'G'] {
        if value < 999.5 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    let num = if value < 9.95 {
        format!("{value:.1}")
    } else {
        format!("{}", value.round() as u64)
    };
    format!("{num:>3}{unit}")
}

fn window_period(w: &RateWindow) -> String {
    if let Some(period) = &w.period
        && !period.is_empty()
    {
        return period.clone();
    }
    if w.window_minutes.is_multiple_of(1440) {
        format!("{}d", w.window_minutes / 1440)
    } else if w.window_minutes.is_multiple_of(60) {
        format!("{}h", w.window_minutes / 60)
    } else {
        format!("{}m", w.window_minutes)
    }
}

fn format_reset(resets_at_sec: i64, now_ms: i64) -> String {
    let diff_ms = resets_at_sec.saturating_mul(1_000) - now_ms;
    let minutes = if diff_ms <= 0 {
        0
    } else {
        (diff_ms + 59_999) / 60_000
    };
    if minutes <= 0 {
        return "待更新".to_owned();
    }
    let days = minutes / 1440;
    let hours = (minutes % 1440) / 60;
    let rest = minutes % 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{rest}m")
    } else {
        format!("{rest}m")
    }
}

pub fn token_usage_model(
    info: Option<&SessionInfo>,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> Option<TokenUsageView> {
    let info = info?;
    if !info.alive {
        return None;
    }
    let current = info.foreground.as_ref()?;
    let provider = current.provider?;
    if !matches!(
        provider,
        Provider::Claude | Provider::Codex | Provider::Kimi | Provider::Agy
    ) {
        return None;
    }

    let valid_usage = info.usage.as_ref().filter(|usage| {
        usage.provider == provider
            && usage.agent_run_id == current.pid.to_string()
            && info
                .agent
                .as_ref()
                .is_none_or(|agent| usage.agent_session_id == agent.agent_session_id)
    });

    let Some(usage) = valid_usage else {
        if provider != Provider::Claude {
            return None;
        }
        return Some(TokenUsageView {
            label: "Token · 暂无数据".to_owned(),
            detail: info
                .usage_error
                .clone()
                .unwrap_or_else(|| "等待当前会话的用量数据".to_owned()),
            available: false,
            compact_total: "—".to_owned(),
            observed: false,
            total_tokens: 0,
            non_cached_input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            cache_hit_percent: None,
            context: None,
            windows: Vec::new(),
            rate_source_label: None,
            rate_observed_at: None,
            limits: None,
            limits_detail: None,
        });
    };

    let compact = format_compact_tokens(usage.total_tokens);
    let observed = usage.scope == Some(UsageScope::Observed);
    let label = format!(
        "Token {compact}{}",
        if observed { "（接入后）" } else { "" }
    );
    let cached_total = usage
        .cache_read_tokens
        .saturating_add(usage.cache_write_tokens);
    let non_cached_input_tokens = usage.input_tokens.saturating_sub(cached_total);
    let cache_hit_percent = (usage.input_tokens > 0).then(|| {
        ((usage.cache_read_tokens as f64 / usage.input_tokens as f64) * 100.0).clamp(0.0, 100.0)
    });
    let context = usage.context.as_ref().map(build_context_model);
    let detail = [
        format!(
            "{}：{} tokens",
            if observed {
                "接入后已捕获请求累计（不含历史与缺失事件）"
            } else {
                "当前会话累计"
            },
            format_grouped(usage.total_tokens)
        ),
        format!("输入（含缓存）：{}", format_grouped(usage.input_tokens)),
        format!("输出：{}", format_grouped(usage.output_tokens)),
        format!("缓存读取：{}", format_grouped(usage.cache_read_tokens)),
        format!("缓存写入：{}", format_grouped(usage.cache_write_tokens)),
    ]
    .join("\n");

    let mut windows_out = Vec::new();
    let mut detail_lines = Vec::new();
    let mut rate_source_label = None;
    let mut rate_observed_at = None;
    if let Some(limits) = &usage.rate_limits {
        let valid_windows: Vec<&RateWindow> = limits
            .windows
            .iter()
            .filter(|w| {
                (w.window_minutes > 0 || w.period.as_ref().is_some_and(|p| !p.is_empty()))
                    && w.used_percent.is_finite()
                    && (0.0..=100.0).contains(&w.used_percent)
                    && w.resets_at > 0
            })
            .collect();

        if !valid_windows.is_empty() {
            let source_label = match limits.source {
                Some(RateLimitSource::Account) => "账户配额（来自账户接口）",
                Some(RateLimitSource::Shared) => "账户配额（同一账户其他会话记录的快照）",
                None => "账户配额（当前会话记录的快照）",
            };
            rate_source_label = Some(source_label);
            rate_observed_at = Some(limits.observed_at.clone());
            detail_lines.push(source_label.to_owned());
            for w in valid_windows {
                let period = window_period(w);
                let pct = w.used_percent.round() as u64;
                let reset = format_reset(w.resets_at, now_ms);
                let tone = if w.used_percent < 50.0 {
                    Tone::Ok
                } else if w.used_percent < 80.0 {
                    Tone::Warn
                } else {
                    Tone::Danger
                };
                detail_lines.push(format!(
                    "{period} 已用 {pct}%：{} 复位",
                    format_datetime(w.resets_at * 1_000, utc_offset_minutes)
                ));
                windows_out.push(QuotaWindowView {
                    period,
                    used_percent: pct,
                    reset,
                    tone,
                });
            }
            detail_lines.push(format!("数据时间：{}", limits.observed_at));
            detail_lines.push("倒计时到零后等待新快照，不推算剩余额度".to_owned());
        }
    }

    let limits_str = if windows_out.is_empty() {
        "配额 · 暂无数据".to_owned()
    } else {
        windows_out
            .iter()
            .map(|w| format!("{} 已用 {}% · {}", w.period, w.used_percent, w.reset))
            .collect::<Vec<_>>()
            .join(" ｜ ")
    };
    let limits_detail = if windows_out.is_empty() {
        "当前会话尚无可用的配额快照".to_owned()
    } else {
        detail_lines.join("\n")
    };

    Some(TokenUsageView {
        label,
        detail,
        available: true,
        compact_total: compact,
        observed,
        total_tokens: usage.total_tokens,
        non_cached_input_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        output_tokens: usage.output_tokens,
        cache_hit_percent,
        context,
        windows: windows_out,
        rate_source_label,
        rate_observed_at,
        limits: Some(limits_str),
        limits_detail: Some(limits_detail),
    })
}

fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let abs = minutes.abs();
    format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
}

pub fn system_model(previous: Option<&SystemSample>, sample: &SystemSample) -> SystemModel {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let offset = sample.utc_offset.filter(|&m| m.abs() <= 16 * 60);
    let clock = offset.map(|m| format_clock(sample.at as i64, m));

    let d_total = previous.map_or(0, |p| sample.cpu_total.saturating_sub(p.cpu_total));
    let cpu_percent = (d_total > 0).then(|| {
        let d_idle = sample
            .cpu_idle
            .saturating_sub(previous.expect("previous checked").cpu_idle);
        let busy = 1.0 - (d_idle as f64 / d_total as f64);
        (busy * 100.0).round().clamp(0.0, 100.0) as u64
    });

    let used = sample.mem_total.saturating_sub(sample.mem_available);
    let mem_percent = if sample.mem_total > 0 {
        ((used as f64 / sample.mem_total as f64) * 100.0).round() as u64
    } else {
        0
    };

    let seconds = previous
        .map(|p| sample.at.saturating_sub(p.at) as f64 / 1000.0)
        .unwrap_or(0.0);
    let net_rates = match (previous.and_then(|p| p.net.as_ref()), &sample.net) {
        (Some(p_net), Some(s_net)) if seconds > 0.0 => {
            let down = s_net.rx.saturating_sub(p_net.rx) as f64 / seconds;
            let up = s_net.tx.saturating_sub(p_net.tx) as f64 / seconds;
            Some((down, up))
        }
        _ => None,
    };

    let mut detail = vec![
        format!(
            "CPU {}（{} 核）",
            cpu_percent.map_or_else(|| "采样中".to_owned(), |p| format!("{p}%")),
            sample.cores
        ),
        format!(
            "内存 已用 {:.1} GiB / 共 {:.1} GiB（{mem_percent}%）",
            used as f64 / GIB,
            sample.mem_total as f64 / GIB
        ),
    ];
    if let (Some(c), Some(off)) = (&clock, offset) {
        detail.push(format!("时间 {c}（{}）", format_offset(off)));
    }
    detail.push(match (&sample.net, net_rates) {
        (Some(_), Some((down, up))) => format!(
            "网络 每秒 下载 {}B 上传 {}B，不含回环与虚拟网卡",
            format_rate(down).trim(),
            format_rate(up).trim()
        ),
        (Some(_), None) => "网络 每秒采样中，不含回环与虚拟网卡".to_owned(),
        (None, _) => "网络 此平台未采集".to_owned(),
    });

    SystemModel {
        clock,
        cpu: cpu_percent.map(|p| format!("{p:>3}%")),
        cpu_percent,
        cpu_tone: cpu_percent.and_then(load_tone),
        mem: format!(
            "{:.1}/{:.1}G",
            used as f64 / GIB,
            sample.mem_total as f64 / GIB
        ),
        mem_percent,
        mem_used_gib: used as f64 / GIB,
        mem_total_gib: sample.mem_total as f64 / GIB,
        cores: sample.cores,
        mem_tone: load_tone(mem_percent),
        net: net_rates.map(|(down, up)| format!("↓{} ↑{}", format_rate(down), format_rate(up))),
        net_down: net_rates.map(|(down, _)| format_rate(down).trim().to_owned()),
        net_up: net_rates.map(|(_, up)| format_rate(up).trim().to_owned()),
        detail: detail.join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::parse_iso_ms;
    use tarmac_proto::{
        AgentView, Foreground, HistoryView, HookHealth, NetCounters, RateLimits, TokenUsage,
    };

    fn info_with_usage(usage: Option<TokenUsage>) -> SessionInfo {
        SessionInfo {
            session_id: "s".to_owned(),
            instance_id: "i".to_owned(),
            pid: 42,
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
            cwd: "/p/start".to_owned(),
            cols: 80,
            rows: 24,
            alive: true,
            exit_code: None,
            error: None,
            foreground: Some(Foreground {
                pid: 43,
                name: "codex".to_owned(),
                cwd: "/p/my-app".to_owned(),
                provider: Some(Provider::Codex),
                profile: None,
            }),
            shell_takeover: None,
            usage,
            usage_error: None,
            agent: None,
            hooks: HookHealth {
                configured: false,
                verified: false,
                source: None,
                config_error: None,
                last_success_at: None,
                error: None,
            },
            history: HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: None,
                display_note: None,
            },
            origin: None,
            title: None,
            restore: None,
        }
    }

    #[test]
    fn token_usage_compact_isolation_and_quota_windows() {
        let usage = TokenUsage {
            provider: Provider::Codex,
            agent_session_id: "a".to_owned(),
            agent_run_id: "43".to_owned(),
            input_tokens: 1_200_000,
            output_tokens: 34_567,
            cache_read_tokens: 800_000,
            cache_write_tokens: 0,
            total_tokens: 1_234_567,
            scope: None,
            rate_limits: None,
            context: None,
        };
        let model = token_usage_model(Some(&info_with_usage(Some(usage.clone()))), 0, 0).unwrap();
        assert_eq!(model.label, "Token 1.2M");
        assert!(model.detail.contains("1,234,567 tokens"));
        assert!(model.detail.contains("输入（含缓存）：1,200,000"));
        assert!(model.detail.contains("缓存读取：800,000"));

        let mut wrong_run = usage.clone();
        wrong_run.agent_run_id = "old".to_owned();
        assert!(token_usage_model(Some(&info_with_usage(Some(wrong_run))), 0, 0).is_none());

        let mut foreign_sess = info_with_usage(Some(usage));
        foreign_sess.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "other".to_owned(),
            agent_run_id: "43".to_owned(),
            activity: tarmac_proto::Activity::Working,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
            model: None,
            reasoning_effort: None,
        });
        assert!(token_usage_model(Some(&foreign_sess), 0, 0).is_none());

        let now = parse_iso_ms("2026-11-19T12:00:00Z").unwrap();
        let kimi = SessionInfo {
            foreground: Some(Foreground {
                pid: 43,
                name: "kimi".to_owned(),
                cwd: "/p".to_owned(),
                provider: Some(Provider::Kimi),
                profile: None,
            }),
            ..info_with_usage(Some(TokenUsage {
                provider: Provider::Kimi,
                agent_session_id: "a".to_owned(),
                agent_run_id: "43".to_owned(),
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 120,
                scope: None,
                rate_limits: Some(RateLimits {
                    observed_at: "2026-11-19T12:00:00Z".to_owned(),
                    source: Some(RateLimitSource::Account),
                    windows: vec![
                        RateWindow {
                            window_minutes: 300,
                            period: None,
                            used_percent: 7.0,
                            resets_at: now / 1000 + 3600,
                        },
                        RateWindow {
                            window_minutes: 0,
                            period: Some("月".to_owned()),
                            used_percent: 33.0,
                            resets_at: now / 1000 + 11 * 86400,
                        },
                        RateWindow {
                            window_minutes: 0,
                            period: None,
                            used_percent: 50.0,
                            resets_at: now / 1000 + 3600,
                        },
                    ],
                }),
                context: None,
            }))
        };
        let km = token_usage_model(Some(&kimi), now, 0).unwrap();
        assert_eq!(
            km.limits.as_deref(),
            Some("5h 已用 7% · 1h0m ｜ 月 已用 33% · 11d0h")
        );
        assert!(
            km.limits_detail
                .as_deref()
                .unwrap()
                .starts_with("账户配额（来自账户接口）")
        );
    }

    #[test]
    fn rates_and_system_figures_match_two_sample_contract() {
        for (bytes, expected) in [
            (0.0, "0.0K"),
            (512.0, "0.5K"),
            (85.0 * 1024.0, " 85K"),
            (999.0 * 1024.0, "999K"),
            (1000.0 * 1024.0, "1.0M"),
            (12.3 * 1024.0 * 1024.0, " 12M"),
            (2.0 * 1024.0 * 1024.0 * 1024.0, "2.0G"),
        ] {
            assert_eq!(format_rate(bytes), expected);
        }

        const GIB: u64 = 1024 * 1024 * 1024;
        let first = SystemSample {
            at: 10_000,
            utc_offset: Some(-210),
            cores: 8,
            cpu_idle: 1000,
            cpu_total: 2000,
            mem_total: 32 * GIB,
            mem_available: 22 * GIB,
            net: Some(NetCounters { rx: 0, tx: 0 }),
        };
        let lone = system_model(None, &first);
        assert_eq!(lone.cpu, None);
        assert_eq!(lone.net, None);
        assert_eq!(lone.mem, "10.0/32.0G");

        let next = SystemSample {
            at: 12_000,
            utc_offset: Some(-210),
            cores: 8,
            cpu_idle: 1100,
            cpu_total: 3000,
            mem_total: 32 * GIB,
            mem_available: 2 * GIB,
            net: Some(NetCounters {
                rx: 2 * 1_572_864,
                tx: 2 * 85 * 1024,
            }),
        };
        let m = system_model(Some(&first), &next);
        assert_eq!(m.cpu.as_deref(), Some(" 90%"));
        assert_eq!(m.cpu_tone, Some(Tone::Danger));
        assert_eq!(m.mem_tone, Some(Tone::Danger));
        assert_eq!(m.net.as_deref(), Some("↓1.5M ↑ 85K"));
        assert!(m.detail.contains("CPU 90%（8 核）"));
    }

    #[test]
    fn titlebar_drag_threshold_and_window_controls_visibility() {
        assert!(!exceeds_drag_threshold(0.0, 0.0));
        assert!(!exceeds_drag_threshold(2.9, 0.0));
        assert!(!exceeds_drag_threshold(2.0, 2.0)); // 8 < 9
        assert!(exceeds_drag_threshold(3.0, 0.0));
        assert!(exceeds_drag_threshold(0.0, -3.0));
        assert!(exceeds_drag_threshold(2.2, 2.2)); // 9.68 >= 9

        assert!(shows_client_window_controls(
            TitlebarStyle::WindowsHitTest,
            true
        ));
        assert!(shows_client_window_controls(
            TitlebarStyle::WindowsHitTest,
            false
        ));
        assert!(shows_client_window_controls(
            TitlebarStyle::LinuxClient,
            true
        ));
        assert!(!shows_client_window_controls(
            TitlebarStyle::LinuxClient,
            false
        ));
        assert!(!shows_client_window_controls(
            TitlebarStyle::MacOsTrafficLights,
            true
        ));
        assert!(!shows_client_window_controls(
            TitlebarStyle::MacOsTrafficLights,
            false
        ));
    }

    #[test]
    fn context_model_handles_known_limit_warning_and_unknown_limit_fallback() {
        let with_limit = build_context_model(&ContextUsage {
            used_tokens: 176_000,
            limit_tokens: Some(200_000),
            used_percent: None,
        });
        assert_eq!(with_limit.compact_pill, "88%");
        assert!(with_limit.warn_compact);
        assert_eq!(with_limit.limit_label.as_deref(), Some("200K"));
        assert_eq!(with_limit.remain_label.as_deref(), Some("24K"));

        let unknown_limit = build_context_model(&ContextUsage {
            used_tokens: 14_304,
            limit_tokens: None,
            used_percent: None,
        });
        assert_eq!(unknown_limit.used_percent, None);
        assert_eq!(unknown_limit.compact_pill, "14.3K");
        assert!(!unknown_limit.warn_compact);

        let narrow = visible_stats(700.0);
        assert!(narrow.show_context);
        assert!(!narrow.show_tokens);
        assert!(!narrow.show_quota);
        assert!(!narrow.show_cpu);

        let wide = visible_stats(1280.0);
        assert!(wide.show_context && wide.show_tokens && wide.show_quota);
        assert!(wide.show_cpu && wide.show_mem && wide.show_net);
    }
}
