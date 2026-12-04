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
