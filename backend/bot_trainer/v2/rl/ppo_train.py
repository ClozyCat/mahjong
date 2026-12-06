from __future__ import annotations

import argparse
import copy
import json
import math
import os
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import warnings
from collections import deque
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
    EVENT_FEATURE_COUNT_V4,
    EVENT_SEQUENCE_LENGTH_V4,
    SCALAR_FEATURE_COUNT,
    SCALAR_FEATURE_COUNT_V4,
    TILE_DISCRETE_PLANE_COUNT_V4,
    TILE_KIND_COUNT,
    TILE_PLANE_COUNT,
    TILE_PLANE_COUNT_V4,
    TILE_TACTICAL_PLANE_COUNT_V4,
    decode_discard_sequence_batch,
)
from export_onnx import INPUT_NAMES, OUTPUT_NAMES, OnnxWrapper, write_export_manifest
from model import (
    GRUDiscardSequenceEncoder,
    GuobiaoTransformerActor,
    HeadMLP,
    LightweightActor,
    ModelConfig,
    SuitFusionTileEncoder,
    build_model,
)


HEAD_DISCARD = 0
HEAD_CLAIM = 1
HEAD_SELF_KONG = 2
HEAD_DIMS = {HEAD_DISCARD: 34, HEAD_CLAIM: 7, HEAD_SELF_KONG: 3}

ORACLE_TILE_PLANE_COUNT = 8
ORACLE_SCALAR_COUNT = 12
WIRE_ITEM_BYTES_V3 = (
    TILE_PLANE_COUNT * TILE_KIND_COUNT + SCALAR_FEATURE_COUNT * 4 + DISCARD_SEQUENCE_LENGTH * 3
)
WIRE_ITEM_BYTES_V4 = (
    TILE_DISCRETE_PLANE_COUNT_V4 * TILE_KIND_COUNT
    + TILE_TACTICAL_PLANE_COUNT_V4 * TILE_KIND_COUNT * 2
    + SCALAR_FEATURE_COUNT_V4 * 4
    + EVENT_SEQUENCE_LENGTH_V4 * 4
)
WIRE_ITEM_BYTES = WIRE_ITEM_BYTES_V3
WIRE_RESP_FLOATS = 34 + 7 + 3 + 2 + 1 + 1 + 3 + 3 * 34


def decode_discard_sequence_gpu(compact_u8: torch.Tensor) -> torch.Tensor:
    """Zero-sync vectorized v3 (32x3 -> 32x40) or v4 (128x4 -> 128x48) sequence decoder."""
    if compact_u8.shape[-1] == 4:
        return decode_event_sequence_v4_gpu(compact_u8)
    bsz, seq_len, _ = compact_u8.shape
    device = compact_u8.device
    tile_code = compact_u8[:, :, 0].long()
    seat_code = compact_u8[:, :, 1].long()
    latest_flag = compact_u8[:, :, 2].float()
    active = ((tile_code > 0) | (seat_code > 0)).float()

    tile_oh = F.one_hot(tile_code.clamp(0, TILE_KIND_COUNT), num_classes=TILE_KIND_COUNT + 1)[..., 1:].float()
    seat_oh = F.one_hot(seat_code.clamp(0, 4), num_classes=5)[..., 1:].float()
    pos = (
        torch.arange(1, seq_len + 1, device=device, dtype=torch.float32) / float(DISCARD_SEQUENCE_LENGTH)
    ).view(1, seq_len, 1)
    pos_feat = pos * active.unsqueeze(-1)
    latest_feat = latest_flag.unsqueeze(-1) * active.unsqueeze(-1)
    return torch.cat([tile_oh, seat_oh, pos_feat, latest_feat], dim=-1)


def decode_event_sequence_v4_gpu(compact_u8: torch.Tensor) -> torch.Tensor:
    """Zero-sync vectorized v4 event sequence decoder matching Rust encode_event_sequence_v4 bit-for-bit."""
    bsz, seq_len, _ = compact_u8.shape
    device = compact_u8.device
    tile_code = compact_u8[:, :, 0].long()
    seat_code = compact_u8[:, :, 1].long()
    kind_code = compact_u8[:, :, 2].long()
    latest_flag = compact_u8[:, :, 3].float()
    active = ((tile_code > 0) | (seat_code > 0) | (kind_code > 0)).float()

    tile_oh = F.one_hot(tile_code.clamp(0, TILE_KIND_COUNT), num_classes=TILE_KIND_COUNT + 1)[..., 1:].float()
    seat_oh = F.one_hot(seat_code.clamp(0, 4), num_classes=5)[..., 1:].float()
    kind_oh = F.one_hot(kind_code.clamp(0, 7), num_classes=8)[..., 1:].float()
    pos = (
        torch.arange(1, seq_len + 1, device=device, dtype=torch.float32) / float(EVENT_SEQUENCE_LENGTH_V4)
    ).view(1, seq_len, 1)
    active_u = active.unsqueeze(-1)
    pos_feat = pos * active_u
    latest_feat = latest_flag.unsqueeze(-1) * active_u
    return torch.cat([tile_oh, seat_oh, kind_oh, pos_feat, latest_feat, active_u], dim=-1)


def assemble_tile_planes_gpu(
    tile_planes_u8: torch.Tensor,
    tactical_planes_u16: torch.Tensor | None = None,
) -> torch.Tensor:
    base = tile_planes_u8.float().mul_(0.25)
    if tactical_planes_u16 is None:
        return base
    tac = tactical_planes_u16.float().mul_(0.001)
    return torch.cat([base, tac], dim=1)


class OracleValueNet(nn.Module):
    """Training-only Asymmetric Oracle Critic (Suphx-style), compatible with both v3 and v4 actors.

    Sees actor's tile planes (24 for v3, 34 for v4) + 8 oracle planes (3 opponents' concealed hands,
    live wall counts, 3 opponents' 8-fan waits, self 8-fan waits) + actor/oracle scalars
    + event sequence. Decoupled from actor and never exported to ONNX.
    """

    def __init__(
        self,
        actor_tile_planes: int = TILE_PLANE_COUNT,
        oracle_tile_planes: int = ORACLE_TILE_PLANE_COUNT,
        actor_scalars: int = SCALAR_FEATURE_COUNT,
        oracle_scalars: int = ORACLE_SCALAR_COUNT,
        event_feature_count: int = DISCARD_EVENT_FEATURE_COUNT,
        channels: int = 64,
        dropout: float = 0.25,
    ) -> None:
        super().__init__()
        enc_channels = min(max(channels, 32), 64)
        drop = min(max(float(dropout), 0.0), 0.5)
        self.tile_encoder = SuitFusionTileEncoder(
            tile_plane_count=actor_tile_planes + oracle_tile_planes,
            embedding_size=128,
            channels=enc_channels,
            use_attention=True,
        )
        self.tile_drop = nn.Dropout(drop)
        self.seq_encoder = GRUDiscardSequenceEncoder(
            event_feature_count=event_feature_count,
            embedding_size=64,
            hidden_size=48,
            num_layers=1,
        )
        self.seq_drop = nn.Dropout(drop)
        self.scalar_encoder = nn.Sequential(
            nn.Linear(actor_scalars + oracle_scalars, 96),
            nn.SiLU(),
            nn.LayerNorm(96),
            nn.Dropout(drop),
            nn.Linear(96, 64),
            nn.SiLU(),
            nn.LayerNorm(64),
            nn.Dropout(drop),
        )
        self.value_head = nn.Sequential(
            nn.Linear(128 + 64 + 64, 128),
            nn.SiLU(),
            nn.LayerNorm(128),
            nn.Dropout(drop),
            nn.Linear(128, 64),
            nn.SiLU(),
            nn.Dropout(drop * 0.5),
            nn.Linear(64, 1),
        )

    def forward(
        self,
        actor_tile_planes: torch.Tensor,
        oracle_tile_planes: torch.Tensor,
        actor_scalars: torch.Tensor,
        oracle_scalars: torch.Tensor,
        discard_sequence: torch.Tensor,
    ) -> torch.Tensor:
        planes = torch.cat([actor_tile_planes, oracle_tile_planes], dim=1)
        scalars = torch.cat([actor_scalars, oracle_scalars], dim=1)
        tile_emb = self.tile_drop(self.tile_encoder(planes))
        seq_emb = self.seq_drop(self.seq_encoder(discard_sequence))
        scalar_emb = self.scalar_encoder(scalars)
        fused = torch.cat([tile_emb, seq_emb, scalar_emb], dim=1)
        return self.value_head(fused).squeeze(-1)


