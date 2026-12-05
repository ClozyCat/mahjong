from __future__ import annotations

import argparse
import json
import math
import time
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from tqdm import tqdm

try:
    import torch
    import torch.nn.functional as F
    from torch.utils.data import DataLoader
except ModuleNotFoundError as exc:
    raise SystemExit("PyTorch is required: pip install torch") from exc

from dataset import (
    DISCARD_EVENT_FEATURE_COUNT,
    DISCARD_SEQUENCE_LENGTH,
    IGNORE_INDEX,
    MahjongDecisionDataset,
    SCALAR_FEATURE_COUNT,
    TILE_PLANE_COUNT,
    is_v4_metadata,
)
from model import ModelConfig, build_model
from amp_config import AmpConfig, amp_dtype_name, resolve_amp_config

CLAIM_ACTION_NAMES = ["pass", "hu", "pung", "kong", "chow_left", "chow_mid", "chow_right"]
SELF_KONG_ACTION_NAMES = ["pass", "concealed_kong", "add_kong"]
DEFAULT_CLAIM_RARE_ACTION_WEIGHT = 2.0
DEFAULT_SELF_KONG_RARE_ACTION_WEIGHT = 3.0
DEFAULT_HU_POSITIVE_WEIGHT = 3.0
DEFAULT_QUALIFYING_FAN_LOSS_WEIGHT = 0.75


def main() -> None:
    args = parse_args()
    torch.manual_seed(args.seed)
    args.output.mkdir(parents=True, exist_ok=True)
    device = resolve_device(args.device)
    math_mode = configure_cuda_math(device, allow_tf32=not args.no_tf32)

    amp_config = resolve_amp_config(device, args.amp)
    if amp_config.disabled_reason:
        print(f"Warning: AMP disabled: {amp_config.disabled_reason}")

    # 动态判断 CUDA/ROCm 后端能力，DirectML 暂不支持 AMP/compile
    is_rocm_or_cuda = device.type == "cuda"

    print("Initializing datasets...")
    train_dataset = MahjongDecisionDataset(
        args.data / "train.jsonl",
        args.data / "metadata.json",
        cache_dir=args.data_cache_dir,
        rebuild_cache=args.rebuild_data_cache,
    )
    val_path = args.data / "val.jsonl"
    val_dataset = (
        MahjongDecisionDataset(
            val_path,
            args.data / "metadata.json",
            cache_dir=args.data_cache_dir,
            rebuild_cache=args.rebuild_data_cache,
        )
        if val_path.exists()
        else None
    )

    train_loader = build_loader(
        train_dataset,
        args.batch_size,
        True,
        args.num_workers,
        device,
        args.prefetch_factor,
        args.shuffle_mode,
        args.shuffle_block_size,
        args.shuffle_chunk_size,
        args.seed,
    )
    val_loader = (
        build_loader(
            val_dataset,
            args.batch_size,
            False,
            args.num_workers,
            device,
            args.prefetch_factor,
            "global",
            args.shuffle_block_size,
            args.shuffle_chunk_size,
            args.seed,
        )
        if val_dataset is not None and len(val_dataset) > 0
        else None
    )

    model_config = model_config_from_args(args, train_dataset.metadata)
    model = build_model(model_config).to(device)
    param_count = sum(p.numel() for p in model.parameters())
    print(
        f"Model arch_version={model_config.arch_version} "
        f"planes={model_config.tile_plane_count} scalars={model_config.scalar_feature_count} "
        f"seq={model_config.discard_sequence_length}x{model_config.discard_event_feature_count} "
        f"params={param_count:,}"
    )
    if args.resume_checkpoint is not None:
        resumed_epoch, resumed_metrics = load_model_checkpoint(
            args.resume_checkpoint,
            model,
            model_config,
            device,
        )
        print(
            f"Resumed model weights from {args.resume_checkpoint} "
            f"(epoch={resumed_epoch}, discard_top1={resumed_metrics.get('discard_top1', 0.0):.4f})"
        )
    
    # 动态处理模型编译：仅在支持的后端上开启
    if args.compile and hasattr(torch, "compile"):
        if is_rocm_or_cuda:
            model = torch.compile(model)
        else:
            print("Warning: 当前硬件后端 (如 DirectML/CPU) 暂不支持 torch.compile，已跳过。")
            
    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    scheduler = torch.optim.lr_scheduler.CosineAnnealingLR(optimizer, T_max=args.epochs, eta_min=args.lr_min)
    scaler = torch.amp.GradScaler(
        amp_config.device_type,
        enabled=amp_config.scaler_enabled,
        init_scale=1024.0,
        growth_interval=4000,
    )
    print(
        f"device={device} amp={amp_config.enabled} amp_dtype={amp_dtype_name(amp_config)} "
        f"math={math_mode} num_workers={args.num_workers} "
        f"prefetch_factor={args.prefetch_factor} shuffle_mode={args.shuffle_mode} "
        f"shuffle_block_size={args.shuffle_block_size} "
        f"shuffle_chunk_size={args.shuffle_chunk_size} "
        f"data_cache={args.data_cache_dir or 'auto'}"
    )
    print(f"Training safeguards: grad_clip={args.grad_clip_norm} nan_check=enabled early_stop_patience={args.early_stop_patience}")
    print(
        f"Fine-tune preset={args.fine_tune_preset} "
        f"low_sample_weight_threshold={args.low_sample_weight_threshold} "
        f"low_sample_weight_scale={args.low_sample_weight_scale} "
        f"early_wall_threshold={args.early_wall_threshold} "
        f"early_wall_scale={args.early_wall_scale}"
    )
    checkpoint_tracker = CheckpointTracker()
    epochs_without_improvement = 0
    nan_count = 0
    
    for epoch in range(1, args.epochs + 1):
        train_loss_weights = build_loss_weights(
            loss_weights_for_epoch(
                epoch=epoch,
                warmup_epochs=args.aux_loss_warmup_epochs,
                claim_weight=args.claim_loss_weight,
                self_kong_weight=args.self_kong_loss_weight,
                hu_weight=args.hu_loss_weight,
                value_start=args.value_loss_start_weight,
                value_target=args.value_loss_weight,
                fan_start=args.fan_loss_start_weight,
                fan_target=args.fan_loss_weight,
                qualifying_fan_start=args.qualifying_fan_loss_start_weight,
                qualifying_fan_target=args.qualifying_fan_loss_weight,
                risk_start=args.risk_loss_start_weight,
                risk_target=args.risk_loss_weight,
            ),
            preset=args.fine_tune_preset,
            risk_pos_weight=args.risk_pos_weight,
            claim_rare_action_weight=args.claim_rare_action_weight,
            self_kong_rare_action_weight=args.self_kong_rare_action_weight,
            hu_positive_weight=args.hu_positive_weight,
            low_sample_weight_threshold=args.low_sample_weight_threshold,
            low_sample_weight_scale=args.low_sample_weight_scale,
            early_wall_threshold=args.early_wall_threshold,
            early_wall_scale=args.early_wall_scale,
            winner_weight_boost=args.winner_weight_boost,
        )
        val_loss_weights = build_loss_weights(
            selection_loss_weights(
                claim_weight=args.claim_loss_weight,
                self_kong_weight=args.self_kong_loss_weight,
                hu_weight=args.hu_loss_weight,
                value_target=args.value_loss_weight,
                fan_target=args.fan_loss_weight,
                qualifying_fan_target=args.qualifying_fan_loss_weight,
                risk_target=args.risk_loss_weight,
            ),
            preset=args.fine_tune_preset,
            risk_pos_weight=args.risk_pos_weight,
            claim_rare_action_weight=args.claim_rare_action_weight,
            self_kong_rare_action_weight=args.self_kong_rare_action_weight,
            hu_positive_weight=args.hu_positive_weight,
            low_sample_weight_threshold=0.0,
            low_sample_weight_scale=1.0,
            early_wall_threshold=0,
            early_wall_scale=1.0,
            winner_weight_boost=1.0,
        )
        current_lr = optimizer.param_groups[0]["lr"]
        train_metrics = run_epoch(
            model, train_loader, optimizer, device, scaler, amp_config,
            loss_weights=train_loss_weights,
            epoch_desc=f"Train Epoch {epoch}/{args.epochs}",
            grad_clip_norm=args.grad_clip_norm,
            profile_batches=args.profile_batches,
            grad_accum_steps=args.grad_accum_steps,
        )

        # NaN检测和early stopping
        if math.isnan(train_metrics["loss"]) or math.isinf(train_metrics["loss"]):
            nan_count += 1
            print(f"⚠️  Warning: NaN/Inf detected in training loss (count: {nan_count}/{args.max_nan_tolerance})")
            if nan_count >= args.max_nan_tolerance:
                print(f"❌ Training stopped: NaN/Inf loss exceeded tolerance ({args.max_nan_tolerance} times)")
                break
            # 跳过这个epoch，不更新scheduler
            continue
        else:
            nan_count = 0  # 重置计数器

        scheduler.step()

        val_metrics = (
            run_epoch(
                model, val_loader, None, device, scaler, amp_config,
                loss_weights=val_loss_weights,
                epoch_desc=f"Val Epoch {epoch}/{args.epochs}",
                grad_clip_norm=None,  # 验证时不需要梯度裁剪
                profile_batches=0,
            )
            if val_loader is not None
            else train_metrics
        )

        checkpoint_decision = checkpoint_tracker.update(val_metrics)
        if checkpoint_decision.save_best_loss:
            epochs_without_improvement = 0
            save_checkpoint(
                args.output / "best.pt",
                model,
                train_dataset.metadata,
                val_metrics,
                epoch,
                model_config,
                optimizer=optimizer,
                scheduler=scheduler,
            )
        else:
            epochs_without_improvement += 1
        if checkpoint_decision.save_best_discard_top1:
            save_checkpoint(
                args.output / "best_discard_top1.pt",
                model,
                train_dataset.metadata,
                val_metrics,
                epoch,
                model_config,
                optimizer=optimizer,
                scheduler=scheduler,
            )
        if checkpoint_decision.save_latest:
            save_checkpoint(
                args.output / "latest.pt",
                model,
                train_dataset.metadata,
                val_metrics,
                epoch,
                model_config,
                optimizer=optimizer,
                scheduler=scheduler,
            )

        print(
            f"Epoch {epoch} Summary: "
            f"lr={current_lr:.2e} | "
            f"train_loss={train_metrics['loss']:.4f} | "
            f"val_loss={val_metrics['loss']:.4f} | "
            f"qfan_loss={val_metrics['qualifying_fan_loss']:.4f} | "
            f"discard_top1={val_metrics['discard_top1']:.4f} | "
            f"discard_top3={val_metrics['discard_top3']:.4f} | "
            f"discard_top5={val_metrics['discard_top5']:.4f} | "
            f"claim_macro_f1={val_metrics['claim_macro_f1']:.4f} | "
            f"hu_precision={val_metrics['hu_precision']:.4f} | "
            f"hu_recall={val_metrics['hu_recall']:.4f} | "
            f"kong_precision={val_metrics['kong_precision']:.4f} | "
            f"kong_recall={val_metrics['kong_recall']:.4f}"
        )
        if args.early_stop_patience > 0 and epochs_without_improvement >= args.early_stop_patience:
            print(f"Early stopping: no improvement for {args.early_stop_patience} epochs")
            break

    (args.output / "metrics.json").write_text(
        json.dumps(checkpoint_tracker.best_metrics, indent=2, ensure_ascii=False),
        encoding="utf-8",
    )
    (args.output / "metrics_discard_top1.json").write_text(
        json.dumps(checkpoint_tracker.best_discard_metrics, indent=2, ensure_ascii=False),
        encoding="utf-8",
    )

