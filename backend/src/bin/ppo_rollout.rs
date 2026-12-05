use std::collections::HashMap;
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

use backend::bot::FeatureVersion;
use backend::bot::batch_infer;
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
const TILE_DISCRETE_PLANE_COUNT_V4: usize = 30;
const TILE_TACTICAL_PLANE_COUNT_V4: usize = 4;
const TILE_PLANE_COUNT_V4: usize = 34;
const SCALAR_FEATURE_COUNT_V3: usize = 18;
const SCALAR_FEATURE_COUNT_V4: usize = 26;
const ORACLE_TILE_PLANE_COUNT: usize = 8;
const ORACLE_SCALAR_COUNT: usize = 12;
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
    pool_gpu_ids: Vec<u32>,
    pool_gpu_weights: Vec<f32>,
    infer_socket: Option<PathBuf>,
    infer_batch: usize,
    feature_version: FeatureVersion,
    output_dir: PathBuf,
    hands: usize,
    seed: u64,
    min_fan: i64,
    threads: usize,
    temperature: f32,
    opp_temperature: f32,
    self_play_ratio: f32,
    anchor_ratio: f32,
    duplicate_1v3: bool,
}

#[derive(Clone, Debug)]
enum RolloutTask {
    SelfPlay {
        deal_idx: usize,
        hand_seed: u64,
        dealer_seat: usize,
        round_wind: &'static str,
    },
    Single1v3 {
        deal_idx: usize,
        hand_seed: u64,
        dealer_seat: usize,
        round_wind: &'static str,
        learner_seat: usize,
        opponent_models: [String; 4],
        match_mode: u8,
    },
    Duplicate1v3 {
        deal_idx: usize,
        hand_seed: u64,
        dealer_seat: usize,
        round_wind: &'static str,
        opponent_model: String,
        match_mode: u8,
    },
}

#[derive(Default)]
struct RolloutBuffer {
    tile_planes: Vec<u8>,
    tactical_planes: Vec<u16>,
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
    opp_fan_threat: Vec<f32>,
    oracle_tile_planes: Vec<u8>,
    oracle_scalars: Vec<f32>,
    seat_baseline: Vec<f32>,
    match_mode: Vec<u8>,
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
    dup_sft_deals: u64,
    dup_sft_total_delta: i64,
    dup_pool_deals: u64,
    dup_pool_total_delta: i64,
    pool_model_stats: HashMap<String, (u64, i64)>,
}

impl RolloutBuffer {
    fn num_steps(&self) -> usize {
        self.head_type.len()
    }

    fn merge(&mut self, mut other: Self) {
        self.tile_planes.append(&mut other.tile_planes);
        self.tactical_planes.append(&mut other.tactical_planes);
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
        self.opp_fan_threat.append(&mut other.opp_fan_threat);
        self.oracle_tile_planes.append(&mut other.oracle_tile_planes);
        self.oracle_scalars.append(&mut other.oracle_scalars);
        self.seat_baseline.append(&mut other.seat_baseline);
        self.match_mode.append(&mut other.match_mode);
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
        self.dup_sft_deals += other.dup_sft_deals;
        self.dup_sft_total_delta += other.dup_sft_total_delta;
        self.dup_pool_deals += other.dup_pool_deals;
        self.dup_pool_total_delta += other.dup_pool_total_delta;
        for (model, (deals, delta)) in other.pool_model_stats {
            let entry = self.pool_model_stats.entry(model).or_insert((0, 0));
            entry.0 += deals;
            entry.1 += delta;
        }
    }
}

struct PendingStep {
    trace: PpoTraceStep,
    opp_tenpai: [u8; 3],
    opp_risk: [u8; 3 * TILE_KIND_COUNT],
    opp_risk_mask: [u8; 3],
    oracle_tile_planes: [u8; ORACLE_TILE_PLANE_COUNT * TILE_KIND_COUNT],
    oracle_scalars: [f32; ORACLE_SCALAR_COUNT],
}

struct SimulatedSeatEpisode {
    seat: usize,
    steps: Vec<PendingStep>,
    delta: i64,
    won: bool,
    self_draw: bool,
    dealt_in: bool,
    is_draw: bool,
    fan: i64,
    has_open_meld: bool,
}

struct SimulatedHandOutcome {
    all_deltas: [i64; 4],
    learner_episodes: Vec<SimulatedSeatEpisode>,
}

#[derive(Clone, PartialEq, Eq)]
struct SeatWaitCacheKey {
    counts: [u8; TILE_KIND_COUNT],
    melds_len: usize,
    flowers_len: usize,
    ready_hand: bool,
}

#[derive(Clone)]
struct SeatWaitCacheEntry {
    key: SeatWaitCacheKey,
    wait_mask: [u8; TILE_KIND_COUNT],
    max_fan: i64,
    is_tenpai: bool,
}

