from __future__ import annotations

import json
import socket
import struct
import sys
from pathlib import Path

import numpy as np
import pytest

RL_DIR = Path(__file__).resolve().parents[1]
SFT_DIR = Path(__file__).resolve().parents[2] / "sft"
for p in (RL_DIR, SFT_DIR):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))


def test_decode_event_sequence_v4_gpu_matches_cpu() -> None:
    torch = pytest.importorskip("torch")
    from dataset import EVENT_SEQUENCE_LENGTH_V4, decode_event_sequence_v4_batch
    from ppo_train import decode_discard_sequence_gpu, decode_event_sequence_v4_gpu

    rng = np.random.default_rng(2026)
    bsz = 12
    compact = np.zeros((bsz, EVENT_SEQUENCE_LENGTH_V4, 4), dtype=np.uint8)
    for b in range(bsz):
        length = int(rng.integers(0, EVENT_SEQUENCE_LENGTH_V4 + 1))
        if length > 0:
            start = EVENT_SEQUENCE_LENGTH_V4 - length
            compact[b, start:, 0] = rng.integers(0, 35, size=length, dtype=np.uint8)
            compact[b, start:, 1] = rng.integers(1, 5, size=length, dtype=np.uint8)
            compact[b, start:, 2] = rng.integers(1, 8, size=length, dtype=np.uint8)
            compact[b, EVENT_SEQUENCE_LENGTH_V4 - 1, 3] = 1

    cpu_out = decode_event_sequence_v4_batch(compact)
    gpu_out = decode_event_sequence_v4_gpu(torch.from_numpy(compact))
    auto_out = decode_discard_sequence_gpu(torch.from_numpy(compact))
    assert gpu_out.shape == (bsz, EVENT_SEQUENCE_LENGTH_V4, 48)
    assert torch.allclose(cpu_out, gpu_out, atol=1e-7)
    assert torch.allclose(cpu_out, auto_out, atol=1e-7)


def test_oracle_replay_buffer_fifo_and_merge() -> None:
    from ppo_train import OracleReplayBuffer

    buf = OracleReplayBuffer(max_iters=3)
    for it in range(5):
        n = 4 + it
        rollout = {
            "tile_planes_u8": np.full((n, 30, 34), it, dtype=np.uint8),
            "tactical_planes_u16": np.full((n, 4, 34), it * 100, dtype="<u2"),
            "oracle_tile_planes_u8": np.zeros((n, 8, 34), dtype=np.uint8),
            "scalar_features": np.zeros((n, 26), dtype=np.float32),
            "oracle_scalars": np.zeros((n, 12), dtype=np.float32),
            "discard_seq_compact": np.zeros((n, 128, 4), dtype=np.uint8),
        }
        targets = np.full(n, float(it), dtype=np.float32)
        buf.push(rollout, targets)

    assert buf.num_shards() == 3
    # Keeps iterations 2, 3, 4 -> 6 + 7 + 8 = 21 items
    assert len(buf) == 21
    merged = buf.merged()
    assert merged["tile_planes_u8"].shape == (21, 30, 34)
    assert merged["tactical_planes_u16"].shape == (21, 4, 34)
    assert merged["target_value"].shape == (21,)
    assert merged["target_value"][0] == pytest.approx(2.0)
    assert merged["target_value"][-1] == pytest.approx(4.0)


def test_compute_pfsp_weights_prioritizes_harder_opponents() -> None:
    from ppo_train import compute_pfsp_weights

    ids = [2, 3, 4]
    # Learner loses badly to 2 (-12), is even with 3 (0), crushes 4 (+12)
    weights = compute_pfsp_weights(ids, {2: -12.0, 3: 0.0, 4: 12.0})
    assert len(weights) == 3
    assert weights[0] > weights[1] > weights[2] > 0.09


