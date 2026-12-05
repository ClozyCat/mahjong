use super::action_space::{
    CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT, TILE_KEYS, TILE_KIND_COUNT, claim_action_index,
    self_kong_action_index, tile_index,
};
use super::context::{BotContext, BotSelfKongKind, seat_wind_key};
use crate::core::state::{
    TABLE_EVENT_CONCEALED_KONG, TABLE_EVENT_HAND_CUT, TABLE_EVENT_TSUMOGIRI,
};
use crate::room_scoring::RoomScoringCache;
use crate::rules::scoring::{
    EvaluationInput, TimingFeatures, decompose_winning_hand_with_melds_uncached,
    evaluate_fans_uncached, extract_hand_features_uncached, winning_tile_indices_from_counts,
};

const TILE_PLANE_COUNT: usize = 10;
const SCALAR_FEATURE_COUNT: usize = 13;
const TILE_PLANE_COUNT_V3: usize = 24;
pub(crate) const SCALAR_FEATURE_COUNT_V3: usize = 18;
pub(crate) const TILE_PLANE_COUNT_V4: usize = 34;
pub(crate) const SCALAR_FEATURE_COUNT_V4: usize = 26;
const DISCARD_SEQUENCE_LENGTH: usize = 32;
const DISCARD_EVENT_FEATURE_COUNT: usize = 40;
pub(crate) const EVENT_SEQUENCE_LENGTH_V4: usize = 128;
pub(crate) const EVENT_FEATURE_COUNT_V4: usize = 48;

#[allow(dead_code)]
const GLOBAL_TILE_PLANE_COUNT: usize = 40;
#[allow(dead_code)]
const GLOBAL_SCALAR_FEATURE_COUNT: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FeatureVersion {
    V2,
    V3,
    V4,
}

#[derive(Clone, Debug)]
pub(crate) struct BotFeaturesV2 {
    pub(crate) feature_version: FeatureVersion,
    pub(crate) tile_plane_count: usize,
    pub(crate) scalar_feature_count: usize,
    pub(crate) sequence_length: usize,
    pub(crate) sequence_feature_count: usize,
    pub(crate) tile_planes: Vec<f32>,
    pub(crate) scalar_features: Vec<f32>,
    pub(crate) discard_sequence: Vec<f32>,
    pub(crate) discard_mask: [bool; TILE_KIND_COUNT],
    pub(crate) claim_mask: [bool; CLAIM_ACTION_COUNT],
    pub(crate) self_kong_mask: [bool; SELF_KONG_ACTION_COUNT],
    pub(crate) hu_mask: [bool; 2],
}

pub(crate) fn encode_bot_context_for_version(
    context: &BotContext,
    version: FeatureVersion,
) -> BotFeaturesV2 {
    match version {
        FeatureVersion::V2 => encode_bot_context_v2(context),
        FeatureVersion::V3 => encode_bot_context_v3(context),
        FeatureVersion::V4 => encode_bot_context_v4(context),
    }
}

pub(crate) fn encode_bot_context_v2(context: &BotContext) -> BotFeaturesV2 {
    BotFeaturesV2 {
        feature_version: FeatureVersion::V2,
        tile_plane_count: TILE_PLANE_COUNT,
        scalar_feature_count: SCALAR_FEATURE_COUNT,
        sequence_length: DISCARD_SEQUENCE_LENGTH,
        sequence_feature_count: DISCARD_EVENT_FEATURE_COUNT,
        tile_planes: encode_tile_planes(context),
        scalar_features: encode_scalar_features(context),
        discard_sequence: encode_discard_sequence(context),
        discard_mask: legal_discard_mask(context),
        claim_mask: legal_claim_mask(context),
        self_kong_mask: legal_self_kong_mask(context),
        hu_mask: legal_hu_mask(context),
    }
}

pub(crate) fn encode_bot_context_v3(context: &BotContext) -> BotFeaturesV2 {
    let (_, meld_open_flags) = crate::rules::standard::win::classify_meld_groups_for_projection(
        context.seat_index,
        &context.player.meld_tile_key_groups,
        &context.kong_entries,
    );
    BotFeaturesV2 {
        feature_version: FeatureVersion::V3,
        tile_plane_count: TILE_PLANE_COUNT_V3,
        scalar_feature_count: SCALAR_FEATURE_COUNT_V3,
        sequence_length: DISCARD_SEQUENCE_LENGTH,
        sequence_feature_count: DISCARD_EVENT_FEATURE_COUNT,
        tile_planes: encode_tile_planes_v3(context, &meld_open_flags),
        scalar_features: encode_scalar_features_v3(context, &meld_open_flags),
        discard_sequence: encode_discard_sequence(context),
        discard_mask: legal_discard_mask(context),
        claim_mask: legal_claim_mask(context),
        self_kong_mask: legal_self_kong_mask(context),
        hu_mask: legal_hu_mask(context),
    }
}

pub(crate) fn encode_bot_context_v4(context: &BotContext) -> BotFeaturesV2 {
    let (_, meld_open_flags) = crate::rules::standard::win::classify_meld_groups_for_projection(
        context.seat_index,
        &context.player.meld_tile_key_groups,
        &context.kong_entries,
    );
    let (tile_planes, self_tenpai_reachable) = encode_tile_planes_v4(context, &meld_open_flags);
    let scalar_features =
        encode_scalar_features_v4(context, &meld_open_flags, self_tenpai_reachable);
    BotFeaturesV2 {
        feature_version: FeatureVersion::V4,
        tile_plane_count: TILE_PLANE_COUNT_V4,
        scalar_feature_count: SCALAR_FEATURE_COUNT_V4,
        sequence_length: EVENT_SEQUENCE_LENGTH_V4,
        sequence_feature_count: EVENT_FEATURE_COUNT_V4,
        tile_planes,
        scalar_features,
        discard_sequence: encode_event_sequence_v4(context),
        discard_mask: legal_discard_mask(context),
        claim_mask: legal_claim_mask(context),
        self_kong_mask: legal_self_kong_mask(context),
        hu_mask: legal_hu_mask(context),
    }
}

pub(crate) fn tile_plane_count_v4() -> usize {
    TILE_PLANE_COUNT_V4
}

#[cfg(test)]
pub(crate) fn tile_plane_count_v2() -> usize {
    TILE_PLANE_COUNT
}

#[cfg(test)]
pub(crate) fn scalar_feature_count_v2() -> usize {
    SCALAR_FEATURE_COUNT
}

