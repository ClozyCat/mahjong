use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::Serialize;

use backend::bot::policy::{BotPolicyConfig, PpoTraceStep};
use backend::core::engine::try_handle_player_action_in_room_state;
use backend::core::state::{RoomState, SeatState};
use backend::evaluation::apply_evaluation_rules;
use backend::rules::scoring::{
    EvaluationInput, TimingFeatures, decompose_winning_hand_with_melds_uncached,
    evaluate_fans_uncached, extract_hand_features_uncached, winning_tile_indices_from_counts,
};
use backend::rules::standard::automation::next_bot_action_with_ppo_trace;
use backend::rules::standard::flow::start_single_round_in_room_state;

const TILE_KIND_COUNT: usize = 34;
const TILE_PLANE_COUNT_V3: usize = 24;
const SCALAR_FEATURE_COUNT_V3: usize = 18;
const MAX_ACTIONS_PER_HAND: usize = 600;
const WINDS: [&str; 4] = ["east", "south", "west", "north"];
const TILE_KEYS: [&str; TILE_KIND_COUNT] = [
    "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "t8", "t9", "b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8", "b9", "east", "south",
    "west", "north", "red", "green", "white",
];

#[derive(Clone, Debug)]
struct RolloutArgs {
    learner_model: String,
    anchor_model: String,
    opponent_pool: Option<PathBuf>,
    output_dir: PathBuf,
    hands: usize,
    seed: u64,
    min_fan: i64,
    threads: usize,
    temperature: f32,
    self_play_ratio: f32,
    anchor_ratio: f32,
}

#[derive(Default)]
struct RolloutBuffer {
    tile_planes: Vec<u8>,
    scalar_features: Vec<f32>,
    discard_seq: Vec<u8>,
    legal_mask: Vec<u8>,
    head_type: Vec<u8>,
    action_idx: Vec<u8>,
    old_log_prob: Vec<f32>,
    value_pred: Vec<f32>,
    reward: Vec<f32>,
    done: Vec<u8>,
    outcome_value: Vec<f32>,
    outcome_fan: Vec<f32>,
    outcome_qfan: Vec<f32>,
    opp_tenpai: Vec<u8>,
    opp_risk: Vec<u8>,
    opp_risk_mask: Vec<u8>,
    head_counts: [u64; 3],
    episodes: u64,
    aborted_hands: u64,
    total_score_delta: i64,
    wins: u64,
    self_draw_wins: u64,
    discard_wins: u64,
    deal_ins: u64,
    draws: u64,
    total_win_fan: i64,
    open_meld_episodes: u64,
}

impl RolloutBuffer {
    fn num_steps(&self) -> usize {
        self.head_type.len()
    }

    fn merge(&mut self, mut other: Self) {
        self.tile_planes.append(&mut other.tile_planes);
        self.scalar_features.append(&mut other.scalar_features);
        self.discard_seq.append(&mut other.discard_seq);
        self.legal_mask.append(&mut other.legal_mask);
        self.head_type.append(&mut other.head_type);
        self.action_idx.append(&mut other.action_idx);
        self.old_log_prob.append(&mut other.old_log_prob);
        self.value_pred.append(&mut other.value_pred);
        self.reward.append(&mut other.reward);
        self.done.append(&mut other.done);
        self.outcome_value.append(&mut other.outcome_value);
        self.outcome_fan.append(&mut other.outcome_fan);
        self.outcome_qfan.append(&mut other.outcome_qfan);
        self.opp_tenpai.append(&mut other.opp_tenpai);
        self.opp_risk.append(&mut other.opp_risk);
        self.opp_risk_mask.append(&mut other.opp_risk_mask);
        for i in 0..3 {
            self.head_counts[i] += other.head_counts[i];
        }
        self.episodes += other.episodes;
        self.aborted_hands += other.aborted_hands;
        self.total_score_delta += other.total_score_delta;
        self.wins += other.wins;
        self.self_draw_wins += other.self_draw_wins;
        self.discard_wins += other.discard_wins;
        self.deal_ins += other.deal_ins;
        self.draws += other.draws;
        self.total_win_fan += other.total_win_fan;
        self.open_meld_episodes += other.open_meld_episodes;
    }
}

struct PendingStep {
    trace: PpoTraceStep,
    opp_tenpai: [u8; 3],
    opp_risk: [u8; 3 * TILE_KIND_COUNT],
    opp_risk_mask: [u8; 3],
}