class OracleReplayBuffer:
    """FIFO multi-iteration replay buffer for OracleValueNet to eliminate single-iter hand overfitting."""

    def __init__(self, max_iters: int = 5) -> None:
        self.max_iters = max(1, int(max_iters))
        self._shards: deque[dict[str, np.ndarray]] = deque(maxlen=self.max_iters)

    def push(
        self,
        rollout: dict[str, np.ndarray],
        target_values: np.ndarray,
    ) -> None:
        shard: dict[str, np.ndarray] = {
            "tile_planes_u8": np.array(rollout["tile_planes_u8"], copy=True),
            "oracle_tile_planes_u8": np.array(rollout["oracle_tile_planes_u8"], copy=True),
            "scalar_features": np.array(rollout["scalar_features"], copy=True),
            "oracle_scalars": np.array(rollout["oracle_scalars"], copy=True),
            "discard_seq_compact": np.array(rollout["discard_seq_compact"], copy=True),
            "target_value": np.array(target_values, dtype=np.float32, copy=True),
        }
        if "tactical_planes_u16" in rollout:
            shard["tactical_planes_u16"] = np.array(rollout["tactical_planes_u16"], copy=True)
        self._shards.append(shard)

    def __len__(self) -> int:
        return sum(int(s["target_value"].shape[0]) for s in self._shards)

    def num_shards(self) -> int:
        return len(self._shards)

    def merged(self) -> dict[str, np.ndarray]:
        if len(self._shards) == 1:
            return self._shards[0]
        keys = list(self._shards[0].keys())
        return {k: np.concatenate([s[k] for s in self._shards], axis=0) for k in keys}


def compute_pfsp_weights(pool_ids: list[int], ema_deltas: dict[int, float]) -> list[float]:
    """Prioritized Fictitious Self-Play weights: sample harder opponents more often."""
    weights: list[float] = []
    for mid in pool_ids:
        delta = float(ema_deltas.get(mid, 0.0))
        x = max(-10.0, min(10.0, delta / 8.0))
        p_win = 1.0 / (1.0 + math.exp(-x))
        w = (1.0 - p_win) ** 2 + 0.10
        weights.append(round(w, 4))
    return weights


class GpuInferServer:
    """Persistent Unix-socket or TCP-loopback batched GPU inference server for Rust ppo_rollout."""

    def __init__(
        self,
        socket_path: Path | None,
        device: torch.device,
        amp_enabled: bool,
        amp_dtype: torch.dtype | None,
        learner_model: nn.Module,
        ref_model: nn.Module,
        max_pool_models: int = 8,
        use_tcp: bool | None = None,
        feature_version: int = 3,
    ) -> None:
        self.socket_path = socket_path
        self.use_tcp = (os.name != "posix" or socket_path is None) if use_tcp is None else use_tcp
        self.feature_version = 4 if int(feature_version) >= 4 else 3
        self.endpoint_str = ""
        self.device = device
        self.amp_enabled = amp_enabled
        self.amp_dtype = amp_dtype
        self.max_pool_models = max(1, max_pool_models)
        self._lock = threading.Lock()
        self._models: dict[int, nn.Module] = {
            0: learner_model,
            1: ref_model,
        }
        self._pool_ids: list[int] = []
        self._pool_ema_delta: dict[int, float] = {}
        self._next_pool_id = 2
        self._stop = threading.Event()
        self._server_sock: socket.socket | None = None
        self._thread: threading.Thread | None = None
        self.total_batches = 0
        self.total_items = 0

    def start(self) -> str:
        if self.use_tcp:
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            srv.bind(("127.0.0.1", 0))
            port = srv.getsockname()[1]
            self.endpoint_str = f"tcp:127.0.0.1:{port}"
        else:
            assert self.socket_path is not None
            if self.socket_path.exists():
                self.socket_path.unlink()
            self.socket_path.parent.mkdir(parents=True, exist_ok=True)
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(str(self.socket_path))
            self.endpoint_str = str(self.socket_path)
        srv.listen(4)
        srv.settimeout(0.5)
        self._server_sock = srv
        self._thread = threading.Thread(target=self._serve_loop, name="gpu-infer-server", daemon=True)
        self._thread.start()
        return self.endpoint_str

    def stop(self) -> None:
        self._stop.set()
        if self._server_sock is not None:
            try:
                self._server_sock.close()
            except OSError:
                pass
        if self._thread is not None:
            self._thread.join(timeout=5.0)
        if not self.use_tcp and self.socket_path is not None and self.socket_path.exists():
            try:
                self.socket_path.unlink()
            except OSError:
                pass

    def add_pool_snapshot(self, model: nn.Module) -> int:
        snap = copy.deepcopy(model).to(self.device).eval()
        for p in snap.parameters():
            p.requires_grad_(False)
        with self._lock:
            model_id = self._next_pool_id
            self._next_pool_id += 1
            self._models[model_id] = snap
            self._pool_ids.append(model_id)
            self._pool_ema_delta[model_id] = 0.0
            while len(self._pool_ids) > self.max_pool_models:
                stale = self._pool_ids.pop(0)
                self._models.pop(stale, None)
                self._pool_ema_delta.pop(stale, None)
            return model_id

    def pool_gpu_ids(self) -> list[int]:
        with self._lock:
            return list(self._pool_ids)

    def update_pool_pfsp(self, pool_model_mean_deltas: dict[str, Any] | None) -> None:
        if not isinstance(pool_model_mean_deltas, dict):
            return
        with self._lock:
            for key, stats in pool_model_mean_deltas.items():
                if not isinstance(key, str) or not key.startswith("gpu:"):
                    continue
                try:
                    mid = int(key.split(":", 1)[1])
                except ValueError:
                    continue
                if mid not in self._pool_ema_delta:
                    continue
                if isinstance(stats, list | tuple) and len(stats) >= 2 and int(stats[0]) > 0:
                    mean_delta = float(stats[1])
                    self._pool_ema_delta[mid] = 0.7 * self._pool_ema_delta[mid] + 0.3 * mean_delta

    def pool_gpu_ids_and_weights(self) -> tuple[list[int], list[float]]:
        with self._lock:
            ids = list(self._pool_ids)
            weights = compute_pfsp_weights(ids, self._pool_ema_delta)
            return ids, weights

    def _recv_exact(self, conn: socket.socket, nbytes: int, buf: bytearray) -> bool:
        if len(buf) < nbytes:
            buf.extend(bytearray(nbytes - len(buf)))
        view = memoryview(buf)[:nbytes]
        got = 0
        while got < nbytes:
            n = conn.recv_into(view[got:], nbytes - got)
            if n == 0:
                return False
            got += n
        return True

    def _serve_loop(self) -> None:
        assert self._server_sock is not None
        is_v4 = self.feature_version >= 4
        item_bytes = WIRE_ITEM_BYTES_V4 if is_v4 else WIRE_ITEM_BYTES_V3
        header_buf = bytearray(8)
        body_buf = bytearray(256 * item_bytes)
        if is_v4:
            discrete_bytes = TILE_DISCRETE_PLANE_COUNT_V4 * TILE_KIND_COUNT
            tactical_end = discrete_bytes + TILE_TACTICAL_PLANE_COUNT_V4 * TILE_KIND_COUNT * 2
            scalar_end = tactical_end + SCALAR_FEATURE_COUNT_V4 * 4
        else:
            plane_bytes = TILE_PLANE_COUNT * TILE_KIND_COUNT
            scalar_end = plane_bytes + SCALAR_FEATURE_COUNT * 4

        while not self._stop.is_set():
            try:
                conn, _ = self._server_sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break

            with conn:
                if self.use_tcp:
                    try:
                        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    except OSError:
                        pass
                while not self._stop.is_set():
                    if not self._recv_exact(conn, 8, header_buf):
                        break
                    model_id, batch_size = struct.unpack_from("<II", header_buf, 0)
                    if batch_size == 0:
                        break
                    total_bytes = batch_size * item_bytes
                    if not self._recv_exact(conn, total_bytes, body_buf):
                        break

                    raw = np.frombuffer(body_buf, dtype=np.uint8, count=total_bytes).reshape(
                        batch_size, item_bytes
                    )
                    if is_v4:
                        planes_np = np.ascontiguousarray(raw[:, :discrete_bytes]).reshape(
                            batch_size, TILE_DISCRETE_PLANE_COUNT_V4, TILE_KIND_COUNT
                        )
                        tactical_np = np.ascontiguousarray(raw[:, discrete_bytes:tactical_end]).view("<u2").reshape(
                            batch_size, TILE_TACTICAL_PLANE_COUNT_V4, TILE_KIND_COUNT
                        )
                        scalars_np = np.ascontiguousarray(raw[:, tactical_end:scalar_end]).view("<f4").reshape(
                            batch_size, SCALAR_FEATURE_COUNT_V4
                        )
                        seq_np = np.ascontiguousarray(raw[:, scalar_end:]).reshape(
                            batch_size, EVENT_SEQUENCE_LENGTH_V4, 4
                        )
                    else:
                        planes_np = np.ascontiguousarray(raw[:, :plane_bytes]).reshape(
                            batch_size, TILE_PLANE_COUNT, TILE_KIND_COUNT
                        )
                        tactical_np = None
                        scalars_np = np.ascontiguousarray(raw[:, plane_bytes:scalar_end]).view("<f4").reshape(
                            batch_size, SCALAR_FEATURE_COUNT
                        )
                        seq_np = np.ascontiguousarray(raw[:, scalar_end:]).reshape(
                            batch_size, DISCARD_SEQUENCE_LENGTH, 3
                        )

                    with self._lock:
                        net = self._models.get(model_id, self._models[0])

                    with torch.inference_mode():
                        tp_u8 = torch.from_numpy(planes_np).to(self.device, non_blocking=True)
                        tac_u16 = (
                            torch.from_numpy(tactical_np.astype(np.int32, copy=False)).to(
                                self.device, non_blocking=True
                            )
                            if tactical_np is not None
                            else None
                        )
                        tp = assemble_tile_planes_gpu(tp_u8, tac_u16)
                        sc = torch.from_numpy(scalars_np).to(self.device, dtype=torch.float32, non_blocking=True)
                        seq_u8 = torch.from_numpy(seq_np).to(self.device, non_blocking=True)
                        ds = decode_discard_sequence_gpu(seq_u8)
                        with torch.autocast(
                            device_type=self.device.type,
                            dtype=self.amp_dtype,
                            enabled=self.amp_enabled and self.amp_dtype is not None,
                        ):
                            out = net(tp, sc, ds)

                        packed = torch.cat(
                            [
                                out["discard_logits"].float(),
                                out["claim_logits"].float(),
                                out["self_kong_logits"].float(),
                                out["hu_logits"].float(),
                                out["value_for_risk"].float().reshape(batch_size, 1),
                                out["qualifying_fan_value"].float().reshape(batch_size, 1),
                                out["opponent_tenpai_logits"].float(),
                                out["opponent_risk_logits"].float().reshape(batch_size, 3 * TILE_KIND_COUNT),
                            ],
                            dim=1,
                        )
                        resp_bytes = packed.contiguous().cpu().numpy().astype("<f4", copy=False).tobytes()

                    conn.sendall(resp_bytes)
                    self.total_batches += 1
                    self.total_items += batch_size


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