def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--epochs", type=int, default=20)
    parser.add_argument("--batch-size", type=int, default=4096)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--resume-checkpoint", type=Path, default=None,
        help="Load model weights from a checkpoint before fine-tuning. Optimizer and scheduler are reset.")
    parser.add_argument("--lr", type=float, default=4.25e-4)
    parser.add_argument("--lr-min", type=float, default=1.5e-5, help="Minimum learning rate for cosine annealing scheduler")
    parser.add_argument("--weight-decay", type=float, default=1e-4)
    parser.add_argument("--device", default="auto")
    parser.add_argument("--num-workers", type=int, default=0)
    parser.add_argument("--prefetch-factor", type=int, default=2,
        help="DataLoader batches prefetched per worker. Only used when num-workers > 0; set <=0 to disable.")
    parser.add_argument("--shuffle-mode", choices=("global", "block", "chunked"), default="chunked",
        help="Use global random shuffle, block shuffle, or chunked shuffle for disk-backed cache locality.")
    parser.add_argument("--shuffle-block-size", type=int, default=65536,
        help="Number of contiguous samples per shuffled block when --shuffle-mode=block.")
    parser.add_argument("--shuffle-chunk-size", type=int, default=1024,
        help="Number of contiguous samples per shuffled chunk when --shuffle-mode=chunked.")
    parser.add_argument("--data-cache-dir", type=Path, default=None)
    parser.add_argument("--rebuild-data-cache", action="store_true")
    amp_group = parser.add_mutually_exclusive_group()
    amp_group.add_argument(
        "--amp",
        dest="amp",
        action="store_true",
        default=True,
        help="Enable BF16 automatic mixed precision on supported CUDA devices. Enabled by default.",
    )
    amp_group.add_argument(
        "--no-amp",
        dest="amp",
        action="store_false",
        help="Disable automatic mixed precision.",
    )
    parser.add_argument("--no-tf32", action="store_true", help="Disable CUDA TF32 acceleration for float32 matmul/convolution.")
    parser.add_argument("--compile", action="store_true")
    parser.add_argument("--seed", type=int, default=7)
    parser.add_argument("--claim-loss-weight", type=float, default=1.0)
    parser.add_argument("--self-kong-loss-weight", type=float, default=1.0)
    parser.add_argument("--hu-loss-weight", type=float, default=1.0)
    parser.add_argument("--value-loss-weight", type=float, default=0.75)
    parser.add_argument("--fan-loss-weight", type=float, default=0.5)
    parser.add_argument("--qualifying-fan-loss-weight", type=float, default=DEFAULT_QUALIFYING_FAN_LOSS_WEIGHT)
    parser.add_argument("--risk-loss-weight", type=float, default=1.0)
    parser.add_argument("--risk-pos-weight", type=float, default=300.0,
        help="Positive class weight for risk BCE loss. Mitigates extreme class imbalance (~0.3%% positive positions).")
    parser.add_argument("--value-loss-start-weight", type=float, default=0.25)
    parser.add_argument("--fan-loss-start-weight", type=float, default=0.1)
    parser.add_argument("--qualifying-fan-loss-start-weight", type=float, default=0.1)
    parser.add_argument("--risk-loss-start-weight", type=float, default=0.25)
    parser.add_argument("--aux-loss-warmup-epochs", type=int, default=4)
    parser.add_argument("--claim-rare-action-weight", type=float, default=DEFAULT_CLAIM_RARE_ACTION_WEIGHT)
    parser.add_argument("--self-kong-rare-action-weight", type=float, default=DEFAULT_SELF_KONG_RARE_ACTION_WEIGHT)
    parser.add_argument("--hu-positive-weight", type=float, default=DEFAULT_HU_POSITIVE_WEIGHT)
    parser.add_argument("--grad-clip-norm", type=float, default=1.0,
        help="Maximum gradient norm for clipping. Set to 0 to disable.")
    parser.add_argument("--max-nan-tolerance", type=int, default=2,
        help="Maximum number of consecutive NaN losses before stopping training.")
    parser.add_argument("--early-stop-patience", type=int, default=0,
        help="Stop training if validation loss doesn't improve for N epochs. 0 to disable.")
    parser.add_argument("--profile-batches", type=int, default=0,
        help="Print timing breakdown for the first N training batches. 0 to disable.")
    parser.add_argument("--fine-tune-preset", choices=("none", "policy-only", "low-aux", "low-risk"), default="none",
        help="Preset loss-weight profile for short fine-tuning runs without changing exported data.")
    parser.add_argument("--low-sample-weight-threshold", type=float, default=0.0,
        help="If >0, samples with original sample_weight below this threshold get extra scaling.")
    parser.add_argument("--low-sample-weight-scale", type=float, default=1.0,
        help="Extra multiplier for samples below --low-sample-weight-threshold.")
    parser.add_argument("--early-wall-threshold", type=int, default=0,
        help="If >0, active-turn samples with wall tiles remaining at or above this threshold get extra scaling.")
    parser.add_argument("--early-wall-scale", type=float, default=1.0,
        help="Extra multiplier for samples selected by --early-wall-threshold.")
    parser.add_argument("--arch-version", type=int, choices=(0, 3, 4), default=0,
        help="Model architecture version: 0=auto from dataset metadata (schema 9 -> v4, schema 8 -> v3).")
    parser.add_argument("--grad-accum-steps", type=int, default=1,
        help="Gradient accumulation micro-steps per optimizer step.")
    parser.add_argument("--winner-weight-boost", type=float, default=1.0,
        help="Optional policy-head sample weight multiplier for winning (value_target > 0) trajectories.")
    return parser.parse_args()

