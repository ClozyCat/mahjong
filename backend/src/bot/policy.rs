use super::context::*;
use super::features::{
    BotFeaturesV2, EVENT_FEATURE_COUNT_V4, EVENT_SEQUENCE_LENGTH_V4, FeatureVersion,
    discard_event_feature_count_v2, discard_sequence_length_v2,
};
use super::neural::{NeuralDecisionScores, RankedClaimScore, RankedTileScore};
use super::search::{SearchConfig, search_claim_logits, search_discard_logits};
use crate::bot::action_space::{CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT};
use rand::{Rng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use std::env;

const NEURAL_DISCARD_VALUE_SCALE: f32 = 0.05;
const NEURAL_DISCARD_VALUE_SCALE_V3: f32 = 0.50;
const LEGACY_NEURAL_DISCARD_VALUE_SCALE: f32 = 8.0;
const NEURAL_HU_PASS_MARGIN: f32 = 3.0;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BotPolicyConfig {
    pub id: String,
    pub model_path: Option<String>,
    #[serde(default)]
    pub sample_actions: bool,
    #[serde(default = "default_policy_temperature")]
    pub temperature: f32,
    #[serde(default)]
    pub temperature_range: Option<[f32; 2]>,
    #[serde(default = "default_discard_base_risk_weight")]
    pub discard_base_risk_weight: f32,
    #[serde(default = "default_discard_value_risk_range")]
    pub discard_value_risk_range: f32,
    #[serde(default = "default_discard_min_risk_weight")]
    pub discard_min_risk_weight: f32,
    #[serde(default = "default_discard_max_risk_weight")]
    pub discard_max_risk_weight: f32,
    #[serde(default = "default_discard_value_scale")]
    pub discard_value_scale: f32,
    #[serde(default = "default_use_joint_tenpai_risk")]
    pub use_joint_tenpai_risk: bool,
    #[serde(default = "default_always_take_legal_hu")]
    pub always_take_legal_hu: bool,
    #[serde(default)]
    pub legacy_unscaled_qualifying_fan_gate: bool,
    #[serde(default)]
    pub search: SearchConfig,
}

impl BotPolicyConfig {
    pub fn default_with_model(id: impl Into<String>, model_path: Option<String>) -> Self {
        Self {
            id: id.into(),
            model_path,
            sample_actions: false,
            temperature: default_policy_temperature(),
            temperature_range: None,
            discard_base_risk_weight: default_discard_base_risk_weight(),
            discard_value_risk_range: default_discard_value_risk_range(),
            discard_min_risk_weight: default_discard_min_risk_weight(),
            discard_max_risk_weight: default_discard_max_risk_weight(),
            discard_value_scale: default_discard_value_scale(),
            use_joint_tenpai_risk: default_use_joint_tenpai_risk(),
            always_take_legal_hu: default_always_take_legal_hu(),
            legacy_unscaled_qualifying_fan_gate: false,
            search: SearchConfig::default(),
        }
    }

    pub fn legacy_with_model(id: impl Into<String>, model_path: Option<String>) -> Self {
        Self {
            id: id.into(),
            model_path,
            sample_actions: false,
            temperature: default_policy_temperature(),
            temperature_range: None,
            discard_base_risk_weight: default_discard_base_risk_weight(),
            discard_value_risk_range: default_discard_value_risk_range(),
            discard_min_risk_weight: default_discard_min_risk_weight(),
            discard_max_risk_weight: default_discard_max_risk_weight(),
            discard_value_scale: LEGACY_NEURAL_DISCARD_VALUE_SCALE,
            use_joint_tenpai_risk: false,
            always_take_legal_hu: false,
            legacy_unscaled_qualifying_fan_gate: true,
            search: SearchConfig::default(),
        }
    }
}

fn default_policy_temperature() -> f32 {
    1.0
}

fn default_discard_base_risk_weight() -> f32 {
    0.90
}

fn default_discard_value_risk_range() -> f32 {
    0.55
}

fn default_discard_min_risk_weight() -> f32 {
    0.25
}

fn default_discard_max_risk_weight() -> f32 {
    1.45
}

fn default_discard_value_scale() -> f32 {
    NEURAL_DISCARD_VALUE_SCALE
}

fn default_use_joint_tenpai_risk() -> bool {
    true
}

fn default_always_take_legal_hu() -> bool {
    true
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RiskConfig {
    pub base_risk_weight: f32,
    pub value_risk_range: f32,
    pub min_risk_weight: f32,
    pub max_risk_weight: f32,
    pub value_scale: f32,
    pub use_joint_tenpai_risk: bool,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            base_risk_weight: default_discard_base_risk_weight(),
            value_risk_range: default_discard_value_risk_range(),
            min_risk_weight: default_discard_min_risk_weight(),
            max_risk_weight: default_discard_max_risk_weight(),
            value_scale: default_discard_value_scale(),
            use_joint_tenpai_risk: default_use_joint_tenpai_risk(),
        }
    }
}

