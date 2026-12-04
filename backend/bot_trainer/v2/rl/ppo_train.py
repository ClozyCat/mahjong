from __future__ import annotations

import argparse
import copy
import json
import math
import os
import shutil
import subprocess
import sys
import time
import warnings
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import numpy as np

SFT_DIR = Path(__file__).resolve().parents[1] / "sft"
if str(SFT_DIR) not in sys.path:
    sys.path.insert(0, str(SFT_DIR))

try:
    import torch
    import torch.nn as nn
    import torch.nn.functional as F
except ModuleNotFoundError as exc:  # pragma: no cover
    raise SystemExit("PyTorch is required: pip install torch") from exc

from amp_config import amp_dtype_name, resolve_amp_config
from dataset import (
    DISCARD_EVENT_FEATURE_COUNT,
    DISCARD_SEQUENCE_LENGTH,
    SCALAR_FEATURE_COUNT,
    TILE_KIND_COUNT,
    TILE_PLANE_COUNT,
    decode_discard_sequence_batch,
)
from export_onnx import INPUT_NAMES, OUTPUT_NAMES, OnnxWrapper, write_export_manifest
from model import LightweightActor, ModelConfig, build_model


HEAD_DISCARD = 0
HEAD_CLAIM = 1
HEAD_SELF_KONG = 2
HEAD_DIMS = {HEAD_DISCARD: 34, HEAD_CLAIM: 7, HEAD_SELF_KONG: 3}


def compute_gae(
    rewards: np.ndarray,
    values: np.ndarray,
    dones: np.ndarray,
    gamma: float = 0.99,
    gae_lambda: float = 0.95,
) -> tuple[np.ndarray, np.ndarray]:
    """Compute per-episode Generalized Advantage Estimation (GAE)."""
    n = int(rewards.shape[0])
    advantages = np.zeros(n, dtype=np.float32)
    last_gae = 0.0
    for t in range(n - 1, -1, -1):
        if dones[t] > 0.5 or t == n - 1:
            next_non_terminal = 0.0
            next_value = 0.0
        else:
            next_non_terminal = 1.0
            next_value = float(values[t + 1])
        delta = float(rewards[t]) + gamma * next_value * next_non_terminal - float(values[t])
        last_gae = delta + gamma * gae_lambda * next_non_terminal * last_gae
        advantages[t] = last_gae
    returns = advantages + values.astype(np.float32)
    return advantages, returns


def load_rollout_shards(rollout_dir: Path) -> tuple[dict[str, np.ndarray], dict[str, Any]]:
    manifest = json.loads((rollout_dir / "manifest.json").read_text(encoding="utf-8"))
    n = int(manifest["num_steps"])
    if n <= 0:
        raise RuntimeError(f"Rollout produced 0 steps in {rollout_dir}")

    data = {
        "tile_planes_u8": np.fromfile(rollout_dir / "tile_planes.bin", dtype=np.uint8).reshape(
            n, TILE_PLANE_COUNT, TILE_KIND_COUNT
        ),
        "scalar_features": np.fromfile(rollout_dir / "scalar_features.bin", dtype="<f4").reshape(
            n, SCALAR_FEATURE_COUNT
        ),
        "discard_seq_compact": np.fromfile(rollout_dir / "discard_seq.bin", dtype=np.uint8).reshape(
            n, DISCARD_SEQUENCE_LENGTH, 3
        ),
        "legal_mask": np.fromfile(rollout_dir / "legal_mask.bin", dtype=np.uint8)
        .reshape(n, TILE_KIND_COUNT)
        .astype(np.bool_),
        "head_type": np.fromfile(rollout_dir / "head_type.bin", dtype=np.uint8).reshape(n),
        "action_idx": np.fromfile(rollout_dir / "action_idx.bin", dtype=np.uint8).reshape(n),
        "old_log_prob": np.fromfile(rollout_dir / "old_log_prob.bin", dtype="<f4").reshape(n),
        "value_pred": np.fromfile(rollout_dir / "value_pred.bin", dtype="<f4").reshape(n),
        "reward": np.fromfile(rollout_dir / "reward.bin", dtype="<f4").reshape(n),
        "done": np.fromfile(rollout_dir / "done.bin", dtype=np.uint8).reshape(n),
        "outcome_value": np.fromfile(rollout_dir / "outcome_value.bin", dtype="<f4").reshape(n),
        "outcome_fan": np.fromfile(rollout_dir / "outcome_fan.bin", dtype="<f4").reshape(n),
        "outcome_qfan": np.fromfile(rollout_dir / "outcome_qfan.bin", dtype="<f4").reshape(n),
        "opp_tenpai": np.fromfile(rollout_dir / "opp_tenpai.bin", dtype=np.uint8)
        .reshape(n, 3)
        .astype(np.float32),
        "opp_risk": np.fromfile(rollout_dir / "opp_risk.bin", dtype=np.uint8)
        .reshape(n, 3, TILE_KIND_COUNT)
        .astype(np.float32),
        "opp_risk_mask": np.fromfile(rollout_dir / "opp_risk_mask.bin", dtype=np.uint8)
        .reshape(n, 3)
        .astype(np.bool_),
    }
    return data, manifest


