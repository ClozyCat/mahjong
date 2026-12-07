use std::path::Path;

use serde::{Deserialize, Serialize};

use super::action_space::{CLAIM_ACTION_COUNT, CLAIM_ACTIONS, TILE_KEYS, TILE_KIND_COUNT};
use super::context::{BotClaimOption, BotContext, HONOR_TILE_START, seat_wind_key, tile_index};
use super::features::BotFeaturesV2;
use super::neural::NeuralDecisionScores;
use super::policy::{RiskConfig, claim_option_for_ranked_action, risk_adjusted_discard_logits};
use crate::core::state::{TABLE_EVENT_CHOW, TABLE_EVENT_PUNG};
use crate::projection::bot_view::BotTableEventView;
use crate::rules::scoring::{
    EvaluationInput, TimingFeatures, decompose_winning_hand_with_melds_uncached,
    evaluate_fans_uncached, extract_hand_features_uncached, winning_tile_indices_from_counts,
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SearchConfig {
    /// Master toggle for Stage 4 inference-time exact 8-fan lookahead & belief-weighted EV search.
    #[serde(default)]
    pub enabled: bool,
    /// Logit bonus scale for exact >=8-fan tenpai expected score (normalized by 64).
    #[serde(default = "default_tenpai_ev_weight")]
    pub tenpai_ev_weight: f32,
    /// Logit bonus scale for exact 2-ply 1-shanten -> >=8-fan tenpai draw-expectation EV.
    #[serde(default = "default_shanten1_ev_weight")]
    pub shanten1_ev_weight: f32,
    /// Enable 1-ply post-claim neural + exact 8-fan lookahead on contested chow/pung windows.
    #[serde(default = "default_claim_lookahead")]
    pub claim_lookahead: bool,
    /// Logit bonus scale for `(V_after_claim - V_pass)` in claim lookahead.
    #[serde(default = "default_claim_value_weight")]
    pub claim_value_weight: f32,
    /// Logit bonus scale for `(EV_tenpai_after_claim - EV_tenpai_pass)` in claim lookahead.
    #[serde(default = "default_claim_tenpai_weight")]
    pub claim_tenpai_weight: f32,
    /// Logit penalty scale for forced post-claim discard deal-in risk in claim lookahead.
    #[serde(default = "default_claim_risk_weight")]
    pub claim_risk_weight: f32,
    /// Top-K neural discard candidates expanded in 2-ply 1-shanten lookahead.
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    /// Enable public-meld opponent threat weighting & push-fold dynamic defense.
    #[serde(default = "default_dynamic_defense")]
    pub dynamic_defense: bool,
    /// Additional threat-weighted deal-in risk penalty scale (in logits per unit threat*P_ron).
    #[serde(default = "default_defense_risk_weight")]
    pub defense_risk_weight: f32,
    /// Number of Common-Random-Number (CRN) next-draw belief rollouts on tight contested turns (0 disables).
    #[serde(default)]
    pub belief_rollout_draws: usize,
    /// Weight converting CRN 1-ply neural value delta into discard logits.
    #[serde(default = "default_belief_value_weight")]
    pub belief_value_weight: f32,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tenpai_ev_weight: default_tenpai_ev_weight(),
            shanten1_ev_weight: default_shanten1_ev_weight(),
            claim_lookahead: default_claim_lookahead(),
            claim_value_weight: default_claim_value_weight(),
            claim_tenpai_weight: default_claim_tenpai_weight(),
            claim_risk_weight: default_claim_risk_weight(),
            top_k: default_top_k(),
            dynamic_defense: default_dynamic_defense(),
            defense_risk_weight: default_defense_risk_weight(),
            belief_rollout_draws: 0,
            belief_value_weight: default_belief_value_weight(),
        }
    }
}

impl SearchConfig {
    pub fn tactical_default() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}

fn default_tenpai_ev_weight() -> f32 {
    0.0
}

fn default_shanten1_ev_weight() -> f32 {
    0.0
}

fn default_claim_lookahead() -> bool {
    false
}

fn default_claim_value_weight() -> f32 {
    1.6
}

fn default_claim_tenpai_weight() -> f32 {
    1.8
}

fn default_claim_risk_weight() -> f32 {
    1.4
}

fn default_top_k() -> usize {
    4
}

fn default_dynamic_defense() -> bool {
    true
}

fn default_defense_risk_weight() -> f32 {
    12.0
}