pub(crate) fn tile_plane_count_v3() -> usize {
    TILE_PLANE_COUNT_V3
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn scalar_feature_count_v3() -> usize {
    SCALAR_FEATURE_COUNT_V3
}

pub(crate) fn discard_sequence_length_v2() -> usize {
    DISCARD_SEQUENCE_LENGTH
}

pub(crate) fn discard_event_feature_count_v2() -> usize {
    DISCARD_EVENT_FEATURE_COUNT
}

fn encode_tile_planes(context: &BotContext) -> Vec<f32> {
    let mut planes = vec![0.0_f32; TILE_PLANE_COUNT * TILE_KIND_COUNT];

    set_count_plane(
        &mut planes,
        0,
        context
            .player
            .concealed_tiles
            .iter()
            .filter(|tile| !tile.is_flower)
            .map(|tile| tile.tile_key.as_str()),
    );
    set_count_plane(
        &mut planes,
        1,
        context
            .player
            .meld_tile_key_groups
            .iter()
            .flat_map(|group| group.iter().map(String::as_str)),
    );
    set_count_plane(
        &mut planes,
        2,
        context.visible_tile_keys.iter().map(String::as_str),
    );

    for offset in 1..=3 {
        let seat = (context.seat_index + offset) % context.seat_count.max(1);
        if let Some(discards) = context.opponent_discards_by_seat.get(seat) {
            set_count_plane(
                &mut planes,
                2 + offset * 2 - 1,
                discards.iter().map(String::as_str),
            );
        }
        if let Some(melds) = context.opponent_melds_by_seat.get(seat) {
            set_count_plane(
                &mut planes,
                2 + offset * 2,
                melds
                    .iter()
                    .flat_map(|group| group.iter().map(String::as_str)),
            );
        }
    }

    if let Some(tile_key) = context.last_discard_tile_key.as_deref() {
        set_binary_tile(&mut planes, 9, tile_key);
    }

    planes
}

fn is_identical_meld(meld: &[String]) -> bool {
    meld.first()
        .is_some_and(|first| meld.iter().all(|tile_key| tile_key == first))
}

fn encode_tile_planes_v3(context: &BotContext, meld_open_flags: &[bool]) -> Vec<f32> {
    let mut planes = vec![0.0_f32; TILE_PLANE_COUNT_V3 * TILE_KIND_COUNT];

    // Planes 0..3: own concealed tiles thermometer encoding (>=1, >=2, >=3, >=4).
    let mut own_counts = [0_u8; TILE_KIND_COUNT];
    for tile in &context.player.concealed_tiles {
        if tile.is_flower {
            continue;
        }
        if let Some(index) = tile_index(&tile.tile_key) {
            own_counts[index] = own_counts[index].saturating_add(1).min(4);
        }
    }
    for (tile_idx, &count) in own_counts.iter().enumerate() {
        for level in 0..4 {
            if usize::from(count) > level {
                planes[level * TILE_KIND_COUNT + tile_idx] = 1.0;
            }
        }
    }

    // Planes 4..7: own melds split by chow / open pung / open kong / concealed kong.
    for (meld_idx, meld) in context.player.meld_tile_key_groups.iter().enumerate() {
        let is_open = meld_open_flags.get(meld_idx).copied().unwrap_or(true);
        if meld.len() == 4 && is_identical_meld(meld) {
            let plane = if is_open { 6 } else { 7 };
            if let Some(first) = meld.first() {
                set_binary_tile(&mut planes, plane, first);
            }
        } else if meld.len() == 3 && is_identical_meld(meld) {
            if let Some(first) = meld.first() {
                set_binary_tile(&mut planes, 5, first);
            }
        } else {
            add_normalized_count_plane(&mut planes, 4, meld.iter().map(String::as_str));
        }
    }

    // Plane 8: remaining unknown copies per tile kind, normalized to [0, 1].
    let mut known_counts = own_counts;
    for tile_key in &context.visible_tile_keys {
        if let Some(index) = tile_index(tile_key) {
            known_counts[index] = known_counts[index].saturating_add(1);
        }
    }
    // 4-tile kongs only add 3 copies into visible_tile_keys; account for the 4th copy.
    for melds in &context.opponent_melds_by_seat {
        for meld in melds {
            if meld.len() == 4 && is_identical_meld(meld) {
                if let Some(index) = meld.first().and_then(|key| tile_index(key)) {
                    known_counts[index] = known_counts[index].saturating_add(1);
                }
            }
        }
    }
    for (tile_idx, &known) in known_counts.iter().enumerate() {
        let remaining = 4_u8.saturating_sub(known);
        planes[8 * TILE_KIND_COUNT + tile_idx] = f32::from(remaining) / 4.0;
    }

    // Plane 9: own discards (count / 4).
    let seat_count = context.seat_count.max(1);
    if let Some(own_discards) = context.opponent_discards_by_seat.get(context.seat_index) {
        add_normalized_count_plane(&mut planes, 9, own_discards.iter().map(String::as_str));
    }

    // Planes 10..15: opponent +1/+2/+3 discards & all melds (count / 4).
    // Planes 16..18: opponent +1/+2/+3 pung/kong meld indicator.
    for offset in 1..=3 {
        let seat = (context.seat_index + offset) % seat_count;
        if let Some(discards) = context.opponent_discards_by_seat.get(seat) {
            add_normalized_count_plane(
                &mut planes,
                10 + (offset - 1) * 2,
                discards.iter().map(String::as_str),
            );
        }
        if let Some(melds) = context.opponent_melds_by_seat.get(seat) {
            add_normalized_count_plane(
                &mut planes,
                11 + (offset - 1) * 2,
                melds
                    .iter()
                    .flat_map(|group| group.iter().map(String::as_str)),
            );
            for meld in melds {
                if meld.len() >= 3 && is_identical_meld(meld) {
                    if let Some(first) = meld.first() {
                        set_binary_tile(&mut planes, 15 + offset, first);
                    }
                }
            }
        }
    }

    // Plane 19: last_discard_tile_key.
    if let Some(tile_key) = context.last_discard_tile_key.as_deref() {
        set_binary_tile(&mut planes, 19, tile_key);
    }

    // Plane 20: drawn_tile.
    if let Some(drawn_id) = context.drawn_tile_id.as_deref() {
        if let Some(drawn_tile) = context
            .player
            .concealed_tiles
            .iter()
            .find(|tile| !tile.is_flower && tile.tile_id == drawn_id)
        {
            set_binary_tile(&mut planes, 20, &drawn_tile.tile_key);
        }
    }

    // Plane 21: restricted_discard_tile_key.
    if let Some(tile_key) = context.restricted_discard_tile_key.as_deref() {
        set_binary_tile(&mut planes, 21, tile_key);
    }

    // Plane 22: round wind tile one-hot (east/south/west/north -> 27..30).
    let round_wind_index = standard_wind_index(context.round_wind.as_deref().unwrap_or("east"));
    planes[22 * TILE_KIND_COUNT + 27 + round_wind_index] = 1.0;

    // Plane 23: seat wind tile one-hot (east/south/west/north -> 27..30).
    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    let seat_wind_index = standard_wind_index(&seat_wind);
    planes[23 * TILE_KIND_COUNT + 27 + seat_wind_index] = 1.0;

    planes
}

fn encode_scalar_features_v3(context: &BotContext, meld_open_flags: &[bool]) -> Vec<f32> {
    let mut features = encode_scalar_features(context);
    features.resize(SCALAR_FEATURE_COUNT_V3, 0.0);

    let mut open_meld_count = 0_usize;
    let mut chow_count = 0_usize;
    let mut pung_or_kong_count = 0_usize;
    for (idx, meld) in context.player.meld_tile_key_groups.iter().enumerate() {
        if meld_open_flags.get(idx).copied().unwrap_or(true) {
            open_meld_count += 1;
        }
        if meld.len() >= 3 && is_identical_meld(meld) {
            pung_or_kong_count += 1;
        } else if !meld.is_empty() {
            chow_count += 1;
        }
    }

    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    let seat_wind_index = standard_wind_index(&seat_wind);
    features[13] = if open_meld_count == 0 { 1.0 } else { 0.0 };
    features[14] = (open_meld_count.min(4) as f32) / 4.0;
    features[15] = (chow_count.min(4) as f32) / 4.0;
    features[16] = (pung_or_kong_count.min(4) as f32) / 4.0;
    features[17] = (seat_wind_index as f32) / 3.0;
    features
}

/// Shared exact Guobiao 8-fan tactical plane calculator used by BOTH live v4 inference
/// (`encode_bot_context_v4`) AND offline v9 dataset export (`replay.rs`) for 100% bit-for-bit parity.
///
/// Returns `([4 * 34] planes, self_tenpai_reachable)`:
/// - Active turn (concealed_total % 3 == 2):
///   - plane 0: 1.0 if discarding tile `d` achieves exact >= min_fan tenpai
///   - plane 1: live unknown copies of qualifying waits / 12.0 (clamped 0..1)
///   - plane 2: ln(1 + max_qualifying_fan) / ln(89)
///   - plane 3: ln(1 + min_qualifying_fan) / ln(89)
/// - Claim window (concealed_total % 3 == 1):
///   - plane 0: 1.0 on each exact >= min_fan winning wait tile `w` of the current hand
///   - plane 1: live unknown copies of wait `w` / 4.0
///   - plane 2: ln(1 + fan(w)) / ln(89)
///   - plane 3: 1.0 on qualifying wait tiles (already-tenpai indicator)
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_guobiao_tactical_planes_v4(
    concealed_counts: &[u8; TILE_KIND_COUNT],
    melds: &[Vec<String>],
    meld_open_flags: &[bool],
    flower_count: usize,
    seat_index: usize,
    seat_wind: &str,
    round_wind: &str,
    visible_tile_keys: &[String],
    unknown_counts: &[u8; TILE_KIND_COUNT],
    minimum_hu_fan: i64,
) -> ([f32; 4 * TILE_KIND_COUNT], f32) {
    let mut out = [0.0_f32; 4 * TILE_KIND_COUNT];
    let total_concealed: usize = concealed_counts.iter().map(|&c| usize::from(c)).sum();
    let max_fan_log = 89.0_f32.ln();
    let mut open_melds_lazy: Option<Vec<Vec<String>>> = None;
    let mut meld_flat_lazy: Option<Vec<String>> = None;
    let mut any_reachable = 0.0_f32;

    let eval_wait_fan = |hand_keys: &[String],
                         wait_idx: usize,
                         open_melds_lazy: &mut Option<Vec<Vec<String>>>,
                         meld_flat_lazy: &mut Option<Vec<String>>|
     -> Option<i64> {
        let tile_key = TILE_KEYS[wait_idx];
        let mut simulated = Vec::with_capacity(hand_keys.len() + 1);
        simulated.extend_from_slice(hand_keys);
        simulated.push(tile_key.to_string());
        let decompositions = decompose_winning_hand_with_melds_uncached(&simulated, melds);
        if decompositions.is_empty() {
            return None;
        }
        let open_melds = open_melds_lazy.get_or_insert_with(|| {
            melds
                .iter()
                .enumerate()
                .filter_map(|(i, m)| meld_open_flags.get(i).copied().unwrap_or(true).then(|| m.clone()))
                .collect()
        });
        let meld_flat = meld_flat_lazy
            .get_or_insert_with(|| melds.iter().flatten().cloned().collect());
        let features = extract_hand_features_uncached(
            hand_keys,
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
        let input = EvaluationInput {
            win_type: "discard".to_string(),
            winner_seat: Some(seat_index),
            discarder_seat: Some((seat_index + 3) % 4),
            ready_hand_declared: false,
            flower_count,
            seat_count: 4,
            features,
            timing: TimingFeatures::default(),
            kong_entries: Vec::new(),
            tile_keys: all_tiles,
            visible_tile_keys: visible_tile_keys.to_vec(),
            concealed_tile_keys: hand_keys.to_vec(),
            meld_tile_key_groups: melds.to_vec(),
            open_meld_tile_key_groups: open_melds.clone(),
            incoming_tile: Some(tile_key.to_string()),
            winning_tile: Some(tile_key.to_string()),
            decompositions,
        };
        let eval = evaluate_fans_uncached(input, minimum_hu_fan);
        if eval.minimum_qualifying_fan_total >= minimum_hu_fan {
            Some(eval.fan_total.max(eval.minimum_qualifying_fan_total))
        } else {
            None
        }
    };

    if total_concealed % 3 == 2 {
        // Active turn: evaluate each candidate discard d
        for d in 0..TILE_KIND_COUNT {
            if concealed_counts[d] == 0 {
                continue;
            }
            let mut after = *concealed_counts;
            after[d] -= 1;
            let shape_waits = winning_tile_indices_from_counts(&after, melds.len());
            if shape_waits.is_empty() {
                continue;
            }
            let mut hand_keys = Vec::with_capacity(total_concealed - 1);
            for (ti, &cnt) in after.iter().enumerate() {
                for _ in 0..cnt {
                    hand_keys.push(TILE_KEYS[ti].to_string());
                }
            }
            let mut qualifying = false;
            let mut live_wait_sum = 0_u32;
            let mut max_fan = 0_i64;
            let mut min_fan = i64::MAX;
            for &wait_idx in &shape_waits {
                if let Some(fan) =
                    eval_wait_fan(&hand_keys, wait_idx, &mut open_melds_lazy, &mut meld_flat_lazy)
                {
                    qualifying = true;
                    live_wait_sum += u32::from(unknown_counts[wait_idx]);
                    max_fan = max_fan.max(fan);
                    min_fan = min_fan.min(fan);
                }
            }
            if qualifying {
                any_reachable = 1.0;
                out[d] = 1.0;
                out[TILE_KIND_COUNT + d] = (live_wait_sum as f32 / 12.0).clamp(0.0, 1.0);
                out[2 * TILE_KIND_COUNT + d] =
                    ((1.0 + max_fan as f32).ln() / max_fan_log).clamp(0.0, 1.0);
                out[3 * TILE_KIND_COUNT + d] =
                    ((1.0 + min_fan.min(max_fan) as f32).ln() / max_fan_log).clamp(0.0, 1.0);
            }
        }
    } else if total_concealed % 3 == 1 {
        // Claim window: evaluate current 13-tile hand waits
        let shape_waits = winning_tile_indices_from_counts(concealed_counts, melds.len());
        if !shape_waits.is_empty() {
            let mut hand_keys = Vec::with_capacity(total_concealed);
            for (ti, &cnt) in concealed_counts.iter().enumerate() {
                for _ in 0..cnt {
                    hand_keys.push(TILE_KEYS[ti].to_string());
                }
            }
            for &wait_idx in &shape_waits {
                if let Some(fan) =
                    eval_wait_fan(&hand_keys, wait_idx, &mut open_melds_lazy, &mut meld_flat_lazy)
                {
                    any_reachable = 1.0;
                    out[wait_idx] = 1.0;
                    out[TILE_KIND_COUNT + wait_idx] =
                        (f32::from(unknown_counts[wait_idx]) / 4.0).clamp(0.0, 1.0);
                    out[2 * TILE_KIND_COUNT + wait_idx] =
                        ((1.0 + fan as f32).ln() / max_fan_log).clamp(0.0, 1.0);
                    out[3 * TILE_KIND_COUNT + wait_idx] = 1.0;
                }
            }
        }
    }

    (out, any_reachable)
}

fn encode_tile_planes_v4(context: &BotContext, meld_open_flags: &[bool]) -> (Vec<f32>, f32) {
    let base_v3 = encode_tile_planes_v3(context, meld_open_flags);
    let mut planes = vec![0.0_f32; TILE_PLANE_COUNT_V4 * TILE_KIND_COUNT];
    planes[..base_v3.len()].copy_from_slice(&base_v3);

    let seat_count = context.seat_count.max(1);

    // Planes 24..27: opponent +1/+2/+3 hand-cut (手切) discard counts (count / 4.0)
    for event in &context.table_events {
        if event.event_kind != TABLE_EVENT_HAND_CUT {
            continue;
        }
        let rel = (event.seat_index + seat_count - context.seat_index) % seat_count;
        if (1..=3).contains(&rel) {
            if let Some(ti) = tile_index(&event.tile_key) {
                let offset = (24 + rel - 1) * TILE_KIND_COUNT + ti;
                planes[offset] = (planes[offset] + 0.25).min(1.0);
            }
        }
    }

    // Planes 27..30: opponent +1/+2/+3 chow meld tile counts (count / 4.0)
    for offset in 1..=3 {
        let seat = (context.seat_index + offset) % seat_count;
        if let Some(melds) = context.opponent_melds_by_seat.get(seat) {
            for meld in melds {
                if !meld.is_empty() && !is_identical_meld(meld) {
                    add_normalized_count_plane(
                        &mut planes,
                        27 + offset - 1,
                        meld.iter().map(String::as_str),
                    );
                }
            }
        }
    }

    // Reconstruct own concealed counts & unknown tile counts for exact 8-fan tactical planes
    let mut own_counts = [0_u8; TILE_KIND_COUNT];
    for tile in &context.player.concealed_tiles {
        if !tile.is_flower {
            if let Some(idx) = tile_index(&tile.tile_key) {
                own_counts[idx] = own_counts[idx].saturating_add(1);
            }
        }
    }
    let mut unknown_counts = [0_u8; TILE_KIND_COUNT];
    for t in 0..TILE_KIND_COUNT {
        unknown_counts[t] = (planes[8 * TILE_KIND_COUNT + t] * 4.0).round().clamp(0.0, 4.0) as u8;
    }

    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    let round_wind = context.round_wind.as_deref().unwrap_or("east");
    let (tactical_planes, self_tenpai_reachable) = compute_guobiao_tactical_planes_v4(
        &own_counts,
        &context.player.meld_tile_key_groups,
        meld_open_flags,
        context.player.flower_count,
        context.seat_index,
        &seat_wind,
        round_wind,
        &context.visible_tile_keys,
        &unknown_counts,
        context.minimum_hu_fan.max(8),
    );
    planes[30 * TILE_KIND_COUNT..34 * TILE_KIND_COUNT].copy_from_slice(&tactical_planes);

    (planes, self_tenpai_reachable)
}

fn encode_scalar_features_v4(
    context: &BotContext,
    meld_open_flags: &[bool],
    self_tenpai_reachable: f32,
) -> Vec<f32> {
    let mut features = encode_scalar_features_v3(context, meld_open_flags);
    features.resize(SCALAR_FEATURE_COUNT_V4, 0.0);

    let seat_count = context.seat_count.max(1);
    for offset in 1..=3 {
        let seat = (context.seat_index + offset) % seat_count;
        let opp_melds = context
            .opponent_melds_by_seat
            .get(seat)
            .map(|m| m.len())
            .unwrap_or(0);
        features[18 + offset - 1] = (opp_melds.min(4) as f32) / 4.0;

        // Hand-cut ratio over this opponent's last 6 discards (sudden drop -> strong tenpai tell)
        let mut recent_total = 0_u32;
        let mut recent_hand_cut = 0_u32;
        for event in context.table_events.iter().rev() {
            if event.seat_index != seat {
                continue;
            }
            if event.event_kind == TABLE_EVENT_HAND_CUT || event.event_kind == TABLE_EVENT_TSUMOGIRI {
                recent_total += 1;
                if event.event_kind == TABLE_EVENT_HAND_CUT {
                    recent_hand_cut += 1;
                }
                if recent_total >= 6 {
                    break;
                }
            }
        }
        features[21 + offset - 1] = if recent_total > 0 {
            recent_hand_cut as f32 / recent_total as f32
        } else {
            0.0
        };
    }

    features[24] = self_tenpai_reachable;
    let event_len = if !context.table_events.is_empty() {
        context.table_events.len()
    } else {
        context.discard_history.len()
    };
    features[25] = (event_len.min(EVENT_SEQUENCE_LENGTH_V4) as f32) / (EVENT_SEQUENCE_LENGTH_V4 as f32);
    features
}

fn encode_event_sequence_v4(context: &BotContext) -> Vec<f32> {
    let mut sequence = vec![0.0_f32; EVENT_SEQUENCE_LENGTH_V4 * EVENT_FEATURE_COUNT_V4];
    let seat_count = context.seat_count.max(1);

    let fallback_events: Vec<crate::projection::bot_view::BotTableEventView>;
    let events: &[crate::projection::bot_view::BotTableEventView] = if !context.table_events.is_empty()
    {
        &context.table_events
    } else {
        fallback_events = context
            .discard_history
            .iter()
            .map(|e| crate::projection::bot_view::BotTableEventView {
                seat_index: e.seat_index,
                tile_key: e.tile_key.clone(),
                event_kind: TABLE_EVENT_HAND_CUT,
            })
            .collect();
        &fallback_events
    };

    let retained_len = events.len().min(EVENT_SEQUENCE_LENGTH_V4);
    let start_idx = events.len().saturating_sub(retained_len);
    let start_slot = EVENT_SEQUENCE_LENGTH_V4 - retained_len;

    for (offset, event) in events[start_idx..].iter().enumerate() {
        let slot = start_slot + offset;
        let base = slot * EVENT_FEATURE_COUNT_V4;
        let hide_tile =
            event.event_kind == TABLE_EVENT_CONCEALED_KONG && event.seat_index != context.seat_index;
        if !hide_tile {
            if let Some(ti) = tile_index(&event.tile_key) {
                sequence[base + ti] = 1.0;
            }
        }
        let rel = (event.seat_index + seat_count - context.seat_index) % seat_count;
        if rel < 4 {
            sequence[base + TILE_KIND_COUNT + rel] = 1.0;
        }
        if (1..=7).contains(&event.event_kind) {
            sequence[base + 38 + usize::from(event.event_kind - 1)] = 1.0;
        }
        sequence[base + 45] = (slot + 1) as f32 / EVENT_SEQUENCE_LENGTH_V4 as f32;
        if offset + 1 == retained_len {
            sequence[base + 46] = 1.0;
        }
        sequence[base + 47] = 1.0;
    }

    sequence
}

fn add_normalized_count_plane<'a>(
    planes: &mut [f32],
    plane: usize,
    tile_keys: impl Iterator<Item = &'a str>,
) {
    for tile_key in tile_keys {
        if let Some(index) = tile_index(tile_key) {
            let offset = plane * TILE_KIND_COUNT + index;
            planes[offset] = (planes[offset] + 0.25).min(1.0);
        }
    }
}

fn encode_discard_sequence(context: &BotContext) -> Vec<f32> {
    let mut sequence = vec![0.0_f32; DISCARD_SEQUENCE_LENGTH * DISCARD_EVENT_FEATURE_COUNT];
    let retained_len = context.discard_history.len().min(DISCARD_SEQUENCE_LENGTH);
    let start_history = context.discard_history.len().saturating_sub(retained_len);
    let start_slot = DISCARD_SEQUENCE_LENGTH - retained_len;
    let seat_count = context.seat_count.max(1);

    for (offset, event) in context.discard_history[start_history..].iter().enumerate() {
        let slot = start_slot + offset;
        let base = slot * DISCARD_EVENT_FEATURE_COUNT;
        if let Some(index) = tile_index(&event.tile_key) {
            sequence[base + index] = 1.0;
        }
        let relative_seat = (event.seat_index + seat_count - context.seat_index) % seat_count;
        if relative_seat < 4 {
            sequence[base + TILE_KIND_COUNT + relative_seat] = 1.0;
        }
        sequence[base + 38] = (slot + 1) as f32 / DISCARD_SEQUENCE_LENGTH as f32;
        if offset + 1 == retained_len {
            sequence[base + 39] = 1.0;
        }
    }

    sequence
}

fn encode_scalar_features(context: &BotContext) -> Vec<f32> {
    let mut features = vec![0.0_f32; SCALAR_FEATURE_COUNT];
    features[0] = context.seat_index as f32 / 3.0;
    features[1] = context.dealer_seat as f32 / 3.0;
    features[2] = context.wall_tiles_remaining.max(0) as f32 / 84.0;
    features[3] = context.player.meld_tile_key_groups.len() as f32 / 4.0;
    features[4] = context.player.flower_count as f32 / 8.0;
    features[5] = f32::from(context.restricted_discard_tile_key.is_some());
    features[6] = f32::from(context.drawn_tile_id.is_some());
    features[7] = context.self_kong_candidates.len() as f32 / 4.0;
    features[8] = context.claim_options.len() as f32 / 4.0;
    features[9] = context
        .cumulative_scores
        .get(context.seat_index)
        .copied()
        .unwrap_or(0) as f32
        / 100.0;
    let round_wind_index = standard_wind_index(context.round_wind.as_deref().unwrap_or("east"));
    features[10] = round_wind_index as f32 / 3.0;
    let seat_wind = seat_wind_key(context.seat_index, context.dealer_seat);
    features[11] = f32::from(context.round_wind.as_deref() == Some(seat_wind.as_str()));
    features[12] = context.minimum_hu_fan as f32 / 16.0;
    features
}

fn standard_wind_index(wind: &str) -> usize {
    match wind {
        "south" => 1,
        "west" => 2,
        "north" => 3,
        _ => 0,
    }
}

fn legal_discard_mask(context: &BotContext) -> [bool; TILE_KIND_COUNT] {
    let mut mask = [false; TILE_KIND_COUNT];
    for tile in &context.player.concealed_tiles {
        if tile.is_flower
            || Some(tile.tile_key.as_str()) == context.restricted_discard_tile_key.as_deref()
        {
            continue;
        }
        if let Some(index) = tile_index(&tile.tile_key) {
            mask[index] = true;
        }
    }
    mask
}

fn legal_claim_mask(context: &BotContext) -> [bool; CLAIM_ACTION_COUNT] {
    let mut mask = [false; CLAIM_ACTION_COUNT];
    mask[claim_action_index("pass").expect("pass action")] = true;
    for option in &context.claim_options {
        if let Some(index) = claim_action_index(claim_mask_action_name(context, option)) {
            mask[index] = true;
        }
    }
    mask
}

fn claim_mask_action_name<'a>(
    context: &BotContext,
    option: &'a crate::projection::bot_view::BotClaimOption,
) -> &'a str {
    if option.action_type != "chow" {
        return option.action_type.as_str();
    }
    chow_action_name(context, option).unwrap_or("chow_mid")
}