def model_config_from_args(
    args: argparse.Namespace,
    metadata: dict[str, Any] | None = None,
) -> ModelConfig:
    arch_version = int(getattr(args, "arch_version", 0))
    if arch_version == 0:
        arch_version = 4 if (metadata is not None and is_v4_metadata(metadata)) else 3
    if arch_version >= 4:
        return ModelConfig.v4_default()
    return ModelConfig(
        tile_plane_count=TILE_PLANE_COUNT,
        scalar_feature_count=SCALAR_FEATURE_COUNT,
        discard_sequence_length=DISCARD_SEQUENCE_LENGTH,
        discard_event_feature_count=DISCARD_EVENT_FEATURE_COUNT,
    )

def resolve_device(requested: str) -> torch.device:
    if requested == "auto":
        # 1. 优先尝试 ROCm / CUDA
        if torch.cuda.is_available():
            return torch.device("cuda")
        # 2. 尝试 Windows 专属的 AMD 加速库 (DirectML)
        try:
            import torch_directml
            if torch_directml.is_available():
                return torch_directml.device()
        except ImportError:
            pass
        # 3. 都没有则回退 CPU
        return torch.device("cpu")
    
    if requested == "dml":
        try:
            import torch_directml
            return torch_directml.device()
        except ImportError as exc:
            raise SystemExit("torch-directml 未安装。请运行: pip install torch-directml") from exc
            
    return torch.device(requested)


def configure_cuda_math(device: torch.device, allow_tf32: bool = True) -> str:
    if device.type != "cuda":
        return "fp32"
    torch.backends.cuda.matmul.allow_tf32 = allow_tf32
    torch.backends.cudnn.allow_tf32 = allow_tf32
    torch.set_float32_matmul_precision("high" if allow_tf32 else "highest")
    return "tf32" if allow_tf32 else "fp32"


class DatasetBatchCollator:
    def __init__(self, dataset: MahjongDecisionDataset) -> None:
        self.dataset = dataset

    def __call__(self, indices: list[int]) -> dict[str, torch.Tensor]:
        return self.dataset.get_batch(indices)


class BlockShuffleSampler(torch.utils.data.Sampler[int]):
    def __init__(self, length: int, block_size: int, seed: int = 0) -> None:
        if block_size <= 0:
            raise ValueError("block_size must be positive")
        self.length = length
        self.block_size = block_size
        self.seed = seed
        self.epoch = 0

    def __iter__(self):
        generator = torch.Generator()
        generator.manual_seed(self.seed + self.epoch)
        self.epoch += 1
        blocks = list(range(0, self.length, self.block_size))
        order = torch.randperm(len(blocks), generator=generator).tolist()
        for block_index in order:
            start = blocks[block_index]
            end = min(start + self.block_size, self.length)
            yield from range(start, end)

    def __len__(self) -> int:
        return self.length


class ChunkShuffleSampler(torch.utils.data.Sampler[int]):
    def __init__(self, length: int, chunk_size: int, seed: int = 0) -> None:
        if chunk_size <= 0:
            raise ValueError("chunk_size must be positive")
        self.length = length
        self.chunk_size = chunk_size
        self.seed = seed
        self.epoch = 0

    def __iter__(self):
        generator = torch.Generator()
        generator.manual_seed(self.seed + self.epoch)
        self.epoch += 1
        chunks = list(range(0, self.length, self.chunk_size))
        order = torch.randperm(len(chunks), generator=generator).tolist()
        for chunk_index in order:
            start = chunks[chunk_index]
            end = min(start + self.chunk_size, self.length)
            yield from range(start, end)

    def __len__(self) -> int:
        return self.length


@dataclass(frozen=True)
class CheckpointDecision:
    save_best_loss: bool
    save_best_discard_top1: bool
    save_latest: bool = True