def apply_counterfactual_baseline(
    advantages: np.ndarray,
    values: np.ndarray,
    dones: np.ndarray,
    seat_baseline: np.ndarray,
    match_mode: np.ndarray,
    coef: float = 0.75,
) -> np.ndarray:
    """Subtract action-independent duplicate seat-luck residual (seat_baseline - V(s_0))
    from 1v3 duplicate episodes (match_mode > 0). Strictly zero-bias control variate."""
    if coef <= 0.0:
        return advantages.copy()
    adj = advantages.astype(np.float32, copy=True)
    n = int(adj.shape[0])
    ep_start = 0
    for t in range(n):
        if dones[t] > 0.5 or t == n - 1:
            if match_mode[ep_start] > 0:
                deal_luck_residual = float(seat_baseline[ep_start]) - float(values[ep_start])
                adj[ep_start : t + 1] -= np.float32(coef * deal_luck_residual)
            ep_start = t + 1
    return adj


def normalize_advantages_by_mode(advantages: np.ndarray, match_mode: np.ndarray | None) -> np.ndarray:
    """Normalize advantages separately for 4-seat self-play (mode=0) vs 1v3 (mode>0)
    to prevent cross-mode mean shift while keeping unit variance."""
    out = advantages.astype(np.float32, copy=True)
    if match_mode is None:
        return (out - float(out.mean())) / (float(out.std()) + 1e-8)
    for mask in (match_mode == 0, match_mode > 0):
        cnt = int(mask.sum())
        if cnt >= 32:
            sub = out[mask]
            out[mask] = (sub - float(sub.mean())) / (float(sub.std()) + 1e-8)
        elif cnt > 0:
            out[mask] = (out[mask] - float(out.mean())) / (float(out.std()) + 1e-8)
    return out


def compute_explained_variance(y_true: np.ndarray, y_pred: np.ndarray) -> float:
    var_y = float(np.var(y_true))
    if var_y < 1e-12:
        return 0.0
    return float(1.0 - np.var(y_true - y_pred) / var_y)