#[derive(Serialize)]
struct RolloutManifest {
    num_steps: usize,
    num_episodes: u64,
    hands_requested: usize,
    aborted_hands: u64,
    tile_plane_count: usize,
    scalar_feature_count: usize,
    discard_seq_len: usize,
    head_counts: [u64; 3],
    mean_score_delta: f64,
    win_rate: f64,
    self_draw_rate: f64,
    discard_win_rate: f64,
    deal_in_rate: f64,
    draw_rate: f64,
    avg_win_fan: f64,
    open_meld_rate: f64,
    elapsed_secs: f64,
    steps_per_sec: f64,
    temperature: f32,
    seed: u64,
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let pool_models = discover_pool_models(args.opponent_pool.as_deref())?;
    let threads = args.threads.max(1).min(args.hands.max(1));
    let started = Instant::now();

    let next_hand = Arc::new(AtomicUsize::new(0));
    let args_arc = Arc::new(args.clone());
    let pool_arc = Arc::new(pool_models);

    let mut handles = Vec::with_capacity(threads);
    for worker_id in 0..threads {
        let next_hand = Arc::clone(&next_hand);
        let args = Arc::clone(&args_arc);
        let pool = Arc::clone(&pool_arc);
        handles.push(thread::spawn(move || {
            let mut local = RolloutBuffer::default();
            loop {
                let hand_idx = next_hand.fetch_add(1, Ordering::Relaxed);
                if hand_idx >= args.hands {
                    break;
                }
                run_rollout_hand(hand_idx, worker_id, &args, &pool, &mut local);
            }
            local
        }));
    }

    let mut total = RolloutBuffer::default();
    for handle in handles {
        let local = handle
            .join()
            .map_err(|_| anyhow::anyhow!("rollout worker panicked"))?;
        total.merge(local);
    }

    let elapsed = started.elapsed().as_secs_f64().max(1e-6);
    write_rollout_shards(&args.output_dir, &total, &args, elapsed)?;

    let eps = total.episodes.max(1) as f64;
    let avg_score = total.total_score_delta as f64 / eps;
    let win_rate = 100.0 * total.wins as f64 / eps;
    let deal_in_rate = 100.0 * total.deal_ins as f64 / eps;
    let avg_fan = if total.wins > 0 {
        total.total_win_fan as f64 / total.wins as f64
    } else {
        0.0
    };
    let open_rate = 100.0 * total.open_meld_episodes as f64 / eps;
    println!(
        "ppo_rollout: hands={} episodes={} steps={} ({:.0} steps/s, {:.2}s) | avg_score={:+.2} win={:.2}% deal_in={:.2}% avg_fan={:.2} open={:.1}% heads={:?}",
        args.hands,
        total.episodes,
        total.num_steps(),
        total.num_steps() as f64 / elapsed,
        elapsed,
        avg_score,
        win_rate,
        deal_in_rate,
        avg_fan,
        open_rate,
        total.head_counts
    );
    Ok(())
}

