"""Final 1,600-deal 4-seat duplicate evaluation for PPO v4 run."""

from __future__ import annotations

import json
import subprocess
import sys
import time
from pathlib import Path

RL_DIR = Path(__file__).resolve().parent
SFT_DIR = RL_DIR.parent / "sft"
REPO_ROOT = RL_DIR.parents[3]
for p in (RL_DIR, SFT_DIR):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

import torch
from ppo_train import export_onnx_checkpoint, load_init_checkpoint


def main() -> None:
    run_dir = REPO_ROOT / "backend/bot_trainer/v2/rl/runs/ppo_v4_a3000"
    arena_bin = REPO_ROOT / "backend/target/release/bot_arena.exe"
    anchor_onnx = REPO_ROOT / ".tmp/ppo_v4_work/sft_v3_anchor.onnx"
    if not anchor_onnx.is_file():
        anchor_onnx = REPO_ROOT / "backend/assets/sft/sft.onnx"

    rows = [
        json.loads(line)
        for line in (run_dir / "ppo_metrics.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    print("=== PERIODIC 400-DEAL EVALS (200 ITERS) ===", flush=True)
    for r in rows:
        ev = r.get("arena")
        if ev:
            print(
                f"iter={r['iteration']:3d} | delta={ev['mean_score_per_hand']:+.3f}+-{ev['ci95_half_width']:.3f} "
                f"(t={ev['t_stat']:+.2f}) W/T/L={ev['deals_won']}/{ev['deals_tied']}/{ev['deals_lost']} "
                f"win={ev['win_rate']*100:.2f}% dealin={ev['deal_in_rate']*100:.2f}% "
                f"open={ev['open_meld_rate']*100:.1f}% fan={ev['avg_win_fan']:.2f} "
                f"kl={r['kl_to_sft']:.4f} ent={r['entropy']:.3f}",
                flush=True,
            )

    best_meta = torch.load(run_dir / "best_ppo.pt", map_location="cpu", weights_only=False)
    last50 = [r.get("rollout_dup_sft_delta", 0.0) for r in rows[-50:]]
    print(
        f"BEST_PT: iter={best_meta.get('iteration')} best_400_delta={best_meta.get('best_arena_delta'):+.3f} | "
        f"LAST_50_DUP_SFT_MEAN={sum(last50)/len(last50):+.3f} (pos={sum(1 for x in last50 if x > 0)}/50)",
        flush=True,
    )

    iter200_onnx = run_dir / "iter200_ppo.onnx"
    m, cfg, _ = load_init_checkpoint(run_dir / "latest_ppo.pt", torch.device("cpu"))
    export_onnx_checkpoint(m, cfg, iter200_onnx, run_dir / "latest_ppo.pt", prefer_single_file=False)

    configs = [
        ("best_ppo_rw0.90", run_dir / "best_ppo.onnx", 0.90),
        ("iter200_rw0.90", iter200_onnx, 0.90),
    ]
    print("\n=== 1600-DEAL (6400 HANDS) HIGH-PRECISION DUPLICATE SHOWDOWN ===", flush=True)
    summary = []
    for name, model_path, rw in configs:
        json_out = run_dir / f"final_eval1600_{name}.json"
        t0 = time.time()
        cmd = [
            str(arena_bin),
            "--candidate", "fixed",
            "--baseline", "fixed",
            "--candidate-model", str(model_path),
            "--baseline-model", str(anchor_onnx),
            "--candidate-risk-weight", f"{rw:.2f}",
            "--deals", "1600",
            "--seed", "20261205",
            "--min-fan", "8",
            "--threads", "20",
            "--json-out", str(json_out),
        ]
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
        rep = json.loads(json_out.read_text(encoding="utf-8"))
        p = rep["paired_duplicate"]
        c = rep["candidate"]
        b = rep["baseline"]
        elapsed = time.time() - t0
        item = {
            "name": name,
            "delta": round(p["mean_score_per_hand"], 3),
            "ci95": round(p["ci95_half_width"], 3),
            "t_stat": round(p["t_stat"], 2),
            "wtl": f"{p['deals_won']}W/{p['deals_tied']}T/{p['deals_lost']}L",
            "win": f"{100.0*c['wins']/c['hands']:.2f}% vs {100.0*b['wins']/b['hands']:.2f}%",
            "dealin": f"{100.0*c['deal_ins']/c['hands']:.2f}% vs {100.0*b['deal_ins']/b['hands']:.2f}%",
            "fan": f"{c['total_win_fan']/max(1,c['wins']):.2f} vs {b['total_win_fan']/max(1,b['wins']):.2f}",
            "open": f"{100.0*c['open_meld_hands']/c['hands']:.1f}% vs {100.0*b['open_meld_hands']/b['hands']:.1f}%",
            "fan24p": f"{c['fan_24_47']+c['fan_48_plus']} ({100.0*(c['fan_24_47']+c['fan_48_plus'])/c['hands']:.2f}%) vs {b['fan_24_47']+b['fan_48_plus']} ({100.0*(b['fan_24_47']+b['fan_48_plus'])/b['hands']:.2f}%)",
            "sec": round(elapsed, 1),
        }
        summary.append(item)
        print(
            f"{name:16s} | delta={item['delta']:+.3f} +- {item['ci95']:.3f} (t={item['t_stat']:+.2f}) "
            f"| {item['wtl']} | Win {item['win']} | DealIn {item['dealin']} | Fan {item['fan']} "
            f"| Open {item['open']} | 24+Fan {item['fan24p']} ({elapsed:.1f}s)",
            flush=True,
        )

    (run_dir / "final_eval1600_summary.json").write_text(
        json.dumps(summary, indent=2), encoding="utf-8"
    )
    print("===FINAL_1600_DONE===", flush=True)


if __name__ == "__main__":
    main()
