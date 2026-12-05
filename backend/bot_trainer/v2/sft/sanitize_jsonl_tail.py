"""Check and safely trim any single incomplete trailing JSONL line (e.g. after interrupted export)."""
from __future__ import annotations

import argparse
import json
from pathlib import Path


def sanitize_file(path: Path) -> str:
    if not path.is_file():
        return "MISSING"
    size = path.stat().st_size
    if size == 0:
        return "EMPTY"
    window = min(size, 262_144)
    with path.open("rb+") as fh:
        start_pos = size - window
        fh.seek(start_pos)
        chunk = fh.read()
        end = len(chunk)
        while end > 0 and chunk[end - 1] in (10, 13):
            end -= 1
        prev_nl = chunk.rfind(b"\n", 0, end)
        tail_offset = start_pos + (prev_nl + 1 if prev_nl >= 0 else 0)
        tail_bytes = chunk[prev_nl + 1 : end] if prev_nl >= 0 else chunk[:end]
        tail_text = tail_bytes.decode("utf-8", errors="replace").strip()
        try:
            json.loads(tail_text)
            return "OK"
        except json.JSONDecodeError:
            fh.truncate(tail_offset)
            return f"TRIMMED ({len(tail_bytes)} bytes)"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("data_dir", type=Path)
    args = parser.parse_args()
    meta = json.loads((args.data_dir / "metadata.json").read_text(encoding="utf-8"))
    print(f"metadata schema_version={meta.get('schema_version')}")
    for name in ("train.jsonl", "val.jsonl", "test.jsonl"):
        p = args.data_dir / name
        status = sanitize_file(p)
        gb = p.stat().st_size / (1024**3) if p.is_file() else 0.0
        print(f"  {name}: {gb:.2f} GB [{status}]")


if __name__ == "__main__":
    main()
