from __future__ import annotations

import json
import sys
from pathlib import Path

import numpy as np
import pytest

RL_DIR = Path(__file__).resolve().parents[1]
SFT_DIR = Path(__file__).resolve().parents[2] / "sft"
for p in (RL_DIR, SFT_DIR):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))


def test_compute_gae_respects_episode_boundaries() -> None:
    from ppo_train import compute_gae

    rewards = np.array([0.0, 1.0, 0.0, -0.5], dtype=np.float32)
    values = np.array([0.2, 0.4, 0.1, -0.1], dtype=np.float32)
    dones = np.array([0, 1, 0, 1], dtype=np.uint8)

    adv, ret = compute_gae(rewards, values, dones, gamma=0.99, gae_lambda=0.95)

    # Episode 1 terminal step t=1: delta = 1.0 - 0.4 = 0.6
    assert adv[1] == pytest.approx(0.6, abs=1e-5)
    assert ret[1] == pytest.approx(1.0, abs=1e-5)
    # Episode 1 step t=0: delta = 0 + 0.99*0.4 - 0.2 = 0.196; adv = 0.196 + 0.99*0.95*0.6
    expected_adv0 = 0.196 + 0.99 * 0.95 * 0.6
    assert adv[0] == pytest.approx(expected_adv0, abs=1e-5)
    # Episode 2 must not leak into episode 1
    assert adv[3] == pytest.approx(-0.4, abs=1e-5)
    assert ret[3] == pytest.approx(-0.5, abs=1e-5)


def test_multi_head_policy_and_zero_kl_against_identical_ref() -> None:
    torch = pytest.importorskip("torch")
    from model import LightweightActor, ModelConfig
    from ppo_train import (
        HEAD_CLAIM,
        HEAD_DISCARD,
        HEAD_SELF_KONG,
        compute_ppo_minibatch_losses,
        eval_multi_head_policy,
        set_ppo_train_mode,
    )

    cfg = ModelConfig(channels=32)
    model = LightweightActor(cfg)
    ref = LightweightActor(cfg)
    ref.load_state_dict(model.state_dict())
    set_ppo_train_mode(model)
    ref.eval()

    bsz = 3
    tp = torch.rand(bsz, 24, 34)
    sc = torch.rand(bsz, 18)
    ds = torch.zeros(bsz, 32, 40)

    out1 = model(tp, sc, ds)
    out2 = ref(tp, sc, ds)

    # With Dropout frozen in set_ppo_train_mode, train forward matches eval forward exactly
    assert torch.allclose(out1["discard_logits"], out2["discard_logits"], atol=1e-5)

    head_type = torch.tensor([HEAD_DISCARD, HEAD_CLAIM, HEAD_SELF_KONG], dtype=torch.long)
    legal_mask = torch.zeros(bsz, 34, dtype=torch.bool)
    legal_mask[0, [0, 5, 12]] = True
    legal_mask[1, [0, 2, 4]] = True
    legal_mask[2, [0, 1]] = True
    action_idx = torch.tensor([5, 2, 1], dtype=torch.long)

    old_logp, ent, _ = eval_multi_head_policy(out2, head_type, legal_mask, action_idx)
    assert torch.all(ent > 0.0)

    batch = {
        "head_type": head_type,
        "legal_mask": legal_mask,
        "action_idx": action_idx,
        "old_log_prob": old_logp.detach(),
        "value_pred": out2["value_for_risk"].squeeze(-1).detach(),
        "advantages": torch.tensor([1.0, -0.5, 0.25]),
        "returns": torch.tensor([0.3, -0.2, 0.1]),
        "outcome_fan": torch.tensor([0.5, 0.0, 0.4]),
        "outcome_qfan": torch.tensor([1.0, 0.0, 1.0]),
        "opp_tenpai": torch.zeros(bsz, 3),
        "opp_risk": torch.zeros(bsz, 3, 34),
        "opp_risk_mask": torch.zeros(bsz, 3, dtype=torch.bool),
    }

    losses = compute_ppo_minibatch_losses(
        out1,
        out2,
        batch,
        clip_eps=0.15,
        value_clip_eps=0.2,
        vf_coef=0.5,
        kl_coef=0.04,
        ent_coef=0.005,
        aux_coef=0.1,
        temperature=1.0,
        critic_only=False,
    )
    assert losses["kl_to_sft"].item() < 1e-5
    assert losses["approx_kl"].item() < 1e-5
    assert losses["logp_diff_max"].item() < 1e-5
    assert torch.isfinite(losses["loss"])
    losses["loss"].backward()


