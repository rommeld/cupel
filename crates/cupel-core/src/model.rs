//! Model registry helpers and cost/thinking level logic.

use crate::types::{CostTier, Model, ModelThinkingLevel, ThinkingLevel, Usage};

const PER_M: f64 = 1_000_000.0;

/// Fill in `usage.cost` from a model's per million pricing.
pub(crate) fn calculate_cost(model: &Model, usage: &mut Usage) {
    usage.cache_write1h = usage
        .cache_write1h
        .map(|tokens| tokens.min(usage.cache_write));
    let hourly = usage.cache_write1h.unwrap_or_default();
    let short_write = (usage.cache_write - hourly) as f64;
    let long_write = hourly as f64;

    // Long context tiers, the highest
    // tier below the total prompt size reprices the whole request.
    let rates = effective_rates(&model.cost, usage);

    usage.cost.input = rates.input / PER_M * usage.input as f64;
    usage.cost.output = rates.output / PER_M * usage.output as f64;
    usage.cost.cache_read = rates.cached_read / PER_M * usage.cache_read as f64;
    // 1h writes cost 2x base input, short writes use the cache write rate.
    // The division by tokens per million applies to the whole sum.
    usage.cost.cache_write =
        (rates.cached_write * short_write + rates.input * 2.0 * long_write) / PER_M;
    usage.cost.total =
        usage.cost.input + usage.cost.output + usage.cost.cache_read + usage.cost.cache_write;
}

/// Per million rates for this request, the matching tier's prices, or
/// the model's base rates when no tier applies.
fn effective_rates(cost: &crate::types::ModelCost, usage: &Usage) -> CostTier {
    let base = CostTier {
        context_over: 0,
        input: cost.input,
        output: cost.output,
        cached_read: cost.cached_read,
        cached_write: cost.cached_write,
    };
    let prompt_tokens = usage.input + usage.cache_read + usage.cache_write;
    cost.tiers
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|tier| tier.context_over < prompt_tokens)
        .max_by_key(|tier| tier.context_over)
        .cloned()
        .unwrap_or(base)
}

const EXTENDED: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::XHigh,
    ModelThinkingLevel::Max,
];

/// By model supported thinking level.
#[must_use]
pub(crate) fn supported_thinking_levels(model: &Model) -> Vec<ModelThinkingLevel> {
    if !model.reasoning {
        return vec![ModelThinkingLevel::Off];
    }
    EXTENDED
        .iter()
        .copied()
        .filter(|level| {
            let entry = model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get(level.as_str()));
            match entry {
                Some(None) => false,
                other => {
                    if matches!(level, ModelThinkingLevel::XHigh | ModelThinkingLevel::Max) {
                        other.is_none()
                    } else {
                        true
                    }
                }
            }
        })
        .collect()
}

/// The thinking level a request really uses (`None` = off). Only "off" can
/// change, a model whose catalog row maps "off" to null cannot turn reasoning
/// off, and leaving the setting out would let the server reason at its own
/// default effort, unseen. Such a model gets its lowest level instead.
#[must_use]
pub fn effective_thinking_level(
    model: &Model,
    requested: Option<ThinkingLevel>,
) -> Option<ThinkingLevel> {
    if requested.is_some() || !model.reasoning {
        return requested;
    }
    // The supported levels are sorted from off upwards, off itself when the
    // model can turn reasoning off, otherwise its lowest real level.
    match supported_thinking_levels(model).first().copied() {
        Some(ModelThinkingLevel::Minimal) => Some(ThinkingLevel::Minimal),
        Some(ModelThinkingLevel::Low) => Some(ThinkingLevel::Low),
        Some(ModelThinkingLevel::Medium) => Some(ThinkingLevel::Medium),
        Some(ModelThinkingLevel::High) => Some(ThinkingLevel::High),
        Some(ModelThinkingLevel::XHigh) => Some(ThinkingLevel::XHigh),
        Some(ModelThinkingLevel::Max) => Some(ThinkingLevel::Max),
        Some(ModelThinkingLevel::Off) | None => None,
    }
}

/// Snap a requested level to the nearest supported one, try the exact
/// level, then walk upward, then downward.
#[must_use]
pub(crate) fn clamp_thinking_level(model: &Model, level: ModelThinkingLevel) -> ModelThinkingLevel {
    clamp_thinking_level_with(model, level, |_| true)
}