fn chow_action_name(
    context: &BotContext,
    option: &crate::projection::bot_view::BotClaimOption,
) -> Option<&'static str> {
    let last_discard = context.last_discard_tile_key.as_deref()?;
    let discard_index = tile_index(last_discard)?;
    if discard_index >= 27 {
        return Some("chow_mid");
    }

    let mut keys = vec![last_discard.to_string()];
    for tile_id in &option.tile_ids {
        let tile = context
            .player
            .concealed_tiles
            .iter()
            .find(|tile| &tile.tile_id == tile_id)?;
        keys.push(tile.tile_key.clone());
    }

    keys.sort_by_key(|key| tile_index(key).unwrap_or(usize::MAX));
    let middle_index = tile_index(keys.get(1)?)?;
    if middle_index >= 27 || middle_index / 9 != discard_index / 9 {
        return Some("chow_mid");
    }
    if discard_index == middle_index - 1 {
        return Some("chow_left");
    }
    if discard_index == middle_index + 1 {
        return Some("chow_right");
    }
    Some("chow_mid")
}

fn legal_self_kong_mask(context: &BotContext) -> [bool; SELF_KONG_ACTION_COUNT] {
    let mut mask = [false; SELF_KONG_ACTION_COUNT];
    mask[self_kong_action_index("pass").expect("pass action")] = true;
    for candidate in &context.self_kong_candidates {
        let action_name = match candidate.kind {
            BotSelfKongKind::Concealed => "concealed_kong",
            BotSelfKongKind::Add => "add_kong",
        };
        if let Some(index) = self_kong_action_index(action_name) {
            mask[index] = true;
        }
    }
    mask
}