def load_rollout_shards(rollout_dir: Path) -> tuple[dict[str, np.ndarray], dict[str, Any]]:
    manifest = json.loads((rollout_dir / "manifest.json").read_text(encoding="utf-8"))
    n = int(manifest["num_steps"])
    if n <= 0:
        raise RuntimeError(f"Rollout produced 0 steps in {rollout_dir}")

    feature_version = int(manifest.get("feature_version", 3))
    is_v4 = feature_version >= 4 or int(manifest.get("tile_plane_count", TILE_PLANE_COUNT)) >= TILE_PLANE_COUNT_V4
    discrete_planes = TILE_DISCRETE_PLANE_COUNT_V4 if is_v4 else TILE_PLANE_COUNT
    scalar_count = SCALAR_FEATURE_COUNT_V4 if is_v4 else SCALAR_FEATURE_COUNT
    seq_len = int(manifest.get("discard_seq_len", EVENT_SEQUENCE_LENGTH_V4 if is_v4 else DISCARD_SEQUENCE_LENGTH))
    seq_cols = int(manifest.get("discard_seq_cols", 4 if is_v4 else 3))

    data: dict[str, np.ndarray] = {
        "tile_planes_u8": np.fromfile(rollout_dir / "tile_planes.bin", dtype=np.uint8).reshape(
            n, discrete_planes, TILE_KIND_COUNT
        ),
        "scalar_features": np.fromfile(rollout_dir / "scalar_features.bin", dtype="<f4").reshape(
            n, scalar_count
        ),
        "discard_seq_compact": np.fromfile(rollout_dir / "discard_seq.bin", dtype=np.uint8).reshape(
            n, seq_len, seq_cols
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
    if is_v4 and (rollout_dir / "tactical_planes.bin").is_file():
        data["tactical_planes_u16"] = np.fromfile(
            rollout_dir / "tactical_planes.bin", dtype="<u2"
        ).reshape(n, TILE_TACTICAL_PLANE_COUNT_V4, TILE_KIND_COUNT)
    if (rollout_dir / "opp_fan_threat.bin").is_file():
        data["opp_fan_threat"] = np.fromfile(
            rollout_dir / "opp_fan_threat.bin", dtype="<f4"
        ).reshape(n, 3)

    oracle_planes_path = rollout_dir / "oracle_tile_planes.bin"
    if oracle_planes_path.is_file():
        data["oracle_tile_planes_u8"] = np.fromfile(oracle_planes_path, dtype=np.uint8).reshape(
            n, ORACLE_TILE_PLANE_COUNT, TILE_KIND_COUNT
        )
        data["oracle_scalars"] = np.fromfile(
            rollout_dir / "oracle_scalars.bin", dtype="<f4"
        ).reshape(n, ORACLE_SCALAR_COUNT)
    if (rollout_dir / "seat_baseline.bin").is_file():
        data["seat_baseline"] = np.fromfile(
            rollout_dir / "seat_baseline.bin", dtype="<f4"
        ).reshape(n)
    if (rollout_dir / "match_mode.bin").is_file():
        data["match_mode"] = np.fromfile(
            rollout_dir / "match_mode.bin", dtype=np.uint8
        ).reshape(n)
    return data, manifest


def set_ppo_train_mode(model: nn.Module) -> None:
    """Enable training mode while keeping all Dropout deterministic so rollout/update log-probs align."""
    model.train()
    for module in model.modules():
        if isinstance(module, nn.Dropout):
            module.eval()
        elif hasattr(module, "dropout") and isinstance(module.dropout, float) and module.dropout > 0.0:
            module.dropout = 0.0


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
    use_external_critic: bool = False,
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
    if use_external_critic:
        # Keep actor's value_for_risk calibrated gently via aux_loss; OracleValueNet owns GAE critic loss.
        target_val = batch.get("outcome_value", returns)
        value_loss = F.huber_loss(values, target_val, delta=1.0)
    else:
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

        fan_threat_loss = torch.zeros_like(value_loss)
        if "opponent_fan_threat" in policy_outputs and "opp_fan_threat" in batch:
            threat_mask = batch["opp_risk_mask"]
            if torch.any(threat_mask):
                threat_err = F.huber_loss(
                    policy_outputs["opponent_fan_threat"].float(),
                    batch["opp_fan_threat"],
                    delta=1.0,
                    reduction="none",
                )
                fan_threat_loss = threat_err[threat_mask].mean()

        hu_log_p = F.log_softmax(policy_outputs["hu_logits"].float(), dim=-1)
        with torch.no_grad():
            ref_hu_log_p = F.log_softmax(ref_outputs["hu_logits"].float(), dim=-1)
        hu_kl = (torch.exp(hu_log_p) * (hu_log_p - ref_hu_log_p)).sum(dim=-1).clamp_min(0.0).mean()

        aux_loss = (
            (0.25 * value_loss if use_external_critic else 0.0)
            + 0.25 * fan_loss
            + 0.35 * qfan_loss
            + 0.5 * (tenpai_loss + risk_loss)
            + 0.25 * fan_threat_loss
            + 0.5 * hu_kl
        )
        vf_term = 0.0 if use_external_critic else vf_coef * value_loss
        total_loss = (
            policy_loss
            + vf_term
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
    model: nn.Module,
    model_config: ModelConfig,
    output_path: Path,
    checkpoint_label: Path,
    *,
    opset: int = 18,
    prefer_single_file: bool = True,
) -> None:
    """Export actor model (v3 LightweightActor or v4 GuobiaoTransformerActor) to ONNX + manifest.json."""
    output_path.parent.mkdir(parents=True, exist_ok=True)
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
                    dynamo=True,
                    external_data=False,
                )
                exported = True
            except TypeError:
                exported = False
        if not exported:
            torch.onnx.export(
                wrapper,
                dummy_inputs,
                tmp_out,
                input_names=INPUT_NAMES,
                output_names=OUTPUT_NAMES,
                opset_version=opset,
                dynamo=True,
            )

        if tmp_data.exists():
            try:
                import onnx

                proto = onnx.load(str(tmp_out), load_external_data=True)
                onnx.save_model(proto, str(output_path), save_as_external_data=False)
                tmp_out.unlink(missing_ok=True)
                tmp_data.unlink(missing_ok=True)
            except Exception:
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
            if not prefer_single_file and output_path.exists():
                output_path.unlink(missing_ok=True)
            if not prefer_single_file:
                tmp_out.unlink(missing_ok=True)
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
    model: nn.Module,
    model_config: ModelConfig,
    metadata: dict[str, Any],
    optimizer: torch.optim.Optimizer,
    iteration: int,
    best_arena_delta: float,
    metrics: dict[str, Any],
    *,
    oracle_critic: OracleValueNet | None = None,
    oracle_optimizer: torch.optim.Optimizer | None = None,
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.with_suffix(path.suffix + ".tmp")
    is_v4 = model_config.arch_version >= 4 or model_config.tile_plane_count >= TILE_PLANE_COUNT_V4
    payload: dict[str, Any] = {
        "model_state": model.state_dict(),
        "optimizer_state": optimizer.state_dict(),
        "model_config": model_config.to_dict(),
        "metadata": metadata,
        "iteration": iteration,
        "best_arena_delta": best_arena_delta,
        "metrics": metrics,
        "training_source": "ppo_v5" if is_v4 else "ppo_v4",
        "created_at_utc": datetime.now(UTC).isoformat(),
    }
    if oracle_critic is not None:
        payload["oracle_critic_state"] = oracle_critic.state_dict()
    if oracle_optimizer is not None:
        payload["oracle_optimizer_state"] = oracle_optimizer.state_dict()
    torch.save(payload, tmp_path)
    tmp_path.replace(path)


def load_init_checkpoint(path: Path, device: torch.device) -> tuple[nn.Module, ModelConfig, dict[str, Any]]:
    ckpt = torch.load(path, map_location=device, weights_only=False)
    model_config = ModelConfig.from_dict(ckpt.get("model_config", {}))
    model = build_model(model_config).to(device)
    model.load_state_dict(ckpt["model_state"], strict=True)
    metadata = ckpt.get("metadata", {})
    return model, model_config, metadata


def build_optimizer(
    model: nn.Module,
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
    warmup_iters: int,
    policy_lr: float,
    policy_lr_min: float,
    value_lr: float,
    oracle_optimizer: torch.optim.Optimizer | None = None,
    oracle_lr: float = 5e-4,
    oracle_lr_min: float = 1e-4,
) -> tuple[float, float]:
    if iteration <= warmup_iters:
        cur_policy_lr = 0.0
        cur_value_lr = value_lr
        cur_oracle_lr = oracle_lr
    else:
        denom = max(1, total_iterations - warmup_iters)
        progress = min(max((iteration - warmup_iters - 1) / denom, 0.0), 1.0)
        cosine = 0.5 * (1.0 + math.cos(math.pi * progress))
        cur_policy_lr = policy_lr_min + (policy_lr - policy_lr_min) * cosine
        cur_value_lr = policy_lr_min + (value_lr - policy_lr_min) * cosine
        cur_oracle_lr = oracle_lr_min + (oracle_lr - oracle_lr_min) * cosine

    for group in optimizer.param_groups:
        if group.get("name") == "value":
            group["lr"] = cur_value_lr
        else:
            group["lr"] = cur_policy_lr
    if oracle_optimizer is not None:
        for group in oracle_optimizer.param_groups:
            group["lr"] = cur_oracle_lr
    return cur_policy_lr, cur_oracle_lr if oracle_optimizer is not None else cur_value_lr


def run_rust_rollout(
    rollout_bin: Path,
    learner_model: str | Path,
    anchor_model: str | Path,
    pool_dir: Path | None,
    output_dir: Path,
    *,
    hands: int,
    seed: int,
    min_fan: int,
    threads: int,
    temperature: float,
    opp_temperature: float,
    self_play_ratio: float,
    anchor_ratio: float,
    duplicate_1v3: bool = False,
    infer_socket: str | Path | None = None,
    infer_batch: int = 64,
    pool_gpu_ids: list[int] | None = None,
    pool_gpu_weights: list[float] | None = None,
    feature_version: int = 3,
) -> None:
    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(rollout_bin),
        "--learner-model",
        str(learner_model),
        "--anchor-model",
        str(anchor_model),
        "--output-dir",
        str(output_dir),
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
        "--opp-temperature",
        f"{opp_temperature:.4f}",
        "--self-play-ratio",
        f"{self_play_ratio:.4f}",
        "--anchor-ratio",
        f"{anchor_ratio:.4f}",
        "--feature-version",
        str(4 if int(feature_version) >= 4 else 3),
    ]
    if duplicate_1v3:
        cmd.append("--duplicate-1v3")
    if infer_socket is not None:
        cmd.extend(["--infer-socket", str(infer_socket), "--infer-batch", str(infer_batch)])
        if pool_gpu_ids:
            cmd.extend(["--pool-gpu-ids", ",".join(str(x) for x in pool_gpu_ids)])
            if pool_gpu_weights and len(pool_gpu_weights) == len(pool_gpu_ids):
                cmd.extend(["--pool-gpu-weights", ",".join(f"{w:.4f}" for w in pool_gpu_weights)])
    elif pool_dir is not None and pool_dir.is_dir():
        cmd.extend(["--opponent-pool", str(pool_dir)])
    subprocess.run(cmd, check=True)


