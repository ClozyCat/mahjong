from __future__ import annotations

import argparse
from pathlib import Path

import torch


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Strip optimizer/scheduler states from an SFT checkpoint for compact RL init."
    )
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    ckpt = torch.load(args.input, map_location="cpu", weights_only=False)
    stripped = {
        k: v
        for k, v in ckpt.items()
        if k not in {"optimizer_state", "scheduler_state"}
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    torch.save(stripped, args.output)
    size_mb = args.output.stat().st_size / (1024 * 1024)
    print(f"Saved weights-only init checkpoint to {args.output} ({size_mb:.2f} MB)")


if __name__ == "__main__":
    main()
