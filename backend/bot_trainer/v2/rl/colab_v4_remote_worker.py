"""Executed inside the Colab GPU VM via `colab exec -s ppo4 --timeout 0 -f ...`.

Runs completely unattended without requiring Google Drive OAuth:
1. Downloads sft_v3_init.pt from GitHub Releases (if absent)
2. Clones/updates ClozyCat/mahjong (feat/sft-v3-guobiao)
3. Compiles ppo_rollout + bot_arena (--release)
4. Runs pytest (6/6) + 2-iter GPU-batched smoke check
5. Runs full 200-iter PPO v4 training into /content/ppo_v4_out (auto-resumes if latest_ppo.pt exists)
6. Runs final 800-deal 4-seat duplicate evaluation of best_ppo.onnx & final_iter200.onnx vs SFT v3
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

INIT_URL = "https://github.com/ClozyCat/mahjong/releases/download/sft-v3-init/sft_v3_init.pt"
INIT_CKPT = Path("/content/sft_v3_init.pt")
REPO_DIR = Path("/content/mahjong")
OUT_DIR = Path("/content/ppo_v4_out")
WORK_DIR = Path("/tmp/mahjong_ppo_v4_work")
BIN_DIR = Path("/tmp/mahjong_bins_v4")
TARGET_ITERS = int(os.environ.get("PPO_V4_ITERATIONS", "200"))
HANDS_PER_ITER = int(os.environ.get("PPO_V4_HANDS_PER_ITER", "2048"))
FINAL_EVAL_DEALS = int(os.environ.get("PPO_V4_FINAL_EVAL_DEALS", "800"))


def run_stream(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f"\n$ {' '.join(cmd)}", flush=True)
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    assert proc.stdout is not None
    for line in proc.stdout:
        print(line, end="", flush=True)
    rc = proc.wait()
    if rc != 0:
        raise RuntimeError(f"Command failed (rc={rc}): {' '.join(cmd)}")


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    BIN_DIR.mkdir(parents=True, exist_ok=True)

    print("=== [1/6] Hardware Check ===", flush=True)
    run_stream(["nvidia-smi", "--query-gpu=name,memory.total,driver_version", "--format=csv"])
    cpus = max(2, os.cpu_count() or 8)
    print(f"CPUs={cpus} TARGET_ITERS={TARGET_ITERS} HANDS_PER_ITER={HANDS_PER_ITER}", flush=True)
    run_stream(["free", "-h"])

    print("\n=== [2/6] Sync Repo & Init Checkpoint ===", flush=True)
    if not INIT_CKPT.is_file() or INIT_CKPT.stat().st_size < 1_000_000:
        run_stream(["curl", "-fsSL", "-o", str(INIT_CKPT), INIT_URL])
    print(f"Init checkpoint ready: {INIT_CKPT} ({INIT_CKPT.stat().st_size / 1e6:.2f} MB)", flush=True)

    if (REPO_DIR / ".git").exists():
        run_stream(["git", "fetch", "origin", "feat/sft-v3-guobiao"], cwd=REPO_DIR)
        run_stream(["git", "reset", "--hard", "origin/feat/sft-v3-guobiao"], cwd=REPO_DIR)
    else:
        run_stream([
            "git", "clone", "--depth", "1", "-b", "feat/sft-v3-guobiao",
            "https://github.com/ClozyCat/mahjong.git", str(REPO_DIR),
        ])

    try:
        import onnx  # noqa: F401
        import onnxscript  # noqa: F401
    except ImportError:
        run_stream([sys.executable, "-m", "pip", "install", "-q", "onnx", "onnxscript"])

    print("\n=== [3/6] Build Rust Binaries (ppo_rollout + bot_arena) ===", flush=True)
    rollout_bin = BIN_DIR / "ppo_rollout"
    arena_bin = BIN_DIR / "bot_arena"
    if not (rollout_bin.is_file() and arena_bin.is_file()):
        env = os.environ.copy()
        cargo_bin = Path.home() / ".cargo" / "bin"
        env["PATH"] = f"{cargo_bin}:{env.get('PATH', '')}"
        if shutil.which("cargo", path=env["PATH"]) is None:
            run_stream([
                "bash", "-lc",
                'curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal',
            ])
        run_stream(
            ["cargo", "build", "--release", "--bin", "ppo_rollout", "--bin", "bot_arena"],
            cwd=REPO_DIR / "backend",
            env=env,
        )
        shutil.copy2(REPO_DIR / "backend/target/release/ppo_rollout", rollout_bin)
        shutil.copy2(REPO_DIR / "backend/target/release/bot_arena", arena_bin)
    os.chmod(rollout_bin, 0o755)
    os.chmod(arena_bin, 0o755)

    print("\n=== [4/6] Unit Tests + 2-Iter GPU-Socket Smoke Check ===", flush=True)
    run_stream([sys.executable, "-m", "pytest", str(REPO_DIR / "backend/bot_trainer/v2/rl/tests"), "-v"])

    if not (OUT_DIR / "latest_ppo.pt").is_file():
        smoke_out = Path("/tmp/ppo_v4_smoke_out")
        if smoke_out.exists():
            shutil.rmtree(smoke_out)
        run_stream([
            sys.executable, "-u", str(REPO_DIR / "backend/bot_trainer/v2/rl/ppo_train.py"),
            "--init-checkpoint", str(INIT_CKPT),
            "--output-dir", str(smoke_out),
            "--work-dir", "/tmp/ppo_v4_smoke_work",
            "--rollout-bin", str(rollout_bin),
            "--arena-bin", str(arena_bin),
            "--iterations", "2",
            "--hands-per-iter", "256",
            "--rollout-workers", "96",
            "--infer-batch", "64",
            "--minibatch-size", "2048",
            "--critic-warmup-iters", "1",
            "--eval-interval", "0",
            "--pool-interval", "0",
            "--threads", str(cpus),
            "--device", "cuda",
        ])

    print("\n=== [5/6] Full PPO v4 Training ===", flush=True)
    # Tune batch/workers slightly if running on T4 (15GB) vs L4 (24GB) / A100 (40GB)
    import torch

    vram_gb = torch.cuda.get_device_properties(0).total_memory / (1024**3) if torch.cuda.is_available() else 0.0
    minibatch = 4096 if vram_gb >= 20.0 else 2048
    print(f"Detected GPU VRAM={vram_gb:.1f} GB -> minibatch_size={minibatch}", flush=True)

    run_stream([
        sys.executable, "-u", str(REPO_DIR / "backend/bot_trainer/v2/rl/ppo_train.py"),
        "--init-checkpoint", str(INIT_CKPT),
        "--output-dir", str(OUT_DIR),
        "--work-dir", str(WORK_DIR),
        "--rollout-bin", str(rollout_bin),
        "--arena-bin", str(arena_bin),
        "--iterations", str(TARGET_ITERS),
        "--hands-per-iter", str(HANDS_PER_ITER),
        "--rollout-workers", "96",
        "--infer-batch", "64",
        "--threads", str(cpus),
        "--temperature", "0.85",
        "--opp-temperature", "0.85",
        "--self-play-ratio", "0.25",
        "--anchor-ratio", "0.50",
        "--duplicate-1v3",
        "--oracle-critic",
        "--gpu-rollout",
        "--counterfactual-coef", "0.75",
        "--critic-warmup-iters", "5",
        "--ppo-epochs", "4",
        "--oracle-epochs", "6",
        "--minibatch-size", str(minibatch),
        "--lr", "3e-5",
        "--lr-min", "5e-6",
        "--oracle-lr", "5e-4",
        "--oracle-lr-min", "1e-4",
        "--gamma", "0.995",
        "--gae-lambda", "0.95",
        "--clip-eps", "0.15",
        "--kl-coef", "0.015",
        "--kl-coef-min", "0.004",
        "--ent-coef", "0.008",
        "--ent-floor", "0.38",
        "--aux-coef", "0.10",
        "--eval-interval", "20",
        "--eval-deals", "400",
        "--pool-interval", "10",
        "--pool-size", "8",
        "--device", "cuda",
    ])

    print(f"\n=== [6/6] Final {FINAL_EVAL_DEALS}-Deal 4-Seat Duplicate Evaluation ===", flush=True)
    sys.path.insert(0, str(REPO_DIR / "backend/bot_trainer/v2/rl"))
    sys.path.insert(0, str(REPO_DIR / "backend/bot_trainer/v2/sft"))
    from ppo_train import export_onnx_checkpoint, load_init_checkpoint

    anchor_onnx = WORK_DIR / "sft_v3_anchor.onnx"
    if not anchor_onnx.is_file():
        sft_m, sft_cfg, _ = load_init_checkpoint(INIT_CKPT, torch.device("cpu"))
        export_onnx_checkpoint(sft_m, sft_cfg, anchor_onnx, INIT_CKPT)

    final_onnx = OUT_DIR / "final_ppo.onnx"
    latest_m, latest_cfg, _ = load_init_checkpoint(OUT_DIR / "latest_ppo.pt", torch.device("cpu"))
    export_onnx_checkpoint(latest_m, latest_cfg, final_onnx, OUT_DIR / "latest_ppo.pt", prefer_single_file=False)

    eval_targets = []
    if (OUT_DIR / "best_ppo.onnx").is_file():
        eval_targets.append(("best_ppo_rw0.90", OUT_DIR / "best_ppo.onnx", 0.90))
    eval_targets.append(("final_ppo_rw0.90", final_onnx, 0.90))
    eval_targets.append(("final_ppo_rw0.00", final_onnx, 0.00))

    summary = []
    for name, model_path, rw in eval_targets:
        json_out = OUT_DIR / f"final_eval_{name}.json"
        t0 = time.time()
        run_stream([
            str(arena_bin),
            "--candidate", "fixed",
            "--baseline", "fixed",
            "--candidate-model", str(model_path),
            "--baseline-model", str(anchor_onnx),
            "--candidate-risk-weight", f"{rw:.2f}",
            "--deals", str(FINAL_EVAL_DEALS),
            "--seed", "20261204",
            "--min-fan", "8",
            "--threads", str(cpus),
            "--diagnostics",
            "--json-out", str(json_out),
        ])
        report = json.loads(json_out.read_text(encoding="utf-8"))
        paired = report["paired_duplicate"]
        cand = report["candidate"]
        base = report["baseline"]
        summary.append({
            "name": name,
            "rw": rw,
            "deals": FINAL_EVAL_DEALS,
            "delta": paired["mean_score_per_hand"],
            "ci95": paired["ci95_half_width"],
            "t_stat": paired["t_stat"],
            "w_t_l": f"{paired['deals_won']}W/{paired['deals_tied']}T/{paired['deals_lost']}L",
            "cand_win_pct": 100.0 * cand["wins"] / max(1, cand["hands"]),
            "base_win_pct": 100.0 * base["wins"] / max(1, base["hands"]),
            "cand_dealin_pct": 100.0 * cand["deal_ins"] / max(1, cand["hands"]),
            "base_dealin_pct": 100.0 * base["deal_ins"] / max(1, base["hands"]),
            "cand_open_pct": 100.0 * cand["open_meld_hands"] / max(1, cand["hands"]),
            "base_open_pct": 100.0 * base["open_meld_hands"] / max(1, base["hands"]),
            "cand_avg_fan": cand["total_win_fan"] / max(1, cand["wins"]),
            "base_avg_fan": base["total_win_fan"] / max(1, base["wins"]),
            "elapsed_s": round(time.time() - t0, 1),
        })

    summary_path = OUT_DIR / "final_eval800_summary.json"
    summary_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print("\n=== FINAL 800-DEAL SUMMARY ===", flush=True)
    print(json.dumps(summary, indent=2), flush=True)
    print("PPO_V4_ALL_DONE", flush=True)


if __name__ == "__main__":
    main()