#[derive(Serialize)]
struct RolloutManifest {
    num_steps: usize,
    num_episodes: u64,
    hands_requested: usize,
    aborted_hands: u64,
    feature_version: u8,
    tile_plane_count: usize,
    scalar_feature_count: usize,
    oracle_tile_plane_count: usize,
    oracle_scalar_count: usize,
    discard_seq_len: usize,
    discard_seq_cols: usize,
    head_counts: [u64; 3],
    mean_score_delta: f64,
    win_rate: f64,
    self_draw_rate: f64,
    discard_win_rate: f64,
    deal_in_rate: f64,
    draw_rate: f64,
    avg_win_fan: f64,
    open_meld_rate: f64,
    dup_sft_deals: u64,
    dup_sft_mean_delta: f64,
    dup_pool_deals: u64,
    dup_pool_mean_delta: f64,
    pool_model_mean_deltas: HashMap<String, (u64, f64)>,
    elapsed_secs: f64,
    steps_per_sec: f64,
    temperature: f32,
    opp_temperature: f32,
    duplicate_1v3: bool,
    gpu_infer_calls: usize,
    gpu_infer_batches: usize,
    seed: u64,
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let pool_models = if !args.pool_gpu_ids.is_empty() {
        args.pool_gpu_ids
            .iter()
            .map(|id| format!("{}{}", batch_infer::GPU_MODEL_PREFIX, id))
            .collect()
    } else {
        discover_pool_models(args.opponent_pool.as_deref())?
    };

    let tasks = build_rollout_tasks(&args, &pool_models);
    let threads = args.threads.max(1).min(tasks.len().max(1));