impl RiskConfig {
    pub fn from_policy_config(config: &BotPolicyConfig) -> Self {
        Self {
            base_risk_weight: config.discard_base_risk_weight,
            value_risk_range: config.discard_value_risk_range,
            min_risk_weight: config.discard_min_risk_weight,
            max_risk_weight: config.discard_max_risk_weight,
            value_scale: config.discard_value_scale,
            use_joint_tenpai_risk: config.use_joint_tenpai_risk,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BotPolicyDecisionTelemetry {
    pub(crate) model_loaded: bool,
    pub(crate) used_neural_action: bool,
}

#[derive(Clone)]
pub(crate) struct BotPolicyDecision {
    pub(crate) action: BotAction,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) telemetry: BotPolicyDecisionTelemetry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NeuralHuChoice {
    Pass,
    Hu,
}

pub fn choose_active_turn_action(context: &BotContext) -> Option<BotAction> {
    choose_active_turn_action_with_config(context, &bot_policy_config_from_env())
}

pub fn choose_active_turn_action_with_config(
    context: &BotContext,
    config: &BotPolicyConfig,
) -> Option<BotAction> {
    choose_active_turn_decision_with_config_and_rng(context, config, None)
        .map(|decision| decision.action)
}

pub(crate) fn choose_active_turn_decision_with_config_and_rng(
    context: &BotContext,
    config: &BotPolicyConfig,
    mut rng: Option<&mut StdRng>,
) -> Option<BotPolicyDecision> {
    let mut telemetry = BotPolicyDecisionTelemetry::default();
    let risk_config = RiskConfig::from_policy_config(config);
    let path = config.model_path.as_deref().map(std::path::Path::new);
    if let Some((scores, features)) =
        super::neural::neural_decision_scores_for_context(path, context)
    {
        telemetry.model_loaded = true;
        let action = if config.sample_actions {
            if let Some(rng) = rng.as_deref_mut() {
                let temperature = sample_temperature(config, rng);
                sample_neural_active_turn_action(
                    context,
                    &features,
                    &scores,
                    temperature,
                    rng,
                    Some(&risk_config),
                )
            } else {
                let mut live_rng = rand::rng();
                let temperature = sample_temperature(config, &mut live_rng);
                sample_neural_active_turn_action(
                    context,
                    &features,
                    &scores,
                    temperature,
                    &mut live_rng,
                    Some(&risk_config),
                )
            }
        } else {
            select_neural_only_active_turn_action_with_search(
                path,
                context,
                &features,
                &scores,
                Some(&risk_config),
                &config.search,
            )
        };
        if let Some(action) = action {
            telemetry.used_neural_action = true;
            return Some(BotPolicyDecision { action, telemetry });
        }
    }

    let action = random_active_turn_action(context, rng)?;
    Some(BotPolicyDecision { action, telemetry })
}

pub fn choose_claim_action(context: &BotContext) -> Option<BotAction> {
    choose_claim_action_with_config(context, &bot_policy_config_from_env())
}

pub fn choose_claim_action_with_config(
    context: &BotContext,
    config: &BotPolicyConfig,
) -> Option<BotAction> {
    choose_claim_decision_with_config_and_rng(context, config, None).map(|decision| decision.action)
}

pub(crate) fn choose_claim_decision_with_config_and_rng(
    context: &BotContext,
    config: &BotPolicyConfig,
    mut rng: Option<&mut StdRng>,
) -> Option<BotPolicyDecision> {
    let mut telemetry = BotPolicyDecisionTelemetry::default();
    let path = config.model_path.as_deref().map(std::path::Path::new);
    if let Some((scores, features)) =
        super::neural::neural_decision_scores_for_context(path, context)
    {
        telemetry.model_loaded = true;
        let action = if config.sample_actions {
            if let Some(rng) = rng.as_deref_mut() {
                let temperature = sample_temperature(config, rng);
                sample_neural_claim_action(context, &features, &scores, temperature, rng)
            } else {
                let mut live_rng = rand::rng();
                let temperature = sample_temperature(config, &mut live_rng);
                sample_neural_claim_action(context, &features, &scores, temperature, &mut live_rng)
            }
        } else {
            let risk_config = RiskConfig::from_policy_config(config);
            select_neural_only_claim_with_search(
                path,
                context,
                &features,
                &scores,
                Some(&risk_config),
                &config.search,
            )
        };
        if let Some(action) = action {
            telemetry.used_neural_action = true;
            return Some(BotPolicyDecision { action, telemetry });
        }
    }

    let action = random_claim_action(context, rng)?;
    Some(BotPolicyDecision { action, telemetry })
}

pub(crate) fn choose_neural_hu_decision_with_config_and_rng(
    context: &BotContext,
    config: &BotPolicyConfig,
    mut rng: Option<&mut StdRng>,
) -> Option<BotPolicyDecision> {
    let path = config.model_path.as_deref().map(std::path::Path::new);
    let version = super::neural::model_feature_version(path);
    let features = crate::bot::features::encode_bot_context_for_version(context, version);
    if config.always_take_legal_hu && features.hu_mask[1] {
        return Some(BotPolicyDecision {
            action: bot_action_for_hu_choice(context.seat_index, NeuralHuChoice::Hu),
            telemetry: BotPolicyDecisionTelemetry {
                model_loaded: true,
                used_neural_action: true,
            },
        });
    }
    let maybe_scores = neural_decision_scores_for_policy_features(&features, config);
    let choice = if let Some(scores) = maybe_scores.as_ref() {
        if config.sample_actions {
            if let Some(rng) = rng.as_deref_mut() {
                let temperature = sample_temperature(config, rng);
                sample_neural_hu_choice(&features, scores, temperature, rng)
            } else {
                let mut live_rng = rand::rng();
                let temperature = sample_temperature(config, &mut live_rng);
                sample_neural_hu_choice(&features, scores, temperature, &mut live_rng)
            }
            .or_else(|| {
                select_neural_hu_choice_with_config(&features, scores, context, config)
            })?
        } else {
            select_neural_hu_choice_with_config(&features, scores, context, config)?
        }
    } else {
        random_hu_choice(&features)?
    };
    Some(BotPolicyDecision {
        action: bot_action_for_hu_choice(context.seat_index, choice),
        telemetry: BotPolicyDecisionTelemetry {
            model_loaded: maybe_scores.is_some(),
            used_neural_action: maybe_scores.is_some(),
        },
    })
}

pub(crate) fn choose_neural_claim_decision_with_config_and_rng(
    context: &BotContext,
    config: &BotPolicyConfig,
    mut rng: Option<&mut StdRng>,
) -> Option<BotPolicyDecision> {
    let path = config.model_path.as_deref().map(std::path::Path::new);
    let version = super::neural::model_feature_version(path);
    let features = crate::bot::features::encode_bot_context_for_version(context, version);
    if config.always_take_legal_hu
        && crate::bot::action_space::claim_action_index("hu")
            .is_some_and(|hu_index| features.claim_mask[hu_index])
    {
        return Some(BotPolicyDecision {
            action: BotAction {
                seat_index: context.seat_index,
                action_type: "hu".to_string(),
                tile_ids: Vec::new(),
            },
            telemetry: BotPolicyDecisionTelemetry {
                model_loaded: true,
                used_neural_action: true,
            },
        });
    }
    let scores = neural_decision_scores_for_policy_features(&features, config)?;
    let action = if config.sample_actions {
        if let Some(rng) = rng.as_deref_mut() {
            let temperature = sample_temperature(config, rng);
            sample_neural_claim_action(context, &features, &scores, temperature, rng)
        } else {
            let mut live_rng = rand::rng();
            let temperature = sample_temperature(config, &mut live_rng);
            sample_neural_claim_action(context, &features, &scores, temperature, &mut live_rng)
        }
        .or_else(|| select_neural_only_claim(context, &features, &scores))?
    } else {
        let risk_config = RiskConfig::from_policy_config(config);
        select_neural_only_claim_with_search(
            path,
            context,
            &features,
            &scores,
            Some(&risk_config),
            &config.search,
        )?
    };
    Some(BotPolicyDecision {
        telemetry: BotPolicyDecisionTelemetry {
            model_loaded: true,
            used_neural_action: true,
        },
        action,
    })
}

pub(crate) fn search_config_from_env() -> SearchConfig {
    match env::var("MAHJONG_BOT_SEARCH").ok().as_deref() {
        Some("0" | "false" | "FALSE" | "off" | "OFF") => SearchConfig::default(),
        _ => SearchConfig::tactical_default(),
    }
}

pub(crate) fn bot_policy_config_from_env() -> BotPolicyConfig {
    let model_path = env::var("MAHJONG_BOT_MODEL_PATH")
        .unwrap_or_else(|_| crate::bot_config::SFT_MODEL_PATH.to_string());
    let mut cfg = BotPolicyConfig::default_with_model("env-neural", Some(model_path));
    cfg.search = search_config_from_env();
    cfg
}

fn neural_decision_scores_for_policy_features(
    features: &BotFeaturesV2,
    config: &BotPolicyConfig,
) -> Option<NeuralDecisionScores> {
    let path = config.model_path.as_deref().map(std::path::Path::new);
    super::neural::neural_decision_scores_for_features(path, features.clone())
}

fn sample_temperature(config: &BotPolicyConfig, rng: &mut impl Rng) -> f32 {
    match config.temperature_range {
        Some([min, max]) if min.is_finite() && max.is_finite() && max > min => {
            rng.random_range(min..max)
        }
        _ => config.temperature,
    }
}

fn random_active_turn_action(context: &BotContext, rng: Option<&mut StdRng>) -> Option<BotAction> {
    let mut actions = context
        .self_kong_candidates
        .iter()
        .filter(|candidate| {
            !(candidate.kind == BotSelfKongKind::Add
                && context.add_kong_risk_tiles.contains(&candidate.tile_key))
        })
        .map(|candidate| BotAction {
            seat_index: context.seat_index,
            action_type: "kong".to_string(),
            tile_ids: candidate.tile_ids.clone(),
        })
        .collect::<Vec<_>>();
    actions.extend(
        context
            .player
            .concealed_tiles
            .iter()
            .filter(|tile| {
                !tile.is_flower
                    && Some(tile.tile_key.as_str())
                        != context.restricted_discard_tile_key.as_deref()
            })
            .map(|tile| BotAction {
                seat_index: context.seat_index,
                action_type: "discard".to_string(),
                tile_ids: vec![tile.tile_id.clone()],
            }),
    );
    choose_random_action(actions, rng)
}

fn random_claim_action(context: &BotContext, rng: Option<&mut StdRng>) -> Option<BotAction> {
    if context
        .claim_options
        .iter()
        .any(|option| option.action_type == "hu")
    {
        return Some(BotAction {
            seat_index: context.seat_index,
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        });
    }
    let mut actions = context
        .claim_options
        .iter()
        .map(|option| BotAction {
            seat_index: context.seat_index,
            action_type: option.action_type.clone(),
            tile_ids: option.tile_ids.clone(),
        })
        .collect::<Vec<_>>();
    actions.push(pass_action(context.seat_index));
    choose_random_action(actions, rng)
}

fn random_hu_choice(features: &BotFeaturesV2) -> Option<NeuralHuChoice> {
    if features.hu_mask[1] {
        Some(NeuralHuChoice::Hu)
    } else if features.hu_mask[0] {
        Some(NeuralHuChoice::Pass)
    } else {
        None
    }
}

fn choose_random_action(actions: Vec<BotAction>, rng: Option<&mut StdRng>) -> Option<BotAction> {
    if actions.is_empty() {
        return None;
    }
    let index = if let Some(rng) = rng {
        rng.random_range(0..actions.len())
    } else {
        rand::rng().random_range(0..actions.len())
    };
    actions.into_iter().nth(index)
}

#[derive(Clone, Debug)]
pub struct PpoTraceStep {
    pub seat_index: usize,
    pub feature_version: FeatureVersion,
    /// 0 = discard (34), 1 = claim (7), 2 = self_kong (3)
    pub head_type: u8,
    pub tile_planes_u8: Vec<u8>,
    pub tactical_planes_u16: Vec<u16>,
    pub scalar_features: Vec<f32>,
    pub discard_seq_compact: Vec<u8>,
    pub legal_mask: [u8; TILE_KIND_COUNT],
    pub action_idx: u8,
    pub old_log_prob: f32,
    pub value_pred: f32,
}

fn compact_discard_sequence_from_features(features: &BotFeaturesV2) -> Vec<u8> {
    if features.feature_version == FeatureVersion::V4 {
        let seq_len = EVENT_SEQUENCE_LENGTH_V4;
        let event_dim = EVENT_FEATURE_COUNT_V4;
        let mut out = vec![0_u8; seq_len * 4];
        for slot in 0..seq_len {
            let base = slot * event_dim;
            if base + event_dim > features.discard_sequence.len() {
                break;
            }
            let slice = &features.discard_sequence[base..base + event_dim];
            if slice[47] <= 0.5 {
                continue;
            }
            let mut tile_code = 0_u8;
            for t in 0..TILE_KIND_COUNT {
                if slice[t] > 0.5 {
                    tile_code = (t + 1) as u8;
                    break;
                }
            }
            let mut seat_code = 0_u8;
            for s in 0..4 {
                if slice[TILE_KIND_COUNT + s] > 0.5 {
                    seat_code = (s + 1) as u8;
                    break;
                }
            }
            let mut kind_code = 0_u8;
            for k in 0..7 {
                if slice[38 + k] > 0.5 {
                    kind_code = (k + 1) as u8;
                    break;
                }
            }
            let latest = if slice[46] > 0.5 { 1_u8 } else { 0_u8 };
            out[slot * 4] = tile_code;
            out[slot * 4 + 1] = seat_code;
            out[slot * 4 + 2] = kind_code;
            out[slot * 4 + 3] = latest;
        }
        return out;
    }

    let seq_len = discard_sequence_length_v2();
    let event_dim = discard_event_feature_count_v2();
    let mut out = vec![0_u8; 96];
    for slot in 0..seq_len.min(32) {
        let base = slot * event_dim;
        if base + event_dim > features.discard_sequence.len() {
            break;
        }
        let slice = &features.discard_sequence[base..base + event_dim];
        let mut tile_code = 0_u8;
        for t in 0..TILE_KIND_COUNT {
            if slice[t] > 0.5 {
                tile_code = (t + 1) as u8;
                break;
            }
        }
        let mut seat_code = 0_u8;
        for s in 0..4 {
            if slice[TILE_KIND_COUNT + s] > 0.5 {
                seat_code = (s + 1) as u8;
                break;
            }
        }
        let latest = if slice[39] > 0.5 { 1_u8 } else { 0_u8 };
        out[slot * 3] = tile_code;
        out[slot * 3 + 1] = seat_code;
        out[slot * 3 + 2] = latest;
    }
    out
}

fn quantize_tile_planes_u8(tile_planes: &[f32]) -> Vec<u8> {
    tile_planes
        .iter()
        .map(|&v| (v * 4.0).round().clamp(0.0, 4.0) as u8)
        .collect()
}

fn quantize_tactical_planes_u16(tactical_planes: &[f32]) -> Vec<u16> {
    tactical_planes
        .iter()
        .map(|&v| (v * 1000.0).round().clamp(0.0, 1000.0) as u16)
        .collect()
}

fn sample_masked_index_with_log_prob<const N: usize, R: Rng + ?Sized>(
    logits: &[f32; N],
    mask: &[bool; N],
    temperature: f32,
    rng: &mut R,
) -> Option<(usize, f32)> {
    let temperature = temperature.clamp(0.05, 5.0) as f64;
    let max_logit = logits
        .iter()
        .zip(mask.iter())
        .filter_map(|(&logit, &allowed)| (allowed && logit.is_finite()).then_some(logit as f64))
        .max_by(f64::total_cmp)?;
    let mut weights = [0.0_f64; N];
    let mut total = 0.0_f64;
    for (index, (&logit, &allowed)) in logits.iter().zip(mask.iter()).enumerate() {
        if !allowed || !logit.is_finite() {
            continue;
        }
        let w = ((logit as f64 - max_logit) / temperature).exp();
        if w.is_finite() && w > 0.0 {
            weights[index] = w;
            total += w;
        }
    }
    if total <= 0.0 || !total.is_finite() {
        return None;
    }
    let log_z = total.ln();
    let mut threshold = rng.random_range(0.0..total);
    let mut chosen = None;
    for (index, &w) in weights.iter().enumerate() {
        if w <= 0.0 {
            continue;
        }
        threshold -= w;
        if threshold <= 0.0 {
            chosen = Some(index);
            break;
        }
    }
    let selected = chosen.or_else(|| weights.iter().rposition(|&w| w > 0.0))?;
    let log_prob = ((logits[selected] as f64 - max_logit) / temperature - log_z) as f32;
    Some((selected, log_prob))
}

fn build_ppo_trace_step<const N: usize>(
    seat_index: usize,
    head_type: u8,
    features: &BotFeaturesV2,
    mask: &[bool; N],
    action_idx: usize,
    old_log_prob: f32,
    value_pred: f32,
) -> Option<PpoTraceStep> {
    if features.feature_version != FeatureVersion::V3
        && features.feature_version != FeatureVersion::V4
    {
        return None;
    }
    let mut legal_mask = [0_u8; TILE_KIND_COUNT];
    for i in 0..N.min(TILE_KIND_COUNT) {
        legal_mask[i] = u8::from(mask[i]);
    }
    let (tile_planes_u8, tactical_planes_u16) = if features.feature_version == FeatureVersion::V4 {
        let split = 30 * TILE_KIND_COUNT;
        if features.tile_planes.len() != 34 * TILE_KIND_COUNT {
            return None;
        }
        (
            quantize_tile_planes_u8(&features.tile_planes[..split]),
            quantize_tactical_planes_u16(&features.tile_planes[split..]),
        )
    } else {
        (quantize_tile_planes_u8(&features.tile_planes), Vec::new())
    };
    Some(PpoTraceStep {
        seat_index,
        feature_version: features.feature_version,
        head_type,
        tile_planes_u8,
        tactical_planes_u16,
        scalar_features: features.scalar_features.clone(),
        discard_seq_compact: compact_discard_sequence_from_features(features),
        legal_mask,
        action_idx: action_idx as u8,
        old_log_prob,
        value_pred,
    })
}

pub(crate) fn choose_active_turn_for_ppo(
    context: &BotContext,
    config: &BotPolicyConfig,
    rng: &mut StdRng,
) -> Option<(BotAction, Vec<PpoTraceStep>)> {
    let path = config.model_path.as_deref().map(std::path::Path::new);
    let (scores, features) = super::neural::neural_decision_scores_for_context(path, context)?;
    let temperature = config.temperature.clamp(0.05, 5.0);
    let mut traces = Vec::new();

    if !context.self_kong_candidates.is_empty() {
        let mut safe_kong_mask = [false; SELF_KONG_ACTION_COUNT];
        safe_kong_mask[0] = true;
        for candidate in &context.self_kong_candidates {
            match candidate.kind {
                BotSelfKongKind::Concealed => safe_kong_mask[1] = true,
                BotSelfKongKind::Add => {
                    if !context.add_kong_risk_tiles.contains(&candidate.tile_key) {
                        safe_kong_mask[2] = true;
                    }
                }
            }
        }
        let legal_kong_count = safe_kong_mask.iter().filter(|&&v| v).count();
        if legal_kong_count >= 2 {
            let (selected, log_prob) = sample_masked_index_with_log_prob(
                &scores.self_kong_logits,
                &safe_kong_mask,
                temperature,
                rng,
            )?;
            if let Some(step) = build_ppo_trace_step(
                context.seat_index,
                2,
                &features,
                &safe_kong_mask,
                selected,
                log_prob,
                scores.value_for_risk,
            ) {
                traces.push(step);
            }
            if selected == 1 || selected == 2 {
                let expected_kind = if selected == 1 {
                    BotSelfKongKind::Concealed
                } else {
                    BotSelfKongKind::Add
                };
                if let Some(candidate) = context.self_kong_candidates.iter().find(|candidate| {
                    candidate.kind == expected_kind
                        && !(candidate.kind == BotSelfKongKind::Add
                            && context.add_kong_risk_tiles.contains(&candidate.tile_key))
                }) {
                    return Some((
                        BotAction {
                            seat_index: context.seat_index,
                            action_type: "kong".to_string(),
                            tile_ids: candidate.tile_ids.clone(),
                        },
                        traces,
                    ));
                }
            }
        }
    }

    // PPO rollout 直接从原始 discard_logits 采样（不叠加外部启发式风险偏移），确保 old_log_prob 与 PyTorch 精确对齐
    let legal_discard_count = features.discard_mask.iter().filter(|&&v| v).count();
    let (tile_idx, log_prob) = sample_masked_index_with_log_prob(
        &scores.discard_logits,
        &features.discard_mask,
        temperature,
        rng,
    )?;
    if legal_discard_count >= 2 {
        if let Some(step) = build_ppo_trace_step(
            context.seat_index,
            0,
            &features,
            &features.discard_mask,
            tile_idx,
            log_prob,
            scores.value_for_risk,
        ) {
            traces.push(step);
        }
    }
    let tile_key = tile_key_for_index(tile_idx);
    let tile_id = resolve_discard_tile_id(context, tile_key)?;
    Some((
        BotAction {
            seat_index: context.seat_index,
            action_type: "discard".to_string(),
            tile_ids: vec![tile_id],
        },
        traces,
    ))
}

pub(crate) fn choose_claim_for_ppo(
    context: &BotContext,
    config: &BotPolicyConfig,
    rng: &mut StdRng,
) -> Option<(BotAction, Vec<PpoTraceStep>)> {
    let path = config.model_path.as_deref().map(std::path::Path::new);
    let (scores, features) = super::neural::neural_decision_scores_for_context(path, context)?;
    let temperature = config.temperature.clamp(0.05, 5.0);
    let mut claim_mask = features.claim_mask;
    // claim_options 不含 hu 时确保 hu 槽位为 false；若包含且 always_take_legal_hu 则由上层直接和牌
    if config.always_take_legal_hu
        && crate::bot::action_space::claim_action_index("hu")
            .is_some_and(|hu_idx| claim_mask[hu_idx])
    {
        return Some((
            BotAction {
                seat_index: context.seat_index,
                action_type: "hu".to_string(),
                tile_ids: Vec::new(),
            },
            Vec::new(),
        ));
    }
    // 剔除无法映射到实际 option 的非法槽位，保证 mask 与可执行动作严格一致
    for idx in 1..CLAIM_ACTION_COUNT {
        if claim_mask[idx] {
            let name = crate::bot::action_space::CLAIM_ACTIONS[idx];
            if claim_option_for_ranked_action(context, name).is_none() {
                claim_mask[idx] = false;
            }
        }
    }
    let legal_count = claim_mask.iter().filter(|&&v| v).count();
    let (selected, log_prob) =
        sample_masked_index_with_log_prob(&scores.claim_logits, &claim_mask, temperature, rng)?;
    let mut traces = Vec::new();
    if legal_count >= 2 {
        if let Some(step) = build_ppo_trace_step(
            context.seat_index,
            1,
            &features,
            &claim_mask,
            selected,
            log_prob,
            scores.value_for_risk,
        ) {
            traces.push(step);
        }
    }
    let action_name = *crate::bot::action_space::CLAIM_ACTIONS.get(selected)?;
    let action = if action_name == "pass" {
        pass_action(context.seat_index)
    } else {
        let option = claim_option_for_ranked_action(context, action_name)?;
        BotAction {
            seat_index: context.seat_index,
            action_type: option.action_type.clone(),
            tile_ids: option.tile_ids.clone(),
        }
    };
    Some((action, traces))
}

fn sample_masked_index<const N: usize, R: Rng + ?Sized>(
    logits: &[f32; N],
    mask: &[bool; N],
    temperature: f32,
    rng: &mut R,
) -> Option<usize> {
    let temperature = temperature.clamp(0.05, 5.0);
    let max_logit = logits
        .iter()
        .zip(mask.iter())
        .filter_map(|(logit, allowed)| (*allowed && logit.is_finite()).then_some(*logit))
        .max_by(f32::total_cmp)?;
    let mut weights = [0.0_f32; N];
    let mut total = 0.0_f32;
    for (index, (logit, allowed)) in logits.iter().zip(mask.iter()).enumerate() {
        if !*allowed || !logit.is_finite() {
            continue;
        }
        let weight = ((*logit - max_logit) / temperature).exp();
        if weight.is_finite() && weight > 0.0 {
            weights[index] = weight;
            total += weight;
        }
    }
    if total <= 0.0 || !total.is_finite() {
        return None;
    }
    let mut threshold = rng.random_range(0.0..total);
    for (index, weight) in weights.iter().enumerate() {
        threshold -= *weight;
        if threshold <= 0.0 {
            return Some(index);
        }
    }
    weights.iter().rposition(|weight| *weight > 0.0)
}

fn sample_neural_active_turn_action(
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    temperature: f32,
    rng: &mut impl Rng,
    risk_config: Option<&RiskConfig>,
) -> Option<BotAction> {
    if context.self_kong_candidates.is_empty() {
        return sample_neural_discard_action(
            context,
            features,
            scores,
            temperature,
            rng,
            risk_config,
        );
    }

    let selected = sample_masked_index(
        &scores.self_kong_logits,
        &features.self_kong_mask,
        temperature,
        rng,
    )?;
    match selected {
        0 => sample_neural_discard_action(context, features, scores, temperature, rng, risk_config),
        1 | 2 => {
            let expected_kind = if selected == 1 {
                BotSelfKongKind::Concealed
            } else {
                BotSelfKongKind::Add
            };
            context
                .self_kong_candidates
                .iter()
                .find(|candidate| {
                    candidate.kind == expected_kind
                        && !(candidate.kind == BotSelfKongKind::Add
                            && context.add_kong_risk_tiles.contains(&candidate.tile_key))
                })
                .map(|candidate| BotAction {
                    seat_index: context.seat_index,
                    action_type: "kong".to_string(),
                    tile_ids: candidate.tile_ids.clone(),
                })
                .or_else(|| {
                    sample_neural_discard_action(
                        context,
                        features,
                        scores,
                        temperature,
                        rng,
                        risk_config,
                    )
                })
        }
        _ => sample_neural_discard_action(context, features, scores, temperature, rng, risk_config),
    }
}

fn sample_neural_discard_action(
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    temperature: f32,
    rng: &mut impl Rng,
    risk_config: Option<&RiskConfig>,
) -> Option<BotAction> {
    let discard_logits = risk_adjusted_discard_logits(scores, risk_config);
    let tile_index =
        sample_masked_index(&discard_logits, &features.discard_mask, temperature, rng)?;
    let tile_key = tile_key_for_index(tile_index);
    let tile_id = resolve_discard_tile_id(context, tile_key)?;
    Some(BotAction {
        seat_index: context.seat_index,
        action_type: "discard".to_string(),
        tile_ids: vec![tile_id],
    })
}

fn sample_neural_claim_action(
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    temperature: f32,
    rng: &mut impl Rng,
) -> Option<BotAction> {
    let selected =
        sample_masked_index(&scores.claim_logits, &features.claim_mask, temperature, rng)?;
    let action_name = crate::bot::action_space::CLAIM_ACTIONS.get(selected)?;
    if *action_name == "pass" {
        return Some(pass_action(context.seat_index));
    }
    let option = claim_option_for_ranked_action(context, action_name)?;
    Some(BotAction {
        seat_index: context.seat_index,
        action_type: option.action_type.clone(),
        tile_ids: option.tile_ids.clone(),
    })
}

fn sample_neural_hu_choice(
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    temperature: f32,
    rng: &mut impl Rng,
) -> Option<NeuralHuChoice> {
    if should_take_legal_hu(features, scores)? {
        return Some(NeuralHuChoice::Hu);
    }
    let selected = sample_masked_index(&scores.hu_logits, &features.hu_mask, temperature, rng)?;
    neural_hu_choice_for_index(selected)
}

fn select_neural_hu_choice_with_config(
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    context: &BotContext,
    config: &BotPolicyConfig,
) -> Option<NeuralHuChoice> {
    if !features.hu_mask[1] {
        return None;
    }
    if config.legacy_unscaled_qualifying_fan_gate {
        let min_fan = context.minimum_hu_fan as f32;
        if min_fan > 0.0 && scores.qualifying_fan_value < min_fan {
            return Some(NeuralHuChoice::Pass);
        }
    }
    select_neural_hu_choice(features, scores, context)
}

fn select_neural_hu_choice(
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    _context: &BotContext,
) -> Option<NeuralHuChoice> {
    if !features.hu_mask[1] {
        return None;
    }
    let pass_logit = scores.hu_logits[0];
    let hu_logit = scores.hu_logits[1];
    if !pass_logit.is_finite() || !hu_logit.is_finite() {
        return None;
    }
    Some(if pass_logit - hu_logit >= NEURAL_HU_PASS_MARGIN {
        NeuralHuChoice::Pass
    } else {
        NeuralHuChoice::Hu
    })
}

fn should_take_legal_hu(features: &BotFeaturesV2, scores: &NeuralDecisionScores) -> Option<bool> {
    if !features.hu_mask[1] {
        return Some(false);
    }
    let pass_logit = scores.hu_logits[0];
    let hu_logit = scores.hu_logits[1];
    if !pass_logit.is_finite() || !hu_logit.is_finite() {
        return None;
    }
    Some(pass_logit - hu_logit < NEURAL_HU_PASS_MARGIN)
}

fn neural_hu_choice_for_index(index: usize) -> Option<NeuralHuChoice> {
    match index {
        0 => Some(NeuralHuChoice::Pass),
        1 => Some(NeuralHuChoice::Hu),
        _ => None,
    }
}

fn bot_action_for_hu_choice(seat_index: usize, choice: NeuralHuChoice) -> BotAction {
    BotAction {
        seat_index,
        action_type: match choice {
            NeuralHuChoice::Pass => "pass",
            NeuralHuChoice::Hu => "hu",
        }
        .to_string(),
        tile_ids: Vec::new(),
    }
}

#[cfg(test)]
fn select_neural_only_active_turn_action(
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
) -> Option<BotAction> {
    select_neural_only_active_turn_action_with_search(
        None,
        context,
        features,
        scores,
        risk_config,
        &SearchConfig::default(),
    )
}

fn select_neural_only_active_turn_action_with_search(
    model_path: Option<&std::path::Path>,
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
    search: &SearchConfig,
) -> Option<BotAction> {
    if let Some(action) = select_neural_only_self_kong(context, scores) {
        return Some(action);
    }
    let (discard_logits, _) =
        search_discard_logits(model_path, context, features, scores, risk_config, search, true);
    select_neural_only_discard_action(
        context,
        &rank_masked_discards_with_features(context, features, &discard_logits),
    )
}

fn select_neural_only_discard_action(
    context: &BotContext,
    neural_scores: &[RankedTileScore],
) -> Option<BotAction> {
    neural_scores.first().map(|score| BotAction {
        seat_index: context.seat_index,
        action_type: "discard".to_string(),
        tile_ids: vec![score.tile_id.clone()],
    })
}

/// Prefer the freshly drawn tile's `tile_id` when discarding a tile kind that matches it,
/// so bots perform natural tsumogiri (摸切) instead of telegraphing fake hand-cuts (空切).
fn resolve_discard_tile_id(context: &BotContext, tile_key: &str) -> Option<String> {
    if let Some(drawn_id) = context.drawn_tile_id.as_deref() {
        if let Some(drawn) = context
            .player
            .concealed_tiles
            .iter()
            .find(|tile| !tile.is_flower && tile.tile_id == drawn_id && tile.tile_key == tile_key)
        {
            return Some(drawn.tile_id.clone());
        }
    }
    context
        .player
        .concealed_tiles
        .iter()
        .find(|tile| !tile.is_flower && tile.tile_key == tile_key)
        .map(|tile| tile.tile_id.clone())
}

fn rank_masked_discards_with_features(
    context: &BotContext,
    features: &BotFeaturesV2,
    logits: &[f32; TILE_KIND_COUNT],
) -> Vec<RankedTileScore> {
    let mut scores = Vec::new();
    let mut visited_tile_keys = std::collections::HashSet::new();
    for tile in &context.player.concealed_tiles {
        if tile.is_flower || !visited_tile_keys.insert(tile.tile_key.clone()) {
            continue;
        }
        let Some(index) = tile_index(&tile.tile_key) else {
            continue;
        };
        if !features.discard_mask[index] {
            continue;
        }
        let Some(tile_id) = resolve_discard_tile_id(context, &tile.tile_key) else {
            continue;
        };
        scores.push(RankedTileScore {
            tile_id,
            tile_key: tile.tile_key.clone(),
            logit: logits[index],
        });
    }
    scores.sort_by(|left, right| {
        right
            .logit
            .total_cmp(&left.logit)
            .then_with(|| right.tile_key.cmp(&left.tile_key))
    });
    scores
}

pub(crate) fn risk_adjusted_discard_logits(
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
) -> [f32; TILE_KIND_COUNT] {
    let mut risk_config = risk_config.copied().unwrap_or_default();
    if matches!(
        scores.feature_version,
        crate::bot::features::FeatureVersion::V3 | crate::bot::features::FeatureVersion::V4
    ) && (risk_config.value_scale - NEURAL_DISCARD_VALUE_SCALE).abs() < 1e-6
    {
        risk_config.value_scale = NEURAL_DISCARD_VALUE_SCALE_V3;
    }
    let risk_weight = neural_discard_risk_weight(scores.value_for_risk, &risk_config);
    let joint_probs = risk_config
        .use_joint_tenpai_risk
        .then(|| scores.joint_deal_in_probabilities());
    let mut adjusted = scores.discard_logits;
    for (index, logit) in adjusted.iter_mut().enumerate() {
        let policy_logit = scores.discard_logits[index];
        if !policy_logit.is_finite() {
            continue;
        }
        let Some(risk_probability) = (if let Some(probs) = joint_probs.as_ref() {
            probs[index].is_finite().then_some(probs[index])
        } else {
            sigmoid_probability(scores.risk_logits[index])
        }) else {
            continue;
        };
        let adjusted_logit = policy_logit - risk_weight * risk_probability;
        if adjusted_logit.is_finite() {
            *logit = adjusted_logit;
        }
    }
    adjusted
}

fn neural_discard_risk_weight(value: f32, risk_config: &RiskConfig) -> f32 {
    let scale = if risk_config.value_scale.is_finite() && risk_config.value_scale > 1e-6 {
        risk_config.value_scale
    } else {
        NEURAL_DISCARD_VALUE_SCALE
    };
    let normalized_value = if value.is_finite() {
        (value / scale).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    (risk_config.base_risk_weight - risk_config.value_risk_range * normalized_value)
        .clamp(risk_config.min_risk_weight, risk_config.max_risk_weight)
}

fn sigmoid_probability(logit: f32) -> Option<f32> {
    if !logit.is_finite() {
        return None;
    }
    if logit >= 0.0 {
        let z = (-logit).exp();
        Some(1.0 / (1.0 + z))
    } else {
        let z = logit.exp();
        Some(z / (1.0 + z))
    }
}

fn select_neural_only_claim(
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
) -> Option<BotAction> {
    select_neural_only_claim_with_search(
        None,
        context,
        features,
        scores,
        None,
        &SearchConfig::default(),
    )
}

fn select_neural_only_claim_with_search(
    model_path: Option<&std::path::Path>,
    context: &BotContext,
    features: &BotFeaturesV2,
    scores: &NeuralDecisionScores,
    risk_config: Option<&RiskConfig>,
    search: &SearchConfig,
) -> Option<BotAction> {
    let claim_logits =
        search_claim_logits(model_path, context, features, scores, risk_config, search);
    let ranked = rank_masked_claims_with_features(context, features, &claim_logits);
    let best = ranked.first()?;
    if best.action_name == "pass" {
        return Some(pass_action(context.seat_index));
    }
    let option = claim_option_for_ranked_action(context, best.action_name)?;
    Some(BotAction {
        seat_index: context.seat_index,
        action_type: option.action_type.clone(),
        tile_ids: option.tile_ids.clone(),
    })
}

fn rank_masked_claims_with_features(
    _context: &BotContext,
    features: &BotFeaturesV2,
    logits: &[f32; CLAIM_ACTION_COUNT],
) -> Vec<RankedClaimScore> {
    let mut scores = crate::bot::action_space::CLAIM_ACTIONS
        .iter()
        .enumerate()
        .filter_map(|(index, action_name)| {
            features.claim_mask[index].then_some(RankedClaimScore {
                action_name,
                logit: logits[index],
            })
        })
        .collect::<Vec<_>>();
    scores.sort_by(|left, right| {
        right
            .logit
            .total_cmp(&left.logit)
            .then_with(|| right.action_name.cmp(left.action_name))
    });
    scores
}

fn select_neural_only_self_kong(
    context: &BotContext,
    scores: &NeuralDecisionScores,
) -> Option<BotAction> {
    if context.self_kong_candidates.is_empty() {
        return None;
    }
    let pass_logit = scores.self_kong_logits[0];
    let mut best = None;
    for candidate in &context.self_kong_candidates {
        if candidate.kind == BotSelfKongKind::Add
            && context.add_kong_risk_tiles.contains(&candidate.tile_key)
        {
            continue;
        }
        let index = match candidate.kind {
            BotSelfKongKind::Concealed => 1,
            BotSelfKongKind::Add => 2,
        };
        let logit = scores.self_kong_logits[index];
        let replace = best
            .as_ref()
            .map(|(_, selected_logit): &(BotAction, f32)| logit > *selected_logit)
            .unwrap_or(true);
        if replace {
            best = Some((
                BotAction {
                    seat_index: context.seat_index,
                    action_type: "kong".to_string(),
                    tile_ids: candidate.tile_ids.clone(),
                },
                logit,
            ));
        }
    }
    let (action, logit) = best?;
    (logit > pass_logit).then_some(action)
}

pub(crate) fn claim_option_for_ranked_action<'a>(
    context: &'a BotContext,
    ranked_action_name: &str,
) -> Option<&'a crate::projection::bot_view::BotClaimOption> {
    context.claim_options.iter().find(|option| {
        if option.action_type == "chow" {
            claim_chow_action_name(context, option) == ranked_action_name
        } else {
            option.action_type == ranked_action_name
        }
    })
}

fn claim_chow_action_name(
    context: &BotContext,
    option: &crate::projection::bot_view::BotClaimOption,
) -> &'static str {
    let Some(last_discard) = context.last_discard_tile_key.as_deref() else {
        return "chow_mid";
    };
    let Some(discard_index) = tile_index(last_discard) else {
        return "chow_mid";
    };
    if discard_index >= HONOR_TILE_START {
        return "chow_mid";
    }

    let mut keys = vec![last_discard.to_string()];
    for tile_id in &option.tile_ids {
        let Some(tile) = context
            .player
            .concealed_tiles
            .iter()
            .find(|tile| &tile.tile_id == tile_id)
        else {
            return "chow_mid";
        };
        keys.push(tile.tile_key.clone());
    }

    keys.sort_by_key(|key| tile_index(key).unwrap_or(usize::MAX));
    let Some(middle_index) = keys.get(1).and_then(|key| tile_index(key)) else {
        return "chow_mid";
    };
    if middle_index >= HONOR_TILE_START || middle_index / 9 != discard_index / 9 {
        return "chow_mid";
    }
    if discard_index == middle_index - 1 {
        return "chow_left";
    }
    if discard_index == middle_index + 1 {
        return "chow_right";
    }
    "chow_mid"
}

fn pass_action(seat_index: usize) -> BotAction {
    BotAction {
        seat_index,
        action_type: "pass".to_string(),
        tile_ids: vec![],
    }
}

#[cfg(test)]
fn normalized_action_tiles(context: &BotContext, action: &BotAction) -> Vec<String> {
    let mut tile_keys = action
        .tile_ids
        .iter()
        .map(|tile_id| {
            context
                .player
                .concealed_tiles
                .iter()
                .find(|tile| &tile.tile_id == tile_id)
                .map(|tile| tile.tile_key.clone())
                .unwrap_or_else(|| tile_id.clone())
        })
        .collect::<Vec<_>>();
    tile_keys.sort();
    tile_keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::action_space::{CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT};
    use crate::bot::neural;
    use rand::SeedableRng;

    fn tiles(keys: &[&str]) -> Vec<BotTileView> {
        keys.iter()
            .enumerate()
            .map(|(index, key)| BotTileView {
                tile_id: format!("{key}-{index}"),
                tile_key: (*key).to_string(),
                is_flower: false,
            })
            .collect()
    }

    fn base_context() -> BotContext {
        BotContext {
            seat_index: 0,
            seat_count: 4,
            dealer_seat: 0,
            round_wind: Some("east".to_string()),
            minimum_hu_fan: crate::core::state::room::default_minimum_hu_fan(),
            cumulative_scores: vec![0, 0, 0, 0],
            wall_tiles_remaining: 18,
            visible_tile_keys: Vec::new(),
            opponent_discards_by_seat: vec![vec![], vec![], vec![], vec![]],
            opponent_melds_by_seat: vec![vec![], vec![], vec![], vec![]],
            discard_history: Vec::new(),
            table_events: Vec::new(),
            kong_entries: Vec::new(),
            player: BotPlayerContext {
                concealed_tiles: Vec::new(),
                concealed_tile_counts: [0; TILE_KIND_COUNT],
                meld_tile_key_groups: Vec::new(),
                flower_count: 0,
            },
            restricted_discard_tile_key: None,
            drawn_tile_id: None,
            self_kong_candidates: Vec::new(),
            claim_options: Vec::new(),
            last_discard_tile_key: None,
            add_kong_risk_tiles: std::collections::HashSet::new(),
        }
    }

    fn neural_scores_for_discards(
        discard_logits: [f32; TILE_KIND_COUNT],
        risk_logits: [f32; TILE_KIND_COUNT],
        value_for_risk: f32,
    ) -> neural::NeuralDecisionScores {
        neural::NeuralDecisionScores {
            feature_version: crate::bot::features::FeatureVersion::V2,
            discard_logits,
            claim_logits: [0.0; CLAIM_ACTION_COUNT],
            self_kong_logits: [0.0; SELF_KONG_ACTION_COUNT],
            hu_logits: [0.0; 2],
            value_for_risk,
            qualifying_fan_value: 0.0,
            risk_logits,
            opponent_tenpai_logits: [20.0; 3],
            opponent_risk_logits: [
                risk_logits,
                [-20.0; TILE_KIND_COUNT],
                [-20.0; TILE_KIND_COUNT],
            ],
        }
    }

    #[test]
    fn missing_neural_model_falls_back_to_random_legal_discard() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w1", "w2", "w3"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles.clone();
        let config =
            BotPolicyConfig::default_with_model("missing", Some("missing-model.onnx".to_string()));
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);

