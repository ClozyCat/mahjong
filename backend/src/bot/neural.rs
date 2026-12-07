use super::action_space::{CLAIM_ACTION_COUNT, SELF_KONG_ACTION_COUNT, TILE_KIND_COUNT};
#[cfg(test)]
use super::action_space::{CLAIM_ACTIONS, tile_index};
use super::context::BotContext;
#[cfg(test)]
use super::context::BotTileView;
#[cfg(test)]
use super::features::encode_bot_context_v2;
use super::features::{
    BotFeaturesV2, FeatureVersion, discard_event_feature_count_v2, discard_sequence_length_v2,
    encode_bot_context_for_version, tile_plane_count_v3, tile_plane_count_v4,
};
use ort::{session::Session, value::Tensor};
use std::{
    cell::RefCell,
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const DEFAULT_MODEL_PATHS: [&str; 4] = [
    "/app/assets/sft/sft.onnx",
    "assets/sft/sft.onnx",
    "backend/assets/sft/sft.onnx",
    "sft.onnx",
];
const MODEL_PATH_ENV: &str = "MAHJONG_BOT_MODEL_PATH";
const FALLBACK_TENPAI_LOGIT: f32 = 20.0;

#[derive(Clone, Debug, PartialEq)]
pub struct NeuralOutputSnapshot {
    pub value_for_risk: f32,
    pub qualifying_fan_value: f32,
    pub hu_logits: [f32; 2],
    pub opponent_tenpai_logits: [f32; 3],
    pub max_conditional_risk_prob: f32,
    pub max_joint_deal_in_prob: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NeuralDecisionScores {
    pub(crate) feature_version: FeatureVersion,
    pub(crate) discard_logits: [f32; TILE_KIND_COUNT],
    pub(crate) claim_logits: [f32; CLAIM_ACTION_COUNT],
    pub(crate) self_kong_logits: [f32; SELF_KONG_ACTION_COUNT],
    pub(crate) hu_logits: [f32; 2],
    pub(crate) value_for_risk: f32,
    pub(crate) qualifying_fan_value: f32,
    pub(crate) risk_logits: [f32; TILE_KIND_COUNT],
    pub(crate) opponent_tenpai_logits: [f32; 3],
    pub(crate) opponent_risk_logits: [[f32; TILE_KIND_COUNT]; 3],
}

impl NeuralDecisionScores {
    pub(crate) fn joint_deal_in_probabilities(&self) -> [f32; TILE_KIND_COUNT] {
        let mut result = [0.0_f32; TILE_KIND_COUNT];
        let tenpai_probs = [
            sigmoid_f32(self.opponent_tenpai_logits[0]).unwrap_or(0.0),
            sigmoid_f32(self.opponent_tenpai_logits[1]).unwrap_or(0.0),
            sigmoid_f32(self.opponent_tenpai_logits[2]).unwrap_or(0.0),
        ];
        for tile_index in 0..TILE_KIND_COUNT {
            let mut safe_prob = 1.0_f32;
            for opponent_index in 0..3 {
                let cond_risk =
                    sigmoid_f32(self.opponent_risk_logits[opponent_index][tile_index])
                        .unwrap_or(0.0);
                let deal_in = (tenpai_probs[opponent_index] * cond_risk).clamp(0.0, 1.0);
                safe_prob *= 1.0 - deal_in;
            }
            result[tile_index] = (1.0 - safe_prob).clamp(0.0, 1.0);
        }
        result
    }
}

pub fn inspect_bot_context_neural_scores(
    model_path: Option<&Path>,
    context: &BotContext,
) -> Option<NeuralOutputSnapshot> {
    let (scores, _) = neural_decision_scores_for_context(model_path, context)?;
    let joint_probs = scores.joint_deal_in_probabilities();
    let max_conditional_risk_prob = scores
        .risk_logits
        .iter()
        .filter_map(|&logit| sigmoid_f32(logit))
        .fold(0.0_f32, f32::max);
    let max_joint_deal_in_prob = joint_probs.iter().copied().fold(0.0_f32, f32::max);
    Some(NeuralOutputSnapshot {
        value_for_risk: scores.value_for_risk,
        qualifying_fan_value: scores.qualifying_fan_value,
        hu_logits: scores.hu_logits,
        opponent_tenpai_logits: scores.opponent_tenpai_logits,
        max_conditional_risk_prob,
        max_joint_deal_in_prob,
    })
}

pub(crate) fn neural_decision_scores_for_context(
    model_path: Option<&Path>,
    context: &BotContext,
) -> Option<(NeuralDecisionScores, BotFeaturesV2)> {
    let version = model_feature_version(model_path);
    let features = encode_bot_context_for_version(context, version);
    let scores = neural_decision_scores_for_features(model_path, features.clone())?;
    Some((scores, features))
}

fn split_ensemble_paths(path: &Path) -> Option<Vec<PathBuf>> {
    let raw = path.to_str()?;
    if !raw.contains(',') {
        return None;
    }
    let parts: Vec<PathBuf> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    (parts.len() >= 2).then_some(parts)
}

fn average_neural_scores(scores_list: &[NeuralDecisionScores]) -> Option<NeuralDecisionScores> {
    let first = scores_list.first()?;
    if scores_list.len() == 1 {
        return Some(first.clone());
    }
    let inv_n = 1.0 / (scores_list.len() as f32);
    let mut out = NeuralDecisionScores {
        feature_version: first.feature_version,
        discard_logits: [0.0; TILE_KIND_COUNT],
        claim_logits: [0.0; CLAIM_ACTION_COUNT],
        self_kong_logits: [0.0; SELF_KONG_ACTION_COUNT],
        hu_logits: [0.0; 2],
        value_for_risk: 0.0,
        qualifying_fan_value: 0.0,
        risk_logits: [0.0; TILE_KIND_COUNT],
        opponent_tenpai_logits: [0.0; 3],
        opponent_risk_logits: [[0.0; TILE_KIND_COUNT]; 3],
    };
    for s in scores_list {
        for i in 0..TILE_KIND_COUNT {
            out.discard_logits[i] += s.discard_logits[i] * inv_n;
            out.risk_logits[i] += s.risk_logits[i] * inv_n;
        }
        for i in 0..CLAIM_ACTION_COUNT {
            out.claim_logits[i] += s.claim_logits[i] * inv_n;
        }
        for i in 0..SELF_KONG_ACTION_COUNT {
            out.self_kong_logits[i] += s.self_kong_logits[i] * inv_n;
        }
        for i in 0..2 {
            out.hu_logits[i] += s.hu_logits[i] * inv_n;
        }
        out.value_for_risk += s.value_for_risk * inv_n;
        out.qualifying_fan_value += s.qualifying_fan_value * inv_n;
        for opp in 0..3 {
            out.opponent_tenpai_logits[opp] += s.opponent_tenpai_logits[opp] * inv_n;
            for t in 0..TILE_KIND_COUNT {
                out.opponent_risk_logits[opp][t] += s.opponent_risk_logits[opp][t] * inv_n;
            }
        }
    }
    Some(out)
}

pub(crate) fn model_feature_version(model_path: Option<&Path>) -> FeatureVersion {
    if let Some(path) = model_path {
        if super::batch_infer::parse_gpu_model_id(path).is_some() {
            return super::batch_infer::active_feature_version();
        }
        if let Some(parts) = split_ensemble_paths(path) {
            let resolved = resolve_model_path(&parts[0]);
            return detect_feature_version_from_manifest(&resolved);
        }
    }
    let resolved = model_path
        .map(resolve_model_path)
        .unwrap_or_else(model_path_from_env);
    if let Some(parts) = split_ensemble_paths(&resolved) {
        return detect_feature_version_from_manifest(&resolve_model_path(&parts[0]));
    }
    detect_feature_version_from_manifest(&resolved)
}

fn detect_feature_version_from_manifest(model_path: &Path) -> FeatureVersion {
    let Some(file_name) = model_path.file_name().and_then(|value| value.to_str()) else {
        return FeatureVersion::V2;
    };
    let manifest_path = model_path.with_file_name(format!("{file_name}.manifest.json"));
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return FeatureVersion::V2;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return FeatureVersion::V2;
    };
    let tile_planes = value
        .get("model_config")
        .and_then(|cfg| cfg.get("tile_plane_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as usize;
    if tile_planes == tile_plane_count_v4() {
        FeatureVersion::V4
    } else if tile_planes == tile_plane_count_v3() {
        FeatureVersion::V3
    } else {
        FeatureVersion::V2
    }
}

pub(crate) fn sigmoid_f32(logit: f32) -> Option<f32> {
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RankedTileScore {
    pub(crate) tile_id: String,
    pub(crate) tile_key: String,
    pub(crate) logit: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RankedClaimScore {
    pub(crate) action_name: &'static str,
    pub(crate) logit: f32,
}

fn run_single_model_session(path: &Path, features: BotFeaturesV2) -> Option<NeuralDecisionScores> {
    let resolved = resolve_model_path(path);
    CACHED_SESSIONS
        .with(|sessions| {
            let session = *sessions
                .borrow_mut()
                .entry(resolved.clone())
                .or_insert_with(|| {
                    // ORT Session destruction can block during arena worker teardown on
                    // Windows. Arena processes are short-lived, so keep per-thread sessions
                    // alive until process exit and let the OS reclaim them.
                    Box::leak(Box::new(RefCell::new(OrtNeuralSession::new(
                        resolved.clone(),
                    ))))
                });
            session.borrow_mut().run(features)
        })
        .ok()
}

pub(crate) fn neural_decision_scores_for_features(
    model_path: Option<&Path>,
    features: BotFeaturesV2,
) -> Option<NeuralDecisionScores> {
    if let Some(path) = model_path {
        if let Some(model_id) = super::batch_infer::parse_gpu_model_id(path) {
            return super::batch_infer::infer_via_gpu_client(model_id, &features);
        }
        if let Some(parts) = split_ensemble_paths(path) {
            let mut results = Vec::with_capacity(parts.len());
            for (idx, part) in parts.iter().enumerate() {
                let feat = if idx + 1 == parts.len() {
                    features.clone()
                } else {
                    features.clone()
                };
                if let Some(scores) = run_single_model_session(part, feat) {
                    results.push(scores);
                }
            }
            return average_neural_scores(&results);
        }
        return run_single_model_session(path, features);
    }
    let env_path = model_path_from_env();
    if let Some(parts) = split_ensemble_paths(&env_path) {
        let mut results = Vec::with_capacity(parts.len());
        for part in &parts {
            if let Some(scores) = run_single_model_session(part, features.clone()) {
                results.push(scores);
            }
        }
        return average_neural_scores(&results);
    }
    shared_session().lock().ok()?.run(features).ok()
}

thread_local! {
    static CACHED_SESSIONS: RefCell<HashMap<PathBuf, &'static RefCell<OrtNeuralSession>>> =
        RefCell::new(HashMap::new());
}

#[cfg(test)]
fn rank_masked_discards(
    context: &BotContext,
    logits: &[f32; TILE_KIND_COUNT],
) -> Vec<RankedTileScore> {
    let features = encode_bot_context_v2(context);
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
        let Some(tile_id) =
            preferred_discard_tile_id_for_key(&context.player.concealed_tiles, &tile.tile_key)
        else {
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

#[cfg(test)]
fn rank_masked_claims(
    context: &BotContext,
    logits: &[f32; CLAIM_ACTION_COUNT],
) -> Vec<RankedClaimScore> {
    let features = encode_bot_context_v2(context);
    let mut scores = CLAIM_ACTIONS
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

fn shared_session() -> &'static Mutex<OrtNeuralSession> {
    static SESSION: OnceLock<Mutex<OrtNeuralSession>> = OnceLock::new();
    SESSION.get_or_init(|| Mutex::new(OrtNeuralSession::new(model_path_from_env())))
}

fn model_path_from_env() -> PathBuf {
    if let Some(path) = env::var_os(MODEL_PATH_ENV) {
        return resolve_model_path(Path::new(&path));
    }
    DEFAULT_MODEL_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MODEL_PATHS[0]))
}

fn resolve_model_path(path: &Path) -> PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }

    if let Ok(relative) = path.strip_prefix("backend") {
        let asset_path = PathBuf::from(relative);
        if asset_path.exists() {
            return asset_path;
        }
        let app_asset_path = PathBuf::from("/app").join(relative);
        if app_asset_path.exists() {
            return app_asset_path;
        }
    }

    path.to_path_buf()
}

struct OrtNeuralSession {
    model_path: PathBuf,
    session: Option<Session>,
    disabled: bool,
    #[cfg(test)]
    load_attempts: usize,
}

impl OrtNeuralSession {
    fn new(model_path: PathBuf) -> Self {
        Self {
            model_path,
            session: None,
            disabled: false,
            #[cfg(test)]
            load_attempts: 0,
        }
    }

    fn run(&mut self, features: BotFeaturesV2) -> Result<NeuralDecisionScores, ()> {
        if self.disabled {
            return Err(());
        }
        if self.session.is_none() {
            #[cfg(test)]
            {
                self.load_attempts += 1;
            }
            self.session = match load_session(&self.model_path) {
                Ok(session) => Some(session),
                Err(_) => {
                    self.disabled = true;
                    return Err(());
                }
            };
        }
        run_session(
            self.session.as_mut().expect("session initialized"),
            features,
        )
    }
}

fn build_session_builder() -> Result<ort::session::builder::SessionBuilder, ()> {
    Session::builder()
        .map_err(|_| ())?
        .with_intra_threads(1)
        .map_err(|_| ())?
        .with_inter_threads(1)
        .map_err(|_| ())?
        .with_intra_op_spinning(false)
        .map_err(|_| ())?
        .with_inter_op_spinning(false)
        .map_err(|_| ())?
        .with_flush_to_zero()
        .map_err(|_| ())
}

fn load_session(model_path: &Path) -> Result<Session, ()> {
    #[cfg(feature = "cuda")]
    {
        let r = build_session_builder()
            .and_then(|b| {
                b.with_execution_providers([
                    ort::execution_providers::CUDAExecutionProvider::default().into(),
                ])
                .map_err(|_| ())
            })
            .and_then(|mut b| b.commit_from_file(model_path).map_err(|_| ()));
        if r.is_ok() {
            eprintln!("[neural] CUDA EP loaded for: {}", model_path.display());
            return r;
        }
        eprintln!(
            "[neural] CUDA EP failed, falling back to CPU: {}",
            model_path.display()
        );
    }
    let session = build_session_builder()?
        .commit_from_file(model_path)
        .map_err(|_| ())?;
    eprintln!("[neural] CPU EP loaded for: {}", model_path.display());
    Ok(session)
}

fn run_session(session: &mut Session, features: BotFeaturesV2) -> Result<NeuralDecisionScores, ()> {
    let BotFeaturesV2 {
        feature_version,
        tile_plane_count,
        scalar_feature_count,
        sequence_length,
        sequence_feature_count,
        tile_planes,
        scalar_features,
        discard_sequence,
        self_kong_mask: _self_kong_mask,
        hu_mask: _hu_mask,
        ..
    } = features;
    let tile_planes = Tensor::from_array(([1_usize, tile_plane_count, TILE_KIND_COUNT], tile_planes))
        .map_err(|_| ())?;
    let scalar_features =
        Tensor::from_array(([1_usize, scalar_feature_count], scalar_features)).map_err(|_| ())?;
    let discard_sequence = Tensor::from_array((
        [1_usize, sequence_length, sequence_feature_count],
        discard_sequence,
    ))
    .map_err(|_| ())?;
    let outputs = session
        .run(ort::inputs![
            "tile_planes" => tile_planes,
            "scalar_features" => scalar_features,
            "discard_sequence" => discard_sequence
        ])
        .map_err(|_| ())?;

    let (risk_logits, opponent_risk_logits) = extract_opponent_risk_outputs(&outputs)?;
    let opponent_tenpai_logits = extract_opponent_tenpai_logits(&outputs);

    Ok(NeuralDecisionScores {
        feature_version,
        discard_logits: extract_array::<TILE_KIND_COUNT>(&outputs, "discard_logits")?,
        claim_logits: extract_array::<CLAIM_ACTION_COUNT>(&outputs, "claim_logits")?,
        self_kong_logits: extract_array::<SELF_KONG_ACTION_COUNT>(&outputs, "self_kong_logits")?,
        hu_logits: extract_array::<2>(&outputs, "hu_logits")?,
        value_for_risk: extract_array::<1>(&outputs, "value_for_risk")?[0],
        qualifying_fan_value: extract_array::<1>(&outputs, "qualifying_fan_value")?[0],
        risk_logits,
        opponent_tenpai_logits,
        opponent_risk_logits,
    })
}

fn extract_opponent_tenpai_logits(outputs: &ort::session::SessionOutputs) -> [f32; 3] {
    extract_array::<3>(outputs, "opponent_tenpai_logits").unwrap_or([FALLBACK_TENPAI_LOGIT; 3])
}

fn extract_opponent_risk_outputs(
    outputs: &ort::session::SessionOutputs,
) -> Result<([f32; TILE_KIND_COUNT], [[f32; TILE_KIND_COUNT]; 3]), ()> {
    let output = &outputs["opponent_risk_logits"];
    let (_, values) = output.try_extract_tensor::<f32>().map_err(|_| ())?;
    let per_opponent = split_opponent_risk_logits(values)?;
    let aggregated = aggregate_opponent_risk_logits(values)?;
    Ok((aggregated, per_opponent))
}

fn split_opponent_risk_logits(values: &[f32]) -> Result<[[f32; TILE_KIND_COUNT]; 3], ()> {
    if values.len() < 3 * TILE_KIND_COUNT {
        return Err(());
    }
    let mut per_opponent = [[0.0_f32; TILE_KIND_COUNT]; 3];
    for opponent_index in 0..3 {
        let start = opponent_index * TILE_KIND_COUNT;
        per_opponent[opponent_index].copy_from_slice(&values[start..start + TILE_KIND_COUNT]);
    }
    Ok(per_opponent)
}

fn aggregate_opponent_risk_logits(values: &[f32]) -> Result<[f32; TILE_KIND_COUNT], ()> {
    if values.len() < 3 * TILE_KIND_COUNT {
        return Err(());
    }
    let mut aggregated = [f32::NEG_INFINITY; TILE_KIND_COUNT];
    for opponent_index in 0..3 {
        let start = opponent_index * TILE_KIND_COUNT;
        for tile_index in 0..TILE_KIND_COUNT {
            let value = values[start + tile_index];
            if value > aggregated[tile_index] {
                aggregated[tile_index] = value;
            }
        }
    }
    Ok(aggregated)
}

fn extract_array<const N: usize>(
    outputs: &ort::session::SessionOutputs,
    output_name: &str,
) -> Result<[f32; N], ()> {
    let output = if outputs.contains_key(output_name) {
        &outputs[output_name]
    } else {
        return Err(());
    };
    let (_, values) = output.try_extract_tensor::<f32>().map_err(|_| ())?;
    values.get(0..N).ok_or(())?.try_into().map_err(|_| ())
}

#[allow(dead_code)]
fn extract_vec(outputs: &ort::session::SessionOutputs, output_name: &str) -> Result<Vec<f32>, ()> {
    let output = outputs.get(output_name).ok_or(())?;
    let (_, values) = output.try_extract_tensor::<f32>().map_err(|_| ())?;
    Ok(values.to_vec())
}

// ──  Batched inference  ──

#[allow(dead_code)]
pub(crate) fn neural_decision_scores_batched(
    model_path: Option<&Path>,
    features_batch: &[BotFeaturesV2],
) -> Option<Vec<NeuralDecisionScores>> {
    if features_batch.is_empty() {
        return Some(vec![]);
    }
    let path_or_env = model_path.map(|p| resolve_model_path(p));
    if let Some(ref path) = path_or_env {
        return CACHED_SESSIONS.with(|sessions| {
            let session = *sessions
                .borrow_mut()
                .entry(path.clone())
                .or_insert_with(|| {
                    Box::leak(Box::new(RefCell::new(OrtNeuralSession::new(path.clone()))))
                });
            session.borrow_mut().run_batched(features_batch).ok()
        });
    }
    shared_session()
        .lock()
        .ok()?
        .run_batched(features_batch)
        .ok()
}

impl OrtNeuralSession {
    #[allow(dead_code)]
    pub(crate) fn run_batched(
        &mut self,
        features_batch: &[BotFeaturesV2],
    ) -> Result<Vec<NeuralDecisionScores>, ()> {
        if self.disabled {
            return Err(());
        }
        if features_batch.is_empty() {
            return Ok(vec![]);
        }
        if features_batch.len() == 1 {
            return self.run(features_batch[0].clone()).map(|s| vec![s]);
        }
        if self.session.is_none() {
            #[cfg(test)]
            {
                self.load_attempts += 1;
            }
            self.session = match load_session(&self.model_path) {
                Ok(session) => Some(session),
                Err(_) => {
                    self.disabled = true;
                    return Err(());
                }
            };
        }
        run_session_batched(
            self.session.as_mut().expect("session initialized"),
            features_batch,
        )
    }
}

#[allow(dead_code)]
fn run_session_batched(
    session: &mut Session,
    features_batch: &[BotFeaturesV2],
) -> Result<Vec<NeuralDecisionScores>, ()> {
    let batch_size = features_batch.len();
    let first = features_batch.first().ok_or(())?;
    let feature_version = first.feature_version;
    let tile_plane_count = first.tile_plane_count;
    let scalar_count = first.scalar_feature_count;
    let seq_len = discard_sequence_length_v2();
    let event_count = discard_event_feature_count_v2();

    let tp_per = tile_plane_count * TILE_KIND_COUNT;
    let mut tp_flat: Vec<f32> = Vec::with_capacity(batch_size * tp_per);
    let mut sf_flat: Vec<f32> = Vec::with_capacity(batch_size * scalar_count);
    let mut ds_flat: Vec<f32> = Vec::with_capacity(batch_size * seq_len * event_count);

    for f in features_batch {
        tp_flat.extend_from_slice(&f.tile_planes);
        sf_flat.extend_from_slice(&f.scalar_features);
        ds_flat.extend_from_slice(&f.discard_sequence);
    }

    let tp_tensor = Tensor::from_array(([batch_size, tile_plane_count, TILE_KIND_COUNT], tp_flat))
        .map_err(|_| ())?;
    let sf_tensor = Tensor::from_array(([batch_size, scalar_count], sf_flat)).map_err(|_| ())?;
    let ds_tensor =
        Tensor::from_array(([batch_size, seq_len, event_count], ds_flat)).map_err(|_| ())?;

    let outputs = session
        .run(ort::inputs![
            "tile_planes" => tp_tensor,
            "scalar_features" => sf_tensor,
            "discard_sequence" => ds_tensor,
        ])
        .map_err(|_| ())?;

    let discard_all = extract_vec(&outputs, "discard_logits")?;
    let claim_all = extract_vec(&outputs, "claim_logits")?;
    let self_kong_all = extract_vec(&outputs, "self_kong_logits")?;
    let hu_all = extract_vec(&outputs, "hu_logits")?;
    let value_all = extract_vec(&outputs, "value_for_risk")?;
    let fan_all = extract_vec(&outputs, "qualifying_fan_value")?;
    let tenpai_all = extract_vec(&outputs, "opponent_tenpai_logits").ok();
    let opp_risk_all = extract_vec(&outputs, "opponent_risk_logits")?;
    let risk_all = extract_risk_logits_batched(&outputs, batch_size)?;

    let mut results = Vec::with_capacity(batch_size);
    for i in 0..batch_size {
        let mut discard = [0.0f32; TILE_KIND_COUNT];
        discard.copy_from_slice(&discard_all[i * TILE_KIND_COUNT..(i + 1) * TILE_KIND_COUNT]);
        let mut claim = [0.0f32; CLAIM_ACTION_COUNT];
        claim.copy_from_slice(&claim_all[i * CLAIM_ACTION_COUNT..(i + 1) * CLAIM_ACTION_COUNT]);
        let mut sk = [0.0f32; SELF_KONG_ACTION_COUNT];
        sk.copy_from_slice(
            &self_kong_all[i * SELF_KONG_ACTION_COUNT..(i + 1) * SELF_KONG_ACTION_COUNT],
        );
        let mut hu = [0.0f32; 2];
        hu.copy_from_slice(&hu_all[i * 2..(i + 1) * 2]);
        let mut risk = [0.0f32; TILE_KIND_COUNT];
        risk.copy_from_slice(&risk_all[i * TILE_KIND_COUNT..(i + 1) * TILE_KIND_COUNT]);
        let opponent_tenpai_logits = tenpai_all
            .as_ref()
            .and_then(|values| values.get(i * 3..(i + 1) * 3))
            .and_then(|slice| <[f32; 3]>::try_from(slice).ok())
            .unwrap_or([FALLBACK_TENPAI_LOGIT; 3]);
        let opp_risk_start = i * 3 * TILE_KIND_COUNT;
        let opponent_risk_logits =
            split_opponent_risk_logits(&opp_risk_all[opp_risk_start..opp_risk_start + 3 * TILE_KIND_COUNT])?;

        results.push(NeuralDecisionScores {
            feature_version,
            discard_logits: discard,
            claim_logits: claim,
            self_kong_logits: sk,
            hu_logits: hu,
            value_for_risk: value_all[i],
            qualifying_fan_value: fan_all[i],
            risk_logits: risk,
            opponent_tenpai_logits,
            opponent_risk_logits,
        });
    }
    Ok(results)
}

#[allow(dead_code)]
fn extract_risk_logits_batched(
    outputs: &ort::session::SessionOutputs,
    batch_size: usize,
) -> Result<Vec<f32>, ()> {
    let output = &outputs["opponent_risk_logits"];
    let (_, all_values) = output.try_extract_tensor::<f32>().map_err(|_| ())?;
    let mut result = Vec::with_capacity(batch_size * TILE_KIND_COUNT);
    for i in 0..batch_size {
        let start = i * 3 * TILE_KIND_COUNT;
        let sample = &all_values[start..start + 3 * TILE_KIND_COUNT];
        let aggregated = aggregate_opponent_risk_logits(sample)?;
        result.extend_from_slice(&aggregated);
    }
    Ok(result)
}

#[cfg(test)]
fn preferred_discard_tile_id_for_key(
    concealed_tiles: &[BotTileView],
    tile_key: &str,
) -> Option<String> {
    concealed_tiles
        .iter()
        .find(|tile| !tile.is_flower && tile.tile_key == tile_key)
        .map(|tile| tile.tile_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::action_space::claim_action_index;
    use crate::projection::bot_view::{BotContextView, BotPlayerView, BotTileView};
    use std::{collections::HashSet, fs};

    fn tile(tile_id: &str, tile_key: &str) -> BotTileView {
        BotTileView {
            tile_id: tile_id.to_string(),
            tile_key: tile_key.to_string(),
            is_flower: false,
        }
    }

    fn base_context() -> BotContextView {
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
                concealed_tiles: Vec::new(),
                concealed_tile_counts: [0; 34],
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
    fn v2_session_outputs_named_multi_head_scores() {
        let scores =
            neural_decision_scores_for_features(None, encode_bot_context_v2(&base_context()));

        if let Some(scores) = scores {
            assert_eq!(scores.discard_logits.len(), 34);
            assert_eq!(scores.claim_logits.len(), 7);
            assert_eq!(scores.self_kong_logits.len(), 3);
            assert_eq!(scores.hu_logits.len(), 2);
            assert_eq!(scores.risk_logits.len(), 34);
            assert!(scores.value_for_risk.is_finite());
        }
    }

    #[test]
    fn v2_masking_never_selects_illegal_discard() {
        let mut context = base_context();
        context.player.concealed_tiles = vec![tile("w1#0", "w1"), tile("t1#0", "t1")];
        context.restricted_discard_tile_key = Some("w1".to_string());

        let mut logits = [0.0_f32; TILE_KIND_COUNT];
        logits[tile_index("w1").expect("w1 index")] = 100.0;
        logits[tile_index("t1").expect("t1 index")] = 1.0;
        let ranked = rank_masked_discards(&context, &logits);

        assert_eq!(ranked[0].tile_key, "t1");
    }

    #[test]
    fn ranked_discards_follow_backend_tile_order_without_remap() {
        let mut context = base_context();
        context.player.concealed_tiles = vec![tile("b1#0", "b1"), tile("t1#0", "t1")];

        let mut logits = [0.0_f32; TILE_KIND_COUNT];
        logits[tile_index("b1").expect("b1 index")] = 4.0;
        logits[tile_index("t1").expect("t1 index")] = 2.0;
        let ranked = rank_masked_discards(&context, &logits);

        assert_eq!(ranked[0].tile_key, "b1");
    }

    #[test]
    fn claim_mask_ranking_filters_illegal_actions() {
        let mut context = base_context();
        context.claim_options = vec![crate::projection::bot_view::BotClaimOption {
            action_type: "pung".to_string(),
            tile_ids: vec!["w1#0".to_string(), "w1#1".to_string()],
        }];

        let mut logits = [0.0_f32; CLAIM_ACTION_COUNT];
        logits[claim_action_index("kong").expect("kong index")] = 100.0;
        logits[claim_action_index("pung").expect("pung index")] = 2.0;
        let ranked = rank_masked_claims(&context, &logits);

        assert_eq!(ranked[0].action_name, "pung");
    }

    #[test]
    fn runs_local_onnx_model_when_available() {
        let model_path = model_path_from_env();
        if !model_path.exists() {
            return;
        }
        if !local_model_manifest_is_sequence_aware(&model_path) {
            return;
        }
        let version = detect_feature_version_from_manifest(&model_path);
        let scores = OrtNeuralSession::new(model_path)
            .run(encode_bot_context_for_version(&base_context(), version))
            .expect("local ONNX model should run");

        assert_eq!(scores.discard_logits.len(), TILE_KIND_COUNT);
        assert_eq!(scores.claim_logits.len(), CLAIM_ACTION_COUNT);
        assert_eq!(scores.self_kong_logits.len(), SELF_KONG_ACTION_COUNT);
        assert_eq!(scores.hu_logits.len(), 2);
        assert_eq!(scores.risk_logits.len(), TILE_KIND_COUNT);
    }

    #[test]
    fn opponent_risk_logits_are_aggregated_by_tile() {
        let mut values = vec![-5.0_f32; 3 * TILE_KIND_COUNT];
        values[tile_index("w1").expect("w1 index")] = 1.0;
        values[TILE_KIND_COUNT + tile_index("w1").expect("w1 index")] = 3.0;
        values[2 * TILE_KIND_COUNT + tile_index("w1").expect("w1 index")] = 2.0;

        let aggregated = aggregate_opponent_risk_logits(&values).expect("aggregated risk");

        assert_eq!(aggregated[tile_index("w1").expect("w1 index")], 3.0);
        assert_eq!(aggregated[tile_index("t1").expect("t1 index")], -5.0);
    }

    #[test]
    fn explicit_model_path_reuses_thread_local_session_after_load_failure() {
        let model_path = PathBuf::from("missing-model-for-cache-test.onnx");
        CACHED_SESSIONS.with(|sessions| sessions.borrow_mut().clear());

        assert!(
            neural_decision_scores_for_features(
                Some(&model_path),
                encode_bot_context_v2(&base_context())
            )
            .is_none()
        );
        assert!(
            neural_decision_scores_for_features(
                Some(&model_path),
                encode_bot_context_v2(&base_context())
            )
            .is_none()
        );

        CACHED_SESSIONS.with(|sessions| {
            let sessions = sessions.borrow();
            let session = sessions
                .get(&model_path)
                .expect("session cached by path")
                .borrow();
            assert_eq!(session.load_attempts, 1);
            assert!(session.disabled);
        });
    }

    #[test]
    fn explicit_backend_asset_path_resolves_to_runtime_asset_path_when_available() {
        let path = PathBuf::from("backend/assets/sft/sft.onnx");
        let resolved = resolve_model_path(&path);
        if Path::new("assets/sft/sft.onnx").exists() {
            assert_eq!(resolved, PathBuf::from("assets/sft/sft.onnx"));
        } else if Path::new("/app/assets/sft/sft.onnx").exists() {
            assert_eq!(resolved, PathBuf::from("/app/assets/sft/sft.onnx"));
        } else {
            assert_eq!(resolved, path);
        }
    }

    fn local_model_manifest_is_sequence_aware(model_path: &Path) -> bool {
        let Some(file_name) = model_path.file_name().and_then(|value| value.to_str()) else {
            return false;
        };
        let manifest_path = model_path.with_file_name(format!("{file_name}.manifest.json"));
        fs::read_to_string(manifest_path)
            .map(|content| {
                content.contains("discard_sequence_length")
                    && content.contains("discard_event_feature_count")
            })
            .unwrap_or(false)
    }
}