class CheckpointTracker:
    def __init__(self) -> None:
        self.best_loss = math.inf
        self.best_discard_top1 = -math.inf
        self.best_metrics: dict[str, float] = {}
        self.best_discard_metrics: dict[str, float] = {}

    def update(self, metrics: dict[str, float]) -> CheckpointDecision:
        loss = float(metrics["loss"])
        discard_top1 = float(metrics["discard_top1"])
        save_best_loss = loss < self.best_loss
        save_best_discard_top1 = discard_top1 > self.best_discard_top1
        if save_best_loss:
            self.best_loss = loss
            self.best_metrics = dict(metrics)
        if save_best_discard_top1:
            self.best_discard_top1 = discard_top1
            self.best_discard_metrics = dict(metrics)
        return CheckpointDecision(
            save_best_loss=save_best_loss,
            save_best_discard_top1=save_best_discard_top1,
        )


def build_loader(
    dataset: MahjongDecisionDataset,
    batch_size: int,
    shuffle: bool,
    num_workers: int,
    device: torch.device,
    prefetch_factor: int = 2,
    shuffle_mode: str = "global",
    shuffle_block_size: int = 65536,
    shuffle_chunk_size: int = 1024,
    seed: int = 0,
) -> DataLoader:
    sampler = None
    loader_shuffle = shuffle
    if shuffle and shuffle_mode == "block":
        sampler = BlockShuffleSampler(len(dataset), shuffle_block_size, seed)
        loader_shuffle = False
    elif shuffle and shuffle_mode == "chunked":
        sampler = ChunkShuffleSampler(len(dataset), shuffle_chunk_size, seed)
        loader_shuffle = False

    kwargs: dict[str, Any] = {
        "batch_size": batch_size,
        "shuffle": loader_shuffle,
        "num_workers": num_workers,
        "collate_fn": DatasetBatchCollator(dataset),
        "pin_memory": device.type == "cuda", # pin_memory 仅适用于真正的 cuda/ROCm 后端
    }
    if sampler is not None:
        kwargs["sampler"] = sampler
    if num_workers > 0:
        kwargs["persistent_workers"] = True
        if prefetch_factor > 0:
            kwargs["prefetch_factor"] = prefetch_factor
    return DataLoader(dataset, **kwargs)

def run_epoch(
    model: torch.nn.Module,
    loader: DataLoader | None,
    optimizer: torch.optim.Optimizer | None,
    device: torch.device,
    scaler: torch.amp.GradScaler,
    amp_config: AmpConfig,
    loss_weights: dict[str, float] | None = None,
    epoch_desc: str = "",
    grad_clip_norm: float | None = None,
    profile_batches: int = 0,
    grad_accum_steps: int = 1,
) -> dict[str, float]:
    if loader is None:
        return empty_metrics()

    is_training = optimizer is not None
    accum_steps = max(1, int(grad_accum_steps))
    model.train(is_training)
    totals = MetricTotals(device)

    total_batches = len(loader)
    pbar = tqdm(total=total_batches, desc=epoch_desc, leave=False, dynamic_ncols=True)
    nan_batch_count = 0
    max_nan_batches = 5  # 单个epoch内最多容忍5个NaN batch
    accum_counter = 0

    if is_training:
        optimizer.zero_grad(set_to_none=True)

    iterator = iter(loader)
    next_batch_started_at = time.perf_counter()
    for i in range(total_batches):
        should_profile = profile_batches > 0 and i < profile_batches
        batch = next(iterator)
        batch_ready_at = time.perf_counter()
        if should_profile:
            synchronize_device(device)
        batch = move_batch(batch, device)
        if should_profile:
            synchronize_device(device)
        batch_moved_at = time.perf_counter()
        with torch.set_grad_enabled(is_training):
            with torch.amp.autocast(
                amp_config.device_type,
                enabled=amp_config.enabled,
                dtype=amp_config.dtype,
            ):
                outputs = forward_model(model, batch)
                losses = compute_losses(outputs, batch, **(loss_weights or {}))
            loss = losses["loss"]
            if should_profile:
                synchronize_device(device)
            forward_done_at = time.perf_counter()

            # NaN/Inf检测
            if torch.isnan(loss) or torch.isinf(loss):
                nan_batch_count += 1
                print(f"\n⚠️  Batch {i}: NaN/Inf loss detected, skipping batch ({nan_batch_count}/{max_nan_batches})")
                if is_training:
                    optimizer.zero_grad(set_to_none=True)
                    accum_counter = 0
                if nan_batch_count >= max_nan_batches:
                    print(f"❌ Too many NaN batches in this epoch, stopping epoch early")
                    break
                continue

            if is_training:
                scaled_loss = loss / float(accum_steps)
                scaler.scale(scaled_loss).backward()
                accum_counter += 1
                is_step_boundary = (accum_counter >= accum_steps) or (i + 1 == total_batches)
                if is_step_boundary:
                    scaler.unscale_(optimizer)

                    if not gradients_are_finite(model.parameters()):
                        print(f"\n⚠️  Batch {i}: NaN/Inf gradient detected, skipping step")
                        optimizer.zero_grad(set_to_none=True)
                        scaler.update()
                        accum_counter = 0
                        continue

                    # 梯度裁剪
                    if grad_clip_norm is not None and grad_clip_norm > 0:
                        grad_norm = torch.nn.utils.clip_grad_norm_(model.parameters(), grad_clip_norm)

                        # 检测梯度异常
                        if not torch.isfinite(grad_norm):
                            print(f"\n⚠️  Batch {i}: NaN/Inf gradient detected, skipping step")
                            optimizer.zero_grad(set_to_none=True)
                            scaler.update()  # 必须调用update()重置scaler状态
                            accum_counter = 0
                            continue

                        if i % 100 == 0 and grad_norm > grad_clip_norm * 0.8:
                            pbar.set_postfix({"loss": f"{loss.item():.4f}", "grad_norm": f"{grad_norm:.2f}"})

                    scaler.step(optimizer)
                    scaler.update()
                    optimizer.zero_grad(set_to_none=True)
                    accum_counter = 0
                    if should_profile:
                        synchronize_device(device)

        totals.update(outputs, batch, losses)
        step_done_at = time.perf_counter()

        if i % 10 == 0:
            pbar.set_postfix({"loss": f"{loss.item():.4f}"})
        pbar.update(1)

        if should_profile:
            print_profile_timing(
                epoch_desc,
                i,
                data_wait=batch_ready_at - next_batch_started_at,
                h2d=batch_moved_at - batch_ready_at,
                forward_loss=forward_done_at - batch_moved_at,
                backward_step=step_done_at - forward_done_at,
                total=step_done_at - next_batch_started_at,
            )
        next_batch_started_at = time.perf_counter()

    return totals.as_metrics()


def synchronize_device(device: torch.device) -> None:
    if device.type == "cuda":
        torch.cuda.synchronize(device)


def print_profile_timing(
    epoch_desc: str,
    batch_index: int,
    data_wait: float,
    h2d: float,
    forward_loss: float,
    backward_step: float,
    total: float,
) -> None:
    print(
        "[profile] "
        f"{epoch_desc} batch={batch_index} "
        f"data_wait_ms={data_wait * 1000:.1f} "
        f"h2d_ms={h2d * 1000:.1f} "
        f"forward_loss_ms={forward_loss * 1000:.1f} "
        f"backward_step_ms={backward_step * 1000:.1f} "
        f"total_step_ms={total * 1000:.1f}"
    )


def gradients_are_finite(parameters) -> bool:
    for param in parameters:
        if param.grad is not None and not torch.isfinite(param.grad).all():
            return False
    return True