fn default_belief_value_weight() -> f32 {
    12.0
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExactTenpaiSummary {
    pub(crate) ev: f32,
    #[allow(dead_code)]
    pub(crate) live_waits: u32,
    #[allow(dead_code)]
    pub(crate) max_fan: i64,
    pub(crate) qualifying: bool,
}

fn sigmoid(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

pub(crate) fn compute_unknown_counts_from_context(context: &BotContext) -> ([u8; TILE_KIND_COUNT], u32) {
    let mut visible = [0_u8; TILE_KIND_COUNT];
    for key in &context.visible_tile_keys {
        if let Some(idx) = tile_index(key) {
            visible[idx] = visible[idx].saturating_add(1).min(4);
        }
    }
    for tile in &context.player.concealed_tiles {
        if !tile.is_flower {
            if let Some(idx) = tile_index(&tile.tile_key) {
                visible[idx] = visible[idx].saturating_add(1).min(4);
            }
        }
    }
    let mut unknown = [0_u8; TILE_KIND_COUNT];
    let mut total = 0_u32;
    for i in 0..TILE_KIND_COUNT {
        let rem = 4_u8.saturating_sub(visible[i]);
        unknown[i] = rem;
        total += u32::from(rem);
    }
    (unknown, total)
}

fn concealed_counts_from_context(context: &BotContext) -> [u8; TILE_KIND_COUNT] {
    let mut counts = [0_u8; TILE_KIND_COUNT];
    for tile in &context.player.concealed_tiles {
        if !tile.is_flower {
            if let Some(idx) = tile_index(&tile.tile_key) {
                counts[idx] = counts[idx].saturating_add(1);
            }
        }
    }
    counts
}

fn opponent_tenpai_probs(scores: &NeuralDecisionScores) -> [f32; 3] {
    [
        sigmoid(scores.opponent_tenpai_logits[0]),
        sigmoid(scores.opponent_tenpai_logits[1]),
        sigmoid(scores.opponent_tenpai_logits[2]),
    ]
}

/// Strictly public-information opponent fan-threat multiplier (higher when an opponent's
/// open melds indicate flush / all-pungs / honors / 3+ melds).
pub(crate) fn opponent_threat_multipliers(context: &BotContext) -> [f32; 3] {
    let seat_count = context.seat_count.max(1);
    let mut mult = [1.0_f32; 3];
    for offset in 1..=3 {
        let seat = (context.seat_index + offset) % seat_count;
        let Some(melds) = context.opponent_melds_by_seat.get(seat) else {
            continue;
        };
        if melds.is_empty() {
            continue;
        }
        let mut suits = [false; 3];
        let mut honor_pungs = 0_usize;
        let mut pungs_or_kongs = 0_usize;
        let mut kongs = 0_usize;
        for meld in melds {
            if meld.len() >= 4 {
                kongs += 1;
            }
            let identical = meld.len() >= 3 && meld.iter().all(|k| k == &meld[0]);
            if identical {
                pungs_or_kongs += 1;
            }
            if let Some(first) = meld.first().and_then(|k| tile_index(k)) {
                if first >= HONOR_TILE_START {
                    if identical {
                        honor_pungs += 1;
                    }
                } else {
                    suits[first / 9] = true;
                }
            }
        }
        let suit_count = suits.iter().filter(|&&s| s).count();
        let mut score = 1.0_f32;
        if melds.len() >= 3 {
            score += 0.25;
        } else if melds.len() == 2 {
            score += 0.10;
        }
        // Single-suit open melds strongly correlate with Half/Full Flush (混一色/清一色).
        if melds.len() >= 2 && suit_count <= 1 {
            score += 0.22;
        }
        // Multiple pungs indicate All Pungs (碰碰和) / dragon-wind fan stacks.
        if pungs_or_kongs >= 2 {
            score += 0.14;
        }
        if honor_pungs >= 1 {
            score += 0.10 * (honor_pungs.min(2) as f32);
        }
        if kongs >= 1 {
            score += 0.08;
        }
        mult[offset - 1] = score.clamp(0.90, 1.75);
    }
    mult
}

/// Evaluate exact Guobiao >= min_fan tenpai EV for a 13-tile (or `3*(4-m)+1`-tile) hand,
/// scoring BOTH `self_draw` (3 * (min_fan + fan)) and `discard` (3 * min_fan + fan) wins.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_exact_tenpai_ev(
    concealed_counts: &[u8; TILE_KIND_COUNT],
    melds: &[Vec<String>],
    meld_open_flags: &[bool],
    flower_count: usize,
    seat_index: usize,
    seat_wind: &str,
    round_wind: &str,
    visible_tile_keys: &[String],
    unknown_counts: &[u8; TILE_KIND_COUNT],
    unknown_total: u32,
    wall_remaining: i64,
    opp_tenpai: [f32; 3],
    minimum_hu_fan: i64,
) -> ExactTenpaiSummary {
    let shape_waits = winning_tile_indices_from_counts(concealed_counts, melds.len());
    if shape_waits.is_empty() {
        return ExactTenpaiSummary::default();
    }

    let total_concealed: usize = concealed_counts.iter().map(|&c| usize::from(c)).sum();
    let mut hand_keys = Vec::with_capacity(total_concealed);
    for (ti, &cnt) in concealed_counts.iter().enumerate() {
        for _ in 0..cnt {
            hand_keys.push(TILE_KEYS[ti].to_string());
        }
    }

    let open_melds: Vec<Vec<String>> = melds
        .iter()
        .enumerate()
        .filter_map(|(i, m)| meld_open_flags.get(i).copied().unwrap_or(true).then(|| m.clone()))
        .collect();
    let meld_flat: Vec<String> = melds.iter().flatten().cloned().collect();

    let min_fan = minimum_hu_fan.max(1);
    let mut total_live_tsumo = 0_u32;
    let mut total_live_ron = 0_u32;
    let mut weighted_tsumo_payoff = 0.0_f32;
    let mut weighted_ron_payoff = 0.0_f32;
    let mut live_waits_union = 0_u32;
    let mut max_fan = 0_i64;
    let mut qualifying = false;

    for &wait_idx in &shape_waits {
        let live_copies = u32::from(unknown_counts[wait_idx]);
        if live_copies == 0 {
            continue;
        }
        let tile_key = TILE_KEYS[wait_idx];
        let mut simulated = Vec::with_capacity(hand_keys.len() + 1);
        simulated.extend_from_slice(&hand_keys);
        simulated.push(tile_key.to_string());
        let decompositions = decompose_winning_hand_with_melds_uncached(&simulated, melds);
        if decompositions.is_empty() {
            continue;
        }
        let features = extract_hand_features_uncached(
            &hand_keys,
            melds,
            Some(meld_open_flags),
            Some(tile_key),
            Some(seat_wind),
            Some(round_wind),
            Some(&decompositions),
        );
        let mut all_tiles = Vec::with_capacity(simulated.len() + meld_flat.len());
        all_tiles.extend(simulated);
        all_tiles.extend(meld_flat.iter().cloned());

        let discard_input = EvaluationInput {
            win_type: "discard".to_string(),
            winner_seat: Some(seat_index),
            discarder_seat: Some((seat_index + 3) % 4),
            ready_hand_declared: false,
            flower_count,
            seat_count: 4,
            features: features.clone(),
            timing: TimingFeatures::default(),
            kong_entries: Vec::new(),
            tile_keys: all_tiles.clone(),
            visible_tile_keys: visible_tile_keys.to_vec(),
            concealed_tile_keys: hand_keys.clone(),
            meld_tile_key_groups: melds.to_vec(),
            open_meld_tile_key_groups: open_melds.clone(),
            incoming_tile: Some(tile_key.to_string()),
            winning_tile: Some(tile_key.to_string()),
            decompositions: decompositions.clone(),
        };
        let eval_ron = evaluate_fans_uncached(discard_input, min_fan);

        let tsumo_input = EvaluationInput {
            win_type: "self_draw".to_string(),
            winner_seat: Some(seat_index),
            discarder_seat: None,
            ready_hand_declared: false,
            flower_count,
            seat_count: 4,
            features,
            timing: TimingFeatures::default(),
            kong_entries: Vec::new(),
            tile_keys: all_tiles,
            visible_tile_keys: visible_tile_keys.to_vec(),
            concealed_tile_keys: hand_keys.clone(),
            meld_tile_key_groups: melds.to_vec(),
            open_meld_tile_key_groups: open_melds.clone(),
            incoming_tile: Some(tile_key.to_string()),
            winning_tile: Some(tile_key.to_string()),
            decompositions,
        };
        let eval_tsumo = evaluate_fans_uncached(tsumo_input, min_fan);

        let mut wait_qualifies = false;
        if eval_ron.minimum_qualifying_fan_total >= min_fan {
            let fan = eval_ron.fan_total.max(eval_ron.minimum_qualifying_fan_total);
            let payoff = (3 * min_fan + fan) as f32;
            total_live_ron += live_copies;
            weighted_ron_payoff += (live_copies as f32) * payoff;
            max_fan = max_fan.max(fan);
            wait_qualifies = true;
        }
        if eval_tsumo.minimum_qualifying_fan_total >= min_fan {
            let fan = eval_tsumo
                .fan_total
                .max(eval_tsumo.minimum_qualifying_fan_total);
            let payoff = (3 * (min_fan + fan)) as f32;
            total_live_tsumo += live_copies;
            weighted_tsumo_payoff += (live_copies as f32) * payoff;
            max_fan = max_fan.max(fan);
            wait_qualifies = true;
        }
        if wait_qualifies {
            qualifying = true;
            live_waits_union += live_copies;
        }
    }

    if !qualifying || (total_live_tsumo == 0 && total_live_ron == 0) {
        return ExactTenpaiSummary::default();
    }

    let u = unknown_total.max(1) as f32;
    let cycles = ((wall_remaining.max(0) as f32) / 4.0).max(0.5);
    let opp_hazard = (opp_tenpai[0] + opp_tenpai[1] + opp_tenpai[2]) * 0.13;
    let eff_cycles = if opp_hazard > 1e-4 {
        (1.0 - (-opp_hazard * cycles).exp()) / opp_hazard
    } else {
        cycles
    };

    let h_tsumo = (total_live_tsumo as f32) / u;
    let h_ron = 1.65 * (total_live_ron as f32) / u;
    let h_total = h_tsumo + h_ron;
    let p_win = 1.0 - (-h_total * eff_cycles).exp();
    let e_payoff = (weighted_tsumo_payoff + 1.65 * weighted_ron_payoff)
        / ((total_live_tsumo as f32) + 1.65 * (total_live_ron as f32)).max(1e-6);

    ExactTenpaiSummary {
        ev: (p_win * e_payoff) / 64.0,
        live_waits: live_waits_union,
        max_fan,
        qualifying: true,
    }
}

fn is_terminal_or_honor(tile_idx: usize) -> bool {
    if tile_idx >= HONOR_TILE_START {
        return true;
    }
    let rank = tile_idx % 9;
    rank == 0 || rank == 8
}

fn is_relevant_1shanten_draw(
    after_d: &[u8; TILE_KIND_COUNT],
    draw_idx: usize,
    meld_count: usize,
) -> bool {
    if after_d[draw_idx] > 0 {
        return true;
    }
    if draw_idx < HONOR_TILE_START {
        let suit_start = (draw_idx / 9) * 9;
        let rank = draw_idx % 9;
        let lo = rank.saturating_sub(2);
        let hi = (rank + 2).min(8);
        for r in lo..=hi {
            if after_d[suit_start + r] > 0 {
                return true;
            }
        }
    }
    meld_count == 0 && is_terminal_or_honor(draw_idx)
}

/// Exact 2-ply 1-shanten -> >=8-fan tenpai expected value for a post-discard 13-tile hand.
#[allow(clippy::too_many_arguments)]
fn evaluate_shanten1_exact_ev(
    after_d: &[u8; TILE_KIND_COUNT],
    melds: &[Vec<String>],
    meld_open_flags: &[bool],
    flower_count: usize,
    seat_index: usize,
    seat_wind: &str,
    round_wind: &str,
    visible_tile_keys: &[String],
    unknown_counts: &[u8; TILE_KIND_COUNT],
    unknown_total: u32,
    wall_remaining: i64,
    opp_tenpai: [f32; 3],
    minimum_hu_fan: i64,
) -> f32 {
    if unknown_total == 0 || wall_remaining < 4 {
        return 0.0;
    }
    let next_wall = (wall_remaining - 4).max(1);
    let next_unknown_total = unknown_total.saturating_sub(1).max(1);
    let mut expected_ev = 0.0_f32;

    for draw_idx in 0..TILE_KIND_COUNT {
        let draw_copies = unknown_counts[draw_idx];
        if draw_copies == 0 || after_d[draw_idx] >= 4 {
            continue;
        }
        if !is_relevant_1shanten_draw(after_d, draw_idx, melds.len()) {
            continue;
        }
        let mut after_draw = *after_d;
        after_draw[draw_idx] += 1;
        let mut next_unknown = *unknown_counts;
        next_unknown[draw_idx] = next_unknown[draw_idx].saturating_sub(1);

        let mut best_draw_ev = 0.0_f32;
        for d2 in 0..TILE_KIND_COUNT {
            if d2 == draw_idx || after_draw[d2] == 0 {
                continue;
            }
            let mut candidate13 = after_draw;
            candidate13[d2] -= 1;
            if winning_tile_indices_from_counts(&candidate13, melds.len()).is_empty() {
                continue;
            }
            let summary = evaluate_exact_tenpai_ev(
                &candidate13,
                melds,
                meld_open_flags,
                flower_count,
                seat_index,
                seat_wind,
                round_wind,
                visible_tile_keys,
                &next_unknown,
                next_unknown_total,
                next_wall,
                opp_tenpai,
                minimum_hu_fan,
            );
            if summary.ev > best_draw_ev {
                best_draw_ev = summary.ev;
            }
        }
        if best_draw_ev > 0.0 {
            expected_ev += (f32::from(draw_copies) / (unknown_total as f32)) * best_draw_ev;
        }
    }

    expected_ev
}

/// Stage 4 Discard Search: combines neural policy prior + push/fold threat-weighted defense
/// + exact 8-fan tenpai EV + exact 2-ply 1-shanten -> >=8-fan tenpai ukeire search
/// + optional CRN 1-ply neural belief rollout on tight contested turns.
pub(crate) fn search_discard_logits(
    model_path: Option<&Path>,
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
    search: &SearchConfig,
    allow_shanten1: bool,
) -> ([f32; TILE_KIND_COUNT], [ExactTenpaiSummary; TILE_KIND_COUNT]) {
    let mut adjusted = risk_adjusted_discard_logits(scores, risk_config);
    let mut tenpai_summaries = [ExactTenpaiSummary::default(); TILE_KIND_COUNT];
    if !search.enabled {
        return (adjusted, tenpai_summaries);
    }

    let own_counts = concealed_counts_from_context(context);
    let total_concealed: usize = own_counts.iter().map(|&c| usize::from(c)).sum();
    if total_concealed % 3 != 2 {
        return (adjusted, tenpai_summaries);
    }

    let (unknown_counts, unknown_total) = compute_unknown_counts_from_context(context);
    let (_, meld_open_flags) = crate::rules::standard::win::classify_meld_groups_for_projection(
        context.seat_index,
        &context.player.meld_tile_key_groups,
        &context.kong_entries,
    );
    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    let round_wind = context.round_wind.as_deref().unwrap_or("east");
    let opp_tenpai = opponent_tenpai_probs(scores);
    let min_fan = context.minimum_hu_fan.max(8);

    // 1. Exact >=8-fan tenpai EV across all legal discards (scores both tsumo & ron exact payoffs).
    let mut any_qualifying_tenpai = false;
    let mut best_tenpai_ev = 0.0_f32;
    for d in 0..TILE_KIND_COUNT {
        if !features.discard_mask[d] || own_counts[d] == 0 {
            continue;
        }
        let mut after_d = own_counts;
        after_d[d] -= 1;
        let summary = evaluate_exact_tenpai_ev(
            &after_d,
            &context.player.meld_tile_key_groups,
            &meld_open_flags,
            context.player.flower_count,
            context.seat_index,
            &seat_wind,
            round_wind,
            &context.visible_tile_keys,
            &unknown_counts,
            unknown_total,
            context.wall_tiles_remaining,
            opp_tenpai,
            min_fan,
        );
        if summary.qualifying {
            any_qualifying_tenpai = true;
            best_tenpai_ev = best_tenpai_ev.max(summary.ev);
            tenpai_summaries[d] = summary;
            if search.tenpai_ev_weight > 0.0 {
                adjusted[d] += search.tenpai_ev_weight * summary.ev;
            }
        }
    }

    // 2. Push/Fold calibrated opponent-threat defense (unclamped, adapts sharply to our tenpai EV & hand value).
    if search.dynamic_defense && search.defense_risk_weight > 0.0 {
        let threat_mult = opponent_threat_multipliers(context);
        let norm_val = if scores.value_for_risk.is_finite() {
            (scores.value_for_risk / 0.14).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        // Push harder when holding high-EV tenpai; fold much harder when non-tenpai / weak hand / late wall.
        let offense_strength = (best_tenpai_ev * 2.2 + 0.45 * norm_val).clamp(-0.7, 1.0);
        let late_wall_boost = if !any_qualifying_tenpai && context.wall_tiles_remaining <= 24 {
            0.45 * ((24 - context.wall_tiles_remaining.max(0)) as f32 / 24.0)
        } else {
            0.0
        };
        let defense_scale = (1.0 - 0.55 * offense_strength + late_wall_boost).clamp(0.35, 1.85);
        for d in 0..TILE_KIND_COUNT {
            if !features.discard_mask[d] || !adjusted[d].is_finite() {
                continue;
            }
            let mut threat_risk = 0.0_f32;
            for opp in 0..3 {
                let p_ron = opp_tenpai[opp] * sigmoid(scores.opponent_risk_logits[opp][d]);
                threat_risk += threat_mult[opp] * p_ron;
            }
            if threat_risk.is_finite() && threat_risk > 0.0 {
                adjusted[d] -= search.defense_risk_weight * defense_scale * threat_risk;
            }
        }
    }

    // 3. Exact 2-ply 1-shanten -> >=8-fan tenpai draw-expectation search on contested top-K discards.
    if allow_shanten1
        && !any_qualifying_tenpai
        && search.shanten1_ev_weight > 0.0
        && context.wall_tiles_remaining >= 4
    {
        let mut ranked: Vec<(usize, f32)> = (0..TILE_KIND_COUNT)
            .filter(|&d| features.discard_mask[d] && own_counts[d] > 0 && adjusted[d].is_finite())
            .map(|d| (d, adjusted[d]))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

        if ranked.len() >= 2 {
            let best_logit = ranked[0].1;
            let second_logit = ranked[1].1;
            if best_logit - second_logit <= 2.4 {
                let k = search.top_k.clamp(2, 6).min(ranked.len());
                for &(d, logit) in ranked.iter().take(k) {
                    if best_logit - logit > 2.4 {
                        break;
                    }
                    let mut after_d = own_counts;
                    after_d[d] -= 1;
                    let ev_1sh = evaluate_shanten1_exact_ev(
                        &after_d,
                        &context.player.meld_tile_key_groups,
                        &meld_open_flags,
                        context.player.flower_count,
                        context.seat_index,
                        &seat_wind,
                        round_wind,
                        &context.visible_tile_keys,
                        &unknown_counts,
                        unknown_total,
                        context.wall_tiles_remaining,
                        opp_tenpai,
                        min_fan,
                    );
                    if ev_1sh > 0.0 {
                        adjusted[d] += search.shanten1_ev_weight * ev_1sh;
                    }
                }
            }
        }
    }

    // 4. Optional CRN 1-ply neural belief rollout on tight contested non-tenpai turns.
    if allow_shanten1
        && !any_qualifying_tenpai
        && search.belief_rollout_draws > 0
        && search.belief_value_weight > 0.0
        && context.wall_tiles_remaining >= 8
    {
        apply_crn_belief_rollout(
            model_path,
            context,
            features,
            &own_counts,
            &unknown_counts,
            search,
            &mut adjusted,
        );
    }

    (adjusted, tenpai_summaries)
}

fn simulate_discard_and_draw_context(
    context: &BotContext,
    discard_idx: usize,
    draw_idx: usize,
) -> Option<BotContext> {
    let discard_key = TILE_KEYS[discard_idx];
    let draw_key = TILE_KEYS[draw_idx];
    let mut next = context.clone();
    let pos = next
        .player
        .concealed_tiles
        .iter()
        .position(|t| !t.is_flower && t.tile_key == discard_key)?;
    next.player.concealed_tiles.remove(pos);
    next.player.concealed_tile_counts[discard_idx] =
        next.player.concealed_tile_counts[discard_idx].saturating_sub(1);

    let draw_id = format!("sim_{draw_key}");
    next.player
        .concealed_tiles
        .push(crate::projection::bot_view::BotTileView {
            tile_id: draw_id.clone(),
            tile_key: draw_key.to_string(),
            is_flower: false,
        });
    next.player.concealed_tile_counts[draw_idx] =
        next.player.concealed_tile_counts[draw_idx].saturating_add(1);
    next.drawn_tile_id = Some(draw_id);
    next.visible_tile_keys.push(discard_key.to_string());
    if let Some(own_river) = next.opponent_discards_by_seat.get_mut(context.seat_index) {
        own_river.push(discard_key.to_string());
    }
    next.table_events.push(BotTableEventView {
        seat_index: context.seat_index,
        tile_key: discard_key.to_string(),
        event_kind: crate::core::state::TABLE_EVENT_HAND_CUT,
    });
    next.wall_tiles_remaining = (next.wall_tiles_remaining - 4).max(1);
    next.restricted_discard_tile_key = None;
    next.self_kong_candidates.clear();
    next.claim_options.clear();
    next.last_discard_tile_key = None;
    Some(next)
}

fn apply_crn_belief_rollout(
    model_path: Option<&Path>,
    context: &BotContext,
    features: &BotFeaturesV2,
    own_counts: &[u8; TILE_KIND_COUNT],
    unknown_counts: &[u8; TILE_KIND_COUNT],
    search: &SearchConfig,
    adjusted: &mut [f32; TILE_KIND_COUNT],
) {
    let mut ranked: Vec<(usize, f32)> = (0..TILE_KIND_COUNT)
        .filter(|&d| features.discard_mask[d] && own_counts[d] > 0 && adjusted[d].is_finite())
        .map(|d| (d, adjusted[d]))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    if ranked.len() < 2 || ranked[0].1 - ranked[1].1 > 0.75 {
        return;
    }

    let cands: Vec<usize> = ranked
        .iter()
        .take(3)
        .filter(|&&(_, l)| ranked[0].1 - l <= 0.75)
        .map(|&(d, _)| d)
        .collect();
    if cands.len() < 2 {
        return;
    }

    // Select M deterministic high-probability useful live draws shared across ALL candidates (CRN).
    let mut draw_pool: Vec<(usize, u8, u8)> = (0..TILE_KIND_COUNT)
        .filter_map(|t| {
            let rem = unknown_counts[t];
            if rem == 0 || own_counts[t] >= 4 {
                return None;
            }
            let rel = if own_counts[t] > 0 {
                2
            } else if t < HONOR_TILE_START {
                let s = (t / 9) * 9;
                let r = t % 9;
                if (r > 0 && own_counts[s + r - 1] > 0) || (r < 8 && own_counts[s + r + 1] > 0) {
                    2
                } else if (r > 1 && own_counts[s + r - 2] > 0) || (r < 7 && own_counts[s + r + 2] > 0)
                {
                    1
                } else {
                    0
                }
            } else {
                0
            };
            (rel > 0).then_some((t, rel, rem))
        })
        .collect();
    draw_pool.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
    draw_pool.truncate(search.belief_rollout_draws.clamp(2, 12));
    if draw_pool.is_empty() {
        return;
    }

    let weight_sum: f32 = draw_pool.iter().map(|&(_, _, rem)| f32::from(rem)).sum();
    if weight_sum <= 0.0 {
        return;
    }

    let mut cand_vals = Vec::with_capacity(cands.len());
    for &d in &cands {
        let mut expected_v = 0.0_f32;
        let mut ok_weight = 0.0_f32;
        for &(t, _, rem) in &draw_pool {
            let Some(next_ctx) = simulate_discard_and_draw_context(context, d, t) else {
                continue;
            };
            let Some((next_scores, _)) =
                super::neural::neural_decision_scores_for_context(model_path, &next_ctx)
            else {
                return;
            };
            let w = f32::from(rem);
            expected_v += w * next_scores.value_for_risk;
            ok_weight += w;
        }
        if ok_weight > 0.0 {
            cand_vals.push((d, expected_v / ok_weight));
        }
    }
    if cand_vals.len() < 2 {
        return;
    }
    let mean_v = cand_vals.iter().map(|&(_, v)| v).sum::<f32>() / (cand_vals.len() as f32);
    for (d, v) in cand_vals {
        let bonus = search.belief_value_weight * (v - mean_v).clamp(-0.25, 0.25);
        if bonus.is_finite() {
            adjusted[d] += bonus;
        }
    }
}

fn masked_softmax_claims(
    logits: &[f32; CLAIM_ACTION_COUNT],
    mask: &[bool; CLAIM_ACTION_COUNT],
) -> [f32; CLAIM_ACTION_COUNT] {
    let mut probs = [0.0_f32; CLAIM_ACTION_COUNT];
    let Some(max_l) = logits
        .iter()
        .zip(mask.iter())
        .filter_map(|(&l, &ok)| (ok && l.is_finite()).then_some(l))
        .max_by(f32::total_cmp)
    else {
        return probs;
    };
    let mut sum = 0.0_f32;
    for i in 0..CLAIM_ACTION_COUNT {
        if mask[i] && logits[i].is_finite() {
            let w = (logits[i] - max_l).exp();
            probs[i] = w;
            sum += w;
        }
    }
    if sum > 0.0 {
        for p in &mut probs {
            *p /= sum;
        }
    }
    probs
}

/// Construct an exact post-claim `BotContext` after executing a `chow` or `pung` option.
fn simulate_post_claim_context(
    context: &BotContext,
    option: &BotClaimOption,
) -> Option<BotContext> {
    if option.action_type != "chow" && option.action_type != "pung" {
        return None;
    }
    let claimed_key = context.last_discard_tile_key.as_deref()?;
    let mut next = context.clone();
    let mut consumed_keys = Vec::with_capacity(option.tile_ids.len() + 1);
    consumed_keys.push(claimed_key.to_string());

    for remove_id in &option.tile_ids {
        let pos = next
            .player
            .concealed_tiles
            .iter()
            .position(|t| &t.tile_id == remove_id)?;
        let removed = next.player.concealed_tiles.remove(pos);
        if let Some(ti) = tile_index(&removed.tile_key) {
            next.player.concealed_tile_counts[ti] =
                next.player.concealed_tile_counts[ti].saturating_sub(1);
        }
        next.visible_tile_keys.push(removed.tile_key.clone());
        consumed_keys.push(removed.tile_key);
    }
    consumed_keys.sort_by_key(|k| tile_index(k).unwrap_or(usize::MAX));
    next.player.meld_tile_key_groups.push(consumed_keys);

    let event_kind = if option.action_type == "chow" {
        TABLE_EVENT_CHOW
    } else {
        TABLE_EVENT_PUNG
    };
    next.table_events.push(BotTableEventView {
        seat_index: context.seat_index,
        tile_key: claimed_key.to_string(),
        event_kind,
    });
    next.drawn_tile_id = None;
    next.claim_options.clear();
    next.self_kong_candidates.clear();
    next.last_discard_tile_key = None;
    next.restricted_discard_tile_key = None;
    Some(next)
}

/// Stage 4 Claim 1-Ply Search: on contested chow/pung windows, simulates each plausible claim,
/// evaluates the post-claim hand with the v4 Transformer + exact 8-fan tenpai EV + forced discard
/// deal-in risk, and refines the claim logits.
pub(crate) fn search_claim_logits(
    model_path: Option<&Path>,
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
    search: &SearchConfig,
) -> [f32; CLAIM_ACTION_COUNT] {
    let mut adjusted = scores.claim_logits;
    if !search.enabled || !search.claim_lookahead {
        return adjusted;
    }

    let probs = masked_softmax_claims(&scores.claim_logits, &features.claim_mask);
    // Fast path: if the neural policy is overwhelmingly sure to pass, do zero extra NN calls.
    if probs[0] >= 0.94 {
        return adjusted;
    }

    let own_counts = concealed_counts_from_context(context);
    let (unknown_counts, unknown_total) = compute_unknown_counts_from_context(context);
    let (_, meld_open_flags) = crate::rules::standard::win::classify_meld_groups_for_projection(
        context.seat_index,
        &context.player.meld_tile_key_groups,
        &context.kong_entries,
    );
    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    let round_wind = context.round_wind.as_deref().unwrap_or("east");
    let opp_tenpai = opponent_tenpai_probs(scores);
    let min_fan = context.minimum_hu_fan.max(8);

    let pass_tenpai = evaluate_exact_tenpai_ev(
        &own_counts,
        &context.player.meld_tile_key_groups,
        &meld_open_flags,
        context.player.flower_count,
        context.seat_index,
        &seat_wind,
        round_wind,
        &context.visible_tile_keys,
        &unknown_counts,
        unknown_total,
        context.wall_tiles_remaining,
        opp_tenpai,
        min_fan,
    );
    let v_pass = scores.value_for_risk;

    for idx in 1..CLAIM_ACTION_COUNT {
        if !features.claim_mask[idx] || probs[idx] < 0.05 {
            continue;
        }
        let action_name = CLAIM_ACTIONS[idx];
        if action_name == "hu" || action_name == "kong" {
            continue;
        }
        let Some(option) = claim_option_for_ranked_action(context, action_name) else {
            continue;
        };
        let Some(post_ctx) = simulate_post_claim_context(context, option) else {
            continue;
        };
        let Some((post_scores, post_features)) =
            super::neural::neural_decision_scores_for_context(model_path, &post_ctx)
        else {
            continue;
        };

        let (post_discard_logits, post_tenpai_summaries) = search_discard_logits(
            model_path,
            &post_ctx,
            &post_features,
            &post_scores,
            risk_config,
            search,
            false,
        );
        let best_discard_idx = (0..TILE_KIND_COUNT)
            .filter(|&d| post_features.discard_mask[d] && post_discard_logits[d].is_finite())
            .max_by(|&a, &b| post_discard_logits[a].total_cmp(&post_discard_logits[b]));
        let Some(best_d) = best_discard_idx else {
            continue;
        };

        let joint_risk = post_scores.joint_deal_in_probabilities();
        let forced_risk = joint_risk[best_d].clamp(0.0, 1.0);
        let delta_v = (post_scores.value_for_risk - v_pass).clamp(-0.6, 0.6);
        let delta_tenpai = (post_tenpai_summaries[best_d].ev - pass_tenpai.ev).clamp(-0.8, 0.8);

        let bonus = search.claim_value_weight * delta_v
            + search.claim_tenpai_weight * delta_tenpai
            - search.claim_risk_weight * forced_risk;
        if bonus.is_finite() {
            adjusted[idx] += bonus;
        }
    }

    adjusted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::action_space::{CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT};
    use crate::bot::context::{BotPlayerContext, BotTileView, tile_counts34};
    use crate::bot::features::{FeatureVersion, encode_bot_context_v4};
    use std::collections::HashSet;

    fn make_context(keys: &[&str], visible: &[&str]) -> BotContext {
        let concealed_tiles: Vec<BotTileView> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| BotTileView {
                tile_id: format!("{k}#{i}"),
                tile_key: (*k).to_string(),
                is_flower: false,
            })
            .collect();
        let counts = tile_counts34(keys.iter().copied());
        BotContext {
            seat_index: 0,
            seat_count: 4,
            dealer_seat: 0,
            round_wind: Some("east".to_string()),
            minimum_hu_fan: 8,
            cumulative_scores: vec![0, 0, 0, 0],
            wall_tiles_remaining: 40,
            visible_tile_keys: visible.iter().map(|s| (*s).to_string()).collect(),
            opponent_discards_by_seat: vec![vec![], vec![], vec![], vec![]],
            opponent_melds_by_seat: vec![vec![], vec![], vec![], vec![]],
            discard_history: Vec::new(),
            table_events: Vec::new(),
            kong_entries: Vec::new(),
            player: BotPlayerContext {
                concealed_tiles,
                concealed_tile_counts: counts,
                meld_tile_key_groups: Vec::new(),
                flower_count: 0,
            },
            restricted_discard_tile_key: None,
            drawn_tile_id: None,
            self_kong_candidates: Vec::new(),
            claim_options: Vec::new(),
            last_discard_tile_key: None,
            add_kong_risk_tiles: HashSet::new(),
        }
    }

    #[test]
    fn exact_tenpai_ev_scores_dead_wait_as_zero_and_live_wait_positive() {
        // Full Flush (清一色, 24 fan) tenpai waiting on w1/w4
        let ctx_live = make_context(
            &[
                "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w9", "w9", "w2", "w3", "w4",
            ],
            &[],
        );
        let (unk_live, tot_live) = compute_unknown_counts_from_context(&ctx_live);
        let s_live = evaluate_exact_tenpai_ev(
            &ctx_live.player.concealed_tile_counts,
            &[],
            &[],
            0,
            0,
            "east",
            "east",
            &[],
            &unk_live,
            tot_live,
            40,
            [0.1, 0.1, 0.1],
            8,
        );
        assert!(s_live.qualifying);
        assert!(s_live.ev > 0.25, "expected high EV for live 24+ fan flush, got {}", s_live.ev);
        assert!(s_live.max_fan >= 24);

        // Single wait on w1 where all 4 copies of w1 are already visible -> dead wait EV = 0
        let ctx_dead = make_context(
            &[
                "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w9", "w9", "w9", "w2",
            ],
            &["w2", "w2", "w2"],
        );
        let (unk_dead, tot_dead) = compute_unknown_counts_from_context(&ctx_dead);
        // Only w2 is the single wait here, and all 4 copies of w2 are accounted for (1 in hand + 3 visible)
        assert_eq!(unk_dead[tile_index("w2").unwrap()], 0);
        let s_dead = evaluate_exact_tenpai_ev(
            &ctx_dead.player.concealed_tile_counts,
            &[],
            &[],
            0,
            0,
            "east",
            "east",
            &ctx_dead.visible_tile_keys,
            &unk_dead,
            tot_dead,
            40,
            [0.1, 0.1, 0.1],
            8,
        );
        assert_eq!(s_dead.ev, 0.0);
    }

    #[test]
    fn discard_search_prefers_qualifying_8fan_tenpai_over_dead_or_non_qualifying() {
        // Hand has two candidate discards with equal NN logits:
        // - Discard "t9" -> Full Flush (清一色 24+ fan) waiting on w1/w4 (live!)
        // - Discard "w2" -> breaks flush into non-tenpai / worse hand
        let ctx = make_context(
            &[
                "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w9", "w9", "w2", "w3", "w4", "t9",
            ],
            &[],
        );
        let features = encode_bot_context_v4(&ctx);
        let scores = NeuralDecisionScores {
            feature_version: FeatureVersion::V4,
            discard_logits: [0.0; TILE_KIND_COUNT],
            claim_logits: [0.0; CLAIM_ACTION_COUNT],
            self_kong_logits: [0.0; SELF_KONG_ACTION_COUNT],
            hu_logits: [0.0; 2],
            value_for_risk: 0.0,
            qualifying_fan_value: 0.2,
            risk_logits: [-4.0; TILE_KIND_COUNT],
            opponent_tenpai_logits: [-3.0; 3],
            opponent_risk_logits: [[-4.0; TILE_KIND_COUNT]; 3],
        };
        let mut search = SearchConfig::tactical_default();
        search.tenpai_ev_weight = 6.0;
        let (logits, summaries) =
            search_discard_logits(None, &ctx, &features, &scores, None, &search, true);
        let t9_idx = tile_index("t9").unwrap();
        let w2_idx = tile_index("w2").unwrap();
        assert!(summaries[t9_idx].qualifying);
        assert!(
            logits[t9_idx] > logits[w2_idx] + 0.5,
            "expected t9 ({}) >> w2 ({})",
            logits[t9_idx],
            logits[w2_idx]
        );
    }

    #[test]
    fn opponent_threat_multiplier_scales_up_for_single_suit_open_melds() {
        let mut ctx = make_context(&["w1", "w2", "w3"], &[]);
        ctx.opponent_melds_by_seat[1] = vec![
            vec!["b1".to_string(), "b2".to_string(), "b3".to_string()],
            vec!["b5".to_string(), "b5".to_string(), "b5".to_string()],
            vec!["red".to_string(), "red".to_string(), "red".to_string()],
        ];
        let mults = opponent_threat_multipliers(&ctx);
        assert!(mults[0] >= 1.50, "expected high flush+3meld threat, got {}", mults[0]);
        assert_eq!(mults[1], 1.0);
        assert_eq!(mults[2], 1.0);
    }

    #[test]
    fn tactical_default_uses_verified_push_fold_defense_params() {
        let cfg = SearchConfig::tactical_default();
        assert!(cfg.enabled);
        assert!(cfg.dynamic_defense);
        assert!(!cfg.claim_lookahead);
        assert_eq!(cfg.tenpai_ev_weight, 0.0);
        assert_eq!(cfg.shanten1_ev_weight, 0.0);
        assert_eq!(cfg.defense_risk_weight, 12.0);
        assert_eq!(cfg.belief_rollout_draws, 0);
    }
}
