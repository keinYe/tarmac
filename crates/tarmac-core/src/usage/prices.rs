//! Official API list prices, built into each release and never fetched. They turn stored token
//! counts into a dollar value for comparison; they are not what a subscription is billed.
//!
//! Every price was read from its vendor's page on [`PRICES_AS_OF`]:
//! - Claude: <https://platform.claude.com/docs/en/about-claude/pricing>
//! - OpenAI: <https://developers.openai.com/api/docs/pricing>
//! - Kimi: <https://platform.kimi.ai/docs/pricing/chat>, with the Kimi Code model names from
//!   <https://www.kimi.com/code/docs/en/kimi-code/models.html>
//! - Gemini: <https://ai.google.dev/gemini-api/docs/pricing> (text prices)
//!
//! A model without a price there is left out, and its usage stays unpriced.

use tarmac_agents::usage::history::RecordTime;

use super::StoredUsage;

pub(super) const PRICES_AS_OF: &str = "2026-12-27";
/// Midnight UTC of [`PRICES_AS_OF`]: the price of a record whose date is unknown.
const AS_OF_MS: i64 = 1_798_329_600_000;
const YEAR_2027_MS: i64 = 1_798_761_600_000;

/// Thousandths of a dollar per million tokens.
#[derive(Debug, Clone, Copy)]
struct Rates {
    input: u64,
    cache_read: u64,
    /// The default cache lifetime. Equal to `input` where writes have no price of their own.
    cache_write: u64,
    cache_write_1h: u64,
    output: u64,
}

#[derive(Debug)]
struct Price {
    /// The API model ID first, then other names for the same model in agent logs.
    models: &'static [&'static str],
    rates: Rates,
    /// Rates for a whole request whose input, cache included, is longer than this.
    long: Option<(u64, Rates)>,
    /// Multiplies every rate in fast mode.
    fast: Option<u64>,
    /// An announced change: from this time on, these rates apply.
    change: Option<(i64, Rates)>,
}

impl Price {
    const fn or_longer_than(mut self, tokens: u64, rates: Rates) -> Self {
        self.long = Some((tokens, rates));
        self
    }

    const fn fast(mut self, multiplier: u64) -> Self {
        self.fast = Some(multiplier);
        self
    }

    const fn from(mut self, at: i64, rates: Rates) -> Self {
        self.change = Some((at, rates));
        self
    }
}

const fn rates(
    input: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
    output: u64,
) -> Rates {
    Rates {
        input,
        cache_read,
        cache_write,
        cache_write_1h,
        output,
    }
}

const fn price(models: &'static [&'static str], rates: Rates) -> Price {
    Price {
        models,
        rates,
        long: None,
        fast: None,
        change: None,
    }
}

/// OpenAI's long-context rates are double the input and cache rates and 1.5 times the output.
/// Codex logs do not tell its 12-hour cache writes apart, so all count at the 30-minute rate.
const fn openai(
    models: &'static [&'static str],
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
) -> Price {
    price(
        models,
        rates(input, cache_read, cache_write, cache_write, output),
    )
    .or_longer_than(
        272_000,
        rates(
            input * 2,
            cache_read * 2,
            cache_write * 2,
            cache_write * 2,
            output * 3 / 2,
        ),
    )
}

/// Models without separately priced cache writes.
const fn unwritten(
    models: &'static [&'static str],
    input: u64,
    cache_read: u64,
    output: u64,
) -> Price {
    price(models, rates(input, cache_read, input, input, output))
}

