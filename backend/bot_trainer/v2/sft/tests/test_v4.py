from __future__ import annotations

import json
from pathlib import Path

import numpy as np
import pytest
import torch

from dataset import (
    EVENT_FEATURE_COUNT_V4,
    EVENT_SEQUENCE_LENGTH_V4,
    MahjongDecisionDataset,
    SCALAR_FEATURE_COUNT_V4,
    TABLE_EVENT_CONCEALED_KONG,
    TABLE_EVENT_HAND_CUT,
    TABLE_EVENT_TSUMOGIRI,
    TILE_PLANE_COUNT_V4,
    decode_event_sequence_v4_batch,
    encode_event_sequence_v4,
    encode_event_sequence_v4_compact,
    encode_row,
    encode_row_for_disk_cache,
    encode_row_for_disk_cache_v4_direct,
)
from export_onnx import INPUT_NAMES, OUTPUT_NAMES, OnnxWrapper, inline_external_onnx_data
from model import GuobiaoTransformerActor, ModelConfig, build_model
from train import compute_losses, model_config_from_args

TILE_KEYS = [
    "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9",
    "t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9",
    "b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8", "b9",
    "east", "south", "west", "north", "red", "green", "white",
]


def _make_v4_metadata() -> dict:
    return {
        "schema_version": 9,
        "tile_keys": TILE_KEYS,
        "claim_actions": ["pass", "hu", "pung", "kong", "chow_left", "chow_mid", "chow_right"],
        "self_kong_actions": ["pass", "concealed_kong", "add_kong"],
    }


def _make_v4_row() -> dict:
    return {
        "schema_version": 2,
        "sample_weight": 1.0,
        "match_id": "v4_fixture",
        "decision_index": 7,
        "seat_index": 0,
        "decision_kind": "active_turn",
        "context": {
            "seat_index": 0,
            "seat_count": 4,
            "dealer_seat": 0,
            "seat_wind": "east",
            "round_wind": "east",
            "cumulative_scores": [10, -5, -5, 0],
            "wall_tiles_remaining": 52,
            "visible_tile_keys": ["w1", "w2", "w3", "t5", "b9"],
            "opponent_discards_by_seat": [[], ["t5"], ["b9"], []],
            "opponent_melds_by_seat": [
                [],
                [["w1", "w2", "w3"]],
                [["red", "red", "red"]],
                [],
            ],
            "discard_history": [
                {"seat_index": 1, "tile_key": "t5"},
                {"seat_index": 2, "tile_key": "b9"},
            ],
            "table_events": [
                {"seat_index": 1, "tile_key": "t5", "event_kind": TABLE_EVENT_HAND_CUT},
                {"seat_index": 1, "tile_key": "t6", "event_kind": TABLE_EVENT_TSUMOGIRI},
                {"seat_index": 1, "tile_key": "w2", "event_kind": 3},
                {"seat_index": 2, "tile_key": "b9", "event_kind": TABLE_EVENT_TSUMOGIRI},
                {"seat_index": 2, "tile_key": "white", "event_kind": TABLE_EVENT_CONCEALED_KONG},
                {"seat_index": 0, "tile_key": "east", "event_kind": TABLE_EVENT_CONCEALED_KONG},
            ],
            "tactical_entries_v4": [
                [0, 500, 625, 480],  # discarding w1 gives 6 live waits, max/min fan logs
            ],
            "self_tenpai_reachable": True,
            "player": {
                "concealed_tiles": [
                    {"tile_id": "t0", "tile_key": "w1", "is_flower": False},
                    {"tile_id": "t1", "tile_key": "t1", "is_flower": False},
                    {"tile_id": "t2", "tile_key": "t2", "is_flower": False},
                    {"tile_id": "t3", "tile_key": "t3", "is_flower": False},
                ],
                "meld_tile_key_groups": [],
                "meld_open_flags": [],
                "flower_count": 0,
            },
            "restricted_discard_tile_key": None,
            "drawn_tile_id": "t0",
            "self_kong_candidates": [],
            "claim_options": [],
            "last_discard_tile_key": "b9",
        },
        "legal_actions": ["discard:w1", "discard:t1", "discard:t2", "discard:t3"],
        "label": {"type": "discard", "tile_key": "w1"},
        "outcome": {
            "won": True,
            "score_delta": 24,
            "fan_count": 12,
            "fan_families": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        },
        "opponent_tenpai_target": [1.0, 0.0, 0.0],
        "opponent_risk_target": [[0.0] * 34 for _ in range(3)],
        "opponent_risk_mask": [[1.0] * 34, [0.0] * 34, [0.0] * 34],
        "opponent_fan_threat_target": [0.65, 0.0, 0.0],
    }