def run_arena_eval(
    arena_bin: Path,
    candidate_onnx: Path,
    baseline_onnx: Path,
    json_out: Path,
    *,
    deals: int,
    seed: int,
    min_fan: int,
    threads: int,
) -> dict[str, Any]:
    json_out.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(arena_bin),
        "--candidate",
        "fixed",
        "--baseline",
        "fixed",
        "--candidate-model",
        str(candidate_onnx),
        "--baseline-model",
        str(baseline_onnx),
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


@torch.no_grad()
def predict_oracle_values_gpu(
    oracle_critic: OracleValueNet,
    tile_planes_u8_gpu: torch.Tensor,
    oracle_planes_u8_gpu: torch.Tensor,
    scalar_features_gpu: torch.Tensor,
    oracle_scalars_gpu: torch.Tensor,
    discard_seq_compact_gpu: torch.Tensor,
    *,
    batch_size: int,
    device: torch.device,
    amp_enabled: bool,
    amp_dtype: torch.dtype | None,
    tactical_planes_u16_gpu: torch.Tensor | None = None,
) -> np.ndarray:
    oracle_critic.eval()
    n = int(tile_planes_u8_gpu.shape[0])
    preds = np.empty(n, dtype=np.float32)
    for start in range(0, n, batch_size):
        end = min(n, start + batch_size)
        tp = assemble_tile_planes_gpu(
            tile_planes_u8_gpu[start:end],
            tactical_planes_u16_gpu[start:end] if tactical_planes_u16_gpu is not None else None,
        )
        op = oracle_planes_u8_gpu[start:end].float().mul_(0.25)
        sc = scalar_features_gpu[start:end]
        os_ = oracle_scalars_gpu[start:end]
        ds = decode_discard_sequence_gpu(discard_seq_compact_gpu[start:end])
        with torch.autocast(
            device_type=device.type,
            dtype=amp_dtype,
            enabled=amp_enabled and amp_dtype is not None,
        ):
            v = oracle_critic(tp, op, sc, os_, ds)
        preds[start:end] = v.float().cpu().numpy()
    return preds