def compute_losses(
    outputs: dict[str, torch.Tensor],
    batch: dict[str, torch.Tensor],
    claim_weight: float = 1.0,
    self_kong_weight: float = 1.0,
    hu_weight: float = 1.0,
    value_weight: float = 0.25,
    fan_weight: float = 0.1,
    qualifying_fan_weight: float = DEFAULT_QUALIFYING_FAN_LOSS_WEIGHT,
    risk_weight: float = 0.25,
    risk_pos_weight: float = 300.0,
    claim_rare_action_weight: float = DEFAULT_CLAIM_RARE_ACTION_WEIGHT,
    self_kong_rare_action_weight: float = DEFAULT_SELF_KONG_RARE_ACTION_WEIGHT,
    hu_positive_weight: float = DEFAULT_HU_POSITIVE_WEIGHT,
    low_sample_weight_threshold: float = 0.0,
    low_sample_weight_scale: float = 1.0,
    early_wall_threshold: int = 0,
    early_wall_scale: float = 1.0,
    winner_weight_boost: float = 1.0,
) -> dict[str, torch.Tensor]:
    outputs = sanitize_outputs(outputs)
    sample_weights = sample_weights_for_batch(
        batch,
        outputs["discard_logits"].device,
        low_sample_weight_threshold=low_sample_weight_threshold,
        low_sample_weight_scale=low_sample_weight_scale,
        early_wall_threshold=early_wall_threshold,
        early_wall_scale=early_wall_scale,
        winner_weight_boost=winner_weight_boost,
    )
    discard_loss = masked_cross_entropy(
        outputs["discard_logits"],
        batch["discard_mask"],
        batch["discard_target"],
        sample_weights=sample_weights,
    )
    claim_loss = masked_cross_entropy(
        outputs["claim_logits"],
        batch["claim_mask"],
        batch["claim_target"],
        non_pass_class_weights(outputs["claim_logits"], claim_rare_action_weight),
        sample_weights=sample_weights,
    )
    self_kong_loss = masked_cross_entropy(
        outputs["self_kong_logits"],
        batch["self_kong_mask"],
        batch["self_kong_target"],
        non_pass_class_weights(outputs["self_kong_logits"], self_kong_rare_action_weight),
        sample_weights=sample_weights,
    )
    # 策略模仿头使用 sample_weights（偏向 8 番赢家轨迹），辅助估计头保持无偏（权重=1.0）！
    hu_target_filtered = torch.where(
        batch["hu_mask"][:, 1].bool(),
        batch["hu_target"],
        torch.full_like(batch["hu_target"], IGNORE_INDEX),
    )
    hu_loss = masked_cross_entropy(
        outputs["hu_logits"],
        batch["hu_mask"],
        hu_target_filtered,
        hu_class_weights(outputs["hu_logits"], hu_positive_weight),
        sample_weights=sample_weights,
    )

    # 辅助价值/番数头不乘 sample_weights，避免赢家过采样导致的系统性正偏置；使用 HuberLoss 抵抗 88 番长尾
    value_loss = F.huber_loss(
        outputs["value"],
        batch["value_target"].float(),
        delta=1.0,
        reduction="mean",
    )
    value_loss = torch.clamp(value_loss, max=100.0)
    fan_loss = F.huber_loss(
        outputs["fan_value"],
        batch["fan_target"].float(),
        delta=1.0,
        reduction="mean",
    )
    fan_loss = torch.clamp(fan_loss, max=100.0)
    qualifying_fan_loss = F.mse_loss(
        outputs["qualifying_fan_value"],
        batch["qualifying_fan_target"].float(),
        reduction="mean",
    )
    qualifying_fan_loss = torch.clamp(qualifying_fan_loss, max=100.0)

    score_bucket_loss = torch.tensor(0.0, device=value_loss.device)
    if "score_bucket_logits" in outputs and "score_bucket_target" in batch:
        score_bucket_loss = F.cross_entropy(
            outputs["score_bucket_logits"].float(),
            batch["score_bucket_target"].long(),
        )

    fan_family_loss = torch.tensor(0.0, device=value_loss.device)
    if (
        "fan_family_logits" in outputs
        and "fan_family_target" in batch
        and "fan_family_mask" in batch
    ):
        ff_mask = batch["fan_family_mask"].bool()
        if torch.any(ff_mask):
            fan_family_loss = F.binary_cross_entropy_with_logits(
                outputs["fan_family_logits"][ff_mask].float(),
                batch["fan_family_target"][ff_mask].float(),
            )

    opponent_tenpai_loss = torch.tensor(0.0, device=value_loss.device)
    opponent_risk_loss = torch.tensor(0.0, device=value_loss.device)
    opponent_fan_threat_loss = torch.tensor(0.0, device=value_loss.device)
    if "opponent_tenpai_logits" in outputs and "opponent_risk_logits" in outputs:
        if "opponent_tenpai_target" in batch:
            opponent_tenpai_loss = F.binary_cross_entropy_with_logits(
                outputs["opponent_tenpai_logits"].float(),
                batch["opponent_tenpai_target"].float(),
                reduction="mean",
            )
        if "opponent_risk_target" in batch and "opponent_risk_mask" in batch:
            risk_targets = batch["opponent_risk_target"].float()
            risk_masks = batch["opponent_risk_mask"].bool()
            if torch.any(risk_masks):
                # 无偏校准的 masked BCE：直接学出条件放铳概率 P(tile wins >=8 fan | opponent tenpai)
                bce = F.binary_cross_entropy_with_logits(
                    outputs["opponent_risk_logits"].float(),
                    risk_targets,
                    reduction="none",
                )
                opponent_risk_loss = bce[risk_masks].mean()
    if (
        "opponent_fan_threat" in outputs
        and "opponent_fan_threat_target" in batch
        and "opponent_tenpai_target" in batch
    ):
        tenpai_mask = batch["opponent_tenpai_target"].float() > 0.5
        if torch.any(tenpai_mask):
            opponent_fan_threat_loss = F.huber_loss(
                outputs["opponent_fan_threat"].float()[tenpai_mask],
                batch["opponent_fan_threat_target"].float()[tenpai_mask],
                delta=0.5,
                reduction="mean",
            )

    loss = (
        discard_loss
        + claim_weight * claim_loss
        + self_kong_weight * self_kong_loss
        + hu_weight * hu_loss
        + value_weight * (value_loss + 0.35 * score_bucket_loss)
        + fan_weight * (fan_loss + 0.35 * fan_family_loss)
        + qualifying_fan_weight * qualifying_fan_loss
        + risk_weight * (opponent_tenpai_loss + opponent_risk_loss + 0.25 * opponent_fan_threat_loss)
    )
    return {
        "loss": loss,
        "discard_loss": discard_loss,
        "claim_loss": claim_loss,
        "self_kong_loss": self_kong_loss,
        "hu_loss": hu_loss,
        "value_loss": value_loss,
        "fan_loss": fan_loss,
        "qualifying_fan_loss": qualifying_fan_loss,
        "risk_loss": opponent_tenpai_loss + opponent_risk_loss + 0.25 * opponent_fan_threat_loss,
    }


