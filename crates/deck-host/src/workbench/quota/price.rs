//! What tokens cost through each vendor's API, from their price lists in
//! December 2026. Only the ratios matter: they weigh conversations against
//! each other, and nobody is billed by them.
use super::transcript::Tokens;
use deck_protocol::live::Provider;

/// Prompts above this many tokens cost more on some models.
pub(super) const LONG_PROMPT: u64 = 100_000;

/// Thousandths of a dollar per million tokens.
#[derive(Clone, Copy)]
struct Price {
    input: u64,
    cached: u64,
    output: u64,
}

const fn price(input: u64, cached: u64, output: u64) -> Price {
    Price {
        input,
        cached,
        output,
    }
}

/// By the start of the model's name. The first match wins, so a version
/// comes before the versions it is a prefix of.
const CLAUDE: &[(&str, Price)] = &[
    ("claude-fable-5-2", price(8000, 200, 40_000)),
    ("claude-mythos-5-2", price(8000, 200, 40_000)),
    ("claude-fable-5-1", price(10_000, 250, 50_000)),
    ("claude-mythos-5-1", price(10_000, 250, 50_000)),
    ("claude-fable-5", price(10_000, 1000, 50_000)),
    ("claude-mythos-5", price(10_000, 1000, 50_000)),
    ("claude-opus-5-5", price(4000, 200, 20_000)),
    ("claude-opus-5-6", price(4000, 200, 20_000)),
    ("claude-opus", price(5000, 500, 25_000)),
    ("claude-sonnet-5-5", price(2000, 100, 10_000)),
    ("claude-sonnet-5-6", price(2000, 100, 10_000)),
    ("claude-sonnet-5", price(2000, 200, 10_000)),
    ("claude-sonnet", price(3000, 300, 15_000)),
    ("claude-haiku-5", price(100, 10, 500)),
    ("claude-haiku", price(1000, 100, 5000)),
];

const CODEX: &[(&str, Price)] = &[
    ("gpt-6.3-astra", price(8000, 400, 40_000)),
    ("gpt-6.2-astra", price(8000, 400, 40_000)),
    ("gpt-6-astra", price(10_000, 1000, 50_000)),
    ("gpt-6.2-sol", price(2000, 100, 10_000)),
    ("gpt-6.1-sol", price(2000, 100, 10_000)),
    ("gpt-6-sol", price(2000, 200, 10_000)),
    ("gpt-6.1-terra", price(1000, 50, 5000)),
    ("gpt-6-luna", price(100, 10, 500)),
    ("gpt-5.6-sol", price(5000, 500, 30_000)),
    ("gpt-5.6-terra", price(2000, 200, 12_000)),
    ("gpt-5.6-luna", price(200, 20, 1200)),
    ("gpt-5.3-codex", price(1750, 175, 14_000)),
];

/// What the tokens cost in billionths of a dollar. A model without a known
/// price counts as its vendor's current main one.
pub(super) fn weight(
    provider: Provider,
    model: Option<&str>,
    tokens: Tokens,
    fast: bool,
    long: bool,
) -> u64 {
    let (prices, fallback) = match provider {
        Provider::Claude => (CLAUDE, price(4000, 200, 20_000)),
        Provider::Codex => (CODEX, price(8000, 400, 40_000)),
    };
    let model = model.unwrap_or_default();
    let rate = prices
        .iter()
        .find(|(name, _)| model.starts_with(name))
        .map_or(fallback, |(_, price)| *price);
    // Both vendors charge 1.25 times the input price to write to the cache,
    // and Claude twice the price to keep it for an hour.
    let input = tokens
        .input
        .saturating_add(tokens.written.saturating_mul(5) / 4)
        .saturating_add(tokens.written_hour.saturating_mul(2));
    let cost = input
        .saturating_mul(rate.input)
        .saturating_add(tokens.cached.saturating_mul(rate.cached))
        .saturating_add(tokens.output.saturating_mul(rate.output));
    let factor = match (fast, long && model.starts_with("claude-haiku-5")) {
        (false, false) => 1,
        (true, false) => 2,
        (false, true) => 5,
        (true, true) => 10,
    };
    cost.saturating_mul(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_weighed_by_kind_and_model() {
        let tokens = Tokens {
            input: 100,
            written: 100,
            written_hour: 100,
            cached: 1000,
            output: 10,
        };
        let claude = |model, fast, long| weight(Provider::Claude, model, tokens, fast, long);
        let opus = 425 * 4000 + 1000 * 200 + 10 * 20_000;
        assert_eq!(claude(Some("claude-opus-5-6[1m]"), false, true), opus);
        assert_eq!(claude(Some("claude-opus-5-6"), true, false), 2 * opus);
        assert_eq!(claude(Some("claude-next-7"), false, false), opus);
        assert_eq!(
            claude(Some("claude-opus-5"), false, false),
            425 * 5000 + 1000 * 500 + 10 * 25_000
        );
        let haiku = 425 * 100 + 1000 * 10 + 10 * 500;
        assert_eq!(claude(Some("claude-haiku-5-5"), false, false), haiku);
        assert_eq!(claude(Some("claude-haiku-5-5"), false, true), 5 * haiku);
    }

    #[test]
    fn absurd_counts_do_not_overflow() {
        let huge = Tokens {
            input: u64::MAX,
            written: u64::MAX,
            written_hour: u64::MAX,
            cached: u64::MAX,
            output: u64::MAX,
        };
        assert_eq!(weight(Provider::Codex, None, huge, true, true), u64::MAX);
    }
}
