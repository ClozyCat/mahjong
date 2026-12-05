use std::cell::RefCell;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::botzone::{BotZoneAction, BotZoneMatch, BotZoneResult};
use crate::bot::action_space::{TILE_KEYS, TILE_KIND_COUNT, tile_index};
use crate::bot::features::compute_guobiao_tactical_planes_v4;
use crate::core::state::{
    TABLE_EVENT_ADD_KONG, TABLE_EVENT_CHOW, TABLE_EVENT_CONCEALED_KONG, TABLE_EVENT_EXPOSED_KONG,
    TABLE_EVENT_HAND_CUT, TABLE_EVENT_PUNG, TABLE_EVENT_TSUMOGIRI,
};
use crate::rules::scoring::{
    EvaluationInput, TimingFeatures, decompose_winning_hand_with_melds_uncached,
    evaluate_fans_uncached, extract_hand_features_uncached, winning_tile_indices_from_counts,
};

const TOTAL_TILE_COUNT: i64 = 136;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DecisionKind {
    ActiveTurn,
    ClaimWindow,
    RobKong,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum TrainingLabel {
    Discard { tile_key: String },
    ClaimChow { middle_tile_key: String },
    ClaimPung { tile_key: String },
    ClaimKong { tile_key: String },
    SelfKong { kind: String, tile_key: String },
    Hu,
    Pass,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TrainingDecisionSampleV2 {
    pub(crate) schema_version: u32,
    pub(crate) match_id: String,
    pub(crate) decision_index: u64,
    pub(crate) seat_index: usize,
    pub(crate) decision_kind: DecisionKind,
    pub(crate) sample_weight: f32,
    pub(crate) context: SerializableBotContext,
    pub(crate) legal_actions: Vec<String>,
    pub(crate) label: TrainingLabel,
    pub(crate) outcome: SampleOutcome,
    pub(crate) opponent_tenpai_target: Vec<f32>,
    pub(crate) opponent_risk_target: Vec<Vec<f32>>,
    pub(crate) opponent_risk_mask: Vec<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) opponent_fan_threat_target: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SampleOutcome {
    pub(crate) score_delta: i64,
    pub(crate) fan_count: i64,
    pub(crate) won: bool,
    pub(crate) dealt_in: bool,
    pub(crate) round_drawn: bool,
    #[serde(default)]
    pub(crate) fan_families: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableBotContext {
    pub(crate) seat_index: usize,
    pub(crate) seat_count: usize,
    pub(crate) dealer_seat: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) seat_wind: Option<String>,
    pub(crate) round_wind: String,
    pub(crate) cumulative_scores: Vec<i64>,
    pub(crate) wall_tiles_remaining: i64,
    pub(crate) visible_tile_keys: Vec<String>,
    pub(crate) opponent_discards_by_seat: Vec<Vec<String>>,
    pub(crate) opponent_melds_by_seat: Vec<Vec<Vec<String>>>,
    #[serde(default)]
    pub(crate) opponent_meld_open_flags_by_seat: Vec<Vec<bool>>,
    pub(crate) discard_history: Vec<SerializableDiscardEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) table_events: Vec<SerializableTableEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tactical_entries_v4: Vec<[u16; 4]>,
    #[serde(default)]
    pub(crate) self_tenpai_reachable: bool,
    pub(crate) player: SerializableBotPlayer,
    pub(crate) restricted_discard_tile_key: Option<String>,
    pub(crate) drawn_tile_id: Option<String>,
    pub(crate) self_kong_candidates: Vec<SerializableSelfKongCandidate>,
    pub(crate) claim_options: Vec<SerializableClaimOption>,
    pub(crate) last_discard_tile_key: Option<String>,
    pub(crate) add_kong_risk_tiles: HashSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableDiscardEvent {
    pub(crate) seat_index: usize,
    pub(crate) tile_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SerializableTableEvent {
    pub(crate) seat_index: usize,
    pub(crate) tile_key: String,
    pub(crate) event_kind: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableBotPlayer {
    pub(crate) concealed_tiles: Vec<SerializableBotTile>,
    pub(crate) concealed_tile_counts: Vec<u8>,
    pub(crate) meld_tile_key_groups: Vec<Vec<String>>,
    #[serde(default)]
    pub(crate) meld_open_flags: Vec<bool>,
    pub(crate) flower_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableBotTile {
    pub(crate) tile_id: String,
    pub(crate) tile_key: String,
    pub(crate) is_flower: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableClaimOption {
    pub(crate) action_type: String,
    pub(crate) tile_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializableSelfKongCandidate {
    pub(crate) kind: String,
    pub(crate) tile_ids: Vec<String>,
    pub(crate) tile_key: String,
    pub(crate) meld_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayError {
    message: String,
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ReplayError {}

pub(crate) const FAN_FAMILY_COUNT: usize = 8;
const QUALIFYING_MINIMUM_FAN: i64 = 8;

pub(crate) fn replay_match_to_samples(
    record: &BotZoneMatch,
) -> Result<Vec<TrainingDecisionSampleV2>, ReplayError> {
    let mut state = ReplayState::new(record);
    let mut samples = Vec::new();
    let mut decision_index = 0_u64;
    let (exact_fan, fan_families) = calculate_match_exact_fan_and_families(record);
    let outcome_by_seat = outcome_by_seat(record, exact_fan, &fan_families);

    for (event_index, event) in record.events.iter().enumerate() {
        match &event.action {
            BotZoneAction::Draw { tile_key } => {
                state.add_tile(event.actor, tile_key);
            }
            BotZoneAction::Play { tile_key } => {
                if state.has_self_kong_candidates(event.actor) {
                    samples.push(state.self_kong_sample(
                        record,
                        &mut decision_index,
                        event.actor,
                        TrainingLabel::Pass,
                        outcome_by_seat[event.actor].clone(),
                    ));
                }
                let mut outcome = outcome_by_seat[event.actor].clone();
                outcome.dealt_in = play_event_deals_in(record, event_index, event.actor);
                samples.push(state.active_turn_sample(
                    record,
                    &mut decision_index,
                    event.actor,
                    TrainingLabel::Discard {
                        tile_key: tile_key.clone(),
                    },
                    outcome,
                ));
                let is_tsumogiri = state.current_drawn_tile_keys[event.actor]
                    .as_deref()
                    == Some(tile_key.as_str());
                state.remove_one_tile(event.actor, tile_key);
                state.discards[event.actor].push(tile_key.clone());
                let std_actor = botzone_seat_to_standard(event.actor);
                state.discard_history.push(SerializableDiscardEvent {
                    seat_index: std_actor,
                    tile_key: tile_key.clone(),
                });
                state.table_events.push(SerializableTableEvent {
                    seat_index: std_actor,
                    tile_key: tile_key.clone(),
                    event_kind: if is_tsumogiri {
                        TABLE_EVENT_TSUMOGIRI
                    } else {
                        TABLE_EVENT_HAND_CUT
                    },
                });
                state.last_discard_tile_key = Some(tile_key.clone());
                state.last_discarder_seat = Some(event.actor);
                state.current_drawn_tile_ids[event.actor] = None;
                state.current_drawn_tile_keys[event.actor] = None;
                state.restricted_discard_tile_key = None;

                let declared_claims = declared_claims_after_play(record, event_index);
                samples.extend(state.claim_samples(
                    record,
                    &mut decision_index,
                    event.actor,
                    tile_key,
                    &declared_claims,
                    &outcome_by_seat,
                ));
            }
            BotZoneAction::Chi { middle_tile_key } => {
                state.apply_chow(event.actor, middle_tile_key);
                state.current_drawn_tile_keys[event.actor] = None;
                state.table_events.push(SerializableTableEvent {
                    seat_index: botzone_seat_to_standard(event.actor),
                    tile_key: middle_tile_key.clone(),
                    event_kind: TABLE_EVENT_CHOW,
                });
            }
            BotZoneAction::Peng { tile_key } => {
                state.apply_same_tile_meld(event.actor, tile_key, 2);
                state.current_drawn_tile_keys[event.actor] = None;
                state.table_events.push(SerializableTableEvent {
                    seat_index: botzone_seat_to_standard(event.actor),
                    tile_key: tile_key.clone(),
                    event_kind: TABLE_EVENT_PUNG,
                });
            }
            BotZoneAction::Gang { tile_key } => {
                state.apply_same_tile_meld(event.actor, tile_key, 3);
                state.current_drawn_tile_keys[event.actor] = None;
                state.table_events.push(SerializableTableEvent {
                    seat_index: botzone_seat_to_standard(event.actor),
                    tile_key: tile_key.clone(),
                    event_kind: TABLE_EVENT_EXPOSED_KONG,
                });
            }
            BotZoneAction::AnGang { tile_key } => {
                samples.push(state.self_kong_sample(
                    record,
                    &mut decision_index,
                    event.actor,
                    TrainingLabel::SelfKong {
                        kind: "concealed_kong".to_string(),
                        tile_key: tile_key.clone(),
                    },
                    outcome_by_seat[event.actor].clone(),
                ));
                state.apply_concealed_kong(event.actor, tile_key);
                state.current_drawn_tile_keys[event.actor] = None;
                state.table_events.push(SerializableTableEvent {
                    seat_index: botzone_seat_to_standard(event.actor),
                    tile_key: tile_key.clone(),
                    event_kind: TABLE_EVENT_CONCEALED_KONG,
                });
            }
            BotZoneAction::BuGang { tile_key } => {
                samples.push(state.self_kong_sample(
                    record,
                    &mut decision_index,
                    event.actor,
                    TrainingLabel::SelfKong {
                        kind: "add_kong".to_string(),
                        tile_key: tile_key.clone(),
                    },
                    outcome_by_seat[event.actor].clone(),
                ));
                let declared_rob_kongs = declared_rob_kongs_after_add_kong(record, event_index);
                samples.extend(state.rob_kong_samples(
                    record,
                    &mut decision_index,
                    event.actor,
                    tile_key,
                    &declared_rob_kongs,
                    &outcome_by_seat,
                ));
                state.apply_add_kong(event.actor, tile_key);
                state.current_drawn_tile_keys[event.actor] = None;
                state.table_events.push(SerializableTableEvent {
                    seat_index: botzone_seat_to_standard(event.actor),
                    tile_key: tile_key.clone(),
                    event_kind: TABLE_EVENT_ADD_KONG,
                });
            }
            BotZoneAction::Hu { .. } => {
                if state.current_drawn_tile_ids[event.actor].is_some() {
                    samples.push(state.self_draw_hu_sample(
                        record,
                        &mut decision_index,
                        event.actor,
                        outcome_by_seat[event.actor].clone(),
                    ));
                }
            }
        }
    }

    Ok(samples)
}

#[derive(Clone)]
struct DeclaredClaim {
    seat_index: usize,
    label: TrainingLabel,
}

struct OpponentTargets {
    tenpai: Vec<f32>,
    risk: Vec<Vec<f32>>,
    mask: Vec<Vec<f32>>,
    fan_threat: Vec<f32>,
}

struct ReplayState {
    match_id: String,
    hands: [Vec<SerializableBotTile>; 4],
    discards: [Vec<String>; 4],
    discard_history: Vec<SerializableDiscardEvent>,
    table_events: Vec<SerializableTableEvent>,
    melds: [Vec<Vec<String>>; 4],
    meld_open_flags: [Vec<bool>; 4],
    wall_tiles_remaining: i64,
    last_discard_tile_key: Option<String>,
    last_discarder_seat: Option<usize>,
    current_drawn_tile_ids: [Option<String>; 4],
    current_drawn_tile_keys: [Option<String>; 4],
    restricted_discard_tile_key: Option<String>,
    next_sequence: usize,
    seat_shape_waits: RefCell<[Option<Vec<usize>>; 4]>,
    seat_qualifying_waits: RefCell<[Option<(u64, Vec<f32>, f32)>; 4]>,
}

impl ReplayState {
    fn new(record: &BotZoneMatch) -> Self {
        let mut next_sequence = 0_usize;
        let total_dealt = record
            .deals
            .iter()
            .map(|deal| deal.len() as i64)
            .sum::<i64>();
        let hands = std::array::from_fn(|seat| {
            record.deals[seat]
                .iter()
                .map(|tile_key| {
                    let tile = make_tile(&record.match_id, seat, next_sequence, tile_key);
                    next_sequence += 1;
                    tile
                })
                .collect()
        });
        Self {
            match_id: record.match_id.clone(),
            hands,
            discards: std::array::from_fn(|_| Vec::new()),
            discard_history: Vec::new(),
            table_events: Vec::new(),
            melds: std::array::from_fn(|_| Vec::new()),
            meld_open_flags: std::array::from_fn(|_| Vec::new()),
            wall_tiles_remaining: (TOTAL_TILE_COUNT - total_dealt).max(0),
            last_discard_tile_key: None,
            last_discarder_seat: None,
            current_drawn_tile_ids: std::array::from_fn(|_| None),
            current_drawn_tile_keys: std::array::from_fn(|_| None),
            restricted_discard_tile_key: None,
            next_sequence,
            seat_shape_waits: RefCell::new(std::array::from_fn(|_| None)),
            seat_qualifying_waits: RefCell::new(std::array::from_fn(|_| None)),
        }
    }

    fn invalidate_seat_cache(&self, seat: usize) {
        self.seat_shape_waits.borrow_mut()[seat] = None;
        self.seat_qualifying_waits.borrow_mut()[seat] = None;
    }

    fn add_tile(&mut self, seat: usize, tile_key: &str) {
        let tile = make_tile(&self.match_id, seat, self.next_sequence, tile_key);
        let tile_id = tile.tile_id.clone();
        self.next_sequence += 1;
        self.wall_tiles_remaining = (self.wall_tiles_remaining - 1).max(0);
        self.hands[seat].push(tile);
        self.current_drawn_tile_ids[seat] = Some(tile_id);
        self.current_drawn_tile_keys[seat] = Some(tile_key.to_string());
        self.invalidate_seat_cache(seat);
    }

    fn remove_one_tile(&mut self, seat: usize, tile_key: &str) -> Option<SerializableBotTile> {
        let index = self.hands[seat]
            .iter()
            .position(|tile| tile.tile_key == tile_key)?;
        self.invalidate_seat_cache(seat);
        Some(self.hands[seat].remove(index))
    }

    fn active_turn_sample(
        &self,
        record: &BotZoneMatch,
        decision_index: &mut u64,
        seat_index: usize,
        label: TrainingLabel,
        outcome: SampleOutcome,
    ) -> TrainingDecisionSampleV2 {
        let context = self.context(
            record,
            seat_index,
            self.self_kong_candidates(seat_index),
            Vec::new(),
        );
        let legal_actions = legal_discard_actions(&context);
        let opponent_targets = self.opponent_targets(record, seat_index);
        let sample = TrainingDecisionSampleV2 {
            schema_version: 2,
            match_id: record.match_id.clone(),
            decision_index: *decision_index,
            seat_index: botzone_seat_to_standard(seat_index),
            decision_kind: DecisionKind::ActiveTurn,
            sample_weight: 1.0,
            context,
            legal_actions,
            label,
            outcome,
            opponent_tenpai_target: opponent_targets.tenpai,
            opponent_risk_target: opponent_targets.risk,
            opponent_risk_mask: opponent_targets.mask,
            opponent_fan_threat_target: opponent_targets.fan_threat,
        };
        *decision_index += 1;
        sample
    }

    fn self_draw_hu_sample(
        &self,
        record: &BotZoneMatch,
        decision_index: &mut u64,
        seat_index: usize,
        outcome: SampleOutcome,
    ) -> TrainingDecisionSampleV2 {
        let context = self.context(
            record,
            seat_index,
            self.self_kong_candidates(seat_index),
            vec![SerializableClaimOption {
                action_type: "hu".to_string(),
                tile_ids: Vec::new(),
            }],
        );
        let opponent_targets = self.opponent_targets(record, seat_index);
        let sample = TrainingDecisionSampleV2 {
            schema_version: 2,
            match_id: record.match_id.clone(),
            decision_index: *decision_index,
            seat_index: botzone_seat_to_standard(seat_index),
            decision_kind: DecisionKind::ActiveTurn,
            sample_weight: 1.0,
            context,
            legal_actions: vec!["claim:hu".to_string(), "pass".to_string()],
            label: TrainingLabel::Hu,
            outcome,
            opponent_tenpai_target: opponent_targets.tenpai,
            opponent_risk_target: opponent_targets.risk,
            opponent_risk_mask: opponent_targets.mask,
            opponent_fan_threat_target: opponent_targets.fan_threat,
        };
        *decision_index += 1;
        sample
    }

    fn self_kong_sample(
        &self,
        record: &BotZoneMatch,
        decision_index: &mut u64,
        seat_index: usize,
        label: TrainingLabel,
        outcome: SampleOutcome,
    ) -> TrainingDecisionSampleV2 {
        let context = self.context(
            record,
            seat_index,
            self.self_kong_candidates(seat_index),
            Vec::new(),
        );
        let mut legal_actions = self_kong_legal_actions(&context);
        if let TrainingLabel::SelfKong { kind, tile_key } = &label {
            let action_id = format!("self_kong:{kind}:{tile_key}");
            if !legal_actions.iter().any(|action| action == &action_id) {
                legal_actions.push(action_id);
                legal_actions.sort();
                legal_actions.dedup();
            }
        }
        let opponent_targets = self.opponent_targets(record, seat_index);
        let sample = TrainingDecisionSampleV2 {
            schema_version: 2,
            match_id: record.match_id.clone(),
            decision_index: *decision_index,
            seat_index: botzone_seat_to_standard(seat_index),
            decision_kind: DecisionKind::ActiveTurn,
            sample_weight: 1.0,
            context,
            legal_actions,
            label,
            outcome,
            opponent_tenpai_target: opponent_targets.tenpai,
            opponent_risk_target: opponent_targets.risk,
            opponent_risk_mask: opponent_targets.mask,
            opponent_fan_threat_target: opponent_targets.fan_threat,
        };
        *decision_index += 1;
        sample
    }

    fn claim_samples(
        &self,
        record: &BotZoneMatch,
        decision_index: &mut u64,
        discarder_seat: usize,
        discarded_tile_key: &str,
        declared_claims: &[DeclaredClaim],
        outcome_by_seat: &[SampleOutcome; 4],
    ) -> Vec<TrainingDecisionSampleV2> {
        let mut samples = Vec::new();
        for seat_index in 0..4 {
            if seat_index == discarder_seat {
                continue;
            }
            let label = declared_claims
                .iter()
                .find(|claim| claim.seat_index == seat_index)
                .map(|claim| claim.label.clone())
                .unwrap_or(TrainingLabel::Pass);
            let mut claim_options =
                self.claim_options(seat_index, discarder_seat, discarded_tile_key);
            if matches!(label, TrainingLabel::Hu)
                && !claim_options
                    .iter()
                    .any(|option| option.action_type == "hu")
            {
                claim_options.push(SerializableClaimOption {
                    action_type: "hu".to_string(),
                    tile_ids: Vec::new(),
                });
            }
            if claim_options.is_empty() {
                continue;
            }
            let context = self.context(record, seat_index, Vec::new(), claim_options);
            let legal_actions = claim_legal_actions(&context);
            let opponent_targets = self.opponent_targets(record, seat_index);
            samples.push(TrainingDecisionSampleV2 {
                schema_version: 2,
                match_id: record.match_id.clone(),
                decision_index: *decision_index,
                seat_index: botzone_seat_to_standard(seat_index),
                decision_kind: DecisionKind::ClaimWindow,
                sample_weight: 1.0,
                context,
                legal_actions,
                label,
                outcome: outcome_by_seat[seat_index].clone(),
                opponent_tenpai_target: opponent_targets.tenpai,
                opponent_risk_target: opponent_targets.risk,
                opponent_risk_mask: opponent_targets.mask,
                opponent_fan_threat_target: opponent_targets.fan_threat,
            });
            *decision_index += 1;
        }
        samples
    }

    fn rob_kong_samples(
        &self,
        record: &BotZoneMatch,
        decision_index: &mut u64,
        kong_seat: usize,
        tile_key: &str,
        declared_rob_kongs: &[DeclaredClaim],
        outcome_by_seat: &[SampleOutcome; 4],
    ) -> Vec<TrainingDecisionSampleV2> {
        let mut samples = Vec::new();
        for seat_index in 0..4 {
            if seat_index == kong_seat {
                continue;
            }
            let label = declared_rob_kongs
                .iter()
                .find(|claim| claim.seat_index == seat_index)
                .map(|claim| claim.label.clone())
                .unwrap_or(TrainingLabel::Pass);
            let mut context = self.context(record, seat_index, Vec::new(), Vec::new());
            context.last_discard_tile_key = Some(tile_key.to_string());
            context.add_kong_risk_tiles.insert(tile_key.to_string());
            let opponent_targets = self.opponent_targets(record, seat_index);
            samples.push(TrainingDecisionSampleV2 {
                schema_version: 2,
                match_id: record.match_id.clone(),
                decision_index: *decision_index,
                seat_index: botzone_seat_to_standard(seat_index),
                decision_kind: DecisionKind::RobKong,
                sample_weight: 1.0,
                context,
                legal_actions: vec!["claim:hu".to_string(), "pass".to_string()],
                label,
                outcome: outcome_by_seat[seat_index].clone(),
                opponent_tenpai_target: opponent_targets.tenpai,
                opponent_risk_target: opponent_targets.risk,
                opponent_risk_mask: opponent_targets.mask,
                opponent_fan_threat_target: opponent_targets.fan_threat,
            });
            *decision_index += 1;
        }
        samples
    }

    fn context(
        &self,
        record: &BotZoneMatch,
        seat_index: usize,
        self_kong_candidates: Vec<SerializableSelfKongCandidate>,
        claim_options: Vec<SerializableClaimOption>,
    ) -> SerializableBotContext {
        let standard_seat_index = botzone_seat_to_standard(seat_index);
        let standard_dealer_seat = botzone_seat_to_standard(record.dealer_seat);
        let seat_wind = standard_seat_wind(standard_seat_index, standard_dealer_seat);
        let visible_tile_keys = self.visible_tile_keys();
        let own_counts = tile_counts(&self.hands[seat_index]);
        let mut known_counts = own_counts;
        for tile_key in &visible_tile_keys {
            if let Some(idx) = tile_index(tile_key) {
                known_counts[idx] = known_counts[idx].saturating_add(1);
            }
        }
        for seat_melds in &self.melds {
            for meld in seat_melds {
                if meld.len() == 4 && meld.iter().all(|k| k == &meld[0]) {
                    if let Some(idx) = tile_index(&meld[0]) {
                        known_counts[idx] = known_counts[idx].saturating_add(1);
                    }
                }
            }
        }
        let mut unknown_counts = [0_u8; TILE_KIND_COUNT];
        for t in 0..TILE_KIND_COUNT {
            unknown_counts[t] = 4_u8.saturating_sub(known_counts[t]);
        }

        let (tactical_planes, self_tenpai_reachable_f) = compute_guobiao_tactical_planes_v4(
            &own_counts,
            &self.melds[seat_index],
            &self.meld_open_flags[seat_index],
            0,
            standard_seat_index,
            seat_wind,
            &record.round_wind,
            &visible_tile_keys,
            &unknown_counts,
            QUALIFYING_MINIMUM_FAN,
        );
        let mut tactical_entries_v4 = Vec::new();
        for t in 0..TILE_KIND_COUNT {
            if tactical_planes[t] > 0.5 {
                let q1 = (tactical_planes[TILE_KIND_COUNT + t] * 1000.0)
                    .round()
                    .clamp(0.0, 1000.0) as u16;
                let q2 = (tactical_planes[2 * TILE_KIND_COUNT + t] * 1000.0)
                    .round()
                    .clamp(0.0, 1000.0) as u16;
                let q3 = (tactical_planes[3 * TILE_KIND_COUNT + t] * 1000.0)
                    .round()
                    .clamp(0.0, 1000.0) as u16;
                tactical_entries_v4.push([t as u16, q1, q2, q3]);
            }
        }

        let table_events = self
            .table_events
            .iter()
            .map(|e| SerializableTableEvent {
                seat_index: e.seat_index,
                tile_key: if e.event_kind == TABLE_EVENT_CONCEALED_KONG
                    && e.seat_index != standard_seat_index
                {
                    String::new()
                } else {
                    e.tile_key.clone()
                },
                event_kind: e.event_kind,
            })
            .collect();

        SerializableBotContext {
            seat_index: standard_seat_index,
            seat_count: 4,
            dealer_seat: standard_dealer_seat,
            seat_wind: Some(seat_wind.to_string()),
            round_wind: record.round_wind.clone(),
            cumulative_scores: reorder_botzone_seat_array(&record.cumulative_scores),
            wall_tiles_remaining: self.wall_tiles_remaining,
            visible_tile_keys,
            opponent_discards_by_seat: reorder_botzone_seat_array(&self.discards),
            opponent_melds_by_seat: reorder_botzone_seat_array(&self.melds),
            opponent_meld_open_flags_by_seat: reorder_botzone_seat_array(&self.meld_open_flags),
            discard_history: self.discard_history.clone(),
            table_events,
            tactical_entries_v4,
            self_tenpai_reachable: self_tenpai_reachable_f > 0.5,
            player: SerializableBotPlayer {
                concealed_tiles: self.hands[seat_index].clone(),
                concealed_tile_counts: own_counts.to_vec(),
                meld_tile_key_groups: self.melds[seat_index].clone(),
                meld_open_flags: self.meld_open_flags[seat_index].clone(),
                flower_count: 0,
            },
            restricted_discard_tile_key: self.restricted_discard_tile_key.clone(),
            drawn_tile_id: self.current_drawn_tile_ids[seat_index].clone(),
            self_kong_candidates,
            claim_options,
            last_discard_tile_key: self.last_discard_tile_key.clone(),
            add_kong_risk_tiles: HashSet::new(),
        }
    }

    fn opponent_targets(&self, record: &BotZoneMatch, seat_index: usize) -> OpponentTargets {
        let standard_current = botzone_seat_to_standard(seat_index);
        let standard_dealer = botzone_seat_to_standard(record.dealer_seat);
        let visible_counts = self.visible_tile_counts();
        let mut visible_tiles_lazy: Option<Vec<String>> = None;
        let mut tenpai = Vec::with_capacity(3);
        let mut risk = Vec::with_capacity(3);
        let mut mask = Vec::with_capacity(3);
        let mut fan_threat = Vec::with_capacity(3);

        for opponent_offset in 1..=3 {
            let standard_opponent = (standard_current + opponent_offset) % 4;
            let opponent_seat = standard_seat_to_botzone(standard_opponent);
            let melds = &self.melds[opponent_seat];
            let open_flags = &self.meld_open_flags[opponent_seat];

            let shape_waits = {
                let mut cache = self.seat_shape_waits.borrow_mut();
                if cache[opponent_seat].is_none() {
                    let counts = tile_counts(&self.hands[opponent_seat]);
                    cache[opponent_seat] =
                        Some(winning_tile_indices_from_counts(&counts, melds.len()));
                }
                cache[opponent_seat].as_ref().unwrap().clone()
            };

            if shape_waits.is_empty() {
                tenpai.push(0.0);
                risk.push(vec![0.0; TILE_KIND_COUNT]);
                mask.push(vec![0.0; TILE_KIND_COUNT]);
                fan_threat.push(0.0);
                continue;
            }

            let mut visible_ge3_mask = 0_u64;
            for &tile_idx in &shape_waits {
                if visible_counts[tile_idx] >= 3 {
                    visible_ge3_mask |= 1_u64 << tile_idx;
                }
            }

            let cached_targets = {
                let cache = self.seat_qualifying_waits.borrow();
                cache[opponent_seat]
                    .as_ref()
                    .and_then(|(mask_bits, targets, max_fan_norm)| {
                        if *mask_bits == visible_ge3_mask {
                            Some((targets.clone(), *max_fan_norm))
                        } else {
                            None
                        }
                    })
            };

            let (winning_targets, max_fan_norm) = match cached_targets {
                Some(entry) => entry,
                None => {
                    let concealed_tile_keys = self.hands[opponent_seat]
                        .iter()
                        .filter(|tile| tile_index(&tile.tile_key).is_some())
                        .map(|tile| tile.tile_key.clone())
                        .collect::<Vec<_>>();
                    let visible_tiles =
                        visible_tiles_lazy.get_or_insert_with(|| self.visible_tile_keys());
                    let opponent_seat_wind =
                        standard_seat_wind(standard_opponent, standard_dealer);
                    let (targets, max_fan_norm) = opponent_qualifying_winning_tile_targets(
                        &concealed_tile_keys,
                        melds,
                        open_flags,
                        visible_tiles,
                        opponent_seat_wind,
                        &record.round_wind,
                        opponent_seat,
                        seat_index,
                        &shape_waits,
                    );
                    self.seat_qualifying_waits.borrow_mut()[opponent_seat] =
                        Some((visible_ge3_mask, targets.clone(), max_fan_norm));
                    (targets, max_fan_norm)
                }
            };

            let is_qualified_tenpai = winning_targets.iter().any(|&v| v > 0.5);
            tenpai.push(if is_qualified_tenpai { 1.0 } else { 0.0 });
            risk.push(winning_targets);
            mask.push(vec![
                if is_qualified_tenpai { 1.0 } else { 0.0 };
                TILE_KIND_COUNT
            ]);
            fan_threat.push(if is_qualified_tenpai { max_fan_norm } else { 0.0 });
        }

        OpponentTargets {
            tenpai,
            risk,
            mask,
            fan_threat,
        }
    }

    fn claim_options(
        &self,
        seat_index: usize,
        discarder_seat: usize,
        discarded_tile_key: &str,
    ) -> Vec<SerializableClaimOption> {
        let counts = tile_counts(&self.hands[seat_index]);
        let same_count = tile_index(discarded_tile_key)
            .map(|index| counts[index])
            .unwrap_or(0);
        let mut options = Vec::new();
        if same_count >= 2 {
            options.push(SerializableClaimOption {
                action_type: "pung".to_string(),
                tile_ids: take_tile_ids(&self.hands[seat_index], discarded_tile_key, 2),
            });
        }
        if same_count >= 3 {
            options.push(SerializableClaimOption {
                action_type: "kong".to_string(),
                tile_ids: take_tile_ids(&self.hands[seat_index], discarded_tile_key, 3),
            });
        }
        if seat_index == (discarder_seat + 1) % 4 {
            for tile_ids in chow_tile_id_options(&self.hands[seat_index], discarded_tile_key) {
                options.push(SerializableClaimOption {
                    action_type: "chow".to_string(),
                    tile_ids,
                });
            }
        }
        options
    }

    fn has_self_kong_candidates(&self, seat_index: usize) -> bool {
        !self.self_kong_candidates(seat_index).is_empty()
    }

    fn self_kong_candidates(&self, seat_index: usize) -> Vec<SerializableSelfKongCandidate> {
        let mut candidates = Vec::new();
        let mut seen_concealed = HashSet::new();
        for tile in &self.hands[seat_index] {
            if !seen_concealed.insert(tile.tile_key.clone()) {
                continue;
            }
            let tile_ids = take_tile_ids(&self.hands[seat_index], &tile.tile_key, 4);
            if tile_ids.len() == 4 {
                candidates.push(SerializableSelfKongCandidate {
                    kind: "concealed_kong".to_string(),
                    tile_ids,
                    tile_key: tile.tile_key.clone(),
                    meld_index: None,
                });
            }
        }

        for (meld_index, meld) in self.melds[seat_index].iter().enumerate() {
            if meld.len() != 3 {
                continue;
            }
            let Some(tile_key) = meld.first() else {
                continue;
            };
            if !meld.iter().all(|candidate| candidate == tile_key) {
                continue;
            }
            let tile_ids = take_tile_ids(&self.hands[seat_index], tile_key, 1);
            if tile_ids.len() == 1 {
                candidates.push(SerializableSelfKongCandidate {
                    kind: "add_kong".to_string(),
                    tile_ids,
                    tile_key: tile_key.clone(),
                    meld_index: Some(meld_index),
                });
            }
        }

        candidates
    }

    fn apply_same_tile_meld(&mut self, seat: usize, tile_key: &str, count: usize) {
        self.remove_claimed_discard_from_discards(tile_key);
        for _ in 0..count {
            self.remove_one_tile(seat, tile_key);
        }
        self.melds[seat].push(vec![tile_key.to_string(); count + 1]);
        self.meld_open_flags[seat].push(true);
        self.current_drawn_tile_ids[seat] = None;
        self.restricted_discard_tile_key = Some(tile_key.to_string());
        self.last_discard_tile_key = None;
        self.last_discarder_seat = None;
    }

    fn apply_concealed_kong(&mut self, seat: usize, tile_key: &str) {
        for _ in 0..4 {
            self.remove_one_tile(seat, tile_key);
        }
        self.melds[seat].push(vec![tile_key.to_string(); 4]);
        self.meld_open_flags[seat].push(false);
        self.current_drawn_tile_ids[seat] = None;
    }

    fn apply_chow(&mut self, seat: usize, middle_tile_key: &str) {
        let Some(last_discard) = self.last_discard_tile_key.clone() else {
            return;
        };
        self.remove_claimed_discard_from_discards(&last_discard);
        if let Some(tile_ids) =
            chow_tile_ids_for_middle(&self.hands[seat], &last_discard, middle_tile_key)
        {
            for tile_id in tile_ids {
                if let Some(tile) = self.hands[seat]
                    .iter()
                    .find(|tile| tile.tile_id == tile_id)
                    .cloned()
                {
                    self.remove_one_tile(seat, &tile.tile_key);
                }
            }
        }
        self.melds[seat].push(chow_group(&last_discard, middle_tile_key));
        self.meld_open_flags[seat].push(true);
        self.current_drawn_tile_ids[seat] = None;
        self.restricted_discard_tile_key = Some(last_discard);
        self.last_discard_tile_key = None;
        self.last_discarder_seat = None;
    }

    fn apply_add_kong(&mut self, seat: usize, tile_key: &str) {
        self.remove_one_tile(seat, tile_key);
        self.current_drawn_tile_ids[seat] = None;
        if let Some(meld) = self.melds[seat]
            .iter_mut()
            .find(|meld| meld.len() == 3 && meld.iter().all(|key| key == tile_key))
        {
            meld.push(tile_key.to_string());
        }
    }

    fn remove_claimed_discard_from_discards(&mut self, tile_key: &str) {
        if let Some(discarder_seat) = self.last_discarder_seat
            && self.discards[discarder_seat]
                .last()
                .is_some_and(|discard| discard == tile_key)
        {
            self.discards[discarder_seat].pop();
        }
    }

    fn visible_tile_keys(&self) -> Vec<String> {
        let mut visible_tile_keys = Vec::new();
        for discards in &self.discards {
            visible_tile_keys.extend(discards.iter().cloned());
        }
        for melds in &self.melds {
            for meld in melds {
                extend_visible_meld_tile_keys(&mut visible_tile_keys, meld);
            }
        }
        visible_tile_keys
    }

    fn visible_tile_counts(&self) -> [u8; TILE_KIND_COUNT] {
        let mut counts = [0_u8; TILE_KIND_COUNT];
        for discards in &self.discards {
            for key in discards {
                if let Some(idx) = tile_index(key) {
                    counts[idx] = counts[idx].saturating_add(1);
                }
            }
        }
        for melds in &self.melds {
            for meld in melds {
                let take_len = if meld.len() == 4 && meld.iter().all(|k| k == &meld[0]) {
                    3
                } else {
                    meld.len()
                };
                for key in meld.iter().take(take_len) {
                    if let Some(idx) = tile_index(key) {
                        counts[idx] = counts[idx].saturating_add(1);
                    }
                }
            }
        }
        counts
    }
}

fn declared_claims_after_play(record: &BotZoneMatch, event_index: usize) -> Vec<DeclaredClaim> {
    let mut claims = record.events[event_index]
        .ignored_claims
        .iter()
        .filter_map(|claim| label_for_claim_action(&claim.action).map(|label| (claim.actor, label)))
        .map(|(seat_index, label)| DeclaredClaim { seat_index, label })
        .collect::<Vec<_>>();

    if let Some(next_event) = record.events.get(event_index + 1) {
        if let Some(label) = label_for_claim_action(&next_event.action) {
            claims.push(DeclaredClaim {
                seat_index: next_event.actor,
                label,
            });
        }
    }
    claims
}

fn declared_rob_kongs_after_add_kong(
    record: &BotZoneMatch,
    event_index: usize,
) -> Vec<DeclaredClaim> {
    let mut claims = record.events[event_index]
        .ignored_claims
        .iter()
        .filter_map(|claim| match &claim.action {
            BotZoneAction::Hu { .. } => Some(DeclaredClaim {
                seat_index: claim.actor,
                label: TrainingLabel::Hu,
            }),
            _ => None,
        })
        .collect::<Vec<_>>();

    if let Some(next_event) = record.events.get(event_index + 1)
        && matches!(next_event.action, BotZoneAction::Hu { .. })
    {
        claims.push(DeclaredClaim {
            seat_index: next_event.actor,
            label: TrainingLabel::Hu,
        });
    }

    claims.sort_by_key(|claim| claim.seat_index);
    claims.dedup_by_key(|claim| claim.seat_index);
    claims
}

fn label_for_claim_action(action: &BotZoneAction) -> Option<TrainingLabel> {
    match action {
        BotZoneAction::Chi { middle_tile_key } => Some(TrainingLabel::ClaimChow {
            middle_tile_key: middle_tile_key.clone(),
        }),
        BotZoneAction::Peng { tile_key } => Some(TrainingLabel::ClaimPung {
            tile_key: tile_key.clone(),
        }),
        BotZoneAction::Gang { tile_key } => Some(TrainingLabel::ClaimKong {
            tile_key: tile_key.clone(),
        }),
        BotZoneAction::Hu { .. } => Some(TrainingLabel::Hu),
        _ => None,
    }
}

fn legal_discard_actions(context: &SerializableBotContext) -> Vec<String> {
    let mut seen = HashSet::new();
    context
        .player
        .concealed_tiles
        .iter()
        .filter(|tile| !tile.is_flower)
        .filter(|tile| {
            Some(tile.tile_key.as_str()) != context.restricted_discard_tile_key.as_deref()
        })
        .filter(|tile| seen.insert(tile.tile_key.clone()))
        .map(|tile| format!("discard:{}", tile.tile_key))
        .collect()
}

fn claim_legal_actions(context: &SerializableBotContext) -> Vec<String> {
    let mut actions = vec!["pass".to_string()];
    let Some(last_discard) = context.last_discard_tile_key.as_deref() else {
        return actions;
    };
    for option in &context.claim_options {
        match option.action_type.as_str() {
            "chow" => actions.push(format!(
                "claim:chow:{}",
                chow_middle_key(last_discard, &option.tile_ids, context)
            )),
            "pung" => actions.push(format!("claim:pung:{last_discard}")),
            "kong" => actions.push(format!("claim:kong:{last_discard}")),
            "hu" => actions.push("claim:hu".to_string()),
            _ => {}
        }
    }
    actions.sort();
    actions.dedup();
    actions
}

fn self_kong_legal_actions(context: &SerializableBotContext) -> Vec<String> {
    let mut actions = vec!["pass".to_string()];
    for candidate in &context.self_kong_candidates {
        actions.push(format!(
            "self_kong:{}:{}",
            candidate.kind, candidate.tile_key
        ));
    }
    actions.sort();
    actions.dedup();
    actions
}

fn outcome_by_seat(
    record: &BotZoneMatch,
    exact_fan: i64,
    fan_families: &[f32],
) -> [SampleOutcome; 4] {
    let (score_delta, round_drawn) = match &record.result {
        BotZoneResult::Hu { score_delta, .. } => (*score_delta, false),
        BotZoneResult::Huang { score_delta } => (*score_delta, true),
    };
    let winner_event = record
        .events
        .iter()
        .enumerate()
        .find(|(_, event)| matches!(event.action, BotZoneAction::Hu { .. }));
    let winner = winner_event.map(|(_, event)| event.actor);
    std::array::from_fn(|seat| SampleOutcome {
        score_delta: score_delta[seat],
        fan_count: if winner == Some(seat) { exact_fan } else { 0 },
        won: winner == Some(seat),
        dealt_in: false,
        round_drawn,
        fan_families: if winner == Some(seat) {
            fan_families.to_vec()
        } else {
            vec![0.0; FAN_FAMILY_COUNT]
        },
    })
}

fn play_event_deals_in(record: &BotZoneMatch, event_index: usize, actor: usize) -> bool {
    record
        .events
        .get(event_index + 1)
        .is_some_and(|next_event| {
            next_event.actor != actor && matches!(next_event.action, BotZoneAction::Hu { .. })
        })
}

fn calculate_match_exact_fan_and_families(record: &BotZoneMatch) -> (i64, Vec<f32>) {
    let mut state = ReplayState::new(record);
    for event in &record.events {
        match &event.action {
            BotZoneAction::Draw { tile_key } => state.add_tile(event.actor, tile_key),
            BotZoneAction::Play { tile_key } => {
                state.remove_one_tile(event.actor, tile_key);
                state.discards[event.actor].push(tile_key.clone());
                state.last_discard_tile_key = Some(tile_key.clone());
                state.last_discarder_seat = Some(event.actor);
                state.current_drawn_tile_ids[event.actor] = None;
            }
            BotZoneAction::Chi { middle_tile_key } => {
                state.apply_chow(event.actor, middle_tile_key)
            }
            BotZoneAction::Peng { tile_key } => {
                state.apply_same_tile_meld(event.actor, tile_key, 2)
            }
            BotZoneAction::Gang { tile_key } => {
                state.apply_same_tile_meld(event.actor, tile_key, 3)
            }
            BotZoneAction::AnGang { tile_key } => state.apply_concealed_kong(event.actor, tile_key),
            BotZoneAction::BuGang { tile_key } => state.apply_add_kong(event.actor, tile_key),
            BotZoneAction::Hu { tile_key } => {
                let win_type = if state.current_drawn_tile_ids[event.actor].is_some() {
                    "self_draw"
                } else {
                    "discard"
                };
                return calculate_exact_fan_and_families(
                    &state,
                    record,
                    event.actor,
                    tile_key,
                    win_type,
                );
            }
        }
    }
    (0, vec![0.0; FAN_FAMILY_COUNT])
}

fn calculate_exact_fan_and_families(
    state: &ReplayState,
    record: &BotZoneMatch,
    winner_seat: usize,
    winning_tile: &str,
    win_type: &str,
) -> (i64, Vec<f32>) {
    let standard_winner = botzone_seat_to_standard(winner_seat);
    let standard_dealer = botzone_seat_to_standard(record.dealer_seat);
    let seat_wind = standard_seat_wind(standard_winner, standard_dealer);
    let round_wind = &record.round_wind;

    let concealed_tile_keys: Vec<String> = state.hands[winner_seat]
        .iter()
        .map(|t| t.tile_key.clone())
        .collect();
    let meld_tile_key_groups = state.melds[winner_seat].clone();
    let meld_open_flags = &state.meld_open_flags[winner_seat];
    let open_meld_tile_key_groups: Vec<Vec<String>> = meld_tile_key_groups
        .iter()
        .enumerate()
        .filter(|(idx, _)| meld_open_flags.get(*idx).copied().unwrap_or(true))
        .map(|(_, meld)| meld.clone())
        .collect();
    let incoming_tile = if win_type == "self_draw" {
        None
    } else {
        Some(winning_tile)
    };

    let features = extract_hand_features_uncached(
        &concealed_tile_keys,
        &meld_tile_key_groups,
        Some(meld_open_flags),
        incoming_tile,
        Some(seat_wind),
        Some(round_wind),
        None,
    );

    let timing = TimingFeatures {
        robbing_the_kong: win_type == "rob_kong",
        ..Default::default()
    };

    let mut tile_keys = concealed_tile_keys.clone();
    if let Some(tile) = incoming_tile {
        tile_keys.push(tile.to_string());
    }
    tile_keys.extend(meld_tile_key_groups.iter().flatten().cloned());

    let input = EvaluationInput {
        win_type: win_type.to_string(),
        winner_seat: Some(winner_seat),
        discarder_seat: if win_type == "self_draw" {
            None
        } else {
            state.last_discarder_seat
        },
        ready_hand_declared: false,
        flower_count: 0,
        seat_count: 4,
        features,
        timing,
        kong_entries: Vec::new(),
        tile_keys,
        visible_tile_keys: state.visible_tile_keys(),
        concealed_tile_keys,
        meld_tile_key_groups,
        open_meld_tile_key_groups,
        incoming_tile: incoming_tile.map(ToString::to_string),
        winning_tile: Some(winning_tile.to_string()),
        decompositions: Vec::new(),
    };

    let result = evaluate_fans_uncached(input, QUALIFYING_MINIMUM_FAN);
    let families = fan_family_targets(&result.fan_keys, result.minimum_qualifying_fan_total);
    (result.minimum_qualifying_fan_total, families)
}

fn fan_family_targets(fan_keys: &[String], fan_total: i64) -> Vec<f32> {
    let mut targets = vec![0.0_f32; FAN_FAMILY_COUNT];
    for key in fan_keys {
        match key.as_str() {
            "full_flush" | "half_flush" | "all_green" | "all_honours" | "reversible_tiles"
            | "nine_gates" => targets[0] = 1.0,
            "all_pungs"
            | "all_terminals_and_honours"
            | "all_terminals"
            | "all_even_pungs"
            | "three_concealed_pungs"
            | "four_concealed_pungs"
            | "triple_pung"
            | "mixed_shifted_pungs"
            | "pure_shifted_pungs"
            | "four_pure_shifted_pungs"
            | "two_concealed_kongs"
            | "mixed_kongs"
            | "two_melded_kongs"
            | "three_kongs"
            | "four_kongs" => targets[1] = 1.0,
            "seven_pairs"
            | "seven_shifted_pairs"
            | "lesser_honours_and_knitted_tiles"
            | "greater_honours_and_knitted_tiles"
            | "thirteen_orphans" => targets[2] = 1.0,
            "pure_straight"
            | "mixed_straight"
            | "knitted_straight"
            | "mixed_triple_chow"
            | "pure_triple_chow"
            | "quadruple_chow"
            | "mixed_shifted_chows"
            | "pure_shifted_chows"
            | "four_pure_shifted_chows"
            | "three_suited_terminal_chows"
            | "pure_terminal_chows" => targets[3] = 1.0,
            "dragon_pung"
            | "two_dragon_pungs"
            | "little_three_dragons"
            | "big_three_dragons"
            | "seat_wind"
            | "prevalent_wind"
            | "big_three_winds"
            | "little_four_winds"
            | "big_four_winds" => targets[4] = 1.0,
            "concealed_hand"
            | "fully_concealed_hand"
            | "melded_hand"
            | "out_with_replacement_tile"
            | "last_tile_draw"
            | "last_tile_claim"
            | "robbing_the_kong" => targets[5] = 1.0,
            "all_types"
            | "all_simples"
            | "outside_hand"
            | "all_fives"
            | "upper_four"
            | "lower_four"
            | "upper_tiles"
            | "middle_tiles"
            | "lower_tiles"
            | "all_chows" => targets[6] = 1.0,
            _ => {}
        }
    }
    if fan_total >= 16 {
        targets[7] = 1.0;
    }
    targets
}

fn botzone_seat_to_standard(seat_index: usize) -> usize {
    match seat_index {
        1 => 3,
        3 => 1,
        _ => seat_index,
    }
}

fn standard_seat_to_botzone(seat_index: usize) -> usize {
    match seat_index {
        1 => 3,
        3 => 1,
        _ => seat_index,
    }
}

fn standard_seat_index_to_wind(index: usize) -> &'static str {
    match index {
        1 => "south",
        2 => "west",
        3 => "north",
        _ => "east",
    }
}

fn standard_seat_wind(seat_index: usize, dealer_seat: usize) -> &'static str {
    standard_seat_index_to_wind((seat_index + 4 - dealer_seat) % 4)
}

fn reorder_botzone_seat_array<T: Clone>(values: &[T; 4]) -> Vec<T> {
    [0, 3, 2, 1]
        .into_iter()
        .map(|botzone_seat| values[botzone_seat].clone())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn opponent_qualifying_winning_tile_targets(
    concealed_tile_keys: &[String],
    melds: &[Vec<String>],
    meld_open_flags: &[bool],
    visible_tile_keys: &[String],
    seat_wind: &str,
    round_wind: &str,
    opponent_seat: usize,
    discarder_seat: usize,
    shape_waits: &[usize],
) -> (Vec<f32>, f32) {
    let mut targets = vec![0.0_f32; TILE_KIND_COUNT];
    if shape_waits.is_empty() {
        return (targets, 0.0);
    }
    let mut max_fan = 0_i64;
    let open_melds: Vec<Vec<String>> = melds
        .iter()
        .enumerate()
        .filter(|(idx, _)| meld_open_flags.get(*idx).copied().unwrap_or(true))
        .map(|(_, meld)| meld.clone())
        .collect();
    let meld_flat: Vec<String> = melds.iter().flatten().cloned().collect();

    for &tile_idx in shape_waits {
        let tile_key = TILE_KEYS[tile_idx];
        let mut simulated = Vec::with_capacity(concealed_tile_keys.len() + 1);
        simulated.extend_from_slice(concealed_tile_keys);
        simulated.push(tile_key.to_string());
        let decompositions = decompose_winning_hand_with_melds_uncached(&simulated, melds);
        if decompositions.is_empty() {
            continue;
        }
        let features = extract_hand_features_uncached(
            concealed_tile_keys,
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
            winner_seat: Some(opponent_seat),
            discarder_seat: Some(discarder_seat),
            ready_hand_declared: false,
            flower_count: 0,
            seat_count: 4,
            features,
            timing: TimingFeatures::default(),
            kong_entries: Vec::new(),
            tile_keys: all_tiles,
            visible_tile_keys: visible_tile_keys.to_vec(),
            concealed_tile_keys: concealed_tile_keys.to_vec(),
            meld_tile_key_groups: melds.to_vec(),
            open_meld_tile_key_groups: open_melds.clone(),
            incoming_tile: Some(tile_key.to_string()),
            winning_tile: Some(tile_key.to_string()),
            decompositions,
        };
        let eval = evaluate_fans_uncached(input, QUALIFYING_MINIMUM_FAN);
        if eval.minimum_qualifying_fan_total >= QUALIFYING_MINIMUM_FAN {
            targets[tile_idx] = 1.0;
            max_fan = max_fan.max(eval.fan_total.max(eval.minimum_qualifying_fan_total));
        }
    }
    let max_fan_norm = if max_fan > 0 {
        ((1.0 + max_fan as f32).ln() / 89.0_f32.ln()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (targets, max_fan_norm)
}

fn make_tile(match_id: &str, seat: usize, sequence: usize, tile_key: &str) -> SerializableBotTile {
    SerializableBotTile {
        tile_id: format!("{match_id}:s{seat}:{tile_key}:{sequence}"),
        tile_key: tile_key.to_string(),
        is_flower: false,
    }
}

fn tile_counts(tiles: &[SerializableBotTile]) -> [u8; TILE_KIND_COUNT] {
    let mut counts = [0_u8; TILE_KIND_COUNT];
    for tile in tiles {
        if let Some(index) = tile_index(&tile.tile_key) {
            counts[index] = counts[index].saturating_add(1);
        }
    }
    counts
}

fn extend_visible_meld_tile_keys(target: &mut Vec<String>, meld_tile_keys: &[String]) {
    if meld_tile_keys.len() == 4
        && meld_tile_keys
            .iter()
            .all(|tile_key| tile_key == &meld_tile_keys[0])
    {
        target.extend(meld_tile_keys.iter().take(3).cloned());
    } else {
        target.extend(meld_tile_keys.iter().cloned());
    }
}

fn take_tile_ids(tiles: &[SerializableBotTile], tile_key: &str, count: usize) -> Vec<String> {
    tiles
        .iter()
        .filter(|tile| tile.tile_key == tile_key)
        .map(|tile| tile.tile_id.clone())
        .take(count)
        .collect()
}

fn chow_tile_id_options(
    tiles: &[SerializableBotTile],
    discarded_tile_key: &str,
) -> Vec<Vec<String>> {
    let Some(discard_index) = tile_index(discarded_tile_key) else {
        return Vec::new();
    };
    let mut options = Vec::new();
    for (left, right) in chow_required_tile_pairs(discard_index) {
        let left_key = tile_key_for_index(left);
        let right_key = tile_key_for_index(right);
        let left_id = tiles
            .iter()
            .find(|tile| tile.tile_key == left_key)
            .map(|tile| tile.tile_id.clone());
        let right_id = tiles
            .iter()
            .find(|tile| tile.tile_key == right_key)
            .map(|tile| tile.tile_id.clone());
        if let (Some(left_id), Some(right_id)) = (left_id, right_id) {
            options.push(vec![left_id, right_id]);
        }
    }
    options
}

fn chow_tile_ids_for_middle(
    tiles: &[SerializableBotTile],
    discarded_tile_key: &str,
    middle_tile_key: &str,
) -> Option<Vec<String>> {
    chow_tile_id_options(tiles, discarded_tile_key)
        .into_iter()
        .find(|tile_ids| {
            let mut keys = vec![discarded_tile_key.to_string()];
            for tile_id in tile_ids {
                if let Some(tile) = tiles.iter().find(|tile| &tile.tile_id == tile_id) {
                    keys.push(tile.tile_key.clone());
                }
            }
            keys.sort_by_key(|key| tile_index(key).unwrap_or(usize::MAX));
            keys.get(1).is_some_and(|key| key == middle_tile_key)
        })
}

fn chow_middle_key(
    discarded_tile_key: &str,
    tile_ids: &[String],
    context: &SerializableBotContext,
) -> String {
    let mut keys = vec![discarded_tile_key.to_string()];
    for tile_id in tile_ids {
        if let Some(tile) = context
            .player
            .concealed_tiles
            .iter()
            .find(|tile| &tile.tile_id == tile_id)
        {
            keys.push(tile.tile_key.clone());
        }
    }
    keys.sort_by_key(|key| tile_index(key).unwrap_or(usize::MAX));
    keys.get(1)
        .cloned()
        .unwrap_or_else(|| discarded_tile_key.to_string())
}

fn chow_group(discarded_tile_key: &str, middle_tile_key: &str) -> Vec<String> {
    let Some(middle_index) = tile_index(middle_tile_key) else {
        return vec![discarded_tile_key.to_string()];
    };
    vec![
        tile_key_for_index(middle_index.saturating_sub(1)).to_string(),
        tile_key_for_index(middle_index).to_string(),
        tile_key_for_index(middle_index + 1).to_string(),
    ]
}

fn chow_required_tile_pairs(tile_index: usize) -> Vec<(usize, usize)> {
    if tile_index >= 27 {
        return Vec::new();
    }
    let rank = tile_index % 9 + 1;
    let mut pairs = Vec::new();
    if rank >= 3 {
        pairs.push((tile_index - 2, tile_index - 1));
    }
    if (2..=8).contains(&rank) {
        pairs.push((tile_index - 1, tile_index + 1));
    }
    if rank <= 7 {
        pairs.push((tile_index + 1, tile_index + 2));
    }
    pairs
}

fn tile_key_for_index(index: usize) -> &'static str {
    crate::bot::action_space::TILE_KEYS
        .get(index)
        .copied()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_trainer::botzone::parse_match;

    const SIMPLE_MATCH: &str = r#"
Match fixture
Wind F1
Player 0 Deal T6 W1 W2
Player 1 Deal T4 T5 B1
Player 2 Deal J1 J1 B2
Player 3 Deal W2 W3 B6
Player 0 Draw B1
Player 0 Play T6
Score -8 8 0 0
"#;

    const IGNORE_CLAIM_MATCH: &str = r#"
Match ignore
Player 0 Deal B6 B6 W1
Player 1 Deal B6 W2 W3
Player 2 Deal T1 T2 T3
Player 3 Deal W4 W5 W6
Player 1 Draw T9
Player 1 Play B6 Ignore Player 0 PENG B6
Score 0 0 0 0
"#;

    const PASS_CLAIM_MATCH: &str = r#"
Match pass
Player 0 Deal W1 W9 T9
Player 1 Deal B1 B2 B3
Player 2 Deal T1 T2 T3
Player 3 Deal W2 W3 B6
Player 2 Draw T9
Player 2 Play W1
Score 0 0 0 0
"#;

    const DISCARD_HU_MATCH: &str = r#"
Match discard hu
Player 0 Deal W1 W9 T9
Player 1 Deal B1 B2 B3
Player 2 Deal T1 T2 T3
Player 3 Deal J2 J2 B6
Player 2 Draw T9
Player 2 Play J2
Player 3 Hu J2
Score 0 0 -8 8
"#;

    const CONCEALED_KONG_MATCH: &str = r#"
Match concealed kong
Player 0 Deal W1 W1 W1 W1
Player 1 Deal T1 T2 T3
Player 2 Deal B1 B2 B3
Player 3 Deal W2 W3 W4
Player 0 AnGang W1
Score 0 0 0 0
"#;

    const ADD_KONG_MATCH: &str = r#"
Match add kong
Player 0 Deal W1 B1 B2
Player 1 Deal W1 W1 T1
Player 2 Deal T2 T3 T4
Player 3 Deal B3 B4 B5
Player 0 Draw B3
Player 0 Play W1
Player 1 Peng W1
Player 1 Draw W1
Player 1 BuGang W1
Score 0 0 0 0
"#;

    const CLAIMED_TURN_CONTEXT_MATCH: &str = r#"
Match claimed turn context
Wind 1
Player 0 Deal B1 W1 W2 W3 W4 W5 W6 W7 W8 W9 T1 T2 T3
Player 1 Deal B1 B1 B1 T1 T2 T3 T4 T5 T6 T7 T8 T9 J1
Player 2 Deal W1 W2 W3 W4 W5 W6 W7 W8 W9 B2 B3 B4 B5
Player 3 Deal T1 T2 T3 T4 T5 T6 T7 T8 T9 J2 J3 F1 F2
Player 0 Draw J3
Player 0 Play B1
Player 1 Peng B1
Player 1 Play T1
Score 0 0 0 0
"#;

    const SELF_DRAW_MATCH: &str = r#"
Match self draw outcome
Player 0 Deal W1 W9 T9
Player 1 Deal B1 B2 B3
Player 2 Deal T1 T2 T3
Player 3 Deal J2 J2 B6
Player 0 Draw W2
Player 0 Play W9
Player 1 Draw B4
Player 1 Hu B4
Score 8 -8 0 0
"#;

    const ROB_KONG_MATCH: &str = r#"
Match rob kong
Player 0 Deal W1 B1 B2
Player 1 Deal W1 W1 T1
Player 2 Deal T2 T3 T4
Player 3 Deal B3 B4 B5
Player 0 Draw B3
Player 0 Play W1
Player 1 Peng W1
Player 1 Draw W1
Player 1 BuGang W1 Ignore Player 2 Hu W1
Score 0 0 0 0
"#;

    const LATE_DEAL_IN_MATCH: &str = r#"
Match late deal in
Player 0 Deal W1 J2 B1
Player 1 Deal T1 T2 T3
Player 2 Deal B2 B3 B4
Player 3 Deal J2 J2 W2
Player 0 Draw W2
Player 0 Play W1
Player 1 Draw T4
Player 1 Play T1
Player 0 Draw B5
Player 0 Play J2
Player 3 Hu J2
Score -8 0 0 8
"#;

    const REAL_CONTEXT_MATCH: &str = r#"
Match real context
Wind F3
Dealer 1
Scores 100 -20 30 -110
Player 0 Deal W1 W2 W3
Player 1 Deal B1 B2 B3
Player 2 Deal T1 T2 T3
Player 3 Deal J1 J2 J3
Player 3 Draw W4
Player 3 Play J1
Score 0 0 0 0
"#;

    #[test]
    fn replay_emits_active_turn_discard_sample_before_play_event() {
        let record = parse_match(SIMPLE_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let first_discard = samples
            .iter()
            .find(|sample| sample.decision_kind == DecisionKind::ActiveTurn)
            .expect("active turn sample");

        assert_eq!(first_discard.seat_index, 0);
        assert_eq!(
            first_discard.label,
            TrainingLabel::Discard {
                tile_key: "t6".to_string()
            }
        );
        assert!(
            first_discard
                .legal_actions
                .iter()
                .any(|action| action == "discard:t6")
        );
    }

    #[test]
    fn replay_sample_contains_relative_opponent_targets() {
        let record = parse_match(
            r#"
Match opponent targets
Player 0 Deal W1 W2 W3 W4 W5 W6 T1 T2 T3 B1 B2 B3 F1
Player 1 Deal W1 W2 W3 W4 W5 W6 T1 T2 T3 B1 B2 B3 F1
Player 2 Deal W1 W1 W2 W4 W7 T2 T5 T8 B3 B6 B9 F1 J1
Player 3 Deal W1 W2 W3 W4 W5 W6 T1 T2 T3 B1 B2 B3 F1
Player 0 Draw J1
Player 0 Play J1
Score 0 0 0 0
"#,
        )
        .expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");
        let first_discard = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0 && sample.decision_kind == DecisionKind::ActiveTurn
            })
            .expect("active turn sample");

        assert_eq!(first_discard.opponent_tenpai_target, vec![1.0, 0.0, 1.0]);
        assert_eq!(first_discard.opponent_risk_target.len(), 3);
        assert_eq!(first_discard.opponent_risk_target[0].len(), TILE_KIND_COUNT);
        assert_eq!(
            first_discard.opponent_risk_mask[0],
            vec![1.0; TILE_KIND_COUNT]
        );
        assert_eq!(
            first_discard.opponent_risk_mask[1],
            vec![0.0; TILE_KIND_COUNT]
        );
    }

    #[test]
    fn replay_treats_ignore_claim_as_positive_label() {
        let record = parse_match(IGNORE_CLAIM_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let ignored_claim = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0
                    && sample.label
                        == TrainingLabel::ClaimPung {
                            tile_key: "b6".to_string(),
                        }
            })
            .expect("ignored pung sample");

        assert_eq!(ignored_claim.decision_kind, DecisionKind::ClaimWindow);
        assert!(
            ignored_claim
                .legal_actions
                .iter()
                .any(|action| action == "claim:pung:b6")
        );
    }

    #[test]
    fn replay_emits_pass_for_unclaimed_legal_claim() {
        let record = parse_match(PASS_CLAIM_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let pass = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 1
                    && sample
                        .legal_actions
                        .iter()
                        .any(|action| action.starts_with("claim:chow"))
                    && sample.label == TrainingLabel::Pass
            })
            .expect("legal chow pass sample");

        assert_eq!(pass.decision_kind, DecisionKind::ClaimWindow);
    }

    #[test]
    fn replay_declared_discard_hu_is_a_legal_claim_action() {
        let record = parse_match(DISCARD_HU_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let hu = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 1
                    && sample.decision_kind == DecisionKind::ClaimWindow
                    && sample.label == TrainingLabel::Hu
            })
            .expect("discard hu sample");

        assert!(hu.legal_actions.iter().any(|action| action == "claim:hu"));
    }

    #[test]
    fn replay_emits_concealed_kong_sample_before_an_gang() {
        let record = parse_match(CONCEALED_KONG_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let kong = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0
                    && sample.label
                        == TrainingLabel::SelfKong {
                            kind: "concealed_kong".to_string(),
                            tile_key: "w1".to_string(),
                        }
            })
            .expect("concealed kong sample");

        assert_eq!(kong.decision_kind, DecisionKind::ActiveTurn);
        assert!(
            kong.legal_actions
                .iter()
                .any(|action| action == "self_kong:concealed_kong:w1")
        );
        assert_eq!(kong.context.self_kong_candidates.len(), 1);
    }

    #[test]
    fn replay_emits_add_kong_sample_before_bu_gang() {
        let record = parse_match(ADD_KONG_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let kong = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 3
                    && sample.label
                        == TrainingLabel::SelfKong {
                            kind: "add_kong".to_string(),
                            tile_key: "w1".to_string(),
                        }
            })
            .expect("add kong sample");

        assert_eq!(kong.decision_kind, DecisionKind::ActiveTurn);
        assert!(
            kong.legal_actions
                .iter()
                .any(|action| action == "self_kong:add_kong:w1")
        );
        assert_eq!(kong.context.self_kong_candidates[0].meld_index, Some(0));
    }

    #[test]
    fn claimed_turn_context_matches_runtime_active_turn_state() {
        let record = parse_match(CLAIMED_TURN_CONTEXT_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let claimed_turn = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 3
                    && sample.decision_kind == DecisionKind::ActiveTurn
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "t1".to_string(),
                        }
            })
            .expect("active turn after pung claim");

        assert_eq!(claimed_turn.seat_index, 3);
        assert_eq!(claimed_turn.context.seat_index, 3);
        assert_eq!(claimed_turn.context.round_wind, "north");
        assert_eq!(claimed_turn.context.seat_wind.as_deref(), Some("north"));
        assert_eq!(claimed_turn.context.wall_tiles_remaining, 83);
        assert_eq!(claimed_turn.context.drawn_tile_id, None);
        assert_eq!(
            claimed_turn.context.restricted_discard_tile_key.as_deref(),
            Some("b1")
        );
        assert!(
            !claimed_turn
                .legal_actions
                .iter()
                .any(|action| action == "discard:b1")
        );
        assert!(!claimed_turn.context.opponent_discards_by_seat[0].contains(&"b1".to_string()));
        assert!(
            claimed_turn.context.opponent_melds_by_seat[3]
                .iter()
                .any(|meld| meld == &vec!["b1".to_string(), "b1".to_string(), "b1".to_string()])
        );
        assert_eq!(
            claimed_turn
                .context
                .visible_tile_keys
                .iter()
                .filter(|tile_key| tile_key.as_str() == "b1")
                .count(),
            3
        );
        assert_eq!(claimed_turn.context.last_discard_tile_key, None);
        assert_eq!(claimed_turn.context.discard_history.len(), 1);
        assert_eq!(claimed_turn.context.discard_history[0].seat_index, 0);
        assert_eq!(claimed_turn.context.discard_history[0].tile_key, "b1");
    }

    #[test]
    fn same_tile_key_after_chow_matches_runtime_restricted_discard_rule() {
        let record = parse_match(
            r#"
Match same key after chow
Player 0 Deal B9 W1 W2
Player 1 Deal B7 B8 B9 T3 T4 J3
Player 2 Deal W3 W4 W5
Player 3 Deal T1 T2 T3
Player 0 Draw J1
Player 0 Play B9
Player 1 Chi B8
Player 1 Play B9
Score 0 0 0 0
"#,
        )
        .expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let claimed_turn = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 3
                    && sample.decision_kind == DecisionKind::ActiveTurn
                    && sample.context.restricted_discard_tile_key.as_deref() == Some("b9")
            })
            .expect("active turn after chow");

        assert!(
            !claimed_turn
                .legal_actions
                .iter()
                .any(|action| action == "discard:b9")
        );
    }

    #[test]
    fn self_draw_outcome_does_not_mark_previous_discarder_as_dealt_in() {
        let record = parse_match(SELF_DRAW_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        assert!(samples.iter().all(|sample| !sample.outcome.dealt_in));
    }

    #[test]
    fn only_dealing_discard_sample_is_marked_dealt_in() {
        let record = parse_match(LATE_DEAL_IN_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let safe_discard = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "w1".to_string(),
                        }
            })
            .expect("safe discard");
        let dealing_discard = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "green".to_string(),
                        }
            })
            .expect("dealing discard");

        assert!(!safe_discard.outcome.dealt_in);
        assert!(dealing_discard.outcome.dealt_in);
    }

    #[test]
    fn replay_emits_rob_kong_hu_and_pass_samples_after_bu_gang() {
        let record = parse_match(ROB_KONG_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let hu = samples
            .iter()
            .find(|sample| {
                sample.decision_kind == DecisionKind::RobKong
                    && sample.seat_index == 2
                    && sample.label == TrainingLabel::Hu
            })
            .expect("rob kong hu sample");
        assert!(hu.legal_actions.iter().any(|action| action == "claim:hu"));
        assert!(hu.context.add_kong_risk_tiles.contains("w1"));

        let pass = samples
            .iter()
            .find(|sample| {
                sample.decision_kind == DecisionKind::RobKong
                    && sample.seat_index == 1
                    && sample.label == TrainingLabel::Pass
            })
            .expect("rob kong pass sample");
        assert!(pass.legal_actions.iter().any(|action| action == "pass"));
    }

    #[test]
    fn replay_context_uses_match_dealer_and_cumulative_scores() {
        let record = parse_match(REAL_CONTEXT_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let active_turn = samples
            .iter()
            .find(|sample| {
                sample.decision_kind == DecisionKind::ActiveTurn
                    && sample.seat_index == 1
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "red".to_string(),
                        }
            })
            .expect("player 3 active turn sample");

        assert_eq!(active_turn.context.dealer_seat, 3);
        assert_eq!(active_turn.context.seat_wind.as_deref(), Some("west"));
        assert_eq!(active_turn.context.round_wind, "west");
        assert_eq!(
            active_turn.context.cumulative_scores,
            vec![100, -110, 30, -20]
        );
    }

    #[test]
    fn sub_eight_fan_shape_tenpai_is_excluded_from_opponent_targets() {
        // Player 1 has an open chow (W1 W2 W3) plus plain shapes waiting on T5/T8 -> < 8 fan (not a legal discard Hu).
        let record = parse_match(
            r#"
Match sub eight fan tenpai
Wind F1
Player 0 Deal W1 W9 T9 B1 B9 F1 F2 F3 F4 J1 J2 J3 W5
Player 1 Deal W2 W3 W4 W5 W6 T6 T7 B2 B3 B4 B7 B7 W1
Player 2 Deal W1 W4 W7 T2 T5 T8 B3 B6 B9 F1 F2 F3 J1
Player 3 Deal W1 W4 W7 T2 T5 T8 B3 B6 B9 F1 F2 F3 J2
Player 0 Draw W1
Player 0 Play W1
Player 1 Chi W2
Player 1 Play W1
Player 2 Draw J3
Player 2 Play J3
Score 0 0 0 0
"#,
        )
        .expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");
        let p2_discard = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 2
                    && sample.decision_kind == DecisionKind::ActiveTurn
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "white".to_string(),
                        }
            })
            .expect("player 2 discard sample");

        // Standard seat 3 (BotZone player 1) is relative offset +1 from seat 2.
        // Its hand is shape-tenpai on T5/T8, but cannot reach 8 fan on discard, so tenpai target must be 0.
        assert_eq!(p2_discard.opponent_tenpai_target[0], 0.0);
        assert!(p2_discard.opponent_risk_target[0].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn self_draw_hu_emits_active_turn_hu_sample() {
        let record = parse_match(SELF_DRAW_MATCH).expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");

        let self_hu = samples
            .iter()
            .find(|sample| {
                sample.decision_kind == DecisionKind::ActiveTurn && sample.label == TrainingLabel::Hu
            })
            .expect("self draw hu sample");
        assert!(self_hu.legal_actions.iter().any(|a| a == "claim:hu"));
    }

    #[test]
    fn concealed_kong_marks_meld_open_flag_false() {
        let record = parse_match(
            r#"
Match angang flag
Player 0 Deal W1 W1 W1 W1 W2 W3
Player 1 Deal T1 T2 T3
Player 2 Deal B1 B2 B3
Player 3 Deal J1 J2 J3
Player 0 AnGang W1
Player 0 Draw W4
Player 0 Play W2
Score 0 0 0 0
"#,
        )
        .expect("match");
        let samples = replay_match_to_samples(&record).expect("samples");
        let discard = samples
            .iter()
            .find(|sample| {
                sample.seat_index == 0
                    && sample.label
                        == TrainingLabel::Discard {
                            tile_key: "w2".to_string(),
                        }
            })
            .expect("discard after angang");
        assert_eq!(discard.context.player.meld_open_flags, vec![false]);
    }
}