class TestGuobiaoTransformerActorV4:
    def test_v4_config_roundtrip_and_param_budget(self) -> None:
        cfg = ModelConfig.v4_default()
        assert cfg.arch_version == 4
        assert cfg.tile_plane_count == TILE_PLANE_COUNT_V4
        assert cfg.scalar_feature_count == SCALAR_FEATURE_COUNT_V4
        assert cfg.discard_sequence_length == EVENT_SEQUENCE_LENGTH_V4
        assert cfg.discard_event_feature_count == EVENT_FEATURE_COUNT_V4
        assert ModelConfig.from_dict(cfg.to_dict()) == cfg

        model = build_model(cfg)
        assert isinstance(model, GuobiaoTransformerActor)
        params = sum(p.numel() for p in model.parameters())
        assert 4_000_000 < params < 20_000_000, f"Unexpected v4 param count: {params}"

    def test_turn_zero_all_padded_produces_finite_outputs_and_grads(self) -> None:
        cfg = ModelConfig.v4_default()
        model = build_model(cfg)
        model.train()
        tp = torch.zeros((2, TILE_PLANE_COUNT_V4, 34))
        sf = torch.zeros((2, SCALAR_FEATURE_COUNT_V4))
        seq = torch.zeros((2, EVENT_SEQUENCE_LENGTH_V4, EVENT_FEATURE_COUNT_V4))

        out = model(tp, sf, seq)
        assert out["discard_logits"].shape == (2, 34)
        assert out["claim_logits"].shape == (2, 7)
        assert out["self_kong_logits"].shape == (2, 3)
        assert out["hu_logits"].shape == (2, 2)
        assert out["opponent_tenpai_logits"].shape == (2, 3)
        assert out["opponent_risk_logits"].shape == (2, 3, 34)
        assert out["opponent_fan_threat"].shape == (2, 3)
        for name, tensor in out.items():
            assert torch.isfinite(tensor).all(), f"Non-finite output for {name} on Turn-0 empty seq"

        loss = sum(t.sum() for t in out.values())
        loss.backward()
        for name, param in model.named_parameters():
            if param.grad is not None:
                assert torch.isfinite(param.grad).all(), f"Non-finite grad for {name}"

    def test_v4_training_heads_and_loss(self) -> None:
        cfg = ModelConfig.v4_default()
        model = build_model(cfg)
        assert "opponent_fan_threat" in model.TRAINING_ONLY_HEADS
        assert "opponent_fan_threat" not in model.ONNX_OUTPUT_NAMES

        metadata = _make_v4_metadata()
        row = _make_v4_row()
        encoded = encode_row(row, metadata)
        batch = {k: torch.from_numpy(v).unsqueeze(0) for k, v in encoded.items()}
        outputs = model(
            batch["tile_planes"].float(),
            batch["scalar_features"].float(),
            batch["discard_sequence"].float(),
        )
        losses = compute_losses(outputs, batch, winner_weight_boost=1.25)
        assert torch.isfinite(losses["loss"])
        losses["loss"].backward()