fn run_rollout_hand(
    hand_idx: usize,
    _worker_id: usize,
    args: &RolloutArgs,
    pool_models: &[String],
    out: &mut RolloutBuffer,
) {
    let hand_seed = args
        .seed
        .wrapping_add((hand_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut rng = StdRng::seed_from_u64(hand_seed ^ 0xA5A5_5A5A_1234_5678);
    let dealer_seat = hand_idx % 4;
    let round_wind = WINDS[(hand_idx / 4) % 4];

    let bucket = (hand_idx % 100) as f32 / 100.0;
    let mut learner_seats = [false; 4];
    let mut seat_models: [String; 4] = std::array::from_fn(|_| args.anchor_model.clone());

    if bucket < args.self_play_ratio {
        learner_seats = [true; 4];
        for model in &mut seat_models {
            *model = args.learner_model.clone();
        }
    } else if bucket < args.self_play_ratio + args.anchor_ratio || pool_models.is_empty() {
        let learner_seat = hand_idx % 4;
        learner_seats[learner_seat] = true;
        seat_models[learner_seat] = args.learner_model.clone();
    } else {
        let learner_seat = hand_idx % 4;
        learner_seats[learner_seat] = true;
        seat_models[learner_seat] = args.learner_model.clone();
        for seat in 0..4 {
            if seat != learner_seat {
                let pick = rng.random_range(0..pool_models.len());
                seat_models[seat] = pool_models[pick].clone();
            }
        }
    }

    let seat_policies: [BotPolicyConfig; 4] = std::array::from_fn(|seat| {
        let mut cfg = BotPolicyConfig::default_with_model(
            if learner_seats[seat] {
                "ppo_learner"
            } else {
                "ppo_opponent"
            },
            Some(seat_models[seat].clone()),
        );
        if learner_seats[seat] {
            cfg.sample_actions = true;
            cfg.temperature = args.temperature;
        } else {
            cfg.sample_actions = false;
            cfg.temperature = 1.0;
        }
        cfg
    });

    let mut room = build_bot_room(args.min_fan);
    if start_single_round_in_room_state(&mut room, dealer_seat, round_wind, hand_seed).is_err() {
        out.aborted_hands += 1;
        return;
    }

    let mut pending_by_seat: [Vec<PendingStep>; 4] = std::array::from_fn(|_| Vec::new());
    let mut actions_taken = 0_usize;

    while room.phase == "playing" && actions_taken < MAX_ACTIONS_PER_HAND {
        let policy_resolver = |seat: usize| seat_policies[seat].clone();
        let next = next_bot_action_with_ppo_trace(&room, &policy_resolver, learner_seats, &mut rng);
        let Ok(Some((action, traces))) = next else {
            break;
        };

        if !traces.is_empty() {
            let actor_seat = traces[0].seat_index;
            let (opp_tenpai, opp_risk, opp_risk_mask) =
                compute_opponent_targets_for_room(&room, actor_seat, args.min_fan);
            for trace in traces {
                let seat = trace.seat_index;
                pending_by_seat[seat].push(PendingStep {
                    trace,
                    opp_tenpai,
                    opp_risk,
                    opp_risk_mask,
                });
            }
        }

        match try_handle_player_action_in_room_state(
            &mut room,
            action.seat_index,
            &action.action_type,
            &action.tile_ids,
        ) {
            Ok(Some(Ok(_))) => actions_taken += 1,
            _ => break,
        }
    }

    let Some(round) = room.round_state.as_ref() else {
        out.aborted_hands += 1;
        return;
    };
    let Some(settlement) = round.settlement.as_ref() else {
        out.aborted_hands += 1;
        return;
    };

    let winning_seats = settlement.winning_seats();
    let is_draw = settlement.win_type == "draw";
    let max_fan_log = 89.0_f32.ln();

    for seat in 0..4 {
        if !learner_seats[seat] {
            continue;
        }
        let steps = std::mem::take(&mut pending_by_seat[seat]);
        if steps.is_empty() {
            continue;
        }

        let delta = settlement
            .score_delta
            .total_delta_by_seat
            .get(&seat)
            .copied()
            .unwrap_or(0);
        let won = !is_draw && winning_seats.contains(&seat);
        let fan = if won {
            settlement
                .winning_details
                .iter()
                .find(|detail| detail.winner_seat == seat)
                .map(|detail| detail.fan_total)
                .unwrap_or(settlement.fan_total)
                .max(0)
        } else {
            0
        };
        let dealt_in =
            !is_draw && settlement.win_type == "discard" && settlement.discarder_seat == Some(seat);
        let has_open_meld = round
            .players
            .get(seat)
            .is_some_and(|player| !player.melds.is_empty());

        out.episodes += 1;
        out.total_score_delta += delta;
        if has_open_meld {
            out.open_meld_episodes += 1;
        }
        if is_draw {
            out.draws += 1;
        } else if won {
            out.wins += 1;
            out.total_win_fan += fan;
            if settlement.win_type == "self_draw" {
                out.self_draw_wins += 1;
            } else {
                out.discard_wins += 1;
            }
        }
        if dealt_in {
            out.deal_ins += 1;
        }

        let terminal_reward = (delta as f32 / 100.0).clamp(-3.0, 3.0);
        let outcome_val = (delta as f32 / 100.0).clamp(-2.5, 2.5);
        let outcome_fan = ((1.0 + fan as f32).ln() / max_fan_log).clamp(0.0, 1.0);
        let outcome_qfan = if won && fan >= args.min_fan { 1.0 } else { 0.0 };

        let n = steps.len();
        for (i, step) in steps.into_iter().enumerate() {
            let is_last = i + 1 == n;
            let t = step.trace;
            if t.tile_planes_u8.len() != TILE_PLANE_COUNT_V3 * TILE_KIND_COUNT
                || t.scalar_features.len() != SCALAR_FEATURE_COUNT_V3
            {
                continue;
            }
            out.tile_planes.extend_from_slice(&t.tile_planes_u8);
            out.scalar_features.extend_from_slice(&t.scalar_features);
            out.discard_seq.extend_from_slice(&t.discard_seq_compact);
            out.legal_mask.extend_from_slice(&t.legal_mask);
            out.head_type.push(t.head_type);
            if (t.head_type as usize) < 3 {
                out.head_counts[t.head_type as usize] += 1;
            }
            out.action_idx.push(t.action_idx);
            out.old_log_prob.push(t.old_log_prob);
            out.value_pred.push(t.value_pred);
            out.reward.push(if is_last { terminal_reward } else { 0.0 });
            out.done.push(u8::from(is_last));
            out.outcome_value.push(outcome_val);
            out.outcome_fan.push(outcome_fan);
            out.outcome_qfan.push(outcome_qfan);
            out.opp_tenpai.extend_from_slice(&step.opp_tenpai);
            out.opp_risk.extend_from_slice(&step.opp_risk);
            out.opp_risk_mask.extend_from_slice(&step.opp_risk_mask);
        }
    }
}

fn compute_opponent_targets_for_room(
    room: &RoomState,
    seat_index: usize,
    min_fan: i64,
) -> ([u8; 3], [u8; 3 * TILE_KIND_COUNT], [u8; 3]) {
    let mut opp_tenpai = [0_u8; 3];
    let mut opp_risk = [0_u8; 3 * TILE_KIND_COUNT];
    let mut opp_risk_mask = [0_u8; 3];

    let Some(round) = room.round_state.as_ref() else {
        return (opp_tenpai, opp_risk, opp_risk_mask);
    };
    let mut visible_tiles_lazy: Option<Vec<String>> = None;

    for offset in 1..=3 {
        let opp_seat = (seat_index + offset) % 4;
        let Some(player) = round.players.get(opp_seat) else {
            continue;
        };
        let mut counts = [0_u8; TILE_KIND_COUNT];
        for tile in &player.concealed_tiles {
            if tile.kind != "flower" {
                if let Some(idx) = tile_index_local(&tile.tile_key) {
                    counts[idx] = counts[idx].saturating_add(1);
                }
            }
        }
        let shape_waits = winning_tile_indices_from_counts(&counts, player.melds.len());
        if shape_waits.is_empty() {
            continue;
        }

        let concealed_tile_keys: Vec<String> = player
            .concealed_tiles
            .iter()
            .filter(|t| t.kind != "flower")
            .map(|t| t.tile_key.clone())
            .collect();
        let mut open_melds = Vec::new();
        let mut meld_open_flags = Vec::with_capacity(player.melds.len());
        for meld in &player.melds {
            let is_open = if meld.len() == 4 && meld.iter().all(|k| k == &meld[0]) {
                !round.score_trackers.kong_entries.iter().rev().any(|e| {
                    e.actor_seat == opp_seat
                        && e.tile_key.as_deref() == Some(meld[0].as_str())
                        && e.kong_type == "concealed_kong"
                })
            } else {
                true
            };
            meld_open_flags.push(is_open);
            if is_open {
                open_melds.push(meld.clone());
            }
        }
        let meld_flat: Vec<String> = player.melds.iter().flatten().cloned().collect();
        let seat_wind = WINDS[(opp_seat + 4 - round.dealer_seat) % 4];
        let visible_tiles = visible_tiles_lazy.get_or_insert_with(|| {
            let mut v = Vec::new();
            for p in &round.players {
                for d in &p.discards {
                    if d.kind != "flower" {
                        v.push(d.tile_key.clone());
                    }
                }
                for m in &p.melds {
                    if m.len() == 4 && m.iter().all(|k| k == &m[0]) {
                        v.extend(m.iter().take(3).cloned());
                    } else {
                        v.extend(m.iter().cloned());
                    }
                }
            }
            v
        });

        let slot = offset - 1;
        let mut any_qualifying = false;
        for &tile_idx in &shape_waits {
            let tile_key = TILE_KEYS[tile_idx];
            let mut simulated = Vec::with_capacity(concealed_tile_keys.len() + 1);
            simulated.extend_from_slice(&concealed_tile_keys);
            simulated.push(tile_key.to_string());
            let decompositions =
                decompose_winning_hand_with_melds_uncached(&simulated, &player.melds);
            if decompositions.is_empty() {
                continue;
            }
            let features = extract_hand_features_uncached(
                &concealed_tile_keys,
                &player.melds,
                Some(&meld_open_flags),
                Some(tile_key),
                Some(seat_wind),
                Some(&round.round_wind),
                Some(&decompositions),
            );
            let mut all_tiles = Vec::with_capacity(simulated.len() + meld_flat.len());
            all_tiles.extend(simulated);
            all_tiles.extend(meld_flat.iter().cloned());
            let input = EvaluationInput {
                win_type: "discard".to_string(),
                winner_seat: Some(opp_seat),
                discarder_seat: Some(seat_index),
                ready_hand_declared: player.is_ready_hand,
                flower_count: player.flowers.len(),
                seat_count: 4,
                features,
                timing: TimingFeatures::default(),
                kong_entries: Vec::new(),
                tile_keys: all_tiles,
                visible_tile_keys: visible_tiles.clone(),
                concealed_tile_keys: concealed_tile_keys.clone(),
                meld_tile_key_groups: player.melds.clone(),
                open_meld_tile_key_groups: open_melds.clone(),
                incoming_tile: Some(tile_key.to_string()),
                winning_tile: Some(tile_key.to_string()),
                decompositions,
            };
            if evaluate_fans_uncached(input, min_fan).minimum_qualifying_fan_total >= min_fan {
                opp_risk[slot * TILE_KIND_COUNT + tile_idx] = 1;
                any_qualifying = true;
            }
        }
        if any_qualifying {
            opp_tenpai[slot] = 1;
            opp_risk_mask[slot] = 1;
        }
    }
    (opp_tenpai, opp_risk, opp_risk_mask)
}

fn tile_index_local(tile_key: &str) -> Option<usize> {
    TILE_KEYS.iter().position(|&k| k == tile_key)
}

fn build_bot_room(min_fan: i64) -> RoomState {
    let mut room = RoomState {
        table_code: "PPO".to_string(),
        phase: "waiting".to_string(),
        mode: "evaluation".to_string(),
        multiplier: 1,
        minimum_hu_fan: min_fan,
        ..RoomState::default()
    };
    apply_evaluation_rules(&mut room);
    room.minimum_hu_fan = min_fan;
    for seat_index in 0..4 {
        room.seats.push(SeatState {
            seat_index,
            user_id: None,
            nickname: Some(format!("PpoBot{seat_index}")),
            points: Some(0),
            title: None,
            connected: true,
            is_bot: true,
            seat_type: "bot".to_string(),
            bot_persona: None,
            bot_aggression: None,
            disconnect_deadline_at: None,
            consecutive_timeout_auto_response_count: 0,
        });
    }
    room
}

fn write_u8_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(data)?;
    w.flush()?;
    Ok(())
}

fn write_f32_file(path: &Path, data: &[f32]) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    for &v in data {
        w.write_all(&v.to_le_bytes())?;
    }
    w.flush()?;
    Ok(())
}