def test_v4_gpu_infer_server_wire_protocol_roundtrip() -> None:
    torch = pytest.importorskip("torch")
    from model import GuobiaoTransformerActor, ModelConfig
    from ppo_train import (
        WIRE_ITEM_BYTES_V4,
        WIRE_RESP_FLOATS,
        GpuInferServer,
        assemble_tile_planes_gpu,
        decode_event_sequence_v4_gpu,
    )

    cfg = ModelConfig(
        tile_plane_count=34,
        scalar_feature_count=26,
        discard_sequence_length=128,
        discard_event_feature_count=48,
        channels=64,
        arch_version=4,
        transformer_d_model=64,
        transformer_heads=4,
        transformer_layers=1,
    )
    model = GuobiaoTransformerActor(cfg).eval()
    ref = GuobiaoTransformerActor(cfg).eval()

    srv = GpuInferServer(
        None,
        device=torch.device("cpu"),
        amp_enabled=False,
        amp_dtype=None,
        learner_model=model,
        ref_model=ref,
        use_tcp=True,
        feature_version=4,
    )
    endpoint = srv.start()
    port = int(endpoint.rsplit(":", 1)[1])
    try:
        bsz = 3
        rng = np.random.default_rng(19)
        planes_u8 = rng.integers(0, 5, size=(bsz, 30, 34), dtype=np.uint8)
        tactical_u16 = rng.integers(0, 1001, size=(bsz, 4, 34), dtype="<u2")
        scalars = rng.standard_normal((bsz, 26)).astype("<f4")
        seq_u8 = np.zeros((bsz, 128, 4), dtype=np.uint8)
        seq_u8[:, -1, 0] = 7
        seq_u8[:, -1, 1] = 1
        seq_u8[:, -1, 2] = 2
        seq_u8[:, -1, 3] = 1

        frame = bytearray(struct.pack("<II", 0, bsz))
        for i in range(bsz):
            item = (
                planes_u8[i].tobytes()
                + tactical_u16[i].tobytes()
                + scalars[i].tobytes()
                + seq_u8[i].tobytes()
            )
            assert len(item) == WIRE_ITEM_BYTES_V4
            frame.extend(item)

        with socket.create_connection(("127.0.0.1", port), timeout=5.0) as cli:
            cli.sendall(frame)
            need = bsz * WIRE_RESP_FLOATS * 4
            buf = bytearray()
            while len(buf) < need:
                chunk = cli.recv(need - len(buf))
                assert chunk
                buf.extend(chunk)
            cli.sendall(struct.pack("<II", 0, 0))

        resp = np.frombuffer(buf, dtype="<f4").reshape(bsz, WIRE_RESP_FLOATS)
        with torch.no_grad():
            tp = assemble_tile_planes_gpu(
                torch.from_numpy(planes_u8),
                torch.from_numpy(tactical_u16.astype(np.int32)),
            )
            expected = model(
                tp,
                torch.from_numpy(scalars),
                decode_event_sequence_v4_gpu(torch.from_numpy(seq_u8)),
            )
        assert np.allclose(resp[:, :34], expected["discard_logits"].numpy(), atol=1e-5)
        assert np.allclose(resp[:, 34:41], expected["claim_logits"].numpy(), atol=1e-5)
        assert np.allclose(resp[:, 46], expected["value_for_risk"].squeeze(-1).numpy(), atol=1e-5)
    finally:
        srv.stop()