def run_ppo_epoch_updates(
    model: nn.Module,
    ref_model: nn.Module,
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
    oracle_critic: OracleValueNet | None = None,
    oracle_optimizer: torch.optim.Optimizer | None = None,
    oracle_epochs: int = 1,
    counterfactual_coef: float = 0.75,
    oracle_replay_buffer: OracleReplayBuffer | None = None,
    oracle_mc_mix: float = 0.85,
    oracle_subsample: float = 0.20,
) -> dict[str, float]:
    n = int(rollout["head_type"].shape[0])
    has_oracle = (
        oracle_critic is not None
        and oracle_optimizer is not None
        and "oracle_tile_planes_u8" in rollout
        and "oracle_scalars" in rollout
    )

    # Pre-stage compact rollout tensors on GPU once -> zero PCIe transfer overhead across epochs!
    tp_u8_gpu = torch.from_numpy(rollout["tile_planes_u8"]).to(device=device, non_blocking=True)
    tac_u16_gpu: torch.Tensor | None = None
    if "tactical_planes_u16" in rollout:
        tac_u16_gpu = torch.from_numpy(
            rollout["tactical_planes_u16"].astype(np.int32, copy=False)
        ).to(device=device, non_blocking=True)
    sc_gpu = torch.from_numpy(rollout["scalar_features"]).to(device=device, dtype=torch.float32, non_blocking=True)
    seq_u8_gpu = torch.from_numpy(rollout["discard_seq_compact"]).to(device=device, non_blocking=True)
    legal_mask_gpu = torch.from_numpy(rollout["legal_mask"]).to(device=device, non_blocking=True)
    head_type_gpu = torch.from_numpy(rollout["head_type"]).to(device=device, dtype=torch.long, non_blocking=True)
    action_idx_gpu = torch.from_numpy(rollout["action_idx"]).to(device=device, dtype=torch.long, non_blocking=True)
    old_log_prob_gpu = torch.from_numpy(rollout["old_log_prob"]).to(device=device, dtype=torch.float32, non_blocking=True)
    value_pred_gpu = torch.from_numpy(rollout["value_pred"]).to(device=device, dtype=torch.float32, non_blocking=True)
    outcome_val_gpu = torch.from_numpy(rollout["outcome_value"]).to(device=device, dtype=torch.float32, non_blocking=True)
    outcome_fan_gpu = torch.from_numpy(rollout["outcome_fan"]).to(device=device, dtype=torch.float32, non_blocking=True)
    outcome_qfan_gpu = torch.from_numpy(rollout["outcome_qfan"]).to(device=device, dtype=torch.float32, non_blocking=True)
    opp_tenpai_gpu = torch.from_numpy(rollout["opp_tenpai"]).to(device=device, dtype=torch.float32, non_blocking=True)
    opp_risk_gpu = torch.from_numpy(rollout["opp_risk"]).to(device=device, dtype=torch.float32, non_blocking=True)
    opp_risk_mask_gpu = torch.from_numpy(rollout["opp_risk_mask"]).to(device=device, non_blocking=True)
    opp_fan_threat_gpu: torch.Tensor | None = None
    if "opp_fan_threat" in rollout:
        opp_fan_threat_gpu = torch.from_numpy(rollout["opp_fan_threat"]).to(
            device=device, dtype=torch.float32, non_blocking=True
        )

    oracle_planes_u8_gpu: torch.Tensor | None = None
    oracle_scalars_gpu: torch.Tensor | None = None
    if has_oracle:
        assert oracle_critic is not None and oracle_optimizer is not None
        oracle_planes_u8_gpu = torch.from_numpy(rollout["oracle_tile_planes_u8"]).to(
            device=device, non_blocking=True
        )
        oracle_scalars_gpu = torch.from_numpy(rollout["oracle_scalars"]).to(
            device=device, dtype=torch.float32, non_blocking=True
        )
        critic_values_np = predict_oracle_values_gpu(
            oracle_critic,
            tp_u8_gpu,
            oracle_planes_u8_gpu,
            sc_gpu,
            oracle_scalars_gpu,
            seq_u8_gpu,
            batch_size=max(minibatch_size, 2048),
            device=device,
            amp_enabled=amp_enabled,
            amp_dtype=amp_dtype,
            tactical_planes_u16_gpu=tac_u16_gpu,
        )
    else:
        critic_values_np = rollout["value_pred"]

    advantages_raw, returns_np = compute_gae(
        rollout["reward"],
        critic_values_np,
        rollout["done"],
        gamma=gamma,
        gae_lambda=gae_lambda,
    )
    oracle_ev = compute_explained_variance(returns_np, critic_values_np)
    oracle_outcome_ev = compute_explained_variance(rollout["outcome_value"], critic_values_np)
    actor_ev = compute_explained_variance(returns_np, rollout["value_pred"])

    if "seat_baseline" in rollout and "match_mode" in rollout and counterfactual_coef > 0.0:
        advantages_adj = apply_counterfactual_baseline(
            advantages_raw,
            critic_values_np,
            rollout["done"],
            rollout["seat_baseline"],
            rollout["match_mode"],
            coef=counterfactual_coef,
        )
    else:
        advantages_adj = advantages_raw

    adv_std = float(advantages_adj.std())
    advantages_norm = normalize_advantages_by_mode(advantages_adj, rollout.get("match_mode"))

    advantages_gpu = torch.from_numpy(advantages_norm).to(device=device, dtype=torch.float32, non_blocking=True)
    returns_gpu = torch.from_numpy(returns_np).to(device=device, dtype=torch.float32, non_blocking=True)

    # 1. Train Asymmetric Oracle Critic (with subsampled multi-iter FIFO replay buffer to prevent hand memorization)
    oracle_vf_loss_sum = 0.0
    oracle_val_loss = 0.0
    oracle_batches = 0
    if has_oracle:
        assert oracle_critic is not None and oracle_optimizer is not None
        assert oracle_planes_u8_gpu is not None and oracle_scalars_gpu is not None
        mc_mix = 1.0 if critic_only else min(max(float(oracle_mc_mix), 0.0), 1.0)
        oracle_target_np = (
            mc_mix * rollout["outcome_value"].astype(np.float32, copy=False)
            + (1.0 - mc_mix) * returns_np.astype(np.float32, copy=False)
        ).astype(np.float32, copy=False)
        oracle_val_loss = float(
            F.huber_loss(
                torch.from_numpy(critic_values_np.astype(np.float32, copy=False)),
                torch.from_numpy(oracle_target_np),
                delta=1.0,
            ).item()
        )

        oracle_critic.train()
        oracle_mb = max(minibatch_size, 2048)
        if oracle_replay_buffer is not None:
            oracle_replay_buffer.push(rollout, oracle_target_np)
            buf = oracle_replay_buffer.merged()
            buf_n = int(buf["target_value"].shape[0])
            buf_has_tac = "tactical_planes_u16" in buf
            sub = float(oracle_subsample)
            if 0.0 < sub < 1.0:
                min_steps = min(buf_n, max(16, int(n * 0.5)))
                sample_n = min(buf_n, max(min_steps, int(buf_n * sub)))
            else:
                sample_n = buf_n
            for _ in range(max(1, oracle_epochs)):
                perm_np = rng.permutation(buf_n)[:sample_n]
                for start in range(0, sample_n, oracle_mb):
                    idx_np = perm_np[start : start + oracle_mb]
                    if idx_np.shape[0] < 16:
                        continue
                    tp_u8_b = torch.from_numpy(buf["tile_planes_u8"][idx_np]).to(device=device, non_blocking=True)
                    tac_b = (
                        torch.from_numpy(buf["tactical_planes_u16"][idx_np].astype(np.int32, copy=False)).to(
                            device=device, non_blocking=True
                        )
                        if buf_has_tac
                        else None
                    )
                    tp = assemble_tile_planes_gpu(tp_u8_b, tac_b)
                    op = torch.from_numpy(buf["oracle_tile_planes_u8"][idx_np]).to(
                        device=device, non_blocking=True
                    ).float().mul_(0.25)
                    sc = torch.from_numpy(buf["scalar_features"][idx_np]).to(
                        device=device, dtype=torch.float32, non_blocking=True
                    )
                    os_ = torch.from_numpy(buf["oracle_scalars"][idx_np]).to(
                        device=device, dtype=torch.float32, non_blocking=True
                    )
                    ds = decode_discard_sequence_gpu(
                        torch.from_numpy(buf["discard_seq_compact"][idx_np]).to(device=device, non_blocking=True)
                    )
                    target_b = torch.from_numpy(buf["target_value"][idx_np]).to(
                        device=device, dtype=torch.float32, non_blocking=True
                    )

                    oracle_optimizer.zero_grad(set_to_none=True)
                    with torch.autocast(
                        device_type=device.type,
                        dtype=amp_dtype,
                        enabled=amp_enabled and amp_dtype is not None,
                    ):
                        pred_v = oracle_critic(tp, op, sc, os_, ds).float()
                    o_loss = F.huber_loss(pred_v, target_b, delta=1.0)
                    if torch.isfinite(o_loss):
                        o_loss.backward()
                        torch.nn.utils.clip_grad_norm_(oracle_critic.parameters(), max_grad_norm)
                        oracle_optimizer.step()
                        oracle_vf_loss_sum += float(o_loss.item())
                        oracle_batches += 1
        else:
            oracle_target_gpu = torch.from_numpy(oracle_target_np).to(
                device=device, dtype=torch.float32, non_blocking=True
            )
            for _ in range(max(1, oracle_epochs)):
                perm_t = torch.randperm(n, device=device)
                for start in range(0, n, oracle_mb):
                    idx = perm_t[start : start + oracle_mb]
                    if idx.shape[0] < 16:
                        continue
                    tp = assemble_tile_planes_gpu(
                        tp_u8_gpu[idx],
                        tac_u16_gpu[idx] if tac_u16_gpu is not None else None,
                    )
                    op = oracle_planes_u8_gpu[idx].float().mul_(0.25)
                    sc = sc_gpu[idx]
                    os_ = oracle_scalars_gpu[idx]
                    ds = decode_discard_sequence_gpu(seq_u8_gpu[idx])
                    target_b = oracle_target_gpu[idx]

                    oracle_optimizer.zero_grad(set_to_none=True)
                    with torch.autocast(
                        device_type=device.type,
                        dtype=amp_dtype,
                        enabled=amp_enabled and amp_dtype is not None,
                    ):
                        pred_v = oracle_critic(tp, op, sc, os_, ds).float()
                    o_loss = F.huber_loss(pred_v, target_b, delta=1.0)
                    if torch.isfinite(o_loss):
                        o_loss.backward()
                        torch.nn.utils.clip_grad_norm_(oracle_critic.parameters(), max_grad_norm)
                        oracle_optimizer.step()
                        oracle_vf_loss_sum += float(o_loss.item())
                        oracle_batches += 1

    # 2. Train Actor Policy (and auxiliary heads) via Clipped PPO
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

    actor_epochs = 1 if (critic_only and has_oracle) else ppo_epochs
    for _epoch_idx in range(actor_epochs):
        perm = torch.from_numpy(rng.permutation(n)).to(device=device, dtype=torch.long)
        epoch_approx_kl = 0.0
        epoch_batches = 0
        for start in range(0, n, minibatch_size):
            idx = perm[start : start + minibatch_size]
            if idx.shape[0] < 16:
                continue

            tile_planes = assemble_tile_planes_gpu(
                tp_u8_gpu[idx],
                tac_u16_gpu[idx] if tac_u16_gpu is not None else None,
            )
            scalar_features = sc_gpu[idx]
            discard_sequence = decode_discard_sequence_gpu(seq_u8_gpu[idx])

            batch = {
                "legal_mask": legal_mask_gpu[idx],
                "head_type": head_type_gpu[idx],
                "action_idx": action_idx_gpu[idx],
                "old_log_prob": old_log_prob_gpu[idx],
                "value_pred": value_pred_gpu[idx],
                "advantages": advantages_gpu[idx],
                "returns": returns_gpu[idx],
                "outcome_value": outcome_val_gpu[idx],
                "outcome_fan": outcome_fan_gpu[idx],
                "outcome_qfan": outcome_qfan_gpu[idx],
                "opp_tenpai": opp_tenpai_gpu[idx],
                "opp_risk": opp_risk_gpu[idx],
                "opp_risk_mask": opp_risk_mask_gpu[idx],
            }
            if opp_fan_threat_gpu is not None:
                batch["opp_fan_threat"] = opp_fan_threat_gpu[idx]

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
                use_external_critic=has_oracle,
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
    result["oracle_value_loss"] = oracle_vf_loss_sum / max(1, oracle_batches)
    result["oracle_val_loss"] = oracle_val_loss
    result["oracle_ev"] = oracle_ev
    result["oracle_outcome_ev"] = oracle_outcome_ev
    result["oracle_buf_shards"] = float(oracle_replay_buffer.num_shards() if oracle_replay_buffer is not None else 1)
    result["actor_ev"] = actor_ev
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
    parser = argparse.ArgumentParser(description="Guobiao 8-fan Mahjong PPO Self-Play Trainer (v4/v5)")
    parser.add_argument("--init-checkpoint", type=Path, required=True)
    parser.add_argument(
        "--anchor-checkpoint",
        type=Path,
        default=None,
        help="Optional separate frozen anchor opponent for duplicate rollout & arena eval (defaults to --init-checkpoint).",
    )
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--rollout-bin", type=Path, required=True)
    parser.add_argument("--arena-bin", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, default=Path("/tmp/mahjong_ppo_work"))
    parser.add_argument("--iterations", type=int, default=200)
    parser.add_argument("--hands-per-iter", type=int, default=2048)
    parser.add_argument("--threads", type=int, default=max(1, (os.cpu_count() or 4)))
    parser.add_argument("--rollout-workers", type=int, default=96)
    parser.add_argument("--infer-batch", type=int, default=64)
    parser.add_argument("--min-fan", type=int, default=8)
    parser.add_argument("--temperature", type=float, default=0.85)
    parser.add_argument("--opp-temperature", type=float, default=0.85)
    parser.add_argument("--self-play-ratio", type=float, default=0.25)
    parser.add_argument("--anchor-ratio", type=float, default=0.50)
    parser.add_argument("--duplicate-1v3", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--oracle-critic", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--oracle-replay-iters", type=int, default=10)
    parser.add_argument("--oracle-mc-mix", type=float, default=0.85)
    parser.add_argument("--oracle-subsample", type=float, default=0.20)
    parser.add_argument("--oracle-channels", type=int, default=64)
    parser.add_argument("--oracle-dropout", type=float, default=0.25)
    parser.add_argument("--oracle-weight-decay", type=float, default=1e-2)
    parser.add_argument("--pfsp", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--gpu-rollout", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--counterfactual-coef", type=float, default=0.75)
    parser.add_argument("--critic-warmup-iters", type=int, default=8)
    parser.add_argument("--ppo-epochs", type=int, default=4)
    parser.add_argument("--oracle-epochs", type=int, default=1)
    parser.add_argument("--minibatch-size", type=int, default=4096)
    parser.add_argument("--lr", type=float, default=3e-5)
    parser.add_argument("--lr-min", type=float, default=5e-6)
    parser.add_argument("--value-lr", type=float, default=1.5e-4)
    parser.add_argument("--oracle-lr", type=float, default=1e-4)
    parser.add_argument("--oracle-lr-min", type=float, default=3e-5)
    parser.add_argument("--weight-decay", type=float, default=1e-4)
    parser.add_argument("--gamma", type=float, default=0.995)
    parser.add_argument("--gae-lambda", type=float, default=0.95)
    parser.add_argument("--clip-eps", type=float, default=0.15)
    parser.add_argument("--value-clip-eps", type=float, default=0.25)
    parser.add_argument("--vf-coef", type=float, default=0.50)
    parser.add_argument("--kl-coef", type=float, default=0.015)
    parser.add_argument("--kl-coef-min", type=float, default=0.004)
    parser.add_argument("--ent-coef", type=float, default=0.008)
    parser.add_argument("--ent-floor", type=float, default=0.38)
    parser.add_argument("--aux-coef", type=float, default=0.10)
    parser.add_argument("--target-kl", type=float, default=0.03)
    parser.add_argument("--max-grad-norm", type=float, default=0.5)
    parser.add_argument("--eval-interval", type=int, default=20)
    parser.add_argument("--eval-deals", type=int, default=400)
    parser.add_argument("--pool-interval", type=int, default=10)
    parser.add_argument("--pool-size", type=int, default=8)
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

    use_gpu_rollout = bool(args.gpu_rollout and device.type == "cuda")

    args.output_dir.mkdir(parents=True, exist_ok=True)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    pool_dir = args.output_dir / "pool"
    eval_dir = args.output_dir / "eval"
    pool_dir.mkdir(parents=True, exist_ok=True)
    eval_dir.mkdir(parents=True, exist_ok=True)

    ref_model, model_config, metadata = load_init_checkpoint(args.init_checkpoint, device)
    ref_model.eval()
    for p in ref_model.parameters():
        p.requires_grad_(False)

    feature_version = (
        4
        if (model_config.arch_version >= 4 or model_config.tile_plane_count >= TILE_PLANE_COUNT_V4)
        else 3
    )
    trainer_tag = "PPO v5" if feature_version >= 4 else "PPO v4"

    if args.anchor_checkpoint is not None and args.anchor_checkpoint.resolve() != args.init_checkpoint.resolve():
        anchor_model, anchor_config, _ = load_init_checkpoint(args.anchor_checkpoint, device)
        anchor_model.eval()
        for p in anchor_model.parameters():
            p.requires_grad_(False)
        anchor_label = args.anchor_checkpoint
    else:
        anchor_model = ref_model
        anchor_config = model_config
        anchor_label = args.init_checkpoint

    print(
        f"{trainer_tag} Init | feat=v{feature_version} arch=v{model_config.arch_version} "
        f"device={device} amp={amp_dtype_name(amp_cfg)} "
        f"gpu_rollout={use_gpu_rollout} oracle_critic={args.oracle_critic}(buf={args.oracle_replay_iters}) "
        f"pfsp={args.pfsp} dup1v3={args.duplicate_1v3} "
        f"hands/iter={args.hands_per_iter} mb={args.minibatch_size} iters={args.iterations}",
        flush=True,
    )

    anchor_onnx = args.work_dir / f"sft_v{feature_version}_anchor.onnx"
    export_onnx_checkpoint(anchor_model, anchor_config, anchor_onnx, anchor_label, prefer_single_file=True)

    latest_ckpt = args.output_dir / "latest_ppo.pt"
    start_iter = 1
    best_arena_delta = float("-inf")

    model = build_model(model_config).to(device)
    optimizer = build_optimizer(model, args.lr, args.value_lr, args.weight_decay)

    oracle_critic: OracleValueNet | None = None
    oracle_optimizer: torch.optim.Optimizer | None = None
    oracle_replay_buffer: OracleReplayBuffer | None = None
    if args.oracle_critic:
        oracle_critic = OracleValueNet(
            actor_tile_planes=model_config.tile_plane_count,
            oracle_tile_planes=ORACLE_TILE_PLANE_COUNT,
            actor_scalars=model_config.scalar_feature_count,
            oracle_scalars=ORACLE_SCALAR_COUNT,
            event_feature_count=model_config.discard_event_feature_count,
            channels=args.oracle_channels,
            dropout=args.oracle_dropout,
        ).to(device)
        oracle_optimizer = torch.optim.AdamW(
            oracle_critic.parameters(),
            lr=args.oracle_lr,
            weight_decay=args.oracle_weight_decay,
        )
        oracle_replay_buffer = OracleReplayBuffer(max_iters=args.oracle_replay_iters)

    if latest_ckpt.is_file():
        saved = torch.load(latest_ckpt, map_location=device, weights_only=False)
        model.load_state_dict(saved["model_state"], strict=True)
        if "optimizer_state" in saved:
            optimizer.load_state_dict(saved["optimizer_state"])
        if oracle_critic is not None and "oracle_critic_state" in saved:
            oracle_critic.load_state_dict(saved["oracle_critic_state"], strict=True)
        if oracle_optimizer is not None and "oracle_optimizer_state" in saved:
            oracle_optimizer.load_state_dict(saved["oracle_optimizer_state"])
        start_iter = int(saved.get("iteration", 0)) + 1
        best_arena_delta = float(saved.get("best_arena_delta", float("-inf")))
        print(
            f"Resumed from {latest_ckpt} at iter={start_iter} best_arena_delta={best_arena_delta:+.3f}",
            flush=True,
        )
    else:
        model.load_state_dict(ref_model.state_dict(), strict=True)
        print(f"Initialized learner weights from {args.init_checkpoint}", flush=True)

    gpu_server: GpuInferServer | None = None
    infer_endpoint: str | None = None
    infer_socket_path = args.work_dir / "gpu_infer.sock"
    if use_gpu_rollout:
        gpu_server = GpuInferServer(
            infer_socket_path if os.name == "posix" else None,
            device=device,
            amp_enabled=amp_cfg.enabled,
            amp_dtype=amp_cfg.dtype,
            learner_model=model,
            ref_model=anchor_model,
            max_pool_models=args.pool_size,
            feature_version=feature_version,
        )
        infer_endpoint = gpu_server.start()
        print(f"Started GPU batched inference server (v{feature_version}) at {infer_endpoint}", flush=True)

    current_onnx = args.work_dir / "ppo_current.onnx"
    rollout_dir = args.work_dir / "rollout_latest"
    metrics_path = args.output_dir / "ppo_metrics.jsonl"
    prev_entropy = 0.50

    try:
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
                oracle_optimizer=oracle_optimizer,
                oracle_lr=args.oracle_lr,
                oracle_lr_min=args.oracle_lr_min,
            )
            progress = min(max((iteration - 1) / max(1, args.iterations - 1), 0.0), 1.0)
            cur_kl_coef = args.kl_coef_min + (args.kl_coef - args.kl_coef_min) * 0.5 * (
                1.0 + math.cos(math.pi * progress)
            )
            # Adaptive entropy floor protection: gently boost ent_coef if entropy drops below ent_floor
            cur_ent_coef = args.ent_coef
            if not critic_only and args.ent_floor > 0.0 and prev_entropy < args.ent_floor:
                deficit = min(1.0, (args.ent_floor - prev_entropy) / max(0.05, args.ent_floor))
                cur_ent_coef = args.ent_coef * (1.0 + 3.0 * deficit)

            t_exp0 = time.perf_counter()
            if gpu_server is not None:
                model.eval()
                export_secs = 0.0
            else:
                export_onnx_checkpoint(model, model_config, current_onnx, latest_ckpt)
                export_secs = time.perf_counter() - t_exp0

            t_roll0 = time.perf_counter()
            if gpu_server is not None:
                if args.pfsp:
                    pool_ids, pool_weights = gpu_server.pool_gpu_ids_and_weights()
                else:
                    pool_ids, pool_weights = gpu_server.pool_gpu_ids(), None
                run_rust_rollout(
                    args.rollout_bin,
                    "gpu:0",
                    "gpu:1",
                    None,
                    rollout_dir,
                    hands=args.hands_per_iter,
                    seed=args.seed * 100_000 + iteration * 997,
                    min_fan=args.min_fan,
                    threads=args.rollout_workers,
                    temperature=args.temperature,
                    opp_temperature=args.opp_temperature,
                    self_play_ratio=args.self_play_ratio,
                    anchor_ratio=args.anchor_ratio,
                    duplicate_1v3=args.duplicate_1v3,
                    infer_socket=infer_endpoint,
                    infer_batch=args.infer_batch,
                    pool_gpu_ids=pool_ids,
                    pool_gpu_weights=pool_weights,
                    feature_version=feature_version,
                )
            else:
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
                    opp_temperature=args.opp_temperature,
                    self_play_ratio=args.self_play_ratio,
                    anchor_ratio=args.anchor_ratio,
                    duplicate_1v3=args.duplicate_1v3,
                    feature_version=feature_version,
                )
            rollout_secs = time.perf_counter() - t_roll0

            rollout_data, manifest = load_rollout_shards(rollout_dir)
            if gpu_server is not None and args.pfsp:
                gpu_server.update_pool_pfsp(manifest.get("pool_model_mean_deltas"))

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
                ent_coef=cur_ent_coef,
                aux_coef=args.aux_coef,
                temperature=args.temperature,
                target_kl=args.target_kl,
                max_grad_norm=args.max_grad_norm,
                critic_only=critic_only,
                rng=np_rng,
                oracle_critic=oracle_critic,
                oracle_optimizer=oracle_optimizer,
                oracle_epochs=args.oracle_epochs,
                counterfactual_coef=args.counterfactual_coef,
                oracle_replay_buffer=oracle_replay_buffer,
                oracle_mc_mix=args.oracle_mc_mix,
                oracle_subsample=args.oracle_subsample,
            )
            update_secs = time.perf_counter() - t_upd0
            prev_entropy = update_stats["entropy"]

            if iteration == start_iter and update_stats["first_logp_diff_mean"] > 0.02:
                print(
                    f"WARNING: Rollout vs PyTorch log-prob parity drift detected! "
                    f"mean={update_stats['first_logp_diff_mean']:.5f} "
                    f"max={update_stats['first_logp_diff_max']:.5f}",
                    file=sys.stderr,
                    flush=True,
                )

            if args.pool_interval > 0 and iteration % args.pool_interval == 0 and not critic_only:
                if gpu_server is not None:
                    snap_id = gpu_server.add_pool_snapshot(model)
                    print(f"  -> Added GPU opponent pool snapshot gpu:{snap_id} (pool={len(gpu_server.pool_gpu_ids())})", flush=True)
                else:
                    snap_path = pool_dir / f"snap_iter_{iteration:04d}.onnx"
                    export_onnx_checkpoint(model, model_config, snap_path, latest_ckpt)
                    prune_opponent_pool(pool_dir, args.pool_size)

            arena_record: dict[str, Any] | None = None
            if args.eval_interval > 0 and (
                iteration % args.eval_interval == 0 or iteration == args.iterations
            ):
                eval_onnx = args.work_dir / "ppo_eval.onnx"
                export_onnx_checkpoint(model, model_config, eval_onnx, latest_ckpt, prefer_single_file=True)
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
                    "open_meld_rate": float(cand.get("open_meld_hands", 0)) / cand_hands,
                    "avg_win_fan": float(cand.get("total_win_fan", 0)) / max(1, int(cand.get("wins", 0))),
                }
                print(
                    f"[EVAL iter={iteration:04d}] vs Anchor_v{feature_version} ({args.eval_deals} deals): "
                    f"delta={delta:+.3f} +- {ci95:.3f} (t={t_stat:+.2f}) "
                    f"W/T/L={arena_record['deals_won']}/{arena_record['deals_tied']}/{arena_record['deals_lost']} "
                    f"win={arena_record['win_rate']*100:.2f}% deal_in={arena_record['deal_in_rate']*100:.2f}% "
                    f"open={arena_record['open_meld_rate']*100:.1f}% fan={arena_record['avg_win_fan']:.2f}",
                    flush=True,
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
                        oracle_critic=oracle_critic,
                        oracle_optimizer=oracle_optimizer,
                    )
                    export_onnx_checkpoint(
                        model,
                        model_config,
                        best_onnx,
                        best_ckpt,
                        prefer_single_file=True,
                    )
                    print(f"  -> Saved NEW BEST PPO model to {best_onnx} (delta={delta:+.3f})", flush=True)

            iter_secs = time.perf_counter() - iter_t0
            record = {
                "iteration": iteration,
                "critic_only": critic_only,
                "policy_lr": cur_policy_lr,
                "value_lr": cur_value_lr,
                "kl_coef": cur_kl_coef,
                "ent_coef": cur_ent_coef,
                "steps": manifest["num_steps"],
                "episodes": manifest["num_episodes"],
                "rollout_mean_score": manifest["mean_score_delta"],
                "rollout_dup_sft_delta": manifest.get("dup_sft_mean_delta", 0.0),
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
                oracle_critic=oracle_critic,
                oracle_optimizer=oracle_optimizer,
            )

            phase = "CRITIC" if critic_only else "PPO"
            vram_gb = (
                torch.cuda.max_memory_allocated(device) / (1024**3)
                if device.type == "cuda"
                else 0.0
            )
            print(
                f"[{phase:6s} {iteration:04d}/{args.iterations}] "
                f"steps={manifest['num_steps']:6d} ({iter_secs:4.1f}s: roll={rollout_secs:.1f}s upd={update_secs:.1f}s) | "
                f"dup_sft={manifest.get('dup_sft_mean_delta', 0.0):+.2f} "
                f"pi={update_stats['policy_loss']:+.4f} "
                f"ovf={update_stats['oracle_value_loss']:.4f}/{update_stats['oracle_val_loss']:.4f}(EV={update_stats['oracle_ev']:+.2f}) "
                f"kl={update_stats['kl_to_sft']:.4f} ent={update_stats['entropy']:.3f} "
                f"clip={update_stats['clip_frac']:.3f} logp={update_stats['first_logp_diff_mean']:.5f} vram={vram_gb:.1f}G",
                flush=True,
            )
    finally:
        if gpu_server is not None:
            gpu_server.stop()


if __name__ == "__main__":
    main()