fn write_rollout_shards(
    output_dir: &Path,
    buf: &RolloutBuffer,
    args: &RolloutArgs,
    elapsed: f64,
) -> Result<()> {
    fs::create_dir_all(output_dir)?;
    write_u8_file(&output_dir.join("tile_planes.bin"), &buf.tile_planes)?;
    write_f32_file(&output_dir.join("scalar_features.bin"), &buf.scalar_features)?;
    write_u8_file(&output_dir.join("discard_seq.bin"), &buf.discard_seq)?;
    write_u8_file(&output_dir.join("legal_mask.bin"), &buf.legal_mask)?;
    write_u8_file(&output_dir.join("head_type.bin"), &buf.head_type)?;
    write_u8_file(&output_dir.join("action_idx.bin"), &buf.action_idx)?;
    write_f32_file(&output_dir.join("old_log_prob.bin"), &buf.old_log_prob)?;
    write_f32_file(&output_dir.join("value_pred.bin"), &buf.value_pred)?;
    write_f32_file(&output_dir.join("reward.bin"), &buf.reward)?;
    write_u8_file(&output_dir.join("done.bin"), &buf.done)?;
    write_f32_file(&output_dir.join("outcome_value.bin"), &buf.outcome_value)?;
    write_f32_file(&output_dir.join("outcome_fan.bin"), &buf.outcome_fan)?;
    write_f32_file(&output_dir.join("outcome_qfan.bin"), &buf.outcome_qfan)?;
    write_u8_file(&output_dir.join("opp_tenpai.bin"), &buf.opp_tenpai)?;
    write_u8_file(&output_dir.join("opp_risk.bin"), &buf.opp_risk)?;
    write_u8_file(&output_dir.join("opp_risk_mask.bin"), &buf.opp_risk_mask)?;

    let eps = buf.episodes.max(1) as f64;
    let manifest = RolloutManifest {
        num_steps: buf.num_steps(),
        num_episodes: buf.episodes,
        hands_requested: args.hands,
        aborted_hands: buf.aborted_hands,
        tile_plane_count: TILE_PLANE_COUNT_V3,
        scalar_feature_count: SCALAR_FEATURE_COUNT_V3,
        discard_seq_len: 32,
        head_counts: buf.head_counts,
        mean_score_delta: buf.total_score_delta as f64 / eps,
        win_rate: buf.wins as f64 / eps,
        self_draw_rate: buf.self_draw_wins as f64 / eps,
        discard_win_rate: buf.discard_wins as f64 / eps,
        deal_in_rate: buf.deal_ins as f64 / eps,
        draw_rate: buf.draws as f64 / eps,
        avg_win_fan: if buf.wins > 0 {
            buf.total_win_fan as f64 / buf.wins as f64
        } else {
            0.0
        },
        open_meld_rate: buf.open_meld_episodes as f64 / eps,
        elapsed_secs: elapsed,
        steps_per_sec: buf.num_steps() as f64 / elapsed,
        temperature: args.temperature,
        seed: args.seed,
    };
    fs::write(
        output_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    Ok(())
}

fn discover_pool_models(pool_dir: Option<&Path>) -> Result<Vec<String>> {
    let Some(dir) = pool_dir else {
        return Ok(Vec::new());
    };
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut models = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("onnx") {
            models.push(path.to_string_lossy().to_string());
        }
    }
    models.sort();
    Ok(models)
}