def set_ppo_train_mode(model: nn.Module) -> None:
    """Enable training mode while keeping Dropout deterministic so rollout/update log-probs align."""
    model.train()
    for module in model.modules():
        if isinstance(module, nn.Dropout):
            module.eval()


def eval_multi_head_policy(
    outputs: dict[str, torch.Tensor],
    head_type: torch.Tensor,
    legal_mask: torch.Tensor,
    action_idx: torch.Tensor,
    temperature: float = 1.0,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
    """Compute exact masked log-prob, entropy, and padded log-probs across discard/claim/self_kong heads."""
    bsz = head_type.shape[0]
    device = head_type.device
    logits_padded = torch.full((bsz, TILE_KIND_COUNT), -1e9, dtype=torch.float32, device=device)

    is_discard = head_type == HEAD_DISCARD
    if torch.any(is_discard):
        logits_padded[is_discard] = outputs["discard_logits"][is_discard].float()

    is_claim = head_type == HEAD_CLAIM
    if torch.any(is_claim):
        logits_padded[is_claim, :7] = outputs["claim_logits"][is_claim].float()

    is_kong = head_type == HEAD_SELF_KONG
    if torch.any(is_kong):
        logits_padded[is_kong, :3] = outputs["self_kong_logits"][is_kong].float()

    safe_logits = torch.nan_to_num(logits_padded, nan=0.0, posinf=50.0, neginf=-50.0)
    masked_logits = safe_logits.masked_fill(~legal_mask, -1e9)
    scaled_logits = masked_logits / max(temperature, 1e-4)
    log_probs = F.log_softmax(scaled_logits, dim=-1)
    probs = torch.exp(log_probs) * legal_mask.float()

    chosen_log_prob = log_probs.gather(1, action_idx.long().unsqueeze(1)).squeeze(1)
    safe_log_p = torch.where(legal_mask, log_probs, torch.zeros_like(log_probs))
    entropy = -(probs * safe_log_p).sum(dim=-1)
    return chosen_log_prob, entropy, log_probs


def compute_masked_kl(
    policy_log_probs: torch.Tensor,
    ref_log_probs: torch.Tensor,
    legal_mask: torch.Tensor,
) -> torch.Tensor:
    """Exact KL(pi_theta || pi_ref) over legal actions only."""
    probs = torch.exp(policy_log_probs) * legal_mask.float()
    diff = torch.where(
        legal_mask,
        policy_log_probs - ref_log_probs,
        torch.zeros_like(policy_log_probs),
    )
    return (probs * diff).sum(dim=-1).clamp_min(0.0)


def compute_ppo_minibatch_losses(
    policy_outputs: dict[str, torch.Tensor],
    ref_outputs: dict[str, torch.Tensor],
    batch: dict[str, torch.Tensor],
    *,
    clip_eps: float,
    value_clip_eps: float,
    vf_coef: float,
    kl_coef: float,
    ent_coef: float,
    aux_coef: float,
    temperature: float,
    critic_only: bool,
) -> dict[str, torch.Tensor]:
    head_type = batch["head_type"]
    legal_mask = batch["legal_mask"]
    action_idx = batch["action_idx"]
    old_log_prob = batch["old_log_prob"]
    old_values = batch["value_pred"]
    advantages = batch["advantages"]
    returns = batch["returns"]

    new_log_prob, entropy, policy_log_probs = eval_multi_head_policy(
        policy_outputs, head_type, legal_mask, action_idx, temperature=temperature
    )
    with torch.no_grad():
        _, _, ref_log_probs = eval_multi_head_policy(
            ref_outputs, head_type, legal_mask, action_idx, temperature=temperature
        )

    values = policy_outputs["value_for_risk"].float().squeeze(-1)
    value_pred_clipped = old_values + (values - old_values).clamp(-value_clip_eps, value_clip_eps)
    vf_loss_unclipped = F.huber_loss(values, returns, delta=1.0, reduction="none")
    vf_loss_clipped = F.huber_loss(value_pred_clipped, returns, delta=1.0, reduction="none")
    value_loss = torch.max(vf_loss_unclipped, vf_loss_clipped).mean()

    log_ratio = (new_log_prob - old_log_prob).clamp(-10.0, 10.0)
    ratio = torch.exp(log_ratio)
    approx_kl = ((ratio - 1.0) - log_ratio).mean()
    clip_frac = ((ratio - 1.0).abs() > clip_eps).float().mean()
    kl_to_sft = compute_masked_kl(policy_log_probs, ref_log_probs, legal_mask).mean()
    entropy_mean = entropy.mean()

    if critic_only:
        policy_loss = torch.zeros_like(value_loss)
        aux_loss = torch.zeros_like(value_loss)
        total_loss = vf_coef * value_loss
    else:
        surr1 = ratio * advantages
        surr2 = ratio.clamp(1.0 - clip_eps, 1.0 + clip_eps) * advantages
        policy_loss = -torch.min(surr1, surr2).mean()

        # 温和的 on-policy 辅助监督 + hu 头锚定，防止 SFT 番型/风险/和牌头在自博弈中漂移
        fan_loss = F.huber_loss(
            policy_outputs["fan_value"].float().squeeze(-1),
            batch["outcome_fan"],
            delta=1.0,
        )
        qfan_loss = F.mse_loss(
            policy_outputs["qualifying_fan_value"].float().squeeze(-1),
            batch["outcome_qfan"],
        )
        tenpai_loss = F.binary_cross_entropy_with_logits(
            policy_outputs["opponent_tenpai_logits"].float(),
            batch["opp_tenpai"],
        )
        risk_mask_expanded = batch["opp_risk_mask"].unsqueeze(-1).expand_as(batch["opp_risk"])
        if torch.any(risk_mask_expanded):
            risk_bce = F.binary_cross_entropy_with_logits(
                policy_outputs["opponent_risk_logits"].float(),
                batch["opp_risk"],
                reduction="none",
            )
            risk_loss = risk_bce[risk_mask_expanded].mean()
        else:
            risk_loss = torch.zeros_like(value_loss)

        hu_log_p = F.log_softmax(policy_outputs["hu_logits"].float(), dim=-1)
        with torch.no_grad():
            ref_hu_log_p = F.log_softmax(ref_outputs["hu_logits"].float(), dim=-1)
        hu_kl = (torch.exp(hu_log_p) * (hu_log_p - ref_hu_log_p)).sum(dim=-1).clamp_min(0.0).mean()

        aux_loss = 0.25 * fan_loss + 0.35 * qfan_loss + 0.5 * (tenpai_loss + risk_loss) + 0.5 * hu_kl
        total_loss = (
            policy_loss
            + vf_coef * value_loss
            + kl_coef * kl_to_sft
            - ent_coef * entropy_mean
            + aux_coef * aux_loss
        )

    return {
        "loss": total_loss,
        "policy_loss": policy_loss,
        "value_loss": value_loss,
        "kl_to_sft": kl_to_sft,
        "approx_kl": approx_kl,
        "clip_frac": clip_frac,
        "entropy": entropy_mean,
        "aux_loss": aux_loss,
        "logp_diff_mean": (new_log_prob - old_log_prob).abs().mean(),
        "logp_diff_max": (new_log_prob - old_log_prob).abs().max(),
    }


def export_onnx_checkpoint(
    model: LightweightActor,
    model_config: ModelConfig,
    output_path: Path,
    checkpoint_label: Path,
    *,
    opset: int = 18,
    prefer_single_file: bool = True,
) -> None:
    """Export LightweightActor to ONNX + manifest.json cleanly on CPU."""
    output_path.parent.mkdir(parents=True, exist_ok=True)
    # 清理可能残留的旧 .data，避免外部权重文件失配
    data_file = output_path.with_suffix(output_path.suffix + ".data")
    if data_file.exists():
        data_file.unlink()

    cpu_model = copy.deepcopy(model).cpu().eval()
    wrapper = OnnxWrapper(cpu_model).eval()
    dummy_inputs = (
        torch.zeros((1, model_config.tile_plane_count, TILE_KIND_COUNT), dtype=torch.float32),
        torch.zeros((1, model_config.scalar_feature_count), dtype=torch.float32),
        torch.zeros(
            (1, model_config.discard_sequence_length, model_config.discard_event_feature_count),
            dtype=torch.float32,
        ),
    )

    tmp_out = output_path.with_suffix(".tmp.onnx")
    tmp_data = tmp_out.with_suffix(tmp_out.suffix + ".data")
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        exported = False
        if prefer_single_file:
            try:
                torch.onnx.export(
                    wrapper,
                    dummy_inputs,
                    tmp_out,
                    input_names=INPUT_NAMES,
                    output_names=OUTPUT_NAMES,
                    opset_version=opset,
                    dynamo=False,
                )
                exported = True
            except Exception:
                exported = False
        if not exported:
            torch.onnx.export(
                wrapper,
                dummy_inputs,
                output_path,
                input_names=INPUT_NAMES,
                output_names=OUTPUT_NAMES,
                opset_version=opset,
                dynamo=True,
            )
        else:
            if tmp_data.exists():
                # 若仍生成了外部 data，则改用正式路径重导，保证 protobuf 内文件名一致
                tmp_out.unlink(missing_ok=True)
                tmp_data.unlink(missing_ok=True)
                torch.onnx.export(
                    wrapper,
                    dummy_inputs,
                    output_path,
                    input_names=INPUT_NAMES,
                    output_names=OUTPUT_NAMES,
                    opset_version=opset,
                    dynamo=True,
                )
            else:
                tmp_out.replace(output_path)

    write_export_manifest(output_path, checkpoint_label, model_config)


def save_ppo_checkpoint(
    path: Path,
    model: LightweightActor,
    model_config: ModelConfig,
    metadata: dict[str, Any],
    optimizer: torch.optim.Optimizer,
    iteration: int,
    best_arena_delta: float,
    metrics: dict[str, Any],
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.with_suffix(path.suffix + ".tmp")
    payload = {
        "model_state": model.state_dict(),
        "optimizer_state": optimizer.state_dict(),
        "model_config": model_config.to_dict(),
        "metadata": metadata,
        "iteration": iteration,
        "best_arena_delta": best_arena_delta,
        "metrics": metrics,
        "training_source": "ppo_v3",
        "created_at_utc": datetime.now(UTC).isoformat(),
    }
    torch.save(payload, tmp_path)
    tmp_path.replace(path)


def load_init_checkpoint(path: Path, device: torch.device) -> tuple[LightweightActor, ModelConfig, dict[str, Any]]:
    ckpt = torch.load(path, map_location=device, weights_only=False)
    model_config = ModelConfig.from_dict(ckpt.get("model_config", {}))
    model = build_model(model_config).to(device)
    model.load_state_dict(ckpt["model_state"], strict=True)
    metadata = ckpt.get("metadata", {})
    return model, model_config, metadata


def build_optimizer(
    model: LightweightActor,
    policy_lr: float,
    value_lr: float,
    weight_decay: float,
) -> torch.optim.AdamW:
    value_params = []
    policy_params = []
    for name, param in model.named_parameters():
        if not param.requires_grad:
            continue
        if name.startswith("value_head."):
            value_params.append(param)
        else:
            policy_params.append(param)
    return torch.optim.AdamW(
        [
            {"params": policy_params, "lr": policy_lr, "name": "policy"},
            {"params": value_params, "lr": value_lr, "name": "value"},
        ],
        weight_decay=weight_decay,
    )


def update_learning_rates(
    optimizer: torch.optim.Optimizer,
    iteration: int,
    total_iterations: int,
    critic_warmup_iters: int,
    policy_lr: float,
    policy_lr_min: float,
    value_lr: float,
) -> tuple[float, float]:
    if iteration <= critic_warmup_iters:
        cur_policy_lr = 0.0
        cur_value_lr = value_lr
    else:
        progress = (iteration - critic_warmup_iters - 1) / max(1, total_iterations - critic_warmup_iters)
        progress = min(max(progress, 0.0), 1.0)
        cosine = 0.5 * (1.0 + math.cos(math.pi * progress))
        cur_policy_lr = policy_lr_min + (policy_lr - policy_lr_min) * cosine
        cur_value_lr = max(policy_lr_min * 2.0, value_lr * (0.25 + 0.75 * cosine))

    for group in optimizer.param_groups:
        if group.get("name") == "value":
            group["lr"] = cur_value_lr
        else:
            group["lr"] = cur_policy_lr
    return cur_policy_lr, cur_value_lr


def run_rust_rollout(
    rollout_bin: Path,
    learner_onnx: Path,
    anchor_onnx: Path,
    pool_dir: Path,
    rollout_dir: Path,
    *,
    hands: int,
    seed: int,
    min_fan: int,
    threads: int,
    temperature: float,
    self_play_ratio: float,
    anchor_ratio: float,
) -> None:
    if rollout_dir.exists():
        shutil.rmtree(rollout_dir)
    cmd = [
        str(rollout_bin),
        "--learner-model",
        str(learner_onnx),
        "--anchor-model",
        str(anchor_onnx),
        "--opponent-pool",
        str(pool_dir),
        "--output-dir",
        str(rollout_dir),
        "--hands",
        str(hands),
        "--seed",
        str(seed),
        "--min-fan",
        str(min_fan),
        "--threads",
        str(threads),
        "--temperature",
        f"{temperature:.4f}",
        "--self-play-ratio",
        f"{self_play_ratio:.4f}",
        "--anchor-ratio",
        f"{anchor_ratio:.4f}",
    ]
    subprocess.run(cmd, check=True)


def run_arena_eval(
    arena_bin: Path,
    candidate_onnx: Path,
    anchor_onnx: Path,
    json_out: Path,
    *,
    deals: int,
    seed: int,
    min_fan: int,
    threads: int,
) -> dict[str, Any]:
    cmd = [
        str(arena_bin),
        "--candidate",
        "fixed",
        "--candidate-model",
        str(candidate_onnx),
        "--baseline",
        "fixed",
        "--baseline-model",
        str(anchor_onnx),
        "--deals",
        str(deals),
        "--seed",
        str(seed),
        "--min-fan",
        str(min_fan),
        "--threads",
        str(threads),
        "--diagnostics",
        "--json-out",
        str(json_out),
    ]
    subprocess.run(cmd, check=True)
    return json.loads(json_out.read_text(encoding="utf-8"))


def prune_opponent_pool(pool_dir: Path, max_snapshots: int) -> None:
    snaps = sorted(pool_dir.glob("snap_iter_*.onnx"))
    if len(snaps) <= max_snapshots:
        return
    for stale in snaps[: len(snaps) - max_snapshots]:
        stale.unlink(missing_ok=True)
        stale.with_suffix(".onnx.data").unlink(missing_ok=True)
        stale.with_suffix(".onnx.manifest.json").unlink(missing_ok=True)


def run_ppo_epoch_updates(
    model: LightweightActor,
    ref_model: LightweightActor,
    optimizer: torch.optim.Optimizer,
    rollout: dict[str, np.ndarray],
    device: torch.device,
    *,
    amp_enabled: bool,
    amp_dtype: torch.dtype | None,
    gamma: float,
    gae_lambda: float,
    ppo_epochs: int,
    minibatch_size: int,
    clip_eps: float,
    value_clip_eps: float,
    vf_coef: float,
    kl_coef: float,
    ent_coef: float,
    aux_coef: float,
    temperature: float,
    target_kl: float,
    max_grad_norm: float,
    critic_only: bool,
    rng: np.random.Generator,
) -> dict[str, float]:
    advantages_np, returns_np = compute_gae(
        rollout["reward"],
        rollout["value_pred"],
        rollout["done"],
        gamma=gamma,
        gae_lambda=gae_lambda,
    )
    adv_mean = float(advantages_np.mean())
    adv_std = float(advantages_np.std())
    advantages_norm = (advantages_np - adv_mean) / (adv_std + 1e-8)

    n = int(rollout["head_type"].shape[0])
    set_ppo_train_mode(model)
    ref_model.eval()

    sums: dict[str, float] = {
        "loss": 0.0,
        "policy_loss": 0.0,
        "value_loss": 0.0,
        "kl_to_sft": 0.0,
        "approx_kl": 0.0,
        "clip_frac": 0.0,
        "entropy": 0.0,
        "aux_loss": 0.0,
    }
    first_batch_logp_diff_mean = 0.0
    first_batch_logp_diff_max = 0.0
    batches_run = 0
    epochs_run = 0

    for epoch_idx in range(ppo_epochs):
        perm = rng.permutation(n)
        epoch_approx_kl = 0.0
        epoch_batches = 0
        for start in range(0, n, minibatch_size):
            idx = perm[start : start + minibatch_size]
            if idx.shape[0] < 16:
                continue

            tile_planes = (
                torch.from_numpy(rollout["tile_planes_u8"][idx])
                .to(device=device, dtype=torch.float32, non_blocking=True)
                .mul_(0.25)
            )
            scalar_features = torch.from_numpy(rollout["scalar_features"][idx]).to(
                device=device, dtype=torch.float32, non_blocking=True
            )
            discard_sequence = decode_discard_sequence_batch(
                rollout["discard_seq_compact"][idx]
            ).to(device=device, non_blocking=True)

            batch = {
                "legal_mask": torch.from_numpy(rollout["legal_mask"][idx]).to(
                    device=device, non_blocking=True
                ),
                "head_type": torch.from_numpy(rollout["head_type"][idx]).to(
                    device=device, dtype=torch.long, non_blocking=True
                ),
                "action_idx": torch.from_numpy(rollout["action_idx"][idx]).to(
                    device=device, dtype=torch.long, non_blocking=True
                ),
                "old_log_prob": torch.from_numpy(rollout["old_log_prob"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "value_pred": torch.from_numpy(rollout["value_pred"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "advantages": torch.from_numpy(advantages_norm[idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "returns": torch.from_numpy(returns_np[idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "outcome_fan": torch.from_numpy(rollout["outcome_fan"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "outcome_qfan": torch.from_numpy(rollout["outcome_qfan"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "opp_tenpai": torch.from_numpy(rollout["opp_tenpai"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "opp_risk": torch.from_numpy(rollout["opp_risk"][idx]).to(
                    device=device, dtype=torch.float32, non_blocking=True
                ),
                "opp_risk_mask": torch.from_numpy(rollout["opp_risk_mask"][idx]).to(
                    device=device, non_blocking=True
                ),
            }

            optimizer.zero_grad(set_to_none=True)
            with torch.autocast(
                device_type=device.type,
                dtype=amp_dtype,
                enabled=amp_enabled and amp_dtype is not None,
            ):
                policy_outputs = model(tile_planes, scalar_features, discard_sequence)
                with torch.no_grad():
                    ref_outputs = ref_model(tile_planes, scalar_features, discard_sequence)

            losses = compute_ppo_minibatch_losses(
                policy_outputs,
                ref_outputs,
                batch,
                clip_eps=clip_eps,
                value_clip_eps=value_clip_eps,
                vf_coef=vf_coef,
                kl_coef=kl_coef,
                ent_coef=ent_coef,
                aux_coef=aux_coef,
                temperature=temperature,
                critic_only=critic_only,
            )

            if batches_run == 0:
                first_batch_logp_diff_mean = float(losses["logp_diff_mean"].item())
                first_batch_logp_diff_max = float(losses["logp_diff_max"].item())

            loss = losses["loss"]
            if not torch.isfinite(loss):
                continue
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), max_grad_norm)
            optimizer.step()

            for key in sums:
                sums[key] += float(losses[key].item())
            epoch_approx_kl += float(losses["approx_kl"].item())
            epoch_batches += 1
            batches_run += 1

        epochs_run += 1
        if not critic_only and epoch_batches > 0 and target_kl > 0.0:
            mean_epoch_kl = epoch_approx_kl / epoch_batches
            if mean_epoch_kl > 1.5 * target_kl:
                break

    denom = max(1, batches_run)
    result = {k: v / denom for k, v in sums.items()}
    result["epochs_run"] = float(epochs_run)
    result["first_logp_diff_mean"] = first_batch_logp_diff_mean
    result["first_logp_diff_max"] = first_batch_logp_diff_max
    result["returns_mean"] = float(returns_np.mean())
    result["returns_std"] = float(returns_np.std())
    result["adv_std"] = adv_std
    return result


def resolve_device(requested: str) -> torch.device:
    if requested == "auto":
        return torch.device("cuda" if torch.cuda.is_available() else "cpu")
    return torch.device(requested)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Guobiao 8-fan Mahjong PPO Self-Play Trainer (v3)")
    parser.add_argument("--init-checkpoint", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--rollout-bin", type=Path, required=True)
    parser.add_argument("--arena-bin", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, default=Path("/tmp/mahjong_ppo_work"))
    parser.add_argument("--iterations", type=int, default=150)
    parser.add_argument("--hands-per-iter", type=int, default=512)
    parser.add_argument("--threads", type=int, default=max(1, (os.cpu_count() or 4)))
    parser.add_argument("--min-fan", type=int, default=8)
    parser.add_argument("--temperature", type=float, default=1.0)
    parser.add_argument("--self-play-ratio", type=float, default=0.50)
    parser.add_argument("--anchor-ratio", type=float, default=0.30)
    parser.add_argument("--critic-warmup-iters", type=int, default=3)
    parser.add_argument("--ppo-epochs", type=int, default=4)
    parser.add_argument("--minibatch-size", type=int, default=1024)
    parser.add_argument("--lr", type=float, default=3e-5)
    parser.add_argument("--lr-min", type=float, default=5e-6)
    parser.add_argument("--value-lr", type=float, default=1.5e-4)
    parser.add_argument("--weight-decay", type=float, default=1e-4)
    parser.add_argument("--gamma", type=float, default=0.99)
    parser.add_argument("--gae-lambda", type=float, default=0.95)
    parser.add_argument("--clip-eps", type=float, default=0.15)
    parser.add_argument("--value-clip-eps", type=float, default=0.20)
    parser.add_argument("--vf-coef", type=float, default=0.50)
    parser.add_argument("--kl-coef", type=float, default=0.04)
    parser.add_argument("--kl-coef-min", type=float, default=0.015)
    parser.add_argument("--ent-coef", type=float, default=0.005)
    parser.add_argument("--aux-coef", type=float, default=0.10)
    parser.add_argument("--target-kl", type=float, default=0.03)
    parser.add_argument("--max-grad-norm", type=float, default=0.5)
    parser.add_argument("--eval-interval", type=int, default=10)
    parser.add_argument("--eval-deals", type=int, default=200)
    parser.add_argument("--pool-interval", type=int, default=5)
    parser.add_argument("--pool-size", type=int, default=12)
    parser.add_argument("--device", default="auto")
    parser.add_argument("--no-amp", action="store_true")
    parser.add_argument("--seed", type=int, default=42)
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    torch.manual_seed(args.seed)
    np_rng = np.random.default_rng(args.seed)

    device = resolve_device(args.device)
    if device.type == "cuda":
        torch.backends.cuda.matmul.allow_tf32 = True
        torch.backends.cudnn.allow_tf32 = True
        torch.set_float32_matmul_precision("high")
    amp_cfg = resolve_amp_config(device, requested_amp=not args.no_amp)

    args.output_dir.mkdir(parents=True, exist_ok=True)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    pool_dir = args.output_dir / "pool"
    eval_dir = args.output_dir / "eval"
    pool_dir.mkdir(parents=True, exist_ok=True)
    eval_dir.mkdir(parents=True, exist_ok=True)

    print(
        f"PPO v3 Init | device={device} amp={amp_dtype_name(amp_cfg)} "
        f"threads={args.threads} hands/iter={args.hands_per_iter} iters={args.iterations}"
    )

    ref_model, model_config, metadata = load_init_checkpoint(args.init_checkpoint, device)
    ref_model.eval()
    for p in ref_model.parameters():
        p.requires_grad_(False)

    anchor_onnx = args.work_dir / "sft_v3_anchor.onnx"
    export_onnx_checkpoint(ref_model, model_config, anchor_onnx, args.init_checkpoint)

    latest_ckpt = args.output_dir / "latest_ppo.pt"
    start_iter = 1
    best_arena_delta = float("-inf")

    model = build_model(model_config).to(device)
    optimizer = build_optimizer(model, args.lr, args.value_lr, args.weight_decay)

    if latest_ckpt.is_file():
        saved = torch.load(latest_ckpt, map_location=device, weights_only=False)
        model.load_state_dict(saved["model_state"], strict=True)
        if "optimizer_state" in saved:
            optimizer.load_state_dict(saved["optimizer_state"])
        start_iter = int(saved.get("iteration", 0)) + 1
        best_arena_delta = float(saved.get("best_arena_delta", float("-inf")))
        print(f"Resumed from {latest_ckpt} at iter={start_iter} best_arena_delta={best_arena_delta:+.3f}")
    else:
        model.load_state_dict(ref_model.state_dict(), strict=True)
        print(f"Initialized learner weights from {args.init_checkpoint}")

    current_onnx = args.work_dir / "ppo_current.onnx"
    rollout_dir = args.work_dir / "rollout_latest"
    metrics_path = args.output_dir / "ppo_metrics.jsonl"

    for iteration in range(start_iter, args.iterations + 1):
        iter_t0 = time.perf_counter()
        critic_only = iteration <= args.critic_warmup_iters
        cur_policy_lr, cur_value_lr = update_learning_rates(
            optimizer,
            iteration,
            args.iterations,
            args.critic_warmup_iters,
            args.lr,
            args.lr_min,
            args.value_lr,
        )
        progress = min(max((iteration - 1) / max(1, args.iterations - 1), 0.0), 1.0)
        cur_kl_coef = args.kl_coef_min + (args.kl_coef - args.kl_coef_min) * 0.5 * (
            1.0 + math.cos(math.pi * progress)
        )

        t_exp0 = time.perf_counter()
        export_onnx_checkpoint(model, model_config, current_onnx, latest_ckpt)
        export_secs = time.perf_counter() - t_exp0

        t_roll0 = time.perf_counter()
        run_rust_rollout(
            args.rollout_bin,
            current_onnx,
            anchor_onnx,
            pool_dir,
            rollout_dir,
            hands=args.hands_per_iter,
            seed=args.seed * 100_000 + iteration * 997,
            min_fan=args.min_fan,
            threads=args.threads,
            temperature=args.temperature,
            self_play_ratio=args.self_play_ratio,
            anchor_ratio=args.anchor_ratio,
        )
        rollout_secs = time.perf_counter() - t_roll0

        rollout_data, manifest = load_rollout_shards(rollout_dir)

        t_upd0 = time.perf_counter()
        update_stats = run_ppo_epoch_updates(
            model,
            ref_model,
            optimizer,
            rollout_data,
            device,
            amp_enabled=amp_cfg.enabled,
            amp_dtype=amp_cfg.dtype,
            gamma=args.gamma,
            gae_lambda=args.gae_lambda,
            ppo_epochs=args.ppo_epochs,
            minibatch_size=args.minibatch_size,
            clip_eps=args.clip_eps,
            value_clip_eps=args.value_clip_eps,
            vf_coef=args.vf_coef,
            kl_coef=cur_kl_coef,
            ent_coef=args.ent_coef,
            aux_coef=args.aux_coef,
            temperature=args.temperature,
            target_kl=args.target_kl,
            max_grad_norm=args.max_grad_norm,
            critic_only=critic_only,
            rng=np_rng,
        )
        update_secs = time.perf_counter() - t_upd0

        if iteration == start_iter and update_stats["first_logp_diff_mean"] > 0.02:
            print(
                f"WARNING: Rust vs PyTorch log-prob parity drift detected! "
                f"mean={update_stats['first_logp_diff_mean']:.5f} "
                f"max={update_stats['first_logp_diff_max']:.5f}",
                file=sys.stderr,
            )

        if args.pool_interval > 0 and iteration % args.pool_interval == 0 and not critic_only:
            snap_path = pool_dir / f"snap_iter_{iteration:04d}.onnx"
            export_onnx_checkpoint(model, model_config, snap_path, latest_ckpt)
            prune_opponent_pool(pool_dir, args.pool_size)

        arena_record: dict[str, Any] | None = None
        if args.eval_interval > 0 and (
            iteration % args.eval_interval == 0 or iteration == args.iterations
        ):
            eval_onnx = args.work_dir / "ppo_eval.onnx"
            export_onnx_checkpoint(model, model_config, eval_onnx, latest_ckpt)
            eval_json = eval_dir / f"arena_iter_{iteration:04d}.json"
            report = run_arena_eval(
                args.arena_bin,
                eval_onnx,
                anchor_onnx,
                eval_json,
                deals=args.eval_deals,
                seed=7777,
                min_fan=args.min_fan,
                threads=args.threads,
            )
            paired = report.get("paired_duplicate") or {}
            cand = report.get("candidate") or {}
            delta = float(paired.get("mean_score_per_hand", 0.0))
            ci95 = float(paired.get("ci95_half_width", 0.0))
            t_stat = float(paired.get("t_stat", 0.0))
            cand_hands = max(1, int(cand.get("hands", 1)))
            arena_record = {
                "mean_score_per_hand": delta,
                "ci95_half_width": ci95,
                "t_stat": t_stat,
                "deals_won": int(paired.get("deals_won", 0)),
                "deals_tied": int(paired.get("deals_tied", 0)),
                "deals_lost": int(paired.get("deals_lost", 0)),
                "win_rate": float(cand.get("wins", 0)) / cand_hands,
                "deal_in_rate": float(cand.get("deal_ins", 0)) / cand_hands,
                "avg_win_fan": float(cand.get("total_win_fan", 0)) / max(1, int(cand.get("wins", 0))),
            }
            print(
                f"[EVAL iter={iteration:04d}] vs SFT_v3 ({args.eval_deals} deals): "
                f"delta={delta:+.3f} +- {ci95:.3f} (t={t_stat:+.2f}) "
                f"W/T/L={arena_record['deals_won']}/{arena_record['deals_tied']}/{arena_record['deals_lost']} "
                f"win={arena_record['win_rate']*100:.2f}% deal_in={arena_record['deal_in_rate']*100:.2f}% "
                f"fan={arena_record['avg_win_fan']:.2f}"
            )
            if delta > best_arena_delta:
                best_arena_delta = delta
                best_ckpt = args.output_dir / "best_ppo.pt"
                best_onnx = args.output_dir / "best_ppo.onnx"
                save_ppo_checkpoint(
                    best_ckpt,
                    model,
                    model_config,
                    metadata,
                    optimizer,
                    iteration,
                    best_arena_delta,
                    {"update": update_stats, "arena": arena_record},
                )
                export_onnx_checkpoint(
                    model,
                    model_config,
                    best_onnx,
                    best_ckpt,
                    prefer_single_file=False,
                )
                print(f"  -> Saved NEW BEST PPO model to {best_onnx} (delta={delta:+.3f})")

        iter_secs = time.perf_counter() - iter_t0
        record = {
            "iteration": iteration,
            "critic_only": critic_only,
            "policy_lr": cur_policy_lr,
            "value_lr": cur_value_lr,
            "kl_coef": cur_kl_coef,
            "steps": manifest["num_steps"],
            "episodes": manifest["num_episodes"],
            "rollout_mean_score": manifest["mean_score_delta"],
            "rollout_win_rate": manifest["win_rate"],
            "rollout_deal_in_rate": manifest["deal_in_rate"],
            "rollout_avg_fan": manifest["avg_win_fan"],
            "rollout_open_rate": manifest["open_meld_rate"],
            "export_secs": round(export_secs, 2),
            "rollout_secs": round(rollout_secs, 2),
            "update_secs": round(update_secs, 2),
            "iter_secs": round(iter_secs, 2),
            **update_stats,
            "arena": arena_record,
        }
        with metrics_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(record, ensure_ascii=False) + "\n")

        save_ppo_checkpoint(
            latest_ckpt,
            model,
            model_config,
            metadata,
            optimizer,
            iteration,
            best_arena_delta,
            record,
        )

        phase = "CRITIC" if critic_only else "PPO"
        print(
            f"[{phase:6s} {iteration:04d}/{args.iterations}] "
            f"steps={manifest['num_steps']:5d} ({iter_secs:4.1f}s: roll={rollout_secs:.1f}s upd={update_secs:.1f}s) | "
            f"pi={update_stats['policy_loss']:+.4f} vf={update_stats['value_loss']:.4f} "
            f"kl_sft={update_stats['kl_to_sft']:.4f} akl={update_stats['approx_kl']:.4f} "
            f"ent={update_stats['entropy']:.3f} clip={update_stats['clip_frac']:.3f} "
            f"logp_err={update_stats['first_logp_diff_mean']:.5f}"
        )


if __name__ == "__main__":
    main()