/// Clamp against model metadata and additional constraints of the wire protocol.
#[must_use]
pub(crate) fn clamp_thinking_level_with(
    model: &Model,
    level: ModelThinkingLevel,
    supported: impl Fn(ModelThinkingLevel) -> bool,
) -> ModelThinkingLevel {
    let mut available = supported_thinking_levels(model);
    available.retain(|level| supported(*level));
    if available.contains(&level) {
        return level;
    }
    let requested_idx = match EXTENDED.iter().position(|l| *l == level) {
        Some(i) => i,
        None => {
            return available
                .first()
                .copied()
                .unwrap_or(ModelThinkingLevel::Off);
        }
    };
    if let Some(candidates) = EXTENDED.get(requested_idx..) {
        for candidate in candidates {
            if available.contains(candidate) {
                return *candidate;
            }
        }
    }
    if let Some(candidates) = EXTENDED.get(..requested_idx) {
        for candidate in candidates.iter().rev() {
            if available.contains(candidate) {
                return *candidate;
            }
        }
    }
    available
        .first()
        .copied()
        .unwrap_or(ModelThinkingLevel::Off)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Api, CostTier, InputModality, ModelCost, Provider};

    fn tiered_model() -> Model {
        Model {
            id: "tiered-model".into(),
            name: "Tiered Model".into(),
            api: Api::from(Api::OPENAI_RESPONSES),
            provider: Provider::from("openai"),
            base_url: "https://api.openai.com/v1".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![InputModality::Text],
            cost: ModelCost {
                input: 2.0,
                output: 10.0,
                cached_read: 0.2,
                cached_write: 2.0,
                tiers: Some(vec![CostTier {
                    context_over: 272_000,
                    input: 4.0,
                    output: 15.0,
                    cached_read: 0.4,
                    cached_write: 4.0,
                }]),
            },
            context_window: 400_000,
            max_context_window: None,
            max_tokens: 128_000,
            headers: None,
            compat: None,
        }
    }

    /// A catalog row by id.
    fn catalog_row(id: &str) -> Model {
        crate::catalog::builtin_models()
            .into_iter()
            .find(|model| model.id == id)
            .unwrap()
    }

    proptest::proptest! {
        #[test]
        fn prop_thinking_off_selects_lowest_supported_level(disabled in 0_usize..=5) {
            let mut model = tiered_model();
            model.thinking_level_map = Some(EXTENDED.iter().take(disabled)
                .map(|level| (level.as_str().to_owned(), None)).collect());
            let ordered = [None, Some(ThinkingLevel::Minimal), Some(ThinkingLevel::Low),
                Some(ThinkingLevel::Medium), Some(ThinkingLevel::High), Some(ThinkingLevel::XHigh)];
            assert_eq!(effective_thinking_level(&model, None), ordered[disabled]);
            for level in ordered.into_iter().skip(1) {
                assert_eq!(effective_thinking_level(&model, level), level);
            }
        }

        #[test]
        fn prop_cache_write_billing_partitions_tokens_once(total in 0_u64..200_000, hourly in 0_u64..300_000) {
            let mut usage = Usage { cache_write: total, cache_write1h: Some(hourly), ..Usage::default() };
            calculate_cost(&tiered_model(), &mut usage);
            assert_eq!(usage.cache_write1h, Some(total.min(hourly)));
            assert_close(usage.cost.total, (total + total.min(hourly)) as f64 * 2.0 / 1_000_000.0);
        }
    }

    #[test]
    fn off_becomes_the_lowest_level_where_reasoning_cannot_be_turned_off() {
        // "off" and "minimal" map to null, the lowest level is low.
        let opus = catalog_row("claude-opus-5-5");
        assert_eq!(
            effective_thinking_level(&opus, None),
            Some(ThinkingLevel::Low)
        );
        // Only "off" maps to null, minimal is left.
        let codex = catalog_row("codex/gpt-6.1-sol");
        assert_eq!(
            effective_thinking_level(&codex, None),
            Some(ThinkingLevel::Minimal)
        );
        // A model that can turn reasoning off keeps off.
        let sonnet = catalog_row("claude-sonnet-5");
        assert_eq!(effective_thinking_level(&sonnet, None), None);
        // Every other level passes through unchanged.
        assert_eq!(
            effective_thinking_level(&codex, Some(ThinkingLevel::High)),
            Some(ThinkingLevel::High)
        );
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn below_threshold_uses_base_rates() {
        let model = tiered_model();
        let mut usage = Usage {
            input: 100_000,
            output: 1_000,
            ..Usage::default()
        };
        calculate_cost(&model, &mut usage);
        assert_close(usage.cost.input, 2.0 * 100_000.0 / PER_M);
        assert_close(usage.cost.output, 10.0 * 1_000.0 / PER_M);
    }

    #[test]
    fn above_272k_reprices_the_whole_request() {
        let model = tiered_model();
        let mut usage = Usage {
            input: 300_000,
            output: 2_000,
            ..Usage::default()
        };
        calculate_cost(&model, &mut usage);
        // Tier rates apply to all tokens, not just those past the line.
        assert_close(usage.cost.input, 4.0 * 300_000.0 / PER_M);
        assert_close(usage.cost.output, 15.0 * 2_000.0 / PER_M);
        assert_close(usage.cost.total, usage.cost.input + usage.cost.output);
    }

    fn astra_map() -> crate::types::ThinkingLevelMap {
        let mut map = crate::types::ThinkingLevelMap::new();
        map.insert("off".to_string(), None);
        map.insert("minimal".to_string(), None);
        map
    }

    #[test]
    fn max_follow_the_key_absence_rule() {
        let mut model = tiered_model();
        assert!(supported_thinking_levels(&model).contains(&ModelThinkingLevel::Max));

        model.thinking_level_map = Some(astra_map());
        assert_eq!(
            supported_thinking_levels(&model),
            vec![
                ModelThinkingLevel::Low,
                ModelThinkingLevel::Medium,
                ModelThinkingLevel::High,
                ModelThinkingLevel::XHigh,
                ModelThinkingLevel::Max,
            ]
        );

        for entry in [None, Some("max".to_string())] {
            let mut map = astra_map();
            map.insert("max".to_string(), entry);
            model.thinking_level_map = Some(map);
            assert!(!supported_thinking_levels(&model).contains(&ModelThinkingLevel::Max));
            assert_eq!(
                clamp_thinking_level(&model, ModelThinkingLevel::Max),
                ModelThinkingLevel::XHigh
            );
        }
    }

    #[test]
    fn astra_clamps_minimal_up_to_low() {
        let mut model = tiered_model();
        model.thinking_level_map = Some(astra_map());
        assert_eq!(
            clamp_thinking_level(&model, ModelThinkingLevel::Minimal),
            ModelThinkingLevel::Low
        );
    }

    #[test]
    fn cached_tokens_count_toward_the_threshold() {
        let model = tiered_model();
        let mut usage = Usage {
            input: 200_000,
            cache_read: 100_000,
            output: 1_000,
            ..Usage::default()
        };
        calculate_cost(&model, &mut usage);
        // 200k input + 100k cache reads cross 272k together.
        assert_close(usage.cost.input, 4.0 * 200_000.0 / PER_M);
        assert_close(usage.cost.cache_read, 0.4 * 100_000.0 / PER_M);
    }

    #[test]
    fn one_hour_writes_cannot_exceed_the_billed_total() {
        let mut model = tiered_model();
        model.cost.cached_write = 10.0;
        for total in [0, 3, 10] {
            let mut usage = Usage {
                cache_write: total,
                cache_write1h: Some(10),
                ..Usage::default()
            };
            calculate_cost(&model, &mut usage);
            assert_close(
                usage.cost.cache_write,
                2.0 * model.cost.input * total as f64 / PER_M,
            );
            assert_close(usage.cost.total, usage.cost.cache_write);
        }
    }

    #[test]
    fn long_cache_writes_follow_prompt_tier_rates() {
        // Controlled rates, runtime cost math must not pin upstream catalog prices.
        let mut model = tiered_model();
        model.cost = ModelCost {
            input: 0.1,
            output: 0.5,
            cached_read: 0.01,
            cached_write: 0.125,
            tiers: Some(vec![CostTier {
                context_over: 100_000,
                input: 0.5,
                output: 2.5,
                cached_read: 0.05,
                cached_write: 0.625,
            }]),
        };
        for (prompt_tokens, multiplier) in [(99_999, 1.0), (100_000, 1.0), (100_001, 5.0)] {
            // Cache reads and both write durations count as prompt tokens,
            // output tokens do not push an otherwise cheap prompt over 100k.
            let mut usage = Usage {
                input: prompt_tokens - 60_000,
                output: 128_000,
                cache_read: 40_000,
                cache_write: 20_000,
                cache_write1h: Some(5_000),
                ..Usage::default()
            };
            calculate_cost(&model, &mut usage);
            assert_close(
                usage.cost.input,
                0.1 * multiplier * usage.input as f64 / PER_M,
            );
            assert_close(usage.cost.output, 0.5 * multiplier * 128_000.0 / PER_M);
            assert_close(usage.cost.cache_read, 0.01 * multiplier * 40_000.0 / PER_M);
            assert_close(
                usage.cost.cache_write,
                multiplier * (0.125 * 15_000.0 + 0.2 * 5_000.0) / PER_M,
            );
            assert_close(
                usage.cost.total,
                usage.cost.input
                    + usage.cost.output
                    + usage.cost.cache_read
                    + usage.cost.cache_write,
            );
        }
    }
}