class TestDatasetV4Encoding:
    def test_v4_features_privacy_tactical_and_compact_parity(self) -> None:
        metadata = _make_v4_metadata()
        row = _make_v4_row()
        encoded = encode_row(row, metadata)

        tp = encoded["tile_planes"]
        sf = encoded["scalar_features"]
        seq = encoded["discard_sequence"]
        assert tp.shape == (TILE_PLANE_COUNT_V4, 34)
        assert sf.shape == (SCALAR_FEATURE_COUNT_V4,)
        assert seq.shape == (EVENT_SEQUENCE_LENGTH_V4, EVENT_FEATURE_COUNT_V4)

        # Plane 24: opp +1 hand-cut t5 (index 13) -> 0.25; t6 was tsumogiri -> 0.0
        assert np.isclose(tp[24, 13], 0.25)
        assert np.isclose(tp[24, 14], 0.0)
        # Plane 27: opp +1 chow w1/w2/w3 -> 0.25 each; Plane 28: opp +2 pung red -> 0.0
        assert np.isclose(tp[27, 0], 0.25)
        assert np.isclose(tp[27, 1], 0.25)
        assert np.isclose(tp[27, 2], 0.25)
        assert np.isclose(tp[28, 31], 0.0)
        # Planes 30..33: unpacked tactical_entries_v4 for w1 (index 0)
        assert np.isclose(tp[30, 0], 1.0)
        assert np.isclose(tp[31, 0], 0.5)
        assert np.isclose(tp[32, 0], 0.625)
        assert np.isclose(tp[33, 0], 0.48)

        # Scalars 18..25
        assert np.isclose(sf[18], 0.25)  # opp +1 has 1 meld
        assert np.isclose(sf[19], 0.25)  # opp +2 has 1 meld
        assert np.isclose(sf[21], 0.5)   # opp +1: 1 hand-cut, 1 tsumogiri -> 0.5
        assert np.isclose(sf[22], 0.0)   # opp +2: 0 hand-cut, 1 tsumogiri -> 0.0
        assert np.isclose(sf[24], 1.0)   # self_tenpai_reachable
        assert np.isclose(sf[25], 6.0 / 128.0)

        # Concealed kong privacy in event sequence:
        # slot 126 is opp +2 concealed kong -> tile channels 0..34 ALL ZERO, active channel 47 == 1.0
        opp_ck_slot = EVENT_SEQUENCE_LENGTH_V4 - 2
        assert np.all(seq[opp_ck_slot, :34] == 0.0)
        assert seq[opp_ck_slot, 34 + 2] == 1.0
        assert seq[opp_ck_slot, 38 + 6] == 1.0
        assert seq[opp_ck_slot, 47] == 1.0
        # slot 127 is own concealed kong (east = index 27) -> visible + is_latest == 1.0
        own_ck_slot = EVENT_SEQUENCE_LENGTH_V4 - 1
        assert seq[own_ck_slot, 27] == 1.0
        assert seq[own_ck_slot, 34 + 0] == 1.0
        assert seq[own_ck_slot, 46] == 1.0
        assert seq[own_ck_slot, 47] == 1.0

        # Compact encode/decode parity
        tile_to_index = {k: i for i, k in enumerate(TILE_KEYS)}
        compact = encode_event_sequence_v4_compact(row["context"], tile_to_index)
        decoded = decode_event_sequence_v4_batch(compact[None, ...])[0].numpy()
        assert np.allclose(decoded, seq, atol=1e-6)

        # Direct disk cache path parity
        cached_from_encoded = encode_row_for_disk_cache(encoded)
        cached_direct = encode_row_for_disk_cache_v4_direct(
            row,
            metadata,
            {
                "tile_to_index": tile_to_index,
                "claim_to_index": {k: i for i, k in enumerate(metadata["claim_actions"])},
                "self_kong_to_index": {k: i for i, k in enumerate(metadata["self_kong_actions"])},
            },
        )
        assert set(cached_from_encoded.keys()) == set(cached_direct.keys())
        for key in cached_direct:
            assert np.array_equal(cached_from_encoded[key], cached_direct[key]), f"Mismatch on {key}"

    def test_schema_9_disk_cache_roundtrip_and_auto_arch(self, tmp_path: Path) -> None:
        metadata = _make_v4_metadata()
        row = _make_v4_row()
        meta_path = tmp_path / "metadata.json"
        jsonl_path = tmp_path / "train.jsonl"
        meta_path.write_text(json.dumps(metadata), encoding="utf-8")
        jsonl_path.write_text(json.dumps(row) + "\n" + json.dumps(row) + "\n", encoding="utf-8")

        ds = MahjongDecisionDataset(jsonl_path, meta_path, cache_dir=tmp_path / "cache")
        assert len(ds) == 2
        assert ds.is_v4
        batch = ds.get_batch([0, 1])
        assert batch["tile_planes"].shape == (2, TILE_PLANE_COUNT_V4, 34)
        assert batch["scalar_features"].shape == (2, SCALAR_FEATURE_COUNT_V4)
        assert batch["discard_sequence"].shape == (2, EVENT_SEQUENCE_LENGTH_V4, EVENT_FEATURE_COUNT_V4)
        assert batch["opponent_fan_threat_target"].shape == (2, 3)

        expected = encode_row(row, metadata)
        assert np.allclose(batch["tile_planes"][0].numpy(), expected["tile_planes"], atol=2e-3)
        assert np.allclose(batch["scalar_features"][0].numpy(), expected["scalar_features"], atol=1e-6)
        assert np.allclose(batch["discard_sequence"][0].numpy(), expected["discard_sequence"], atol=1e-6)

        # Auto-detect v4 ModelConfig from schema 9 metadata
        class DummyArgs:
            arch_version = 0

        cfg = model_config_from_args(DummyArgs(), ds.metadata)
        assert cfg == ModelConfig.v4_default()


