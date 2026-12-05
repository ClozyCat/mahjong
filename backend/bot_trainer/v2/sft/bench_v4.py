"""Benchmark GuobiaoTransformerActor (v4) param count, ONNX CPU latency, and CUDA BF16 throughput."""
from __future__ import annotations

import sys
import tempfile
import time
from pathlib import Path

import torch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from export_onnx import INPUT_NAMES, OUTPUT_NAMES, OnnxWrapper, inline_external_onnx_data
from model import ModelConfig, build_model


def main() -> None:
    cfg = ModelConfig.v4_default()
    model = build_model(cfg).eval()
    params = sum(p.numel() for p in model.parameters())
    print(f"V4 params: {params:,}")

    try:
        import onnxruntime as ort
    except ModuleNotFoundError:
        ort = None

    with tempfile.TemporaryDirectory() as td:
        onnx_path = Path(td) / "v4_bench.onnx"
        tp = torch.randn((1, cfg.tile_plane_count, 34), dtype=torch.float32)
        sf = torch.randn((1, cfg.scalar_feature_count), dtype=torch.float32)
        seq = torch.zeros(
            (1, cfg.discard_sequence_length, cfg.discard_event_feature_count),
            dtype=torch.float32,
        )
        seq[0, -40:, 47] = 1.0
        seq[0, -1, 46] = 1.0
        wrapper = OnnxWrapper(model).eval()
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
        size_mb = onnx_path.stat().st_size / (1024 * 1024)
        print(f"V4 ONNX single-file size: {size_mb:.2f} MB")

        if ort is not None:
            for threads in (1, 4):
                opts = ort.SessionOptions()
                opts.intra_op_num_threads = threads
                opts.inter_op_num_threads = 1
                sess = ort.InferenceSession(
                    str(onnx_path),
                    sess_options=opts,
                    providers=["CPUExecutionProvider"],
                )
                inp = {
                    "tile_planes": tp.numpy(),
                    "scalar_features": sf.numpy(),
                    "discard_sequence": seq.numpy(),
                }
                for _ in range(10):
                    sess.run(OUTPUT_NAMES, inp)
                t0 = time.perf_counter()
                n_runs = 100
                for _ in range(n_runs):
                    sess.run(OUTPUT_NAMES, inp)
                dt_ms = (time.perf_counter() - t0) * 1000.0 / n_runs
                print(f"ORT CPU latency (threads={threads}): {dt_ms:.2f} ms/step")

    if torch.cuda.is_available():
        dev = torch.device("cuda")
        print(f"CUDA device: {torch.cuda.get_device_name(dev)}")
        m_gpu = build_model(cfg).to(dev).train()
        opt = torch.optim.AdamW(m_gpu.parameters(), lr=3e-4)
        for bs in (512, 1024, 2048):
            try:
                torch.cuda.empty_cache()
                torch.cuda.reset_peak_memory_stats(dev)
                tp_b = torch.randn((bs, cfg.tile_plane_count, 34), device=dev)
                sf_b = torch.randn((bs, cfg.scalar_feature_count), device=dev)
                seq_b = torch.randn(
                    (bs, cfg.discard_sequence_length, cfg.discard_event_feature_count),
                    device=dev,
                )
                seq_b[:, -40:, 47] = 1.0
                for _ in range(3):
                    opt.zero_grad(set_to_none=True)
                    with torch.amp.autocast("cuda", dtype=torch.bfloat16):
                        out = m_gpu(tp_b, sf_b, seq_b)
                        loss = (
                            out["discard_logits"].sum()
                            + out["value"].sum()
                            + out["opponent_fan_threat"].sum()
                        )
                    loss.backward()
                    opt.step()
                torch.cuda.synchronize(dev)
                t0 = time.perf_counter()
                for _ in range(10):
                    opt.zero_grad(set_to_none=True)
                    with torch.amp.autocast("cuda", dtype=torch.bfloat16):
                        out = m_gpu(tp_b, sf_b, seq_b)
                        loss = (
                            out["discard_logits"].sum()
                            + out["value"].sum()
                            + out["opponent_fan_threat"].sum()
                        )
                    loss.backward()
                    opt.step()
                torch.cuda.synchronize(dev)
                dt = (time.perf_counter() - t0) / 10.0
                vram_gb = torch.cuda.max_memory_allocated(dev) / (1024**3)
                print(
                    f"CUDA BF16 bs={bs}: {bs / dt:,.0f} samples/s "
                    f"({dt * 1000:.1f} ms/batch), peak VRAM={vram_gb:.2f} GB"
                )
            except Exception as exc:
                print(f"CUDA BF16 bs={bs} FAILED: {exc}")


if __name__ == "__main__":
    main()