fn parse_args() -> Result<RolloutArgs> {
    let mut learner_model = String::from("backend/assets/sft/sft.onnx");
    let mut anchor_model = String::from("backend/assets/sft/sft.onnx");
    let mut opponent_pool: Option<PathBuf> = None;
    let mut output_dir = PathBuf::from("/tmp/ppo_rollout");
    let mut hands = 256_usize;
    let mut seed = 1_u64;
    let mut min_fan = 8_i64;
    let mut threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut temperature = 1.0_f32;
    let mut self_play_ratio = 0.50_f32;
    let mut anchor_ratio = 0.30_f32;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--learner-model" => learner_model = next_arg(&mut args, "--learner-model")?,
            "--anchor-model" => anchor_model = next_arg(&mut args, "--anchor-model")?,
            "--opponent-pool" => {
                opponent_pool = Some(PathBuf::from(next_arg(&mut args, "--opponent-pool")?))
            }
            "--output-dir" => output_dir = PathBuf::from(next_arg(&mut args, "--output-dir")?),
            "--hands" => hands = next_arg(&mut args, "--hands")?.parse()?,
            "--seed" => seed = next_arg(&mut args, "--seed")?.parse()?,
            "--min-fan" => min_fan = next_arg(&mut args, "--min-fan")?.parse()?,
            "--threads" => threads = next_arg(&mut args, "--threads")?.parse()?,
            "--temperature" => temperature = next_arg(&mut args, "--temperature")?.parse()?,
            "--self-play-ratio" => {
                self_play_ratio = next_arg(&mut args, "--self-play-ratio")?.parse()?
            }
            "--anchor-ratio" => anchor_ratio = next_arg(&mut args, "--anchor-ratio")?.parse()?,
            other => bail!("unknown argument: {other}"),
        }
    }

    Ok(RolloutArgs {
        learner_model,
        anchor_model,
        opponent_pool,
        output_dir,
        hands,
        seed,
        min_fan,
        threads,
        temperature,
        self_play_ratio,
        anchor_ratio,
    })
}

fn next_arg(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .with_context(|| format!("{flag} requires a value"))
}