const PRICES: &[Price] = &[
    price(
        &["claude-fable-5-2"],
        rates(8000, 200, 10_000, 16_000, 40_000),
    )
    .fast(2),
    price(
        &["claude-mythos-5-2"],
        rates(8000, 200, 10_000, 16_000, 40_000),
    )
    .fast(2),
    price(
        &["claude-fable-5-1"],
        rates(10_000, 250, 12_500, 20_000, 50_000),
    ),
    price(
        &["claude-mythos-5-1"],
        rates(10_000, 250, 12_500, 20_000, 50_000),
    ),
    price(
        &["claude-fable-5"],
        rates(10_000, 1000, 12_500, 20_000, 50_000),
    ),
    price(
        &["claude-mythos-5"],
        rates(10_000, 1000, 12_500, 20_000, 50_000),
    ),
    price(&["claude-opus-5-6"], rates(4000, 200, 5000, 8000, 20_000)).fast(2),
    price(&["claude-opus-5-5"], rates(4000, 200, 5000, 8000, 20_000)).fast(2),
    price(&["claude-opus-5"], rates(5000, 500, 6250, 10_000, 25_000)).fast(2),
    price(&["claude-opus-4-8"], rates(5000, 500, 6250, 10_000, 25_000)),
    price(&["claude-opus-4-7"], rates(5000, 500, 6250, 10_000, 25_000)),
    price(&["claude-opus-4-6"], rates(5000, 500, 6250, 10_000, 25_000)),
    price(
        &["claude-opus-4-5-20251101", "claude-opus-4-5"],
        rates(5000, 500, 6250, 10_000, 25_000),
    ),
    price(
        &["claude-opus-4-1-20250805"],
        rates(15_000, 1500, 18_750, 30_000, 75_000),
    ),
    price(
        &["claude-opus-4-20250514"],
        rates(15_000, 1500, 18_750, 30_000, 75_000),
    ),
    price(&["claude-sonnet-5-6"], rates(2000, 100, 2500, 4000, 10_000)),
    price(&["claude-sonnet-5-5"], rates(2000, 100, 2500, 4000, 10_000)),
    price(&["claude-sonnet-5"], rates(2000, 200, 2500, 4000, 10_000)),
    price(&["claude-sonnet-4-6"], rates(3000, 300, 3750, 6000, 15_000)),
    price(
        &["claude-sonnet-4-5-20250929", "claude-sonnet-4-5"],
        rates(3000, 300, 3750, 6000, 15_000),
    ),
    price(
        &["claude-sonnet-4-20250514"],
        rates(3000, 300, 3750, 6000, 15_000),
    ),
    price(&["claude-haiku-5-5"], rates(100, 10, 125, 200, 500))
        .or_longer_than(100_000, rates(500, 50, 625, 1000, 2500)),
    price(
        &["claude-haiku-4-5-20251001"],
        rates(1000, 100, 1250, 2000, 5000),
    ),
    openai(&["gpt-6.3-astra"], 8000, 400, 10_000, 40_000),
    openai(&["gpt-6.2-astra"], 8000, 400, 10_000, 40_000),
    openai(&["gpt-6.2-sol"], 2000, 100, 2500, 10_000),
    openai(&["gpt-6.1-sol"], 2000, 100, 2500, 10_000),
    openai(&["gpt-6.1-terra"], 1000, 50, 1250, 5000),
    openai(&["gpt-6-astra"], 10_000, 1000, 12_500, 50_000),
    openai(&["gpt-6-sol"], 2000, 200, 2500, 10_000),
    openai(&["gpt-6-luna"], 100, 10, 125, 500),
    openai(&["gpt-5.6-sol"], 5000, 500, 6250, 30_000),
    openai(&["gpt-5.6-terra"], 2000, 200, 2500, 12_000),
    openai(&["gpt-5.6-luna"], 200, 20, 250, 1200),
    openai(&["gpt-5.5"], 5000, 500, 5000, 30_000),
    openai(&["gpt-5.4"], 2500, 250, 2500, 15_000),
    unwritten(&["gpt-5.4-mini"], 750, 75, 4500),
    unwritten(&["gpt-5.3-codex"], 1750, 175, 14_000),
    unwritten(&["gpt-5.2"], 1750, 175, 14_000),
    unwritten(&["gpt-5.1"], 1250, 125, 10_000),
    price(
        &["kimi-k3.2-flash", "kimi-code/k3.2-flash"],
        rates(300, 6, 300, 600, 1200),
    ),
    price(
        &["kimi-k3.1-pro", "kimi-code/k3.1-pro"],
        rates(2000, 200, 2000, 4000, 10_000),
    ),
    price(
        &["kimi-k3.1-pro-highspeed", "kimi-code/k3.1-pro-highspeed"],
        rates(4000, 200, 4000, 8000, 20_000),
    ),
    // Kimi Code documents `k3-256k` as K3 with a shorter context; the API has one K3 price.
    price(
        &["kimi-k3", "kimi-code/k3", "kimi-code/k3-256k"],
        rates(3000, 300, 3000, 6000, 15_000),
    ),
    unwritten(&["gemini-4-carbon"], 4000, 200, 20_000),
    unwritten(&["gemini-4-neon"], 3000, 150, 15_000),
    unwritten(&["gemini-4-hydrogen"], 1500, 75, 7500),
    unwritten(&["gemini-helium"], 1500, 75, 7500),
    unwritten(&["gemini-3.8-flash"], 750, 75, 3750)
        .from(YEAR_2027_MS, rates(1500, 150, 1500, 1500, 7500)),
    unwritten(&["gemini-3.6-flash"], 750, 75, 3750)
        .from(YEAR_2027_MS, rates(1500, 150, 1500, 1500, 7500)),
    unwritten(&["gemini-3.5-flash-lite"], 300, 30, 2500),
    unwritten(&["gemini-3.1-flash-lite"], 250, 25, 1500),
    unwritten(&["gemini-3.1-pro-preview"], 2000, 200, 12_000)
        .or_longer_than(200_000, rates(4000, 400, 4000, 4000, 18_000)),
    unwritten(&["gemini-3-flash-preview"], 500, 50, 3000),
];