def test_v4_ppo_epoch_update_parity_and_oracle_buffer(tmp_path: Path) -> None:
    torch = pytest.importorskip("torch")
    from model import GuobiaoTransformerActor, ModelConfig
    from ppo_train import (
        HEAD_DISCARD,
        ORACLE_SCALAR_COUNT,
        ORACLE_TILE_PLANE_COUNT,
        OracleReplayBuffer,
        OracleValueNet,
        assemble_tile_planes_gpu,
        build_optimizer,
        decode_event_sequence_v4_gpu,
        eval_multi_head_policy,
        load_rollout_shards,
        run_ppo_epoch_updates,
    )

    torch.manual_seed(7)
    cfg = ModelConfig(
        tile_plane_count=34,
        scalar_feature_count=26,
        discard_sequence_length=128,
        discard_event_feature_count=48,
        channels=64,
        arch_version=4,
        transformer_d_model=64,
        transformer_heads=4,
        transformer_layers=1,
    )
    model = GuobiaoTransformerActor(cfg)
    ref = GuobiaoTransformerActor(cfg)
    ref.load_state_dict(model.state_dict())
    ref.eval()
    model.eval()

    n = 32
    rng = np.random.default_rng(7)
    planes_u8 = rng.integers(0, 5, size=(n, 30, 34), dtype=np.uint8)
    tactical_u16 = rng.integers(0, 1001, size=(n, 4, 34), dtype="<u2")
    scalars = rng.standard_normal((n, 26)).astype("<f4")
    seq_u8 = np.zeros((n, 128, 4), dtype=np.uint8)
    seq_u8[:, -2:, 0] = rng.integers(1, 35, size=(n, 2), dtype=np.uint8)
    seq_u8[:, -2:, 1] = rng.integers(1, 5, size=(n, 2), dtype=np.uint8)
    seq_u8[:, -2:, 2] = rng.integers(1, 8, size=(n, 2), dtype=np.uint8)
    seq_u8[:, -1, 3] = 1
    legal_mask = np.ones((n, 34), dtype=np.uint8)
    head_type = np.full(n, HEAD_DISCARD, dtype=np.uint8)
    action_idx = rng.integers(0, 34, size=n, dtype=np.uint8)

    with torch.no_grad():
        tp = assemble_tile_planes_gpu(
            torch.from_numpy(planes_u8),
            torch.from_numpy(tactical_u16.astype(np.int32)),
        )
        out_eval = model(tp, torch.from_numpy(scalars), decode_event_sequence_v4_gpu(torch.from_numpy(seq_u8)))
        old_logp, _, _ = eval_multi_head_policy(
            out_eval,
            torch.from_numpy(head_type).long(),
            torch.from_numpy(legal_mask).bool(),
            torch.from_numpy(action_idx).long(),
            temperature=0.85,
        )

    # Round-trip through v4 binary shards
    planes_u8.tofile(tmp_path / "tile_planes.bin")
    tactical_u16.tofile(tmp_path / "tactical_planes.bin")
    scalars.tofile(tmp_path / "scalar_features.bin")
    seq_u8.tofile(tmp_path / "discard_seq.bin")
    legal_mask.tofile(tmp_path / "legal_mask.bin")
    head_type.tofile(tmp_path / "head_type.bin")
    action_idx.tofile(tmp_path / "action_idx.bin")
    old_logp.numpy().astype("<f4").tofile(tmp_path / "old_log_prob.bin")
    out_eval["value_for_risk"].squeeze(-1).numpy().astype("<f4").tofile(tmp_path / "value_pred.bin")
    rewards = np.zeros(n, dtype="<f4")
    dones = np.zeros(n, dtype=np.uint8)
    dones[15] = 1
    dones[31] = 1
    rewards[15] = 0.5
    rewards[31] = -0.5
    rewards.tofile(tmp_path / "reward.bin")
    dones.tofile(tmp_path / "done.bin")
    outcome_val = np.concatenate([np.full(16, 0.5, dtype="<f4"), np.full(16, -0.5, dtype="<f4")])
    outcome_val.tofile(tmp_path / "outcome_value.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "outcome_fan.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "outcome_qfan.bin")
    np.zeros((n, 3), dtype=np.uint8).tofile(tmp_path / "opp_tenpai.bin")
    np.zeros((n, 3, 34), dtype=np.uint8).tofile(tmp_path / "opp_risk.bin")
    np.ones((n, 3), dtype=np.uint8).tofile(tmp_path / "opp_risk_mask.bin")
    np.full((n, 3), 0.3, dtype="<f4").tofile(tmp_path / "opp_fan_threat.bin")
    rng.integers(0, 5, size=(n, ORACLE_TILE_PLANE_COUNT, 34), dtype=np.uint8).tofile(
        tmp_path / "oracle_tile_planes.bin"
    )
    rng.standard_normal((n, ORACLE_SCALAR_COUNT)).astype("<f4").tofile(tmp_path / "oracle_scalars.bin")
    (tmp_path / "manifest.json").write_text(
        json.dumps({"num_steps": n, "feature_version": 4, "tile_plane_count": 34}),
        encoding="utf-8",
    )

    rollout, manifest = load_rollout_shards(tmp_path)
    assert manifest["feature_version"] == 4
    assert rollout["tactical_planes_u16"].shape == (n, 4, 34)
    assert rollout["opp_fan_threat"].shape == (n, 3)

    oracle = OracleValueNet(
        actor_tile_planes=34,
        oracle_tile_planes=ORACLE_TILE_PLANE_COUNT,
        actor_scalars=26,
        oracle_scalars=ORACLE_SCALAR_COUNT,
        event_feature_count=48,
        channels=64,
    )
    opt = build_optimizer(model, policy_lr=1e-4, value_lr=2e-4, weight_decay=1e-4)
    oracle_opt = torch.optim.AdamW(oracle.parameters(), lr=1e-3)
    buf = OracleReplayBuffer(max_iters=3)

    stats = run_ppo_epoch_updates(
        model,
        ref,
        opt,
        rollout,
        torch.device("cpu"),
        amp_enabled=False,
        amp_dtype=None,
        gamma=0.995,
        gae_lambda=0.95,
        ppo_epochs=1,
        minibatch_size=16,
        clip_eps=0.15,
        value_clip_eps=0.25,
        vf_coef=0.5,
        kl_coef=0.015,
        ent_coef=0.008,
        aux_coef=0.1,
        temperature=0.85,
        target_kl=0.03,
        max_grad_norm=0.5,
        critic_only=False,
        rng=np.random.default_rng(99),
        oracle_critic=oracle,
        oracle_optimizer=oracle_opt,
        oracle_epochs=1,
        oracle_replay_buffer=buf,
        oracle_subsample=0.5,
    )
    assert stats["first_logp_diff_max"] < 1e-4
    assert np.isfinite(stats["loss"])
    assert np.isfinite(stats["oracle_value_loss"])
    assert np.isfinite(stats["oracle_val_loss"])
    assert stats["oracle_buf_shards"] == 1.0