def loss_weights_for_epoch(
    epoch: int,
    warmup_epochs: int,
    claim_weight: float,
    self_kong_weight: float,
    hu_weight: float,
    value_start: float,
    value_target: float,
    fan_start: float,
    fan_target: float,
    qualifying_fan_start: float,
    qualifying_fan_target: float,
    risk_start: float,
    risk_target: float,
) -> dict[str, float]:
    if warmup_epochs <= 1:
        progress = 1.0
    else:
        progress = min(max(epoch - 1, 0), warmup_epochs - 1) / float(warmup_epochs - 1)
    return {
        "claim_weight": claim_weight,
        "self_kong_weight": self_kong_weight,
        "hu_weight": hu_weight,
        "value_weight": value_start + (value_target - value_start) * progress,
        "fan_weight": fan_start + (fan_target - fan_start) * progress,
        "qualifying_fan_weight": qualifying_fan_start
        + (qualifying_fan_target - qualifying_fan_start) * progress,
        "risk_weight": risk_start + (risk_target - risk_start) * progress,
    }


def selection_loss_weights(
    claim_weight: float,
    self_kong_weight: float,
    hu_weight: float,
    value_target: float,
    fan_target: float,
    qualifying_fan_target: float,
    risk_target: float,
) -> dict[str, float]:
    return {
        "claim_weight": claim_weight,
        "self_kong_weight": self_kong_weight,
        "hu_weight": hu_weight,
        "value_weight": value_target,
        "fan_weight": fan_target,
        "qualifying_fan_weight": qualifying_fan_target,
        "risk_weight": risk_target,
    }


def with_static_loss_weights(
    weights: dict[str, float],
    risk_pos_weight: float,
    claim_rare_action_weight: float,
    self_kong_rare_action_weight: float,
    hu_positive_weight: float,
) -> dict[str, float]:
    merged = dict(weights)
    merged["risk_pos_weight"] = risk_pos_weight
    merged["claim_rare_action_weight"] = claim_rare_action_weight
    merged["self_kong_rare_action_weight"] = self_kong_rare_action_weight
    merged["hu_positive_weight"] = hu_positive_weight
    return merged


def apply_fine_tune_preset(weights: dict[str, float], preset: str) -> dict[str, float]:
    adjusted = dict(weights)
    if preset == "none":
        return adjusted
    if preset == "policy-only":
        for key in (
            "claim_weight",
            "self_kong_weight",
            "hu_weight",
            "value_weight",
            "fan_weight",
            "qualifying_fan_weight",
            "risk_weight",
        ):
            adjusted[key] = 0.0
        return adjusted
    if preset == "low-aux":
        adjusted["claim_weight"] *= 0.5
        adjusted["self_kong_weight"] *= 0.5
        adjusted["hu_weight"] *= 0.5
        adjusted["value_weight"] *= 0.2
        adjusted["fan_weight"] *= 0.2
        adjusted["qualifying_fan_weight"] *= 0.2
        adjusted["risk_weight"] *= 0.2
        return adjusted
    if preset == "low-risk":
        adjusted["risk_weight"] *= 0.2
        return adjusted
    raise ValueError(f"unknown fine-tune preset: {preset}")


def build_loss_weights(
    weights: dict[str, float],
    preset: str,
    risk_pos_weight: float,
    claim_rare_action_weight: float,
    self_kong_rare_action_weight: float,
    hu_positive_weight: float,
    low_sample_weight_threshold: float,
    low_sample_weight_scale: float,
    early_wall_threshold: int,
    early_wall_scale: float,
    winner_weight_boost: float = 1.0,
) -> dict[str, float]:
    merged = with_static_loss_weights(
        apply_fine_tune_preset(weights, preset),
        risk_pos_weight=risk_pos_weight,
        claim_rare_action_weight=claim_rare_action_weight,
        self_kong_rare_action_weight=self_kong_rare_action_weight,
        hu_positive_weight=hu_positive_weight,
    )
    merged["low_sample_weight_threshold"] = low_sample_weight_threshold
    merged["low_sample_weight_scale"] = low_sample_weight_scale
    merged["early_wall_threshold"] = float(early_wall_threshold)
    merged["early_wall_scale"] = early_wall_scale
    merged["winner_weight_boost"] = winner_weight_boost
    return merged


def masked_cross_entropy(
    logits: torch.Tensor,
    mask: torch.Tensor,
    target: torch.Tensor,
    class_weights: torch.Tensor | None = None,
    sample_weights: torch.Tensor | None = None,
) -> torch.Tensor:
    logits = sanitize_tensor(logits).float()
    active = target != IGNORE_INDEX
    if not torch.any(active):
        return logits.float().sum() * 0.0
    masked_logits = logits.masked_fill(~mask.bool(), -1.0e4)

    # 数值稳定性：裁剪logits防止exp溢出
    masked_logits = torch.clamp(masked_logits, min=-100.0, max=100.0)

    active_targets = target[active].long()
    losses = F.cross_entropy(masked_logits[active], active_targets, reduction="none")
    if class_weights is not None:
        losses = losses * class_weights[active_targets]
    if sample_weights is not None:
        w = sample_weights[active]
        weight_sum = w.sum().clamp_min(1e-6)
        return (losses * w).sum() / weight_sum
    return losses.mean()


def sample_weights_for_batch(
    batch: dict[str, torch.Tensor],
    device: torch.device,
    low_sample_weight_threshold: float = 0.0,
    low_sample_weight_scale: float = 1.0,
    early_wall_threshold: int | float = 0,
    early_wall_scale: float = 1.0,
    winner_weight_boost: float = 1.0,
) -> torch.Tensor:
    raw = batch.get("sample_weight")
    if raw is None:
        size = next(iter(batch.values())).shape[0]
        weights = torch.ones((size,), device=device, dtype=torch.float32)
    else:
        weights = raw.to(device=device, dtype=torch.float32).view(-1).clamp_min(0.0)
    if winner_weight_boost != 1.0:
        value_target = batch.get("value_target")
        if value_target is not None:
            won_mask = value_target.to(device=device, dtype=torch.float32).view(-1) > 0.0
            weights = weights * torch.where(
                won_mask,
                torch.full_like(weights, max(0.0, winner_weight_boost)),
                torch.ones_like(weights),
            )
    if low_sample_weight_threshold > 0.0 and low_sample_weight_scale != 1.0:
        weights = weights * torch.where(
            weights < low_sample_weight_threshold,
            torch.full_like(weights, max(0.0, low_sample_weight_scale)),
            torch.ones_like(weights),
        )
    if early_wall_threshold > 0 and early_wall_scale != 1.0:
        scalar_features = batch.get("scalar_features")
        if scalar_features is not None:
            wall_remaining = scalar_features.to(device=device, dtype=torch.float32)[:, 2] * 84.0
            weights = weights * torch.where(
                wall_remaining >= float(early_wall_threshold),
                torch.full_like(weights, max(0.0, early_wall_scale)),
                torch.ones_like(weights),
            )
    return weights


def weighted_mean(losses: torch.Tensor, sample_weights: torch.Tensor) -> torch.Tensor:
    weights = expand_sample_weights(sample_weights, losses)
    return (losses.float() * weights).mean()