        let decision =
            choose_active_turn_decision_with_config_and_rng(&context, &config, Some(&mut rng))
                .expect("random action");

        assert_eq!(decision.action.action_type, "discard");
        assert_eq!(decision.action.tile_ids.len(), 1);
        assert!(
            concealed_tiles
                .iter()
                .any(|tile| Some(&tile.tile_id) == decision.action.tile_ids.first())
        );
        assert!(!decision.telemetry.model_loaded);
        assert!(!decision.telemetry.used_neural_action);
    }

    #[test]
    fn sample_temperature_uses_configured_range() {
        let mut config = BotPolicyConfig::default_with_model("explorer", None);
        config.sample_actions = true;
        config.temperature_range = Some([1.5, 2.5]);
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);

        for _ in 0..16 {
            let temperature = sample_temperature(&config, &mut rng);
            assert!((1.5..2.5).contains(&temperature));
        }
    }

    #[test]
    fn missing_neural_model_falls_back_to_hu_when_hu_is_available() {
        let mut context = base_context();
        context.claim_options = vec![BotClaimOption {
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        }];
        let mut config =
            BotPolicyConfig::default_with_model("missing", Some("missing-model.onnx".to_string()));
        config.always_take_legal_hu = false;

        let decision = choose_neural_hu_decision_with_config_and_rng(&context, &config, None)
            .expect("hu action");

        assert_eq!(decision.action.action_type, "hu");
    }

    #[test]
    fn ranked_chow_action_matches_the_same_chow_shape() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w2", "w4", "w4", "w5"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles.clone();
        context.last_discard_tile_key = Some("w3".to_string());
        context.claim_options = vec![
            BotClaimOption {
                action_type: "chow".to_string(),
                tile_ids: vec![
                    concealed_tiles[0].tile_id.clone(),
                    concealed_tiles[1].tile_id.clone(),
                ],
            },
            BotClaimOption {
                action_type: "chow".to_string(),
                tile_ids: vec![
                    concealed_tiles[2].tile_id.clone(),
                    concealed_tiles[3].tile_id.clone(),
                ],
            },
        ];

        let selected = claim_option_for_ranked_action(&context, "chow_left").expect("chow option");

        assert_eq!(
            selected.tile_ids,
            vec![
                concealed_tiles[2].tile_id.clone(),
                concealed_tiles[3].tile_id.clone()
            ]
        );
    }

    #[test]
    fn neural_policy_uses_top_neural_discard() {
        let neural_scores = vec![
            neural::RankedTileScore {
                tile_id: "t1#0".to_string(),
                tile_key: "t1".to_string(),
                logit: 9.0,
            },
            neural::RankedTileScore {
                tile_id: "w1#0".to_string(),
                tile_key: "w1".to_string(),
                logit: 0.0,
            },
        ];

        let selected = select_neural_only_discard_action(&base_context(), &neural_scores)
            .expect("neural selection");

        assert_eq!(selected.tile_ids, vec!["t1#0"]);
    }

    #[test]
    fn neural_policy_avoids_slightly_better_logit_when_discard_risk_is_high() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w1", "t1"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles;
        let mut discard_logits = [0.0_f32; TILE_KIND_COUNT];
        discard_logits[tile_index("w1").expect("w1")] = 1.10;
        discard_logits[tile_index("t1").expect("t1")] = 1.00;
        let mut risk_logits = [-5.0_f32; TILE_KIND_COUNT];
        risk_logits[tile_index("w1").expect("w1")] = 5.0;
        risk_logits[tile_index("t1").expect("t1")] = -5.0;
        let scores = neural_scores_for_discards(discard_logits, risk_logits, -8.0);

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let action = select_neural_only_active_turn_action(&context, &features, &scores, None)
            .expect("neural action");

        assert_eq!(action.action_type, "discard");
        assert_eq!(normalized_action_tiles(&context, &action), vec!["t1"]);
    }

    #[test]
    fn neural_discard_risk_penalty_is_weaker_when_value_is_high() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w1", "t1"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles;
        let mut discard_logits = [0.0_f32; TILE_KIND_COUNT];
        discard_logits[tile_index("w1").expect("w1")] = 1.60;
        discard_logits[tile_index("t1").expect("t1")] = 1.00;
        let mut risk_logits = [-5.0_f32; TILE_KIND_COUNT];
        risk_logits[tile_index("w1").expect("w1")] = 5.0;
        risk_logits[tile_index("t1").expect("t1")] = -5.0;
        let low_value_scores = neural_scores_for_discards(discard_logits, risk_logits, -8.0);
        let high_value_scores = neural_scores_for_discards(discard_logits, risk_logits, 8.0);

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let low_value_action =
            select_neural_only_active_turn_action(&context, &features, &low_value_scores, None)
                .expect("low value neural action");
        let high_value_action =
            select_neural_only_active_turn_action(&context, &features, &high_value_scores, None)
                .expect("high value neural action");

        assert_eq!(
            normalized_action_tiles(&context, &low_value_action),
            vec!["t1"]
        );
        assert_eq!(
            normalized_action_tiles(&context, &high_value_action),
            vec!["w1"]
        );
    }

    #[test]
    fn neural_hu_requires_strong_pass_margin() {
        let mut context = base_context();
        context.claim_options = vec![BotClaimOption {
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        }];
        let mut scores =
            neural_scores_for_discards([0.0; TILE_KIND_COUNT], [0.0; TILE_KIND_COUNT], 0.0);
        scores.hu_logits = [2.0, 1.0];
        scores.qualifying_fan_value = 8.0;

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let decision = select_neural_hu_choice(&features, &scores, &context).expect("hu decision");

        assert_eq!(decision, NeuralHuChoice::Hu);
    }

    #[test]
    fn neural_hu_head_can_decline_available_hu_with_strong_pass_margin() {
        let mut context = base_context();
        context.claim_options = vec![BotClaimOption {
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        }];
        let mut scores =
            neural_scores_for_discards([0.0; TILE_KIND_COUNT], [0.0; TILE_KIND_COUNT], 0.0);
        scores.hu_logits = [5.0, 1.0];
        scores.qualifying_fan_value = 8.0;

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let decision = select_neural_hu_choice(&features, &scores, &context).expect("hu decision");

        assert_eq!(decision, NeuralHuChoice::Pass);
    }

    #[test]
    fn neural_hu_head_can_accept_available_hu() {
        let mut context = base_context();
        context.claim_options = vec![BotClaimOption {
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        }];
        let mut scores =
            neural_scores_for_discards([0.0; TILE_KIND_COUNT], [0.0; TILE_KIND_COUNT], 0.0);
        scores.hu_logits = [1.0, 2.0];
        scores.qualifying_fan_value = 8.0;

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let decision = select_neural_hu_choice(&features, &scores, &context).expect("hu decision");

        assert_eq!(decision, NeuralHuChoice::Hu);
    }

    #[test]
    fn sample_masked_index_never_selects_illegal_action() {
        use rand::SeedableRng;

        let logits = [100.0_f32, 1.0, 2.0];
        let mask = [false, true, true];
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);

        for _ in 0..64 {
            let selected =
                sample_masked_index(&logits, &mask, 1.0, &mut rng).expect("sample should exist");
            assert_ne!(selected, 0);
        }
    }

    #[test]
    fn normalized_qualifying_fan_output_does_not_block_verified_eight_fan_hu() {
        let mut context = base_context();
        context.minimum_hu_fan = 8;
        context.claim_options = vec![BotClaimOption {
            action_type: "hu".to_string(),
            tile_ids: Vec::new(),
        }];
        let mut scores =
            neural_scores_for_discards([0.0; TILE_KIND_COUNT], [0.0; TILE_KIND_COUNT], 0.0);
        scores.hu_logits = [1.0, 2.0];
        // SFT dataset normalizes qualifying_fan_target to [0, 1] = min(fan, 8) / 8.
        scores.qualifying_fan_value = 0.85;

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let fixed_config = BotPolicyConfig::default_with_model("fixed", None);
        let legacy_config = BotPolicyConfig::legacy_with_model("legacy", None);

        assert_eq!(
            select_neural_hu_choice_with_config(&features, &scores, &context, &fixed_config),
            Some(NeuralHuChoice::Hu)
        );
        assert_eq!(
            select_neural_hu_choice_with_config(&features, &scores, &context, &legacy_config),
            Some(NeuralHuChoice::Pass)
        );
    }

    #[test]
    fn joint_tenpai_risk_suppresses_false_alarm_when_opponents_not_tenpai() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w1", "t1"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles;

        let mut discard_logits = [0.0_f32; TILE_KIND_COUNT];
        discard_logits[tile_index("w1").expect("w1")] = 1.20;
        discard_logits[tile_index("t1").expect("t1")] = 1.00;

        let mut risk_logits = [-5.0_f32; TILE_KIND_COUNT];
        risk_logits[tile_index("w1").expect("w1")] = 5.0;
        risk_logits[tile_index("t1").expect("t1")] = -5.0;

        let mut scores = neural_scores_for_discards(discard_logits, risk_logits, 0.0);
        // None of the opponents are tenpai yet (sigmoid(-5) ~= 0.0067).
        scores.opponent_tenpai_logits = [-5.0, -5.0, -5.0];

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let joint_risk = RiskConfig {
            use_joint_tenpai_risk: true,
            ..RiskConfig::default()
        };
        let legacy_risk = RiskConfig {
            use_joint_tenpai_risk: false,
            ..RiskConfig::default()
        };

        let joint_action =
            select_neural_only_active_turn_action(&context, &features, &scores, Some(&joint_risk))
                .expect("joint risk action");
        let legacy_action =
            select_neural_only_active_turn_action(&context, &features, &scores, Some(&legacy_risk))
                .expect("legacy risk action");

        // With joint risk, w1 stays best because opponents aren't tenpai; legacy wrongly folds to t1.
        assert_eq!(normalized_action_tiles(&context, &joint_action), vec!["w1"]);
        assert_eq!(
            normalized_action_tiles(&context, &legacy_action),
            vec!["t1"]
        );
    }

    #[test]
    fn normalized_value_for_risk_modulates_risk_weight_at_realistic_sft_scale() {
        let mut context = base_context();
        let concealed_tiles = tiles(&["w1", "t1"]);
        context.player.concealed_tile_counts =
            tile_counts34(concealed_tiles.iter().map(|tile| tile.tile_key.as_str()));
        context.player.concealed_tiles = concealed_tiles;

        let mut discard_logits = [0.0_f32; TILE_KIND_COUNT];
        discard_logits[tile_index("w1").expect("w1")] = 1.60;
        discard_logits[tile_index("t1").expect("t1")] = 1.00;
        let mut risk_logits = [-5.0_f32; TILE_KIND_COUNT];
        risk_logits[tile_index("w1").expect("w1")] = 5.0;
        risk_logits[tile_index("t1").expect("t1")] = -5.0;

        // SFT value_target = score_delta / 1000.0 -> +/-50 points is +/-0.05.
        let low_value_scores = neural_scores_for_discards(discard_logits, risk_logits, -0.05);
        let high_value_scores = neural_scores_for_discards(discard_logits, risk_logits, 0.05);

        let features = crate::bot::features::encode_bot_context_v2(&context);
        let low_action =
            select_neural_only_active_turn_action(&context, &features, &low_value_scores, None)
                .expect("low value action");
        let high_action =
            select_neural_only_active_turn_action(&context, &features, &high_value_scores, None)
                .expect("high value action");

        assert_eq!(normalized_action_tiles(&context, &low_action), vec!["t1"]);
        assert_eq!(normalized_action_tiles(&context, &high_action), vec!["w1"]);
    }

    #[test]
    fn sample_masked_index_accepts_thread_rng_for_live_bot_sampling() {
        let logits = [1.0_f32, 2.0, 3.0];
        let mask = [true, true, true];
        let mut rng = rand::rng();

        let selected = sample_masked_index(&logits, &mask, 1.0, &mut rng);

        assert!(selected.is_some());
    }

    #[test]
    fn resolve_discard_tile_id_prefers_drawn_tile_for_matching_key() {
        let mut context = base_context();
        context.player.concealed_tiles = vec![
            BotTileView {
                tile_id: "w5#old".to_string(),
                tile_key: "w5".to_string(),
                is_flower: false,
            },
            BotTileView {
                tile_id: "t1#hand".to_string(),
                tile_key: "t1".to_string(),
                is_flower: false,
            },
            BotTileView {
                tile_id: "w5#drawn".to_string(),
                tile_key: "w5".to_string(),
                is_flower: false,
            },
        ];
        context.drawn_tile_id = Some("w5#drawn".to_string());

        assert_eq!(
            resolve_discard_tile_id(&context, "w5").as_deref(),
            Some("w5#drawn")
        );
        assert_eq!(
            resolve_discard_tile_id(&context, "t1").as_deref(),
            Some("t1#hand")
        );
    }
}