def test_load_rollout_shards_roundtrip(tmp_path: Path) -> None:
    from ppo_train import load_rollout_shards

    n = 4
    np.zeros((n, 24, 34), dtype=np.uint8).tofile(tmp_path / "tile_planes.bin")
    np.zeros((n, 18), dtype="<f4").tofile(tmp_path / "scalar_features.bin")
    np.zeros((n, 32, 3), dtype=np.uint8).tofile(tmp_path / "discard_seq.bin")
    np.ones((n, 34), dtype=np.uint8).tofile(tmp_path / "legal_mask.bin")
    np.zeros(n, dtype=np.uint8).tofile(tmp_path / "head_type.bin")
    np.zeros(n, dtype=np.uint8).tofile(tmp_path / "action_idx.bin")
    np.full(n, -1.5, dtype="<f4").tofile(tmp_path / "old_log_prob.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "value_pred.bin")
    np.array([0.0, 0.32, 0.0, -0.16], dtype="<f4").tofile(tmp_path / "reward.bin")
    np.array([0, 1, 0, 1], dtype=np.uint8).tofile(tmp_path / "done.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "outcome_value.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "outcome_fan.bin")
    np.zeros(n, dtype="<f4").tofile(tmp_path / "outcome_qfan.bin")
    np.zeros((n, 3), dtype=np.uint8).tofile(tmp_path / "opp_tenpai.bin")
    np.zeros((n, 3, 34), dtype=np.uint8).tofile(tmp_path / "opp_risk.bin")
    np.zeros((n, 3), dtype=np.uint8).tofile(tmp_path / "opp_risk_mask.bin")
    (tmp_path / "manifest.json").write_text(json.dumps({"num_steps": n}), encoding="utf-8")

    data, manifest = load_rollout_shards(tmp_path)
    assert manifest["num_steps"] == n
    assert data["tile_planes_u8"].shape == (n, 24, 34)
    assert data["legal_mask"].dtype == np.bool_
    assert data["reward"].tolist() == pytest.approx([0.0, 0.32, 0.0, -0.16])


def test_decode_discard_sequence_gpu_matches_cpu() -> None:
    torch = pytest.importorskip("torch")
    from dataset import decode_discard_sequence_batch
    from ppo_train import decode_discard_sequence_gpu

    rng = np.random.default_rng(123)
    bsz = 16
    compact = np.zeros((bsz, 32, 3), dtype=np.uint8)
    for b in range(bsz):
        length = int(rng.integers(0, 33))
        if length > 0:
            compact[b, :length, 0] = rng.integers(1, 35, size=length, dtype=np.uint8)
            compact[b, :length, 1] = rng.integers(1, 5, size=length, dtype=np.uint8)
            compact[b, length - 1, 2] = 1

    cpu_out = decode_discard_sequence_batch(compact)
    gpu_out = decode_discard_sequence_gpu(torch.from_numpy(compact))
    assert torch.allclose(cpu_out, gpu_out, atol=1e-7)


def test_oracle_value_net_and_counterfactual_baseline() -> None:
    torch = pytest.importorskip("torch")
    from ppo_train import OracleValueNet, apply_counterfactual_baseline, normalize_advantages_by_mode

    net = OracleValueNet(channels=32)
    bsz = 4
    v = net(
        torch.rand(bsz, 24, 34),
        torch.rand(bsz, 8, 34),
        torch.rand(bsz, 18),
        torch.rand(bsz, 12),
        torch.zeros(bsz, 32, 40),
    )
    assert v.shape == (bsz,)
    v.pow(2).mean().backward()

    adv = np.array([1.0, 0.5, 1.0, 0.5], dtype=np.float32)
    vals = np.array([0.1, 0.2, 0.1, 0.2], dtype=np.float32)
    dones = np.array([0, 1, 0, 1], dtype=np.uint8)
    baselines = np.array([0.5, 0.5, 0.5, 0.5], dtype=np.float32)
    modes = np.array([0, 0, 1, 1], dtype=np.uint8)

    adj = apply_counterfactual_baseline(adv, vals, dones, baselines, modes, coef=0.75)
    # Mode 0 (4-seat self-play) untouched
    assert adj[:2].tolist() == pytest.approx([1.0, 0.5], abs=1e-6)
    # Mode 1 (duplicate 1v3) subtracts 0.75 * (0.5 - 0.1) = 0.3 from entire episode
    assert adj[2:].tolist() == pytest.approx([0.7, 0.2], abs=1e-6)

    normed = normalize_advantages_by_mode(adj, modes)
    assert normed.shape == (4,)


def test_gpu_infer_server_wire_protocol_roundtrip(tmp_path: Path) -> None:
    import os
    import socket
    import struct

    if os.name != "posix":
        pytest.skip("Unix domain sockets only on POSIX")
    torch = pytest.importorskip("torch")
    from model import LightweightActor, ModelConfig
    from ppo_train import GpuInferServer, WIRE_ITEM_BYTES, WIRE_RESP_FLOATS, decode_discard_sequence_gpu

    cfg = ModelConfig(channels=32)
    model = LightweightActor(cfg).eval()
    ref = LightweightActor(cfg).eval()
    sock_path = tmp_path / "test_infer.sock"

    srv = GpuInferServer(
        sock_path,
        device=torch.device("cpu"),
        amp_enabled=False,
        amp_dtype=None,
        learner_model=model,
        ref_model=ref,
    )
    srv.start()
    try:
        bsz = 3
        rng = np.random.default_rng(7)
        planes_u8 = rng.integers(0, 5, size=(bsz, 24, 34), dtype=np.uint8)
        scalars = rng.standard_normal((bsz, 18)).astype("<f4")
        seq_u8 = np.zeros((bsz, 32, 3), dtype=np.uint8)
        seq_u8[:, 0, 0] = 5
        seq_u8[:, 0, 1] = 2
        seq_u8[:, 0, 2] = 1

        frame = bytearray(struct.pack("<II", 0, bsz))
        for i in range(bsz):
            item = planes_u8[i].tobytes() + scalars[i].tobytes() + seq_u8[i].tobytes()
            assert len(item) == WIRE_ITEM_BYTES
            frame.extend(item)

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as cli:
            cli.connect(str(sock_path))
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
            expected = model(
                torch.from_numpy(planes_u8).float() * 0.25,
                torch.from_numpy(scalars),
                decode_discard_sequence_gpu(torch.from_numpy(seq_u8)),
            )
        assert np.allclose(resp[:, :34], expected["discard_logits"].numpy(), atol=1e-5)
        assert np.allclose(resp[:, 34:41], expected["claim_logits"].numpy(), atol=1e-5)
        assert np.allclose(resp[:, 46], expected["value_for_risk"].squeeze(-1).numpy(), atol=1e-5)
    finally:
        srv.stop()