/// The list price of one record in millionths of a dollar, rounded to the nearest. `None` when
/// the model is unknown, or has no official price for how it was used.
pub(super) fn micro_usd(row: &StoredUsage) -> Option<u64> {
    let model = row.details.model.as_deref()?;
    let price = PRICES.iter().find(|price| price.models.contains(&model))?;
    let multiplier = if row.details.fast { price.fast? } else { 1 };
    let at = match row.time {
        RecordTime::Event(at) | RecordTime::Observed(at) => at,
        RecordTime::Unknown => AS_OF_MS,
    };
    let counts = row.counts;
    let rates = match (price.long, price.change) {
        (Some((limit, rates)), _) if counts.input > limit => rates,
        (_, Some((from, rates))) if at >= from => rates,
        _ => price.rates,
    };
    let uncached = counts
        .input
        .checked_sub(counts.cache_read)?
        .checked_sub(counts.cache_write)?;
    let short_writes = counts.cache_write.checked_sub(row.details.cache_write_1h)?;
    let mut sum = 0_u128;
    for (tokens, rate) in [
        (uncached, rates.input),
        (counts.cache_read, rates.cache_read),
        (short_writes, rates.cache_write),
        (row.details.cache_write_1h, rates.cache_write_1h),
        (counts.output, rates.output),
    ] {
        let value = u128::from(tokens).checked_mul(u128::from(rate.checked_mul(multiplier)?))?;
        sum = sum.checked_add(value)?;
    }
    // Tokens times thousandths of a dollar per million tokens is billionths of a dollar.
    u64::try_from(sum.checked_add(500)? / 1000).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tarmac_agents::usage::history::{UsageCounts, UsageDetails};
    use tarmac_proto::Provider;

    use super::*;

    fn usage(
        model: &str,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> StoredUsage {
        StoredUsage {
            provider: Provider::Claude,
            project_path: None,
            time: RecordTime::Event(AS_OF_MS),
            partial: false,
            counts: UsageCounts {
                input,
                output,
                cache_read,
                cache_write,
            },
            details: UsageDetails {
                model: Some(model.to_owned()),
                ..UsageDetails::default()
            },
        }
    }

    #[test]
    fn the_table_names_each_model_once_and_matches_its_check_date() {
        let mut names = HashSet::new();
        for price in PRICES {
            for name in price.models {
                assert!(names.insert(name), "{name}");
            }
            let mut all = vec![price.rates];
            all.extend(price.long.map(|(_, rates)| rates));
            all.extend(price.change.map(|(_, rates)| rates));
            for rates in all {
                assert!(rates.cache_read < rates.input, "{:?}", price.models);
                assert!(rates.input <= rates.cache_write, "{:?}", price.models);
                assert!(
                    rates.cache_write <= rates.cache_write_1h,
                    "{:?}",
                    price.models
                );
                assert!(rates.input < rates.output, "{:?}", price.models);
            }
            assert!(price.long.is_none() || price.change.is_none());
        }
        let calendar = rusqlite::Connection::open_in_memory().unwrap();
        for (day, at) in [(PRICES_AS_OF, AS_OF_MS), ("2027-01-01", YEAR_2027_MS)] {
            let midnight: i64 = calendar
                .query_row("SELECT unixepoch(?1) * 1000", [day], |row| row.get(0))
                .unwrap();
            assert_eq!(midnight, at, "{day}");
        }
    }

    #[test]
    fn values_match_the_vendors_worked_example_and_hand_calculations() {
        // Anthropic's own example: 10,000 uncached + 40,000 cached + 15,000 output on Opus 5.6
        // is $0.04 + $0.008 + $0.30.
        let example = usage("claude-opus-5-6", 50_000, 40_000, 0, 15_000);
        assert_eq!(micro_usd(&example), Some(348_000));

        // 1,000 uncached, 3,000 written (2,000 for an hour), 6,000 read, 500 output:
        // 4,000 + 5,000 + 16,000 + 1,200 + 10,000 millionths.
        let mut mixed = usage("claude-opus-5-6", 10_000, 6000, 3000, 500);
        mixed.details.cache_write_1h = 2000;
        assert_eq!(micro_usd(&mixed), Some(36_200));
        mixed.details.fast = true;
        assert_eq!(micro_usd(&mixed), Some(72_400));

        // 1,000 x $2 + 9,000 x $0.10 + 200 x $10 per million.
        assert_eq!(
            micro_usd(&usage("gpt-6.2-sol", 10_000, 9000, 0, 200)),
            Some(4900)
        );
        let kimi = usage("kimi-code/k3.1-pro", 440, 300, 40, 20);
        assert_eq!(micro_usd(&kimi), Some(200 + 60 + 80 + 200));
        assert_eq!(
            micro_usd(&usage("gemini-4-neon", 14_304, 11_338, 0, 351)),
            // 8,898 + 1,700.7 + 5,265
            Some(15_864)
        );
        // Half a millionth rounds up, less rounds down.
        assert_eq!(micro_usd(&usage("claude-haiku-5-5", 5, 0, 0, 0)), Some(1));
        assert_eq!(micro_usd(&usage("claude-haiku-5-5", 4, 0, 0, 0)), Some(0));
    }

    #[test]
    fn request_length_and_announced_changes_select_the_rates() {
        let haiku = |input| micro_usd(&usage("claude-haiku-5-5", input, 90_000, 0, 1000));
        assert_eq!(haiku(100_000), Some(1000 + 900 + 500));
        assert_eq!(haiku(100_001), Some(5001 + 4500 + 2500));
        let sol = |input| micro_usd(&usage("gpt-6.2-sol", input, 0, 0, 1000));
        assert_eq!(sol(272_000), Some(544_000 + 10_000));
        assert_eq!(sol(272_001), Some(1_088_004 + 15_000));

        let mut flash = usage("gemini-3.8-flash", 1000, 0, 0, 0);
        flash.time = RecordTime::Observed(YEAR_2027_MS - 1);
        assert_eq!(micro_usd(&flash), Some(750));
        flash.time = RecordTime::Event(YEAR_2027_MS);
        assert_eq!(micro_usd(&flash), Some(1500));
        flash.time = RecordTime::Unknown;
        assert_eq!(micro_usd(&flash), Some(750));
    }

    #[test]
    fn unlisted_names_and_unpriced_speeds_are_not_estimated() {
        for name in [
            "claude-opus-5-6-preview",
            "claude-opus",
            "Claude-Opus-5-6",
            "codex-auto-review",
            "kimi-code/kimi-for-coding",
        ] {
            assert_eq!(micro_usd(&usage(name, 10, 0, 0, 1)), None, "{name}");
        }
        let mut unknown = usage("claude-opus-5-6", 10, 0, 0, 1);
        unknown.details.model = None;
        assert_eq!(micro_usd(&unknown), None);
        let mut fast = usage("claude-sonnet-5-6", 10, 0, 0, 1);
        fast.details.fast = true;
        assert_eq!(micro_usd(&fast), None);
        // The largest storable count still computes.
        let most = (1 << 53) - 1;
        assert!(micro_usd(&usage("claude-mythos-5-1", most, 0, 0, 0)).is_some());
    }
}