def masked_weighted_mean(
    losses: torch.Tensor,
    mask: torch.Tensor,
    sample_weights: torch.Tensor,
) -> torch.Tensor:
    active = mask.bool()
    if not torch.any(active):
        return losses.float().sum() * 0.0
    weights = expand_sample_weights(sample_weights, losses)
    return (losses.float() * weights)[active].mean()


def expand_sample_weights(sample_weights: torch.Tensor, losses: torch.Tensor) -> torch.Tensor:
    weights = sample_weights
    while weights.ndim < losses.ndim:
        weights = weights.unsqueeze(-1)
    return weights


def non_pass_class_weights(logits: torch.Tensor, rare_action_weight: float) -> torch.Tensor:
    weights = torch.ones((logits.shape[1],), device=logits.device, dtype=torch.float32)
    if logits.shape[1] > 1:
        weights[1:] = rare_action_weight
    return weights


def hu_class_weights(logits: torch.Tensor, positive_weight: float) -> torch.Tensor:
    weights = torch.ones((logits.shape[1],), device=logits.device, dtype=torch.float32)
    if logits.shape[1] > 1:
        weights[1] = positive_weight
    return weights


def masked_binary_cross_entropy_with_logits(
    logits: torch.Tensor,
    target: torch.Tensor,
    mask: torch.Tensor,
    risk_pos_weight: float,
) -> torch.Tensor:
    logits = sanitize_tensor(logits).float()
    target = target.float()
    active = mask.bool()
    if not torch.any(active):
        return logits.float().sum() * 0.0
    pos_weight = torch.full(
        (logits.shape[1],),
        risk_pos_weight,
        device=logits.device,
    )
    losses = F.binary_cross_entropy_with_logits(
        logits,
        target,
        pos_weight=pos_weight,
        reduction="none",
    )
    return losses[active].mean()


def sanitize_outputs(outputs: dict[str, torch.Tensor]) -> dict[str, torch.Tensor]:
    return {name: sanitize_tensor(tensor).float() for name, tensor in outputs.items()}


def sanitize_tensor(tensor: torch.Tensor) -> torch.Tensor:
    return torch.nan_to_num(tensor, nan=0.0, posinf=100.0, neginf=-100.0)


def forward_model(
    model: torch.nn.Module,
    batch: dict[str, torch.Tensor],
) -> dict[str, torch.Tensor]:
    return model(
        batch["tile_planes"].float(),
        batch["scalar_features"].float(),
        batch["discard_sequence"].float(),
    )

class MetricTotals:
    def __init__(self, device: torch.device) -> None:
        self.device = device
        self.loss_sum = torch.tensor(0.0, device=device)
        self.discard_loss_sum = torch.tensor(0.0, device=device)
        self.claim_loss_sum = torch.tensor(0.0, device=device)
        self.self_kong_loss_sum = torch.tensor(0.0, device=device)
        self.hu_loss_sum = torch.tensor(0.0, device=device)
        self.value_loss_sum = torch.tensor(0.0, device=device)
        self.fan_loss_sum = torch.tensor(0.0, device=device)
        self.qualifying_fan_loss_sum = torch.tensor(0.0, device=device)
        self.risk_loss_sum = torch.tensor(0.0, device=device)
        self.batch_count = 0
        self.discard_top1 = torch.tensor(0, device=device)
        self.discard_top3 = torch.tensor(0, device=device)
        self.discard_top5 = torch.tensor(0, device=device)
        self.discard_count = torch.tensor(0, device=device)
        self.claim_confusion = torch.zeros((7, 7), dtype=torch.int64, device=device)
        self.hu_confusion = torch.zeros((2, 2), dtype=torch.int64, device=device)
        self.kong_confusion = torch.zeros((3, 3), dtype=torch.int64, device=device)

    def update(self, outputs: dict[str, torch.Tensor], batch: dict[str, torch.Tensor], losses: dict[str, torch.Tensor]) -> None:
        self.loss_sum += losses["loss"].detach()
        self.discard_loss_sum += losses["discard_loss"].detach()
        self.claim_loss_sum += losses["claim_loss"].detach()
        self.self_kong_loss_sum += losses["self_kong_loss"].detach()
        self.hu_loss_sum += losses["hu_loss"].detach()
        self.value_loss_sum += losses["value_loss"].detach()
        self.fan_loss_sum += losses["fan_loss"].detach()
        self.qualifying_fan_loss_sum += losses["qualifying_fan_loss"].detach()
        self.risk_loss_sum += losses["risk_loss"].detach()
        self.batch_count += 1
        self.update_discard(outputs["discard_logits"], batch)
        self.update_claim(outputs["claim_logits"], batch)
        self.update_hu(outputs["hu_logits"], batch)
        self.update_kong(outputs["self_kong_logits"], batch)

    def update_discard(self, logits: torch.Tensor, batch: dict[str, torch.Tensor]) -> None:
        target = batch["discard_target"]
        active = target != IGNORE_INDEX
        if not torch.any(active):
            return
        masked = logits.masked_fill(~batch["discard_mask"].bool(), -1.0e4)
        topk = torch.topk(masked[active], k=min(5, masked.shape[1]), dim=1).indices
        target_active = target[active].long()
        self.discard_top1 += (topk[:, 0] == target_active).sum()
        self.discard_top3 += (topk[:, : min(3, topk.shape[1])] == target_active.unsqueeze(1)).any(dim=1).sum()
        self.discard_top5 += (topk == target_active.unsqueeze(1)).any(dim=1).sum()
        self.discard_count += target_active.numel()

    def update_claim(self, logits: torch.Tensor, batch: dict[str, torch.Tensor]) -> None:
        target = batch["claim_target"]
        active = target != IGNORE_INDEX
        if not torch.any(active):
            return
        masked = logits.masked_fill(~batch["claim_mask"].bool(), -1.0e4)
        pred = masked[active].argmax(dim=1)
        target_active = target[active].long()
        indices = target_active * 7 + pred 
        counts = torch.bincount(indices, minlength=49)
        self.claim_confusion += counts.view(7, 7)

    def update_hu(self, logits: torch.Tensor, batch: dict[str, torch.Tensor]) -> None:
        target = batch["hu_target"]
        active = target != IGNORE_INDEX
        if not torch.any(active):
            return
        masked = logits.masked_fill(~batch["hu_mask"].bool(), -1.0e4)
        pred = masked[active].argmax(dim=1)
        target_active = target[active].long()
        indices = target_active * 2 + pred
        counts = torch.bincount(indices, minlength=4)
        self.hu_confusion += counts.view(2, 2)

    def update_kong(self, logits: torch.Tensor, batch: dict[str, torch.Tensor]) -> None:
        target = batch["self_kong_target"]
        active = target != IGNORE_INDEX
        if not torch.any(active):
            return
        masked = logits.masked_fill(~batch["self_kong_mask"].bool(), -1.0e4)
        pred = masked[active].argmax(dim=1)
        target_active = target[active].long()
        indices = target_active * 3 + pred
        counts = torch.bincount(indices, minlength=9)
        self.kong_confusion += counts.view(3, 3)

    def as_metrics(self) -> dict[str, float]:
        claim_f1 = macro_f1(self.claim_confusion)
        hu_precision, hu_recall = positive_precision_recall(self.hu_confusion, 1)
        kong_precision, kong_recall = grouped_positive_precision_recall(self.kong_confusion)
        metrics = {
            "loss": self.loss_sum.item() / max(1, self.batch_count),
            "discard_loss": self.discard_loss_sum.item() / max(1, self.batch_count),
            "claim_loss": self.claim_loss_sum.item() / max(1, self.batch_count),
            "self_kong_loss": self.self_kong_loss_sum.item() / max(1, self.batch_count),
            "hu_loss": self.hu_loss_sum.item() / max(1, self.batch_count),
            "value_loss": self.value_loss_sum.item() / max(1, self.batch_count),
            "fan_loss": self.fan_loss_sum.item() / max(1, self.batch_count),
            "qualifying_fan_loss": self.qualifying_fan_loss_sum.item() / max(1, self.batch_count),
            "risk_loss": self.risk_loss_sum.item() / max(1, self.batch_count),
            "discard_top1": self.discard_top1.item() / max(1, self.discard_count.item()),
            "discard_top3": self.discard_top3.item() / max(1, self.discard_count.item()),
            "discard_top5": self.discard_top5.item() / max(1, self.discard_count.item()),
            "claim_macro_f1": claim_f1,
            "hu_precision": hu_precision,
            "hu_recall": hu_recall,
            "kong_precision": kong_precision,
            "kong_recall": kong_recall,
        }
        metrics.update(per_class_metrics(self.claim_confusion, CLAIM_ACTION_NAMES, "claim"))
        metrics.update(per_class_metrics(self.kong_confusion, SELF_KONG_ACTION_NAMES, "self_kong"))
        return metrics