def test_v4_onnx_export_and_ort_parity(tmp_path: Path) -> None:
    ort = pytest.importorskip("onnxruntime")
    cfg = ModelConfig.v4_default()
    model = build_model(cfg).eval()
    wrapper = OnnxWrapper(model).eval()

    tp = torch.randn((1, TILE_PLANE_COUNT_V4, 34), dtype=torch.float32)
    sf = torch.randn((1, SCALAR_FEATURE_COUNT_V4), dtype=torch.float32)
    seq = torch.zeros((1, EVENT_SEQUENCE_LENGTH_V4, EVENT_FEATURE_COUNT_V4), dtype=torch.float32)
    seq[0, -1, 5] = 1.0
    seq[0, -1, 35] = 1.0
    seq[0, -1, 38] = 1.0
    seq[0, -1, 45] = 1.0
    seq[0, -1, 46] = 1.0
    seq[0, -1, 47] = 1.0

    onnx_path = tmp_path / "v4_test.onnx"
    torch.onnx.export(
        wrapper,
        (tp, sf, seq),
        onnx_path,
        input_names=INPUT_NAMES,
        output_names=OUTPUT_NAMES,
        opset_version=18,
        dynamo=True,
    )
    inline_external_onnx_data(onnx_path)
    assert onnx_path.exists()
    assert not onnx_path.with_suffix(".onnx.data").exists()

    with torch.no_grad():
        pt_outs = wrapper(tp, sf, seq)

    sess = ort.InferenceSession(str(onnx_path), providers=["CPUExecutionProvider"])
    ort_outs = sess.run(
        OUTPUT_NAMES,
        {
            "tile_planes": tp.numpy(),
            "scalar_features": sf.numpy(),
            "discard_sequence": seq.numpy(),
        },
    )
    for name, pt_o, ort_o in zip(OUTPUT_NAMES, pt_outs, ort_outs, strict=True):
        assert np.all(np.isfinite(ort_o)), f"Non-finite ORT output for {name}"
        assert np.allclose(pt_o.numpy(), ort_o, atol=1e-4, rtol=1e-3), f"Mismatch on {name}"