    if let Some(ref sock_path) = args.infer_socket {
        batch_infer::connect_unix_socket_with_version(
            sock_path,
            args.infer_batch,
            threads,
            args.feature_version,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    }

    let started = Instant::now();
    let next_task = Arc::new(AtomicUsize::new(0));
    let tasks_arc = Arc::new(tasks);
    let args_arc = Arc::new(args.clone());

    let mut handles = Vec::with_capacity(threads);
    for _worker_id in 0..threads {
        let next_task = Arc::clone(&next_task);
        let tasks = Arc::clone(&tasks_arc);
        let args = Arc::clone(&args_arc);
        let has_gpu_sock = args.infer_socket.is_some();
        handles.push(thread::spawn(move || {
            let mut local = RolloutBuffer::default();
            loop {
                let idx = next_task.fetch_add(1, Ordering::Relaxed);
                if idx >= tasks.len() {
                    break;
                }
                execute_rollout_task(&tasks[idx], &args, &mut local);
            }
            if has_gpu_sock {
                batch_infer::worker_finished();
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

    let (gpu_calls, gpu_batches) = if args.infer_socket.is_some() {
        batch_infer::shutdown_and_stats()
    } else {
        (0, 0)
    };

    let elapsed = started.elapsed().as_secs_f64().max(1e-6);
    write_rollout_shards(&args.output_dir, &total, &args, elapsed, gpu_calls, gpu_batches)?;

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
    let dup_sft_delta = if total.dup_sft_deals > 0 {
        total.dup_sft_total_delta as f64 / (total.dup_sft_deals * 4) as f64
    } else {
        0.0
    };
    let avg_gpu_batch = if gpu_batches > 0 {
        gpu_calls as f64 / gpu_batches as f64
    } else {
        0.0
    };
    println!(
        "ppo_rollout: hands={} episodes={} steps={} ({:.0} steps/s, {:.2}s, avg_batch={:.1}) | avg_score={:+.2} dup_sft={:+.2}({}d) win={:.2}% deal_in={:.2}% avg_fan={:.2} open={:.1}% heads={:?}",
        args.hands,
        total.episodes,
        total.num_steps(),
        total.num_steps() as f64 / elapsed,
        elapsed,
        avg_gpu_batch,
        avg_score,
        dup_sft_delta,
        total.dup_sft_deals,
        win_rate,
        deal_in_rate,
        avg_fan,
        open_rate,
        total.head_counts
    );
    Ok(())
}

fn sample_pool_index(pool_len: usize, weights: &[f32], rng: &mut StdRng) -> usize {
    if pool_len <= 1 {
        return 0;
    }
    if weights.len() == pool_len {
        let total: f32 = weights.iter().map(|&w| w.max(0.0)).sum();
        if total > 0.0 && total.is_finite() {
            let mut thresh = rng.random_range(0.0..total);
            for (idx, &w) in weights.iter().enumerate() {
                let w_pos = w.max(0.0);
                thresh -= w_pos;
                if thresh <= 0.0 {
                    return idx;
                }
            }
            return pool_len - 1;
        }
    }
    rng.random_range(0..pool_len)
}

fn build_rollout_tasks(args: &RolloutArgs, pool_models: &[String]) -> Vec<RolloutTask> {
    let mut tasks = Vec::new();
    let mut rng = StdRng::seed_from_u64(args.seed ^ 0x517C_C1B7_2722_0A95);

    if !args.duplicate_1v3 {
        for hand_idx in 0..args.hands {
            let hand_seed = args
                .seed
                .wrapping_add((hand_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let dealer_seat = hand_idx % 4;
            let round_wind = WINDS[(hand_idx / 4) % 4];
            let bucket = (hand_idx % 100) as f32 / 100.0;
            if bucket < args.self_play_ratio {
                tasks.push(RolloutTask::SelfPlay {
                    deal_idx: hand_idx,
                    hand_seed,
                    dealer_seat,
                    round_wind,
                });
            } else if bucket < args.self_play_ratio + args.anchor_ratio || pool_models.is_empty() {
                tasks.push(RolloutTask::Single1v3 {
                    deal_idx: hand_idx,
                    hand_seed,
                    dealer_seat,
                    round_wind,
                    learner_seat: hand_idx % 4,
                    opponent_models: std::array::from_fn(|_| args.anchor_model.clone()),
                    match_mode: 1,
                });
            } else {
                let learner_seat = hand_idx % 4;
                let opponent_models = std::array::from_fn(|_| {
                    let pick = sample_pool_index(pool_models.len(), &args.pool_gpu_weights, &mut rng);
                    pool_models[pick].clone()
                });
                tasks.push(RolloutTask::Single1v3 {
                    deal_idx: hand_idx,
                    hand_seed,
                    dealer_seat,
                    round_wind,
                    learner_seat,
                    opponent_models,
                    match_mode: 2,
                });
            }
        }
        return tasks;
    }

    // Duplicate 1v3 mode: allocate hands across 4-seat self-play (1 hand = 4 episodes)
    // and 4-seat duplicate 1v3 deals (4 rotations = 4 hands = 4 episodes, zero seat-luck bias).
    let sp_hands = ((args.hands as f32) * args.self_play_ratio).round() as usize;
    let rem_hands = args.hands.saturating_sub(sp_hands);
    let total_dup_deals = (rem_hands / 4).max(usize::from(rem_hands > 0));
    let non_sp_ratio = (1.0 - args.self_play_ratio).max(1e-4);
    let anchor_frac = (args.anchor_ratio / non_sp_ratio).clamp(0.0, 1.0);
    let anchor_deals = if pool_models.is_empty() {
        total_dup_deals
    } else {
        ((total_dup_deals as f32) * anchor_frac).round() as usize
    };
    let pool_deals = total_dup_deals.saturating_sub(anchor_deals);

    // Schedule longer 4-rotation Duplicate1v3 tasks first, shorter 1-hand SelfPlay tasks last
    // so worker threads finish evenly with minimal tail latency.
    let mut deal_idx = 0_usize;
    for _ in 0..anchor_deals {
        let hand_seed = args
            .seed
            .wrapping_add((deal_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        tasks.push(RolloutTask::Duplicate1v3 {
            deal_idx,
            hand_seed,
            dealer_seat: deal_idx % 4,
            round_wind: WINDS[(deal_idx / 4) % 4],
            opponent_model: args.anchor_model.clone(),
            match_mode: 1,
        });
        deal_idx += 1;
    }
    for _ in 0..pool_deals {
        let hand_seed = args
            .seed
            .wrapping_add((deal_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let pick = sample_pool_index(pool_models.len(), &args.pool_gpu_weights, &mut rng);
        tasks.push(RolloutTask::Duplicate1v3 {
            deal_idx,
            hand_seed,
            dealer_seat: deal_idx % 4,
            round_wind: WINDS[(deal_idx / 4) % 4],
            opponent_model: pool_models[pick].clone(),
            match_mode: 2,
        });
        deal_idx += 1;
    }
    for _ in 0..sp_hands {
        let hand_seed = args
            .seed
            .wrapping_add((deal_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        tasks.push(RolloutTask::SelfPlay {
            deal_idx,
            hand_seed,
            dealer_seat: deal_idx % 4,
            round_wind: WINDS[(deal_idx / 4) % 4],
        });
        deal_idx += 1;
    }
    tasks
}

fn execute_rollout_task(task: &RolloutTask, args: &RolloutArgs, out: &mut RolloutBuffer) {
    match task {
        RolloutTask::SelfPlay {
            deal_idx,
            hand_seed,
            dealer_seat,
            round_wind,
        } => {
            let learner_seats = [true; 4];
            let seat_models = std::array::from_fn(|_| args.learner_model.clone());
            let action_seed = hand_seed ^ 0xA5A5_5A5A_1234_5678 ^ (*deal_idx as u64);
            match simulate_single_hand(
                *hand_seed,
                action_seed,
                *dealer_seat,
                round_wind,
                learner_seats,
                &seat_models,
                args,
            ) {
                Some(outcome) => {
                    for ep in outcome.learner_episodes {
                        commit_episode(ep, 0.0, 0, args.min_fan, out);
                    }
                }
                None => out.aborted_hands += 1,
            }
        }
        RolloutTask::Single1v3 {
            deal_idx,
            hand_seed,
            dealer_seat,
            round_wind,
            learner_seat,
            opponent_models,
            match_mode,
        } => {
            let mut learner_seats = [false; 4];
            learner_seats[*learner_seat] = true;
            let mut seat_models = opponent_models.clone();
            seat_models[*learner_seat] = args.learner_model.clone();
            let action_seed = hand_seed ^ 0xA5A5_5A5A_1234_5678 ^ (*deal_idx as u64);
            match simulate_single_hand(
                *hand_seed,
                action_seed,
                *dealer_seat,
                round_wind,
                learner_seats,
                &seat_models,
                args,
            ) {
                Some(outcome) => {
                    for ep in outcome.learner_episodes {
                        commit_episode(ep, 0.0, *match_mode, args.min_fan, out);
                    }
                }
                None => out.aborted_hands += 1,
            }
        }
        RolloutTask::Duplicate1v3 {
            deal_idx,
            hand_seed,
            dealer_seat,
            round_wind,
            opponent_model,
            match_mode,
        } => {
            let mut rotation_outcomes: [Option<SimulatedHandOutcome>; 4] = [None, None, None, None];
            for rot in 0..4 {
                let mut learner_seats = [false; 4];
                learner_seats[rot] = true;
                let mut seat_models = std::array::from_fn(|_| opponent_model.clone());
                seat_models[rot] = args.learner_model.clone();
                // Independent action RNG per rotation so counterfactual seat baseline
                // from rotations r' != r is strictly independent of learner actions in r.
                let action_seed = hand_seed
                    ^ ((rot as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03))
                    ^ (*deal_idx as u64);
                rotation_outcomes[rot] = simulate_single_hand(
                    *hand_seed,
                    action_seed,
                    *dealer_seat,
                    round_wind,
                    learner_seats,
                    &seat_models,
                    args,
                );
            }

            if rotation_outcomes.iter().any(|o| o.is_none()) {
                for o in &rotation_outcomes {
                    if o.is_none() {
                        out.aborted_hands += 1;
                    }
                }
                return;
            }

            // Compute exact action-independent counterfactual seat baseline for each rotation:
            // baseline(rot) = mean_{r' != rot} opponent_delta(r', seat=rot) / 100.0
            let all_deltas: [[i64; 4]; 4] = std::array::from_fn(|r| {
                rotation_outcomes[r]
                    .as_ref()
                    .map(|o| o.all_deltas)
                    .unwrap_or([0; 4])
            });

            let mut deal_learner_delta_sum = 0_i64;
            for rot in 0..4 {
                let mut opp_sum = 0_i64;
                for other_rot in 0..4 {
                    if other_rot != rot {
                        opp_sum += all_deltas[other_rot][rot];
                    }
                }
                let seat_baseline = ((opp_sum as f32 / 3.0) / 100.0).clamp(-3.0, 3.0);
                if let Some(outcome) = rotation_outcomes[rot].take() {
                    for ep in outcome.learner_episodes {
                        deal_learner_delta_sum += ep.delta;
                        commit_episode(ep, seat_baseline, *match_mode, args.min_fan, out);
                    }
                }
            }
            if *match_mode == 1 {
                out.dup_sft_deals += 1;
                out.dup_sft_total_delta += deal_learner_delta_sum;
            } else if *match_mode == 2 {
                out.dup_pool_deals += 1;
                out.dup_pool_total_delta += deal_learner_delta_sum;
                let entry = out
                    .pool_model_stats
                    .entry(opponent_model.clone())
                    .or_insert((0, 0));
                entry.0 += 1;
                entry.1 += deal_learner_delta_sum;
            }
        }
    }
}

fn simulate_single_hand(
    hand_seed: u64,
    action_seed: u64,
    dealer_seat: usize,
    round_wind: &str,
    learner_seats: [bool; 4],
    seat_models: &[String; 4],
    args: &RolloutArgs,
) -> Option<SimulatedHandOutcome> {
    let mut rng = StdRng::seed_from_u64(action_seed);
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
        } else if args.opp_temperature > 0.0 {
            cfg.sample_actions = true;
            cfg.temperature = args.opp_temperature;
        } else {
            cfg.sample_actions = false;
            cfg.temperature = 1.0;
        }
        cfg
    });

    let mut room = build_bot_room(args.min_fan);
    if start_single_round_in_room_state(&mut room, dealer_seat, round_wind, hand_seed).is_err() {
        return None;
    }

    let mut wait_cache: [Option<SeatWaitCacheEntry>; 4] = [None, None, None, None];
    let mut pending_by_seat: [Vec<PendingStep>; 4] = std::array::from_fn(|_| Vec::new());
    let mut actions_taken = 0_usize;

    while room.phase == "playing" && actions_taken < MAX_ACTIONS_PER_HAND {
        let policy_resolver = |seat: usize| seat_policies[seat].clone();
        let next = next_bot_action_with_ppo_trace(&room, &policy_resolver, learner_seats, &mut rng);
        let Ok(Some((action, traces))) = next else {
            break;
        };

        if !traces.is_empty() {
            for trace in traces {
                let seat = trace.seat_index;
                let (opp_tenpai, opp_risk, opp_risk_mask, oracle_tile_planes, oracle_scalars) =
                    compute_oracle_and_opponent_targets_for_room(
                        &room,
                        &mut wait_cache,
                        seat,
                        args.min_fan,
                    );
                pending_by_seat[seat].push(PendingStep {
                    trace,
                    opp_tenpai,
                    opp_risk,
                    opp_risk_mask,
                    oracle_tile_planes,
                    oracle_scalars,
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

    let round = room.round_state.as_ref()?;
    let settlement = round.settlement.as_ref()?;
    let winning_seats = settlement.winning_seats();
    let is_draw = settlement.win_type == "draw";

    let mut all_deltas = [0_i64; 4];
    for seat in 0..4 {
        all_deltas[seat] = settlement
            .score_delta
            .total_delta_by_seat
            .get(&seat)
            .copied()
            .unwrap_or(0);
    }

    let mut learner_episodes = Vec::new();
    for seat in 0..4 {
        if !learner_seats[seat] {
            continue;
        }
        let steps = std::mem::take(&mut pending_by_seat[seat]);
        if steps.is_empty() {
            continue;
        }
        let delta = all_deltas[seat];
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

        learner_episodes.push(SimulatedSeatEpisode {
            seat,
            steps,
            delta,
            won,
            self_draw: won && settlement.win_type == "self_draw",
            dealt_in,
            is_draw,
            fan,
            has_open_meld,
        });
    }

    Some(SimulatedHandOutcome {
        all_deltas,
        learner_episodes,
    })
}

fn commit_episode(
    ep: SimulatedSeatEpisode,
    seat_baseline: f32,
    match_mode: u8,
    min_fan: i64,
    out: &mut RolloutBuffer,
) {
    let _seat = ep.seat;
    let max_fan_log = 89.0_f32.ln();

    out.episodes += 1;
    out.total_score_delta += ep.delta;
    if ep.has_open_meld {
        out.open_meld_episodes += 1;
    }
    if ep.is_draw {
        out.draws += 1;
    } else if ep.won {
        out.wins += 1;
        out.total_win_fan += ep.fan;
        if ep.self_draw {
            out.self_draw_wins += 1;
        } else {
            out.discard_wins += 1;
        }
    }
    if ep.dealt_in {
        out.deal_ins += 1;
    }

    let terminal_reward = (ep.delta as f32 / 100.0).clamp(-3.0, 3.0);
    let outcome_val = (ep.delta as f32 / 100.0).clamp(-2.5, 2.5);
    let outcome_fan = ((1.0 + ep.fan as f32).ln() / max_fan_log).clamp(0.0, 1.0);
    let outcome_qfan = if ep.won && ep.fan >= min_fan { 1.0 } else { 0.0 };

    let n = ep.steps.len();
    for (i, step) in ep.steps.into_iter().enumerate() {
        let is_last = i + 1 == n;
        let t = step.trace;
        let valid_step = match t.feature_version {
            FeatureVersion::V4 => {
                t.tile_planes_u8.len() == TILE_DISCRETE_PLANE_COUNT_V4 * TILE_KIND_COUNT
                    && t.tactical_planes_u16.len() == TILE_TACTICAL_PLANE_COUNT_V4 * TILE_KIND_COUNT
                    && t.scalar_features.len() == SCALAR_FEATURE_COUNT_V4
            }
            FeatureVersion::V3 => {
                t.tile_planes_u8.len() == TILE_PLANE_COUNT_V3 * TILE_KIND_COUNT
                    && t.scalar_features.len() == SCALAR_FEATURE_COUNT_V3
            }
            _ => false,
        };
        if !valid_step {
            continue;
        }
        out.tile_planes.extend_from_slice(&t.tile_planes_u8);
        if t.feature_version == FeatureVersion::V4 {
            out.tactical_planes.extend_from_slice(&t.tactical_planes_u16);
            out.opp_fan_threat
                .extend_from_slice(&step.oracle_scalars[6..9]);
        }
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
        out.oracle_tile_planes
            .extend_from_slice(&step.oracle_tile_planes);
        out.oracle_scalars.extend_from_slice(&step.oracle_scalars);
        out.seat_baseline.push(seat_baseline);
        out.match_mode.push(match_mode);
    }
}

fn evaluate_seat_waits_cached(
    room: &RoomState,
    wait_cache: &mut [Option<SeatWaitCacheEntry>; 4],
    target_seat: usize,
    discarder_seat: usize,
    min_fan: i64,
    visible_tiles_lazy: &mut Option<Vec<String>>,
) -> ([u8; TILE_KIND_COUNT], [u8; TILE_KIND_COUNT], i64, bool) {
    let mut counts = [0_u8; TILE_KIND_COUNT];
    let Some(round) = room.round_state.as_ref() else {
        return (counts, [0_u8; TILE_KIND_COUNT], 0, false);
    };
    let Some(player) = round.players.get(target_seat) else {
        return (counts, [0_u8; TILE_KIND_COUNT], 0, false);
    };
    for tile in &player.concealed_tiles {
        if tile.kind != "flower" {
            if let Some(idx) = tile_index_local(&tile.tile_key) {
                counts[idx] = counts[idx].saturating_add(1);
            }
        }
    }

    // Only 13-tile (or 1/4/7/10-tile) ready shapes can wait on a single winning tile.
    let key = SeatWaitCacheKey {
        counts,
        melds_len: player.melds.len(),
        flowers_len: player.flowers.len(),
        ready_hand: player.is_ready_hand,
    };
    if let Some(cached) = wait_cache[target_seat].as_ref() {
        if cached.key == key {
            return (counts, cached.wait_mask, cached.max_fan, cached.is_tenpai);
        }
    }

    let mut wait_mask = [0_u8; TILE_KIND_COUNT];
    let mut max_fan = 0_i64;
    let mut is_tenpai = false;

    let shape_waits = winning_tile_indices_from_counts(&counts, player.melds.len());
    if !shape_waits.is_empty() {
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
                    e.actor_seat == target_seat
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
        let seat_wind = WINDS[(target_seat + 4 - round.dealer_seat) % 4];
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
                winner_seat: Some(target_seat),
                discarder_seat: Some(discarder_seat),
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
            let eval = evaluate_fans_uncached(input, min_fan);
            if eval.minimum_qualifying_fan_total >= min_fan {
                wait_mask[tile_idx] = 1;
                max_fan = max_fan.max(eval.fan_total);
                is_tenpai = true;
            }
        }
    }

    wait_cache[target_seat] = Some(SeatWaitCacheEntry {
        key,
        wait_mask,
        max_fan,
        is_tenpai,
    });
    (counts, wait_mask, max_fan, is_tenpai)
}

fn compute_oracle_and_opponent_targets_for_room(
    room: &RoomState,
    wait_cache: &mut [Option<SeatWaitCacheEntry>; 4],
    seat_index: usize,
    min_fan: i64,
) -> (
    [u8; 3],
    [u8; 3 * TILE_KIND_COUNT],
    [u8; 3],
    [u8; ORACLE_TILE_PLANE_COUNT * TILE_KIND_COUNT],
    [f32; ORACLE_SCALAR_COUNT],
) {
    let mut opp_tenpai = [0_u8; 3];
    let mut opp_risk = [0_u8; 3 * TILE_KIND_COUNT];
    let mut opp_risk_mask = [0_u8; 3];
    let mut oracle_planes = [0_u8; ORACLE_TILE_PLANE_COUNT * TILE_KIND_COUNT];
    let mut oracle_scalars = [0.0_f32; ORACLE_SCALAR_COUNT];

    let Some(round) = room.round_state.as_ref() else {
        return (
            opp_tenpai,
            opp_risk,
            opp_risk_mask,
            oracle_planes,
            oracle_scalars,
        );
    };

    // Plane 3: exact remaining live wall counts (0..4)
    let mut live_wall = [0_u8; TILE_KIND_COUNT];
    if round.wall.head_index <= round.wall.tail_index && round.wall.tail_index < round.wall.tiles.len()
    {
        for tile in &round.wall.tiles[round.wall.head_index..=round.wall.tail_index] {
            if tile.kind != "flower" {
                if let Some(idx) = tile_index_local(&tile.tile_key) {
                    live_wall[idx] = live_wall[idx].saturating_add(1).min(4);
                }
            }
        }
    }
    oracle_planes[3 * TILE_KIND_COUNT..4 * TILE_KIND_COUNT].copy_from_slice(&live_wall);

    let max_fan_log = 89.0_f32.ln();
    let mut visible_tiles_lazy: Option<Vec<String>> = None;

    for offset in 1..=3 {
        let opp_seat = (seat_index + offset) % 4;
        let slot = offset - 1;
        let (counts, wait_mask, max_fan, is_tenpai) = evaluate_seat_waits_cached(
            room,
            wait_cache,
            opp_seat,
            seat_index,
            min_fan,
            &mut visible_tiles_lazy,
        );
        // Planes 0..3: opponents' exact concealed hands (0..4)
        oracle_planes[slot * TILE_KIND_COUNT..(slot + 1) * TILE_KIND_COUNT]
            .copy_from_slice(&counts);
        if is_tenpai {
            opp_tenpai[slot] = 1;
            opp_risk_mask[slot] = 1;
            opp_risk[slot * TILE_KIND_COUNT..(slot + 1) * TILE_KIND_COUNT]
                .copy_from_slice(&wait_mask);
            // Planes 4..7: opponents' exact 8-fan waits (0 or 4 so /4.0 -> 0.0 or 1.0)
            let dst = &mut oracle_planes[(4 + slot) * TILE_KIND_COUNT..(5 + slot) * TILE_KIND_COUNT];
            let mut live_wait_sum = 0_u32;
            for t in 0..TILE_KIND_COUNT {
                if wait_mask[t] != 0 {
                    dst[t] = 4;
                    live_wait_sum += live_wall[t] as u32;
                }
            }
            oracle_scalars[slot] = 1.0;
            oracle_scalars[3 + slot] = (live_wait_sum as f32 / 16.0).clamp(0.0, 1.0);
            oracle_scalars[6 + slot] =
                ((1.0 + max_fan.max(0) as f32).ln() / max_fan_log).clamp(0.0, 1.0);
        }
    }

    // Self 8-fan wait info (Plane 7 + scalars 9..12)
    let (_self_counts, self_waits, self_max_fan, self_tenpai) = evaluate_seat_waits_cached(
        room,
        wait_cache,
        seat_index,
        (seat_index + 3) % 4,
        min_fan,
        &mut visible_tiles_lazy,
    );
    if self_tenpai {
        let dst = &mut oracle_planes[7 * TILE_KIND_COUNT..8 * TILE_KIND_COUNT];
        let mut live_wait_sum = 0_u32;
        for t in 0..TILE_KIND_COUNT {
            if self_waits[t] != 0 {
                dst[t] = 4;
                live_wait_sum += live_wall[t] as u32;
            }
        }
        oracle_scalars[9] = 1.0;
        oracle_scalars[10] = (live_wait_sum as f32 / 16.0).clamp(0.0, 1.0);
        oracle_scalars[11] =
            ((1.0 + self_max_fan.max(0) as f32).ln() / max_fan_log).clamp(0.0, 1.0);
    }

    (
        opp_tenpai,
        opp_risk,
        opp_risk_mask,
        oracle_planes,
        oracle_scalars,
    )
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

fn write_u16_file(path: &Path, data: &[u16]) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    for &v in data {
        w.write_all(&v.to_le_bytes())?;
    }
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
    gpu_infer_calls: usize,
    gpu_infer_batches: usize,
) -> Result<()> {
    fs::create_dir_all(output_dir)?;
    let is_v4 = args.feature_version == FeatureVersion::V4;
    write_u8_file(&output_dir.join("tile_planes.bin"), &buf.tile_planes)?;
    if is_v4 {
        write_u16_file(&output_dir.join("tactical_planes.bin"), &buf.tactical_planes)?;
        write_f32_file(&output_dir.join("opp_fan_threat.bin"), &buf.opp_fan_threat)?;
    } else {
        let _ = fs::remove_file(output_dir.join("tactical_planes.bin"));
        let _ = fs::remove_file(output_dir.join("opp_fan_threat.bin"));
    }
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
    write_u8_file(
        &output_dir.join("oracle_tile_planes.bin"),
        &buf.oracle_tile_planes,
    )?;
    write_f32_file(&output_dir.join("oracle_scalars.bin"), &buf.oracle_scalars)?;
    write_f32_file(&output_dir.join("seat_baseline.bin"), &buf.seat_baseline)?;
    write_u8_file(&output_dir.join("match_mode.bin"), &buf.match_mode)?;

    let eps = buf.episodes.max(1) as f64;
    let pool_model_mean_deltas = buf
        .pool_model_stats
        .iter()
        .map(|(k, &(deals, delta_sum))| {
            let mean = if deals > 0 {
                delta_sum as f64 / (deals * 4) as f64
            } else {
                0.0
            };
            (k.clone(), (deals, mean))
        })
        .collect();
    let manifest = RolloutManifest {
        num_steps: buf.num_steps(),
        num_episodes: buf.episodes,
        hands_requested: args.hands,
        aborted_hands: buf.aborted_hands,
        feature_version: if is_v4 { 4 } else { 3 },
        tile_plane_count: if is_v4 {
            TILE_PLANE_COUNT_V4
        } else {
            TILE_PLANE_COUNT_V3
        },
        scalar_feature_count: if is_v4 {
            SCALAR_FEATURE_COUNT_V4
        } else {
            SCALAR_FEATURE_COUNT_V3
        },
        oracle_tile_plane_count: ORACLE_TILE_PLANE_COUNT,
        oracle_scalar_count: ORACLE_SCALAR_COUNT,
        discard_seq_len: if is_v4 { 128 } else { 32 },
        discard_seq_cols: if is_v4 { 4 } else { 3 },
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
        dup_sft_deals: buf.dup_sft_deals,
        dup_sft_mean_delta: if buf.dup_sft_deals > 0 {
            buf.dup_sft_total_delta as f64 / (buf.dup_sft_deals * 4) as f64
        } else {
            0.0
        },
        dup_pool_deals: buf.dup_pool_deals,
        dup_pool_mean_delta: if buf.dup_pool_deals > 0 {
            buf.dup_pool_total_delta as f64 / (buf.dup_pool_deals * 4) as f64
        } else {
            0.0
        },
        pool_model_mean_deltas,
        elapsed_secs: elapsed,
        steps_per_sec: buf.num_steps() as f64 / elapsed,
        temperature: args.temperature,
        opp_temperature: args.opp_temperature,
        duplicate_1v3: args.duplicate_1v3,
        gpu_infer_calls,
        gpu_infer_batches,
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
    let mut pool_gpu_ids: Vec<u32> = Vec::new();
    let mut pool_gpu_weights: Vec<f32> = Vec::new();
    let mut infer_socket: Option<PathBuf> = None;
    let mut infer_batch = 64_usize;
    let mut feature_version = FeatureVersion::V3;
    let mut output_dir = PathBuf::from("/tmp/ppo_rollout");
    let mut hands = 256_usize;
    let mut seed = 1_u64;
    let mut min_fan = 8_i64;
    let mut threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut temperature = 1.0_f32;
    let mut opp_temperature = 0.0_f32;
    let mut self_play_ratio = 0.50_f32;
    let mut anchor_ratio = 0.30_f32;
    let mut duplicate_1v3 = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--learner-model" => learner_model = next_arg(&mut args, "--learner-model")?,
            "--anchor-model" => anchor_model = next_arg(&mut args, "--anchor-model")?,
            "--opponent-pool" => {
                opponent_pool = Some(PathBuf::from(next_arg(&mut args, "--opponent-pool")?))
            }
            "--pool-gpu-ids" => {
                let raw = next_arg(&mut args, "--pool-gpu-ids")?;
                pool_gpu_ids = raw
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().parse::<u32>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
            }
            "--pool-gpu-weights" => {
                let raw = next_arg(&mut args, "--pool-gpu-weights")?;
                pool_gpu_weights = raw
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().parse::<f32>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
            }
            "--feature-version" => {
                let raw = next_arg(&mut args, "--feature-version")?;
                feature_version = match raw.trim() {
                    "3" | "v3" | "V3" => FeatureVersion::V3,
                    "4" | "v4" | "V4" => FeatureVersion::V4,
                    other => bail!("unsupported --feature-version: {other} (expected 3 or 4)"),
                };
            }
            "--infer-socket" => {
                infer_socket = Some(PathBuf::from(next_arg(&mut args, "--infer-socket")?))
            }
            "--infer-batch" => infer_batch = next_arg(&mut args, "--infer-batch")?.parse()?,
            "--output-dir" => output_dir = PathBuf::from(next_arg(&mut args, "--output-dir")?),
            "--hands" => hands = next_arg(&mut args, "--hands")?.parse()?,
            "--seed" => seed = next_arg(&mut args, "--seed")?.parse()?,
            "--min-fan" => min_fan = next_arg(&mut args, "--min-fan")?.parse()?,
            "--threads" => threads = next_arg(&mut args, "--threads")?.parse()?,
            "--temperature" => temperature = next_arg(&mut args, "--temperature")?.parse()?,
            "--opp-temperature" => {
                opp_temperature = next_arg(&mut args, "--opp-temperature")?.parse()?
            }
            "--self-play-ratio" => {
                self_play_ratio = next_arg(&mut args, "--self-play-ratio")?.parse()?
            }
            "--anchor-ratio" => anchor_ratio = next_arg(&mut args, "--anchor-ratio")?.parse()?,
            "--duplicate-1v3" => duplicate_1v3 = true,
            other => bail!("unknown argument: {other}"),
        }
    }

    Ok(RolloutArgs {
        learner_model,
        anchor_model,
        opponent_pool,
        pool_gpu_ids,
        pool_gpu_weights,
        infer_socket,
        infer_batch,
        feature_version,
        output_dir,
        hands,
        seed,
        min_fan,
        threads,
        temperature,
        opp_temperature,
        self_play_ratio,
        anchor_ratio,
        duplicate_1v3,
    })
}

fn next_arg(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .with_context(|| format!("{flag} requires a value"))
}