def macro_f1(confusion: torch.Tensor) -> float:
    scores = []
    for index in range(confusion.shape[0]):
        tp = float(confusion[index, index].item())
        fp = float((confusion[:, index].sum() - confusion[index, index]).item())
        fn = float((confusion[index, :].sum() - confusion[index, index]).item())
        if tp + fp + fn == 0.0:
            continue
        precision = tp / max(1.0, tp + fp)
        recall = tp / max(1.0, tp + fn)
        scores.append(0.0 if precision + recall == 0.0 else 2 * precision * recall / (precision + recall))
    return sum(scores) / max(1, len(scores))

def positive_precision_recall(confusion: torch.Tensor, index: int) -> tuple[float, float]:
    tp = float(confusion[index, index].item())
    fp = float((confusion[:, index].sum() - confusion[index, index]).item())
    fn = float((confusion[index, :].sum() - confusion[index, index]).item())
    return tp / max(1.0, tp + fp), tp / max(1.0, tp + fn)

def grouped_positive_precision_recall(confusion: torch.Tensor) -> tuple[float, float]:
    tp = float(confusion[1:, 1:].sum().item())
    fp = float(confusion[0, 1:].sum().item())
    fn = float(confusion[1:, 0].sum().item())
    return tp / max(1.0, tp + fp), tp / max(1.0, tp + fn)

def per_class_metrics(confusion: torch.Tensor, names: list[str], prefix: str) -> dict[str, float]:
    metrics: dict[str, float] = {}
    for index, name in enumerate(names):
        if index >= confusion.shape[0]:
            continue
        tp = float(confusion[index, index].item())
        fp = float((confusion[:, index].sum() - confusion[index, index]).item())
        fn = float((confusion[index, :].sum() - confusion[index, index]).item())
        support = float(confusion[index, :].sum().item())
        precision = tp / max(1.0, tp + fp)
        recall = tp / max(1.0, tp + fn)
        f1 = 0.0 if precision + recall == 0.0 else 2 * precision * recall / (precision + recall)
        metrics[f"{prefix}_{name}_precision"] = precision
        metrics[f"{prefix}_{name}_recall"] = recall
        metrics[f"{prefix}_{name}_f1"] = f1
        metrics[f"{prefix}_{name}_support"] = support
    return metrics

def empty_metrics() -> dict[str, float]:
    metrics = {
        "loss": 0.0,
        "discard_loss": 0.0,
        "claim_loss": 0.0,
        "self_kong_loss": 0.0,
        "hu_loss": 0.0,
        "value_loss": 0.0,
        "fan_loss": 0.0,
        "qualifying_fan_loss": 0.0,
        "risk_loss": 0.0,
        "discard_top1": 0.0,
        "discard_top3": 0.0,
        "discard_top5": 0.0,
        "claim_macro_f1": 0.0,
        "hu_precision": 0.0,
        "hu_recall": 0.0,
        "kong_precision": 0.0,
        "kong_recall": 0.0,
    }
    for name in CLAIM_ACTION_NAMES:
        metrics[f"claim_{name}_precision"] = 0.0
        metrics[f"claim_{name}_recall"] = 0.0
        metrics[f"claim_{name}_f1"] = 0.0
        metrics[f"claim_{name}_support"] = 0.0
    for name in SELF_KONG_ACTION_NAMES:
        metrics[f"self_kong_{name}_precision"] = 0.0
        metrics[f"self_kong_{name}_recall"] = 0.0
        metrics[f"self_kong_{name}_f1"] = 0.0
        metrics[f"self_kong_{name}_support"] = 0.0
    return metrics

def move_batch(batch: dict[str, torch.Tensor], device: torch.device) -> dict[str, torch.Tensor]:
    return {key: value.to(device, non_blocking=True) for key, value in batch.items()}

def load_model_checkpoint(
    path: Path,
    model: torch.nn.Module,
    expected_config: ModelConfig,
    device: torch.device,
) -> tuple[int | None, dict[str, float]]:
    checkpoint = torch.load(path, map_location=device, weights_only=False)
    checkpoint_config = ModelConfig.from_dict(checkpoint.get("model_config", {}))
    if checkpoint_config != expected_config:
        raise SystemExit(
            f"Checkpoint model config {checkpoint_config.to_dict()} "
            f"does not match current config {expected_config.to_dict()}"
        )
    model.load_state_dict(checkpoint["model_state"], strict=True)
    metrics = checkpoint.get("metrics", {})
    if not isinstance(metrics, dict):
        metrics = {}
    epoch = checkpoint.get("epoch")
    return int(epoch) if epoch is not None else None, {
        str(key): float(value)
        for key, value in metrics.items()
        if isinstance(value, int | float)
    }

def save_checkpoint(
    path: Path,
    model: torch.nn.Module,
    metadata: dict[str, Any],
    metrics: dict[str, float],
    epoch: int,
    model_config: ModelConfig,
    optimizer: torch.optim.Optimizer | None = None,
    scheduler: Any = None,
) -> None:
    raw_model = getattr(model, "_orig_mod", model)
    payload: dict[str, Any] = {
        "model_state": raw_model.state_dict(),
        "metadata": metadata,
        "metrics": metrics,
        "epoch": epoch,
        "model_config": model_config.to_dict(),
        "training_source": "sft",
        "created_at_utc": datetime.now(UTC).isoformat(),
    }
    if optimizer is not None:
        payload["optimizer_state"] = optimizer.state_dict()
    if scheduler is not None:
        payload["scheduler_state"] = scheduler.state_dict()
    torch.save(payload, path)

if __name__ == "__main__":
    main()