fn legal_hu_mask(context: &BotContext) -> [bool; 2] {
    let can_hu = context
        .claim_options
        .iter()
        .any(|option| option.action_type == "hu");
    [true, can_hu]
}

fn set_count_plane<'a>(planes: &mut [f32], plane: usize, tile_keys: impl Iterator<Item = &'a str>) {
    for tile_key in tile_keys {
        if let Some(index) = tile_index(tile_key) {
            let offset = plane * TILE_KIND_COUNT + index;
            planes[offset] = (planes[offset] + 1.0).min(4.0);
        }
    }
}

fn set_binary_tile(planes: &mut [f32], plane: usize, tile_key: &str) {
    if let Some(index) = tile_index(tile_key) {
        planes[plane * TILE_KIND_COUNT + index] = 1.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::bot_view::{BotContextView, BotPlayerView, BotTileView};
    use std::collections::HashSet;

    fn sample_context_with_tiles(tile_keys: &[&str]) -> BotContext {
        let concealed_tiles = tile_keys
            .iter()
            .enumerate()
            .map(|(index, tile_key)| BotTileView {
                tile_id: format!("{tile_key}#{index}"),
                tile_key: (*tile_key).to_string(),
                is_flower: false,
            })
            .collect::<Vec<_>>();
        let mut counts = [0_u8; TILE_KIND_COUNT];
        for tile_key in tile_keys {
            if let Some(index) = tile_index(tile_key) {
                counts[index] = counts[index].saturating_add(1);
            }
        }

        BotContextView {
            seat_index: 0,
            seat_count: 4,
            dealer_seat: 0,
            round_wind: Some("east".to_string()),
            minimum_hu_fan: crate::core::state::room::default_minimum_hu_fan(),
            cumulative_scores: vec![0, 0, 0, 0],
            wall_tiles_remaining: 42,
            visible_tile_keys: Vec::new(),
            opponent_discards_by_seat: vec![vec![], vec![], vec![], vec![]],
            opponent_melds_by_seat: vec![vec![], vec![], vec![], vec![]],
            discard_history: Vec::new(),
            table_events: Vec::new(),
            kong_entries: Vec::new(),
            player: BotPlayerView {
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
    fn active_turn_mask_allows_only_unrestricted_concealed_tiles() {
        let mut context = sample_context_with_tiles(&["w1", "w1", "t5", "red"]);
        context.restricted_discard_tile_key = Some("w1".to_string());

        let encoded = encode_bot_context_v2(&context);

        assert!(!encoded.discard_mask[tile_index("w1").unwrap()]);
        assert!(encoded.discard_mask[tile_index("t5").unwrap()]);
        assert!(encoded.discard_mask[tile_index("red").unwrap()]);
        assert!(!encoded.discard_mask[tile_index("b9").unwrap()]);
    }

    #[test]
    fn chow_claim_mask_preserves_left_middle_right_direction() {
        use crate::bot::action_space::claim_action_index;
        use crate::projection::bot_view::BotClaimOption;

        let mut context = sample_context_with_tiles(&["w4", "w5", "t1"]);
        context.last_discard_tile_key = Some("w3".to_string());
        context.claim_options = vec![BotClaimOption {
            action_type: "chow".to_string(),
            tile_ids: vec!["w4#0".to_string(), "w5#1".to_string()],
        }];

        let encoded = encode_bot_context_v2(&context);

        assert!(encoded.claim_mask[claim_action_index("pass").unwrap()]);
        assert!(encoded.claim_mask[claim_action_index("chow_left").unwrap()]);
        assert!(!encoded.claim_mask[claim_action_index("chow_mid").unwrap()]);
        assert!(!encoded.claim_mask[claim_action_index("chow_right").unwrap()]);
    }

    #[test]
    fn feature_shapes_are_stable() {
        let context = sample_context_with_tiles(&["w1", "t5", "red"]);
        let encoded = encode_bot_context_v2(&context);

        assert_eq!(
            encoded.tile_planes.len(),
            tile_plane_count_v2() * TILE_KIND_COUNT
        );
        assert_eq!(encoded.scalar_features.len(), scalar_feature_count_v2());
        assert_eq!(
            encoded.discard_sequence.len(),
            discard_sequence_length_v2() * discard_event_feature_count_v2()
        );
        assert_eq!(encoded.claim_mask.len(), CLAIM_ACTION_COUNT);
        assert_eq!(encoded.self_kong_mask.len(), SELF_KONG_ACTION_COUNT);
        assert_eq!(encoded.hu_mask.len(), 2);
    }

    #[test]
    fn scalar_features_include_round_wind_and_seat_wind_match() {
        let mut context = sample_context_with_tiles(&["w1", "t5", "red"]);
        context.seat_index = 1;
        context.dealer_seat = 0;
        context.round_wind = Some("south".to_string());

        let encoded = encode_bot_context_v2(&context);

        assert_eq!(encoded.scalar_features.len(), 13);
        assert_eq!(encoded.scalar_features[10], 1.0 / 3.0);
        assert_eq!(encoded.scalar_features[11], 1.0);
    }

    #[test]
    fn scalar_features_do_not_treat_absolute_seat_as_seat_wind() {
        let mut context = sample_context_with_tiles(&["w1", "t5", "red"]);
        context.seat_index = 1;
        context.dealer_seat = 0;
        context.round_wind = Some("north".to_string());

        let encoded = encode_bot_context_v2(&context);

        assert_eq!(encoded.scalar_features[10], 3.0 / 3.0);
        assert_eq!(encoded.scalar_features[11], 0.0);
    }

    #[test]
    fn discard_sequence_encodes_relative_source_and_latest_marker() {
        let mut context = sample_context_with_tiles(&["w1", "t5", "red"]);
        context.discard_history = vec![
            crate::projection::bot_view::BotDiscardEventView {
                seat_index: 1,
                tile_key: "w3".to_string(),
            },
            crate::projection::bot_view::BotDiscardEventView {
                seat_index: 2,
                tile_key: "t5".to_string(),
            },
        ];

        let encoded = encode_bot_context_v2(&context);
        let previous = (DISCARD_SEQUENCE_LENGTH - 2) * DISCARD_EVENT_FEATURE_COUNT;
        let latest = (DISCARD_SEQUENCE_LENGTH - 1) * DISCARD_EVENT_FEATURE_COUNT;

        assert_eq!(
            encoded.discard_sequence[previous + tile_index("w3").unwrap()],
            1.0
        );
        assert_eq!(
            encoded.discard_sequence[previous + TILE_KIND_COUNT + 1],
            1.0
        );
        assert_eq!(encoded.discard_sequence[previous + 39], 0.0);
        assert_eq!(
            encoded.discard_sequence[latest + tile_index("t5").unwrap()],
            1.0
        );
        assert_eq!(encoded.discard_sequence[latest + TILE_KIND_COUNT + 2], 1.0);
        assert_eq!(encoded.discard_sequence[latest + 39], 1.0);
    }

    #[test]
    fn v3_features_encode_thermometer_wind_planes_and_concealed_kong_flags() {
        let mut context = sample_context_with_tiles(&["w1", "w1", "w1", "t5", "red"]);
        context.seat_index = 1;
        context.dealer_seat = 0;
        context.round_wind = Some("south".to_string());
        context.drawn_tile_id = Some("red#4".to_string());
        context.player.meld_tile_key_groups = vec![
            vec![
                "b9".to_string(),
                "b9".to_string(),
                "b9".to_string(),
                "b9".to_string(),
            ],
        ];
        context.kong_entries = vec![crate::rules::scoring::KongEntry {
            kong_type: "concealed_kong".to_string(),
            actor_seat: 1,
            payer_seats: vec![0, 2, 3],
            tile_key: Some("b9".to_string()),
        }];

        let encoded = encode_bot_context_v3(&context);
        assert_eq!(encoded.tile_plane_count, 24);
        assert_eq!(encoded.scalar_feature_count, 18);
        assert_eq!(encoded.tile_planes.len(), 24 * 34);
        assert_eq!(encoded.scalar_features.len(), 18);

        let w1 = tile_index("w1").unwrap();
        // 3 copies of w1 -> planes 0,1,2 are 1.0, plane 3 is 0.0
        assert_eq!(encoded.tile_planes[0 * 34 + w1], 1.0);
        assert_eq!(encoded.tile_planes[1 * 34 + w1], 1.0);
        assert_eq!(encoded.tile_planes[2 * 34 + w1], 1.0);
        assert_eq!(encoded.tile_planes[3 * 34 + w1], 0.0);

        // Concealed kong b9 -> plane 7 (not plane 6), hand still concealed (scalar[13] == 1.0)
        let b9 = tile_index("b9").unwrap();
        assert_eq!(encoded.tile_planes[6 * 34 + b9], 0.0);
        assert_eq!(encoded.tile_planes[7 * 34 + b9], 1.0);
        assert_eq!(encoded.scalar_features[13], 1.0);

        // Drawn tile red -> plane 20
        assert_eq!(encoded.tile_planes[20 * 34 + tile_index("red").unwrap()], 1.0);
        // Round wind south & seat wind south -> planes 22 & 23 at index 28
        assert_eq!(encoded.tile_planes[22 * 34 + tile_index("south").unwrap()], 1.0);
        assert_eq!(encoded.tile_planes[23 * 34 + tile_index("south").unwrap()], 1.0);
    }
}

#[allow(dead_code)]
pub(crate) fn encode_global_features_v2(
    cache: &RoomScoringCache,
    current_seat: usize,
) -> (Vec<f32>, Vec<f32>) {
    let global_tile_planes = encode_global_tile_planes_v2(cache, current_seat);
    let global_scalar_features = encode_global_scalar_features_v2(cache, current_seat);
    (global_tile_planes, global_scalar_features)
}

#[cfg(test)]
pub(crate) fn global_tile_plane_count_v2() -> usize {
    GLOBAL_TILE_PLANE_COUNT
}

#[cfg(test)]
pub(crate) fn global_scalar_feature_count_v2() -> usize {
    GLOBAL_SCALAR_FEATURE_COUNT
}

#[allow(dead_code)]
fn encode_global_tile_planes_v2(cache: &RoomScoringCache, current_seat: usize) -> Vec<f32> {
    let mut planes = vec![0.0_f32; GLOBAL_TILE_PLANE_COUNT * TILE_KIND_COUNT];

    for player_offset in 0..cache.seat_count.min(4) {
        let absolute_seat = (current_seat + player_offset) % cache.seat_count.max(1);
        let base_plane = player_offset * TILE_PLANE_COUNT;

        if let Some(player) = cache.player(absolute_seat) {
            set_count_plane(
                &mut planes,
                base_plane,
                player.concealed_tile_keys.iter().map(String::as_str),
            );

            set_count_plane(
                &mut planes,
                base_plane + 1,
                player
                    .meld_tile_key_groups
                    .iter()
                    .flat_map(|group| group.iter().map(String::as_str)),
            );
        }

        set_count_plane(
            &mut planes,
            base_plane + 2,
            cache.visible_tile_keys.iter().map(String::as_str),
        );

        for opponent_offset in 1..=3 {
            let opponent_seat = (absolute_seat + opponent_offset) % cache.seat_count.max(1);
            if let Some(discards) = cache.opponent_discards_by_seat.get(opponent_seat) {
                set_count_plane(
                    &mut planes,
                    base_plane + 2 + opponent_offset * 2 - 1,
                    discards.iter().map(String::as_str),
                );
            }
            if let Some(melds) = cache.opponent_melds_by_seat.get(opponent_seat) {
                set_count_plane(
                    &mut planes,
                    base_plane + 2 + opponent_offset * 2,
                    melds
                        .iter()
                        .flat_map(|group| group.iter().map(String::as_str)),
                );
            }
        }

        if let Some(tile_key) = cache.last_discard_tile_key.as_deref() {
            set_binary_tile(&mut planes, base_plane + 9, tile_key);
        }
    }

    planes
}

#[allow(dead_code)]
fn encode_global_scalar_features_v2(cache: &RoomScoringCache, current_seat: usize) -> Vec<f32> {
    let mut features = vec![0.0_f32; GLOBAL_SCALAR_FEATURE_COUNT];
    let seat_count = cache.seat_count.max(1);

    for player_offset in 0..cache.seat_count.min(4) {
        let absolute_seat = (current_seat + player_offset) % seat_count;
        let base_idx = player_offset * 4;

        features[base_idx] = player_offset as f32 / 3.0;

        if let Some(player) = cache.player(absolute_seat) {
            features[base_idx + 1] = player.meld_tile_key_groups.len() as f32 / 4.0;
            features[base_idx + 2] = player.flower_count as f32 / 8.0;
        }

        features[base_idx + 3] = cache
            .cumulative_scores
            .get(absolute_seat)
            .copied()
            .unwrap_or(0) as f32
            / 100.0;
    }

    features[16] = cache.dealer_seat as f32 / 3.0;
    features[17] = cache.wall_tiles_remaining.max(0) as f32 / 84.0;

    let round_wind_index = standard_wind_index(cache.round_wind.as_deref().unwrap_or("east"));
    features[18] = round_wind_index as f32 / 3.0;

    features[19] = f32::from(cache.drawn_tile_id.is_some());

    features
}

#[cfg(test)]
mod global_features_tests {
    use super::*;
    use crate::core::state::{
        LastActionContext, MatchState, PendingTimeout, PlayerRoundState, RoomState,
        RoundScoreTrackers, RoundState, RuleRuntimeState, WallState,
    };
    use crate::core::tile::Tile;
    use crate::room_scoring::RoomScoringCache;
    use std::collections::BTreeMap;

    fn sample_global_cache() -> RoomScoringCache {
        let state = RoomState {
            table_code: "TEST".to_string(),
            phase: "playing".to_string(),
            mode: "normal".to_string(),
            owner_user_id: None,
            multiplier: 1,
            minimum_hu_fan: crate::core::state::room::default_minimum_hu_fan(),
            dealer_repeat_enabled: false,
            dealer_double_enabled: false,
            player_multiplier_selection_enabled: false,
            ready_hand_enabled: true,
            seats: Vec::new(),
            match_state: Some(MatchState {
                seed: 0,
                prevailing_wind: "east".to_string(),
                hand_number: 1,
                dealer_seat: 0,
                dealer_repeat_count: 0,
                cumulative_scores: BTreeMap::from([(0, 100), (1, -50), (2, 0), (3, 50)]),
                match_finished: false,
                last_completed_round_id: None,
                statistics: Default::default(),
                extra_time_pool: Default::default(),
            }),
            round_state: Some(RoundState {
                round_id: "round-1".to_string(),
                dealer_seat: 0,
                round_wind: "east".to_string(),
                current_actor: 0,
                phase: "playing".to_string(),
                wall: WallState {
                    tiles: Vec::new(),
                    head_index: 0,
                    tail_index: 41,
                },
                players: vec![
                    PlayerRoundState {
                        seat: 0,
                        is_ready_hand: false,
                        concealed_tiles: vec![
                            Tile::tile_key_only("w1"),
                            Tile::tile_key_only("w2"),
                            Tile::tile_key_only("w3"),
                        ],
                        melds: vec![vec!["t1".to_string(), "t2".to_string(), "t3".to_string()]],
                        display_melds: Vec::new(),
                        discards: vec![Tile::tile_key_only("w9")],
                        flowers: vec![Tile::tile_key_only("plum")],
                    },
                    PlayerRoundState {
                        seat: 1,
                        is_ready_hand: false,
                        concealed_tiles: vec![Tile::tile_key_only("b5"), Tile::tile_key_only("b6")],
                        melds: Vec::new(),
                        display_melds: Vec::new(),
                        discards: vec![Tile::tile_key_only("t9")],
                        flowers: Vec::new(),
                    },
                    PlayerRoundState {
                        seat: 2,
                        is_ready_hand: false,
                        concealed_tiles: vec![
                            Tile::tile_key_only("red"),
                            Tile::tile_key_only("green"),
                        ],
                        melds: Vec::new(),
                        display_melds: Vec::new(),
                        discards: Vec::new(),
                        flowers: vec![Tile::tile_key_only("orchid"), Tile::tile_key_only("bamboo")],
                    },
                    PlayerRoundState {
                        seat: 3,
                        is_ready_hand: false,
                        concealed_tiles: vec![Tile::tile_key_only("east")],
                        melds: Vec::new(),
                        display_melds: Vec::new(),
                        discards: Vec::new(),
                        flowers: Vec::new(),
                    },
                ],
                discard_history: Vec::new(),
                pending_action: None,
                last_discard: Some(Tile::tile_key_only("w9")),
                restricted_discard_tile_key: None,
                score_trackers: RoundScoreTrackers::default(),
                last_action_context: LastActionContext::default(),
                rule_state: RuleRuntimeState::default(),
                settlement: None,
                version: 1,
            }),
            pending_timeout: Some(PendingTimeout {
                kind: "active_turn".to_string(),
                seat_index: 0,
                extra_time_seat: None,
                deadline_at: None,
                drawn_tile_id: Some("tile#123".to_string()),
                extended_with_extra: false,
            }),
            continue_action: None,
        };

        RoomScoringCache::from_state(&state)
    }

    #[test]
    fn global_feature_shapes_are_correct() {
        let cache = sample_global_cache();
        let (tile_planes, scalar_features) = encode_global_features_v2(&cache, 0);

        assert_eq!(
            tile_planes.len(),
            global_tile_plane_count_v2() * TILE_KIND_COUNT
        );
        assert_eq!(scalar_features.len(), global_scalar_feature_count_v2());
        assert_eq!(tile_planes.len(), 40 * 34);
        assert_eq!(scalar_features.len(), 20);
    }

    #[test]
    fn global_tile_planes_encode_all_players() {
        let cache = sample_global_cache();
        let (tile_planes, _) = encode_global_features_v2(&cache, 0);

        let player0_base = 0 * TILE_KIND_COUNT;
        assert_eq!(tile_planes[player0_base + tile_index("w1").unwrap()], 1.0);
        assert_eq!(tile_planes[player0_base + tile_index("w2").unwrap()], 1.0);

        let player1_base = 10 * TILE_KIND_COUNT;
        assert_eq!(tile_planes[player1_base + tile_index("b5").unwrap()], 1.0);
    }

    #[test]
    fn global_scalar_features_encode_per_player_stats() {
        let cache = sample_global_cache();
        let (_, scalar_features) = encode_global_features_v2(&cache, 0);

        assert_eq!(scalar_features[0], 0.0 / 3.0);
        assert_eq!(scalar_features[1], 1.0 / 4.0);
        assert_eq!(scalar_features[2], 1.0 / 8.0);
        assert_eq!(scalar_features[3], 100.0 / 100.0);

        assert_eq!(scalar_features[4], 1.0 / 3.0);
        assert_eq!(scalar_features[5], 0.0 / 4.0);
        assert_eq!(scalar_features[6], 0.0 / 8.0);
        assert_eq!(scalar_features[7], -50.0 / 100.0);
    }

    #[test]
    fn global_scalar_features_encode_shared_stats() {
        let cache = sample_global_cache();
        let (_, scalar_features) = encode_global_features_v2(&cache, 0);

        assert_eq!(scalar_features[16], 0.0 / 3.0);
        assert_eq!(scalar_features[17], 42.0 / 84.0);
        assert_eq!(scalar_features[18], 0.0 / 3.0);
        assert_eq!(scalar_features[19], 1.0);
    }

    #[test]
    fn global_features_handle_relative_seat_transformation() {
        let cache = sample_global_cache();
        let (tile_planes, scalar_features) = encode_global_features_v2(&cache, 1);

        let player0_base = 0 * TILE_KIND_COUNT;
        assert_eq!(tile_planes[player0_base + tile_index("b5").unwrap()], 1.0);

        assert_eq!(scalar_features[0], 0.0 / 3.0);
        assert_eq!(scalar_features[3], -50.0 / 100.0);
    }

    #[test]
    fn v4_features_encode_tactical_8fan_planes_hand_cut_and_concealed_kong_privacy() {
        use super::{
            EVENT_FEATURE_COUNT_V4, EVENT_SEQUENCE_LENGTH_V4, SCALAR_FEATURE_COUNT_V4,
            TILE_PLANE_COUNT_V4, encode_bot_context_v4,
        };
        use crate::bot::action_space::TILE_KIND_COUNT;
        use crate::core::state::{
            TABLE_EVENT_CHOW, TABLE_EVENT_CONCEALED_KONG, TABLE_EVENT_HAND_CUT,
            TABLE_EVENT_TSUMOGIRI,
        };
        use crate::projection::bot_view::{
            BotContextView, BotPlayerView, BotTableEventView, BotTileView,
        };

        let tile_keys = [
            "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w2", "w2", "w5", "w6", "east",
        ];
        let mut counts = [0_u8; TILE_KIND_COUNT];
        let concealed_tiles = tile_keys
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                if let Some(idx) = tile_index(k) {
                    counts[idx] += 1;
                }
                BotTileView {
                    tile_id: format!("{k}#{i}"),
                    tile_key: k.to_string(),
                    is_flower: false,
                }
            })
            .collect();
        let mut ctx = BotContextView {
            seat_index: 0,
            seat_count: 4,
            dealer_seat: 0,
            round_wind: Some("east".to_string()),
            minimum_hu_fan: 8,
            cumulative_scores: vec![0, 0, 0, 0],
            wall_tiles_remaining: 42,
            visible_tile_keys: Vec::new(),
            opponent_discards_by_seat: vec![vec![], vec![], vec![], vec![]],
            opponent_melds_by_seat: vec![vec![], vec![], vec![], vec![]],
            discard_history: Vec::new(),
            table_events: Vec::new(),
            kong_entries: Vec::new(),
            player: BotPlayerView {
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
            add_kong_risk_tiles: std::collections::HashSet::new(),
        };
        ctx.opponent_melds_by_seat[1] = vec![vec![
            "t2".to_string(),
            "t3".to_string(),
            "t4".to_string(),
        ]];
        ctx.table_events = vec![
            BotTableEventView {
                seat_index: 1,
                tile_key: "b9".to_string(),
                event_kind: TABLE_EVENT_HAND_CUT,
            },
            BotTableEventView {
                seat_index: 1,
                tile_key: "b8".to_string(),
                event_kind: TABLE_EVENT_TSUMOGIRI,
            },
            BotTableEventView {
                seat_index: 1,
                tile_key: "t3".to_string(),
                event_kind: TABLE_EVENT_CHOW,
            },
            BotTableEventView {
                seat_index: 2,
                tile_key: "red".to_string(),
                event_kind: TABLE_EVENT_CONCEALED_KONG,
            },
        ];

        let feat = encode_bot_context_v4(&ctx);
        assert_eq!(feat.tile_plane_count, TILE_PLANE_COUNT_V4);
        assert_eq!(feat.scalar_feature_count, SCALAR_FEATURE_COUNT_V4);
        assert_eq!(feat.sequence_length, EVENT_SEQUENCE_LENGTH_V4);
        assert_eq!(feat.sequence_feature_count, EVENT_FEATURE_COUNT_V4);
        assert_eq!(feat.tile_planes.len(), 34 * 34);
        assert_eq!(feat.scalar_features.len(), 26);
        assert_eq!(feat.discard_sequence.len(), 128 * 48);

        // Plane 24: opp +1 hand-cut discard b9 = 0.25, tsumogiri b8 = 0.0
        assert_eq!(feat.tile_planes[24 * 34 + tile_index("b9").unwrap()], 0.25);
        assert_eq!(feat.tile_planes[24 * 34 + tile_index("b8").unwrap()], 0.0);

        // Plane 27: opp +1 chow t2/t3/t4 = 0.25
        assert_eq!(feat.tile_planes[27 * 34 + tile_index("t2").unwrap()], 0.25);
        assert_eq!(feat.tile_planes[27 * 34 + tile_index("t3").unwrap()], 0.25);

        // Planes 30..33: discarding east reaches >= 24-fan tenpai!
        let east_idx = tile_index("east").unwrap();
        assert_eq!(feat.tile_planes[30 * 34 + east_idx], 1.0);
        assert!(feat.tile_planes[31 * 34 + east_idx] > 0.0);
        assert!(feat.tile_planes[32 * 34 + east_idx] > 0.6); // ln(25)/ln(89) ~= 0.71
        assert_eq!(feat.scalar_features[24], 1.0); // self_tenpai_reachable
        assert!((feat.scalar_features[21] - 0.5).abs() < 1e-5); // opp +1 hand-cut ratio = 1/2

        // Event sequence privacy: opp seat 2's concealed kong at last slot (127) hides "red"!
        let last_base = 127 * 48;
        assert_eq!(feat.discard_sequence[last_base + tile_index("red").unwrap()], 0.0);
        assert_eq!(feat.discard_sequence[last_base + 34 + 2], 1.0); // rel seat +2
        assert_eq!(feat.discard_sequence[last_base + 38 + 6], 1.0); // kind=7 -> offset 6
        assert_eq!(feat.discard_sequence[last_base + 46], 1.0); // is_latest
        assert_eq!(feat.discard_sequence[last_base + 47], 1.0); // is_active
    }
}
