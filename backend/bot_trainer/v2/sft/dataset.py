from __future__ import annotations
import json
from pathlib import Path
from typing import Any, Sequence

import numpy as np
from tqdm import tqdm

try:
    import torch
    from torch.utils.data import Dataset
except ModuleNotFoundError:
    torch = None
    Dataset = object

TILE_KIND_COUNT = 34
TILE_PLANE_COUNT = 24
SCALAR_FEATURE_COUNT = 18
FAN_FAMILY_COUNT = 8
DISCARD_SEQUENCE_LENGTH = 32
DISCARD_EVENT_FEATURE_COUNT = 40
TILE_PLANE_COUNT_V4 = 34
TILE_DISCRETE_PLANE_COUNT_V4 = 30
TILE_TACTICAL_PLANE_COUNT_V4 = 4
SCALAR_FEATURE_COUNT_V4 = 26
EVENT_SEQUENCE_LENGTH_V4 = 128
EVENT_FEATURE_COUNT_V4 = 48
TABLE_EVENT_HAND_CUT = 1
TABLE_EVENT_TSUMOGIRI = 2
TABLE_EVENT_CONCEALED_KONG = 7
IGNORE_INDEX = -100
DISK_CACHE_VERSION = 14
CACHE_FLUSH_EVERY_ROWS = 100_000
VALUE_TARGET_SCALE = 100.0
FAN_TARGET_SCALE = 16.0
QUALIFYING_FAN_TARGET = 8.0
EXPECTED_METADATA_SCHEMA_VERSION = 8
SUPPORTED_METADATA_SCHEMA_VERSIONS = (8, 9)
STANDARD_WIND_ORDER = ("east", "south", "west", "north")
ROUND_WIND_TO_INDEX = {"east": 0.0, "south": 1.0, "west": 2.0, "north": 3.0}


def is_v4_metadata(metadata: dict[str, Any]) -> bool:
    return int(metadata.get("schema_version", EXPECTED_METADATA_SCHEMA_VERSION)) >= 9


def dataset_feature_dims(metadata: dict[str, Any]) -> tuple[int, int, int, int]:
    if is_v4_metadata(metadata):
        return (
            TILE_PLANE_COUNT_V4,
            SCALAR_FEATURE_COUNT_V4,
            EVENT_SEQUENCE_LENGTH_V4,
            EVENT_FEATURE_COUNT_V4,
        )
    return (
        TILE_PLANE_COUNT,
        SCALAR_FEATURE_COUNT,
        DISCARD_SEQUENCE_LENGTH,
        DISCARD_EVENT_FEATURE_COUNT,
    )

class MissingTorchError(RuntimeError):
    pass

class MahjongDecisionDataset(Dataset):
    def __init__(
        self,
        jsonl_path: Path,
        metadata_path: Path,
        cache_dir: Path | None = None,
        rebuild_cache: bool = False,
    ) -> None:
        if torch is None:
            raise MissingTorchError("PyTorch is required: pip install torch")
        self.jsonl_path = jsonl_path
        self.metadata_path = metadata_path
        self.metadata = load_metadata(metadata_path)
        self.is_v4 = is_v4_metadata(self.metadata)
        self.lookups = build_encoder_lookups(self.metadata)
        self.cache_dir = resolve_cache_dir(jsonl_path, cache_dir)
        self._arrays: dict[str, np.ndarray] = {}

        if not jsonl_path.exists():
            print(f"Warning: Dataset file not found at {jsonl_path}")
            self.num_samples = 0
            return

        self._load_or_build_disk_cache(rebuild_cache)

    def _load_or_build_disk_cache(self, rebuild_cache: bool) -> None:
        manifest = read_json(self.cache_dir / "manifest.json")
        if rebuild_cache or not cache_is_current(manifest, self):
            self._build_disk_cache()

        try:
            self._open_disk_cache(announce=True)
        except (OSError, ValueError, KeyError) as exc:
            print(f"Disk cache is invalid ({exc}); rebuilding {self.cache_dir.name}...")
            self._build_disk_cache()
            self._open_disk_cache(announce=True)

    def _build_disk_cache(self) -> None:
        self.cache_dir.mkdir(parents=True, exist_ok=True)
        manifest_path = self.cache_dir / "manifest.json"
        if manifest_path.exists():
            manifest_path.unlink()
        self.num_samples = count_jsonl_rows(self.jsonl_path)
        print(
            f"Building disk-backed tensor cache for {self.num_samples} samples: "
            f"{self.cache_dir}"
        )

        specs = tensor_array_specs(self.metadata)
        arrays = {
            name: np.lib.format.open_memmap(
                array_path(self.cache_dir, name),
                mode="w+",
                dtype=dtype,
                shape=(self.num_samples, *shape),
            )
            for name, (shape, dtype) in specs.items()
        }

        row_index = 0
        repaired_rows = 0
        with self.jsonl_path.open("r", encoding="utf-8") as handle:
            with tqdm(total=self.num_samples, desc=f"Caching {self.jsonl_path.name}") as pbar:
                for line_number, line in enumerate(handle, start=1):
                    line = line.strip()
                    if not line:
                        continue
                    row, repaired = decode_jsonl_row(line, self.jsonl_path, line_number)
                    if repaired:
                        repaired_rows += 1
                    if self.is_v4:
                        cached = encode_row_for_disk_cache_v4_direct(row, self.metadata, self.lookups)
                    else:
                        encoded = encode_row(row, self.metadata, self.lookups)
                        cached = encode_row_for_disk_cache(encoded)
                    for name, mmap_array in arrays.items():
                        mmap_array[row_index] = cached[name]
                    row_index += 1
                    flush_disk_cache_arrays(arrays, row_index)
                    pbar.update(1)

        if row_index != self.num_samples:
            raise ValueError(f"expected {self.num_samples} rows, cached {row_index}")

        for mmap_array in arrays.values():
            mmap_array.flush()

        if repaired_rows:
            print(
                f"Warning: repaired {repaired_rows} JSONL row(s) with corrupt "
                f"control-character quotes in {self.jsonl_path}"
            )

        manifest = expected_cache_manifest(self, self.num_samples)
        manifest_path.write_text(
            json.dumps(manifest, indent=2, ensure_ascii=False),
            encoding="utf-8",
        )

    def _open_disk_cache(self, announce: bool) -> None:
        manifest = read_json(self.cache_dir / "manifest.json")
        if manifest is None:
            raise ValueError("missing manifest")

        self.num_samples = int(manifest["num_samples"])
        specs = tensor_array_specs(self.metadata)
        arrays: dict[str, np.ndarray] = {}
        for name, (shape, dtype) in specs.items():
            mmap_array = np.load(array_path(self.cache_dir, name), mmap_mode="r")
            expected_shape = (self.num_samples, *shape)
            if mmap_array.shape != expected_shape:
                raise ValueError(f"{name} shape {mmap_array.shape} != {expected_shape}")
            if mmap_array.dtype != dtype:
                raise ValueError(f"{name} dtype {mmap_array.dtype} != {dtype}")
            arrays[name] = mmap_array
        self._arrays = arrays
        if announce:
            print(f"Using disk-backed tensor cache: {self.cache_dir}")

    def __getstate__(self) -> dict[str, Any]:
        state = self.__dict__.copy()
        # DataLoader worker spawn 会 pickle Dataset；不要把 mmap 内容序列化进子进程。
        state["_arrays"] = {}
        return state

    def __setstate__(self, state: dict[str, Any]) -> None:
        self.__dict__.update(state)
        if getattr(self, "num_samples", 0) > 0:
            self._open_disk_cache(announce=False)

    def __len__(self) -> int:
        return getattr(self, "num_samples", 0)

    def __getitem__(self, index: int) -> int:
        # [核心优化] 不再返回字典，而是仅仅返回索引！
        return index

    def get_batch(self, indices: Sequence[int]) -> dict[str, torch.Tensor]:
        # 每个 batch 只从磁盘映射缓存读取当前索引，避免整份数据常驻内存。
        # chunked shuffle 会生成多个连续片段；分片读取比一次 fancy indexing 更友好。
        indexers = batch_indexers_for_indices(indices)
        batch: dict[str, torch.Tensor] = {}
        tactical_tensor: torch.Tensor | None = None
        for name, mmap_array in self._arrays.items():
            raw = read_indexed_array(mmap_array, indexers)
            if name == "tile_planes":
                batch[name] = torch.from_numpy(raw).to(torch.float32).mul_(0.25)
            elif name == "tactical_planes":
                tactical_tensor = torch.from_numpy(raw).to(torch.float32)
            elif name == "discard_seq_compact":
                batch["discard_sequence"] = decode_discard_sequence_batch(raw)
            elif name == "event_seq_compact":
                batch["discard_sequence"] = decode_event_sequence_v4_batch(raw)
            else:
                batch[name] = torch.from_numpy(raw)
        if tactical_tensor is not None:
            batch["tile_planes"] = torch.cat([batch["tile_planes"], tactical_tensor], dim=1)
        return batch


def encode_row_for_disk_cache(encoded: dict[str, np.ndarray]) -> dict[str, np.ndarray]:
    cached = dict(encoded)
    tile_planes = encoded["tile_planes"]
    if tile_planes.shape[0] == TILE_PLANE_COUNT_V4:
        cached["tile_planes"] = np.clip(
            np.rint(tile_planes[:TILE_DISCRETE_PLANE_COUNT_V4] * 4.0), 0, 4
        ).astype(np.uint8)
        cached["tactical_planes"] = tile_planes[TILE_DISCRETE_PLANE_COUNT_V4:].astype(np.float16)
        cached["event_seq_compact"] = compact_event_sequence_v4(cached.pop("discard_sequence"))
    else:
        cached["tile_planes"] = np.clip(
            np.rint(tile_planes * 4.0), 0, 4
        ).astype(np.uint8)
        cached["discard_seq_compact"] = compact_discard_sequence(cached.pop("discard_sequence"))
    cached["opponent_risk_target"] = encoded["opponent_risk_target"] > 0.5
    return cached


def encode_row_for_disk_cache_v4_direct(
    row: dict[str, Any],
    metadata: dict[str, Any],
    lookups: dict[str, dict[str, int]],
) -> dict[str, np.ndarray]:
    context = row["context"]
    tile_to_index = lookups["tile_to_index"]
    claim_to_index = lookups["claim_to_index"]
    self_kong_to_index = lookups["self_kong_to_index"]
    tile_planes = encode_tile_planes_v4(context, tile_to_index)
    return {
        "tile_planes": np.clip(
            np.rint(tile_planes[:TILE_DISCRETE_PLANE_COUNT_V4] * 4.0), 0, 4
        ).astype(np.uint8),
        "tactical_planes": tile_planes[TILE_DISCRETE_PLANE_COUNT_V4:].astype(np.float16),
        "scalar_features": encode_scalar_features_v4(context),
        "event_seq_compact": encode_event_sequence_v4_compact(context, tile_to_index),
        "discard_mask": encode_discard_mask(row, tile_to_index),
        "claim_mask": encode_claim_mask(row, claim_to_index, tile_to_index),
        "self_kong_mask": encode_self_kong_mask(row, self_kong_to_index),
        "hu_mask": encode_hu_mask(row),
        "discard_target": np.asarray(discard_target(row, tile_to_index), dtype=np.int64),
        "claim_target": np.asarray(claim_target(row, claim_to_index, tile_to_index), dtype=np.int64),
        "self_kong_target": np.asarray(self_kong_target(row, self_kong_to_index), dtype=np.int64),
        "hu_target": np.asarray(hu_target(row), dtype=np.int64),
        "value_target": np.asarray(
            [float(row["outcome"]["score_delta"]) / VALUE_TARGET_SCALE],
            dtype=np.float32,
        ),
        "score_bucket_target": np.asarray(
            score_bucket_target(row),
            dtype=np.int64,
        ),
        "opponent_tenpai_target": np.asarray(
            row["opponent_tenpai_target"], dtype=np.float32
        ),
        "opponent_risk_target": np.asarray(row["opponent_risk_target"], dtype=np.float32) > 0.5,
        "opponent_risk_mask": np.asarray(row["opponent_risk_mask"], dtype=np.bool_),
        "opponent_fan_threat_target": opponent_fan_threat_target(row),
        "fan_target": fan_target(row),
        "qualifying_fan_target": qualifying_fan_target(row),
        "fan_family_target": fan_family_target(row),
        "fan_family_mask": np.asarray(
            bool(row.get("outcome", {}).get("won", False)),
            dtype=np.bool_,
        ),
        "sample_weight": sample_weight(row),
        "decision_kind": np.asarray(decision_kind_index(row["decision_kind"]), dtype=np.int64),
    }


def compact_event_sequence_v4(sequence: np.ndarray) -> np.ndarray:
    compact = np.zeros((EVENT_SEQUENCE_LENGTH_V4, 4), dtype=np.uint8)
    tile_part = sequence[:, :TILE_KIND_COUNT]
    has_tile = tile_part.max(axis=1) > 0.5
    if np.any(has_tile):
        compact[has_tile, 0] = tile_part[has_tile].argmax(axis=1).astype(np.uint8) + 1
    seat_part = sequence[:, TILE_KIND_COUNT : TILE_KIND_COUNT + 4]
    has_seat = seat_part.max(axis=1) > 0.5
    if np.any(has_seat):
        compact[has_seat, 1] = seat_part[has_seat].argmax(axis=1).astype(np.uint8) + 1
    kind_part = sequence[:, 38:45]
    has_kind = kind_part.max(axis=1) > 0.5
    if np.any(has_kind):
        compact[has_kind, 2] = kind_part[has_kind].argmax(axis=1).astype(np.uint8) + 1
    compact[:, 3] = (sequence[:, 46] > 0.5).astype(np.uint8)
    return compact


def decode_event_sequence_v4_batch(compact_np: np.ndarray) -> torch.Tensor:
    compact = torch.from_numpy(compact_np).long()
    bsz, seq_len, _ = compact.shape
    out = torch.zeros((bsz, seq_len, EVENT_FEATURE_COUNT_V4), dtype=torch.float32)
    tile_code = compact[:, :, 0]
    seat_code = compact[:, :, 1]
    kind_code = compact[:, :, 2]
    latest_flag = compact[:, :, 3]

    active = (tile_code > 0) | (seat_code > 0) | (kind_code > 0)
    if torch.any(active):
        b_idx, s_idx = torch.where(active)
        pos_val = (s_idx.to(torch.float32) + 1.0) / float(EVENT_SEQUENCE_LENGTH_V4)
        out[b_idx, s_idx, 45] = pos_val
        out[b_idx, s_idx, 46] = latest_flag[b_idx, s_idx].to(torch.float32)
        out[b_idx, s_idx, 47] = 1.0

        t_active = tile_code > 0
        if torch.any(t_active):
            tb, ts = torch.where(t_active)
            out[tb, ts, tile_code[tb, ts] - 1] = 1.0

        s_active = seat_code > 0
        if torch.any(s_active):
            sb, ss = torch.where(s_active)
            out[sb, ss, TILE_KIND_COUNT + seat_code[sb, ss] - 1] = 1.0

        k_active = (kind_code >= 1) & (kind_code <= 7)
        if torch.any(k_active):
            kb, ks = torch.where(k_active)
            out[kb, ks, 38 + kind_code[kb, ks] - 1] = 1.0
    return out


def compact_discard_sequence(sequence: np.ndarray) -> np.ndarray:
    compact = np.zeros((DISCARD_SEQUENCE_LENGTH, 3), dtype=np.uint8)
    tile_part = sequence[:, :TILE_KIND_COUNT]
    has_tile = tile_part.max(axis=1) > 0.5
    if np.any(has_tile):
        compact[has_tile, 0] = tile_part[has_tile].argmax(axis=1).astype(np.uint8) + 1
    seat_part = sequence[:, TILE_KIND_COUNT : TILE_KIND_COUNT + 4]
    has_seat = seat_part.max(axis=1) > 0.5
    if np.any(has_seat):
        compact[has_seat, 1] = seat_part[has_seat].argmax(axis=1).astype(np.uint8) + 1
    compact[:, 2] = (sequence[:, 39] > 0.5).astype(np.uint8)
    return compact


def decode_discard_sequence_batch(compact_np: np.ndarray) -> torch.Tensor:
    compact = torch.from_numpy(compact_np).long()
    bsz, seq_len, _ = compact.shape
    out = torch.zeros((bsz, seq_len, DISCARD_EVENT_FEATURE_COUNT), dtype=torch.float32)
    tile_code = compact[:, :, 0]
    seat_code = compact[:, :, 1]
    latest_flag = compact[:, :, 2]

    active = (tile_code > 0) | (seat_code > 0)
    if torch.any(active):
        b_idx, s_idx = torch.where(active)
        pos_val = (s_idx.to(torch.float32) + 1.0) / float(DISCARD_SEQUENCE_LENGTH)
        out[b_idx, s_idx, 38] = pos_val
        out[b_idx, s_idx, 39] = latest_flag[b_idx, s_idx].to(torch.float32)

        t_active = tile_code > 0
        if torch.any(t_active):
            tb, ts = torch.where(t_active)
            out[tb, ts, tile_code[tb, ts] - 1] = 1.0

        s_active = seat_code > 0
        if torch.any(s_active):
            sb, ss = torch.where(s_active)
            out[sb, ss, TILE_KIND_COUNT + seat_code[sb, ss] - 1] = 1.0
    return out


def resolve_cache_dir(jsonl_path: Path, cache_dir: Path | None) -> Path:
    root = cache_dir if cache_dir is not None else jsonl_path.parent / ".tensor_cache"
    return root / jsonl_path.stem


def tensor_array_specs(metadata: dict[str, Any]) -> dict[str, tuple[tuple[int, ...], np.dtype]]:
    specs: dict[str, tuple[tuple[int, ...], np.dtype]]
    if is_v4_metadata(metadata):
        specs = {
            "tile_planes": ((TILE_DISCRETE_PLANE_COUNT_V4, TILE_KIND_COUNT), np.dtype(np.uint8)),
            "tactical_planes": ((TILE_TACTICAL_PLANE_COUNT_V4, TILE_KIND_COUNT), np.dtype(np.float16)),
            "scalar_features": ((SCALAR_FEATURE_COUNT_V4,), np.dtype(np.float32)),
            "event_seq_compact": ((EVENT_SEQUENCE_LENGTH_V4, 4), np.dtype(np.uint8)),
            "opponent_fan_threat_target": ((3,), np.dtype(np.float32)),
        }
    else:
        specs = {
            "tile_planes": ((TILE_PLANE_COUNT, TILE_KIND_COUNT), np.dtype(np.uint8)),
            "scalar_features": ((SCALAR_FEATURE_COUNT,), np.dtype(np.float32)),
            "discard_seq_compact": ((DISCARD_SEQUENCE_LENGTH, 3), np.dtype(np.uint8)),
        }
    specs.update({
        "discard_mask": ((TILE_KIND_COUNT,), np.dtype(np.bool_)),
        "claim_mask": ((len(metadata["claim_actions"]),), np.dtype(np.bool_)),
        "self_kong_mask": ((len(metadata["self_kong_actions"]),), np.dtype(np.bool_)),
        "hu_mask": ((2,), np.dtype(np.bool_)),
        "discard_target": ((), np.dtype(np.int64)),
        "claim_target": ((), np.dtype(np.int64)),
        "self_kong_target": ((), np.dtype(np.int64)),
        "hu_target": ((), np.dtype(np.int64)),
        "value_target": ((1,), np.dtype(np.float32)),
        "score_bucket_target": ((), np.dtype(np.int64)),
        "opponent_tenpai_target": ((3,), np.dtype(np.float32)),
        "opponent_risk_target": ((3, TILE_KIND_COUNT), np.dtype(np.bool_)),
        "opponent_risk_mask": ((3, TILE_KIND_COUNT), np.dtype(np.bool_)),
        "fan_target": ((1,), np.dtype(np.float32)),
        "qualifying_fan_target": ((1,), np.dtype(np.float32)),
        "fan_family_target": ((FAN_FAMILY_COUNT,), np.dtype(np.float32)),
        "fan_family_mask": ((), np.dtype(np.bool_)),
        "sample_weight": ((1,), np.dtype(np.float32)),
        "decision_kind": ((), np.dtype(np.int64)),
    })
    return specs


def array_path(cache_dir: Path, name: str) -> Path:
    return cache_dir / f"{name}.npy"


def read_json(path: Path) -> dict[str, Any] | None:
    if not path.exists():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None


def file_signature(path: Path) -> dict[str, int]:
    stat = path.stat()
    return {"size": stat.st_size, "mtime_ns": stat.st_mtime_ns}


def expected_cache_manifest(dataset: MahjongDecisionDataset, num_samples: int | None = None) -> dict[str, Any]:
    tile_plane_count, scalar_feature_count, seq_len, seq_feat = dataset_feature_dims(dataset.metadata)
    manifest: dict[str, Any] = {
        "version": DISK_CACHE_VERSION,
        "jsonl": file_signature(dataset.jsonl_path),
        "metadata": file_signature(dataset.metadata_path),
        "schema_version": dataset.metadata.get("schema_version"),
        "tile_kind_count": TILE_KIND_COUNT,
        "tile_plane_count": tile_plane_count,
        "scalar_feature_count": scalar_feature_count,
        "discard_sequence_length": seq_len,
        "discard_event_feature_count": seq_feat,
        "claim_action_count": len(dataset.metadata["claim_actions"]),
        "self_kong_action_count": len(dataset.metadata["self_kong_actions"]),
    }
    if num_samples is not None:
        manifest["num_samples"] = num_samples
    return manifest


def cache_is_current(manifest: dict[str, Any] | None, dataset: MahjongDecisionDataset) -> bool:
    if manifest is None or not isinstance(manifest.get("num_samples"), int):
        return False

    expected = expected_cache_manifest(dataset)
    for key, expected_value in expected.items():
        if manifest.get(key) != expected_value:
            return False

    for name in tensor_array_specs(dataset.metadata):
        if not array_path(dataset.cache_dir, name).exists():
            return False
    return True


def count_jsonl_rows(jsonl_path: Path) -> int:
    with jsonl_path.open("rb") as handle:
        return sum(1 for line in handle if line.strip())


def batch_indexer_for_indices(indices: Sequence[int]) -> slice | np.ndarray:
    index_array = np.asarray(list(indices), dtype=np.int64)
    if index_array.size == 0:
        return index_array
    if index_array.size == 1:
        start = int(index_array[0])
        return slice(start, start + 1)
    if np.all(index_array[1:] == index_array[:-1] + 1):
        start = int(index_array[0])
        return slice(start, start + int(index_array.size))
    return index_array


def batch_indexers_for_indices(indices: Sequence[int]) -> list[slice | np.ndarray]:
    index_array = np.asarray(list(indices), dtype=np.int64)
    if index_array.size == 0:
        return [index_array]
    indexers: list[slice | np.ndarray] = []
    run_start = 0
    for position in range(1, int(index_array.size)):
        if index_array[position] != index_array[position - 1] + 1:
            indexers.append(batch_indexer_for_indices(index_array[run_start:position]))
            run_start = position
    indexers.append(batch_indexer_for_indices(index_array[run_start:]))
    return indexers


def read_indexed_array(
    mmap_array: np.ndarray,
    indexers: Sequence[slice | np.ndarray],
) -> np.ndarray:
    if len(indexers) == 1:
        return np.asarray(mmap_array[indexers[0]]).copy()
    return np.concatenate(
        [np.asarray(mmap_array[indexer]) for indexer in indexers],
        axis=0,
    ).copy()


def decode_jsonl_row(line: str, jsonl_path: Path, line_number: int) -> tuple[dict[str, Any], bool]:
    try:
        return json.loads(line), False
    except json.JSONDecodeError as exc:
        repaired_line = repair_control_character_quotes(line)
        if repaired_line != line:
            try:
                return json.loads(repaired_line), True
            except json.JSONDecodeError:
                pass
        raise ValueError(format_jsonl_decode_error(jsonl_path, line_number, line, exc)) from exc


def repair_control_character_quotes(line: str) -> str:
    return "".join(
        '"'
        if ord(char) < 32 and char not in ("\t", "\n", "\r")
        else char
        for char in line
    )


def format_jsonl_decode_error(
    jsonl_path: Path,
    line_number: int,
    line: str,
    error: json.JSONDecodeError,
) -> str:
    start = max(0, error.pos - 80)
    end = min(len(line), error.pos + 80)
    snippet = line[start:end].encode("unicode_escape").decode("ascii")
    return (
        f"invalid JSON in {jsonl_path} at line {line_number}, "
        f"column {error.colno}: {error.msg}; snippet={snippet}"
    )


def flush_disk_cache_arrays(
    arrays: dict[str, Any],
    row_index: int,
    flush_every_rows: int = CACHE_FLUSH_EVERY_ROWS,
) -> bool:
    if flush_every_rows <= 0 or row_index <= 0 or row_index % flush_every_rows != 0:
        return False
    for mmap_array in arrays.values():
        mmap_array.flush()
    return True


def load_metadata(metadata_path: Path) -> dict[str, Any]:
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    schema_version = metadata.get("schema_version")
    if schema_version not in SUPPORTED_METADATA_SCHEMA_VERSIONS:
        raise ValueError(
            f"unsupported metadata schema: {schema_version}; "
            f"expected one of {SUPPORTED_METADATA_SCHEMA_VERSIONS}. "
            "Re-export the dataset with backend/bot_trainer/v2/sft/run_sft_pipeline.py, "
            "then rebuild or remove "
            "the data cache."
        )
    if len(metadata["tile_keys"]) != TILE_KIND_COUNT:
        raise ValueError("metadata tile_keys must contain 34 entries")
    return metadata


def load_jsonl(jsonl_path: Path) -> list[dict[str, Any]]:
    if not jsonl_path.exists():
        return []
    return [
        json.loads(line)
        for line in jsonl_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def build_jsonl_offsets(jsonl_path: Path) -> list[int]:
    offsets: list[int] = []
    if not jsonl_path.exists():
        return offsets
    with jsonl_path.open("rb") as handle:
        while True:
            offset = handle.tell()
            line = handle.readline()
            if not line:
                break
            if line.strip():
                offsets.append(offset)
    return offsets


def build_encoder_lookups(metadata: dict[str, Any]) -> dict[str, dict[str, int]]:
    return {
        "tile_to_index": {tile_key: index for index, tile_key in enumerate(metadata["tile_keys"])},
        "claim_to_index": {
            action: index for index, action in enumerate(metadata["claim_actions"])
        },
        "self_kong_to_index": {
            action: index for index, action in enumerate(metadata["self_kong_actions"])
        },
    }


def encode_row(
    row: dict[str, Any],
    metadata: dict[str, Any],
    lookups: dict[str, dict[str, int]] | None = None,
) -> dict[str, np.ndarray]:
    context = row["context"]
    lookups = lookups or build_encoder_lookups(metadata)
    tile_to_index = lookups["tile_to_index"]
    claim_to_index = lookups["claim_to_index"]
    self_kong_to_index = lookups["self_kong_to_index"]
    use_v4 = is_v4_metadata(metadata)

    encoded = {
        "tile_planes": (
            encode_tile_planes_v4(context, tile_to_index)
            if use_v4
            else encode_tile_planes(context, tile_to_index)
        ),
        "scalar_features": (
            encode_scalar_features_v4(context)
            if use_v4
            else encode_scalar_features(context)
        ),
        "discard_sequence": (
            encode_event_sequence_v4(context, tile_to_index)
            if use_v4
            else encode_discard_sequence(context, tile_to_index)
        ),
        "discard_mask": encode_discard_mask(row, tile_to_index),
        "claim_mask": encode_claim_mask(row, claim_to_index, tile_to_index),
        "self_kong_mask": encode_self_kong_mask(row, self_kong_to_index),
        "hu_mask": encode_hu_mask(row),
        "discard_target": np.asarray(discard_target(row, tile_to_index), dtype=np.int64),
        "claim_target": np.asarray(claim_target(row, claim_to_index, tile_to_index), dtype=np.int64),
        "self_kong_target": np.asarray(self_kong_target(row, self_kong_to_index), dtype=np.int64),
        "hu_target": np.asarray(hu_target(row), dtype=np.int64),
        "value_target": np.asarray(
            [float(row["outcome"]["score_delta"]) / VALUE_TARGET_SCALE],
            dtype=np.float32,
        ),
        "score_bucket_target": np.asarray(
            score_bucket_target(row),
            dtype=np.int64,
        ),
        "opponent_tenpai_target": np.asarray(
            row["opponent_tenpai_target"], dtype=np.float32
        ),
        "opponent_risk_target": np.asarray(
            row["opponent_risk_target"], dtype=np.float32
        ),
        "opponent_risk_mask": np.asarray(row["opponent_risk_mask"], dtype=np.bool_),
        "fan_target": fan_target(row),
        "qualifying_fan_target": qualifying_fan_target(row),
        "fan_family_target": fan_family_target(row),
        "fan_family_mask": np.asarray(
            bool(row.get("outcome", {}).get("won", False)),
            dtype=np.bool_,
        ),
        "sample_weight": sample_weight(row),
        "decision_kind": np.asarray(decision_kind_index(row["decision_kind"]), dtype=np.int64),
    }
    if use_v4:
        encoded["opponent_fan_threat_target"] = opponent_fan_threat_target(row)
    return encoded


def opponent_fan_threat_target(row: dict[str, Any]) -> np.ndarray:
    raw = row.get("opponent_fan_threat_target")
    if isinstance(raw, list) and len(raw) == 3:
        return np.asarray(raw, dtype=np.float32)
    return np.zeros((3,), dtype=np.float32)


def _is_identical_meld(meld: Sequence[str]) -> bool:
    return bool(meld) and all(tile_key == meld[0] for tile_key in meld)


def encode_tile_planes(context: dict[str, Any], tile_to_index: dict[str, int]) -> np.ndarray:
    planes = np.zeros((TILE_PLANE_COUNT, TILE_KIND_COUNT), dtype=np.float32)

    # Planes 0..3: own concealed tiles thermometer encoding (>=1, >=2, >=3, >=4).
    own_counts = np.zeros((TILE_KIND_COUNT,), dtype=np.int32)
    for tile in context["player"]["concealed_tiles"]:
        if tile.get("is_flower", False):
            continue
        index = tile_to_index.get(tile["tile_key"])
        if index is not None:
            own_counts[index] = min(4, own_counts[index] + 1)
    for level in range(4):
        planes[level] = (own_counts > level).astype(np.float32)

    # Planes 4..7: own melds split by chow / open pung / open kong / concealed kong.
    meld_groups = context["player"].get("meld_tile_key_groups", [])
    meld_open_flags = context["player"].get("meld_open_flags", [])
    for meld_idx, meld in enumerate(meld_groups):
        is_open = bool(meld_open_flags[meld_idx]) if meld_idx < len(meld_open_flags) else True
        if len(meld) == 4 and _is_identical_meld(meld):
            idx = tile_to_index.get(meld[0])
            if idx is not None:
                planes[6 if is_open else 7, idx] = 1.0
        elif len(meld) == 3 and _is_identical_meld(meld):
            idx = tile_to_index.get(meld[0])
            if idx is not None:
                planes[5, idx] = 1.0
        else:
            add_normalized_count_plane(planes, 4, meld, tile_to_index)

    # Plane 8: remaining unknown copies per tile kind normalized to [0, 1].
    known_counts = own_counts.copy()
    for tile_key in context.get("visible_tile_keys", []):
        idx = tile_to_index.get(tile_key)
        if idx is not None:
            known_counts[idx] += 1
    melds_by_seat = context.get("opponent_melds_by_seat", [])
    for seat_melds in melds_by_seat:
        for meld in seat_melds:
            if len(meld) == 4 and _is_identical_meld(meld):
                idx = tile_to_index.get(meld[0])
                if idx is not None:
                    known_counts[idx] += 1
    planes[8] = np.clip(4 - known_counts, 0, 4).astype(np.float32) / 4.0

    # Plane 9: own discards (count / 4).
    seat_index = int(context["seat_index"])
    seat_count = max(1, int(context.get("seat_count", 4)))
    discards_by_seat = context.get("opponent_discards_by_seat", [])
    if seat_index < len(discards_by_seat):
        add_normalized_count_plane(planes, 9, discards_by_seat[seat_index], tile_to_index)

    # Planes 10..15: opponent +1/+2/+3 discards & melds (count / 4).
    # Planes 16..18: opponent +1/+2/+3 pung/kong meld indicator.
    for offset in range(1, 4):
        seat = (seat_index + offset) % seat_count
        if seat < len(discards_by_seat):
            add_normalized_count_plane(planes, 10 + (offset - 1) * 2, discards_by_seat[seat], tile_to_index)
        if seat < len(melds_by_seat):
            add_normalized_count_plane(planes, 11 + (offset - 1) * 2, flatten(melds_by_seat[seat]), tile_to_index)
            for meld in melds_by_seat[seat]:
                if len(meld) >= 3 and _is_identical_meld(meld):
                    idx = tile_to_index.get(meld[0])
                    if idx is not None:
                        planes[15 + offset, idx] = 1.0

    # Plane 19: last_discard_tile_key.
    last_discard = context.get("last_discard_tile_key")
    if last_discard in tile_to_index:
        planes[19, tile_to_index[last_discard]] = 1.0

    # Plane 20: drawn_tile.
    drawn_tile_id = context.get("drawn_tile_id")
    if drawn_tile_id is not None:
        for tile in context["player"]["concealed_tiles"]:
            if not tile.get("is_flower", False) and tile.get("tile_id") == drawn_tile_id:
                idx = tile_to_index.get(tile["tile_key"])
                if idx is not None:
                    planes[20, idx] = 1.0
                break

    # Plane 21: restricted_discard_tile_key.
    restricted = context.get("restricted_discard_tile_key")
    if restricted in tile_to_index:
        planes[21, tile_to_index[restricted]] = 1.0

    # Plane 22: round wind tile one-hot (27..30).
    round_wind = context.get("round_wind", "east")
    round_wind_idx = int(ROUND_WIND_TO_INDEX.get(round_wind, 0.0))
    planes[22, 27 + round_wind_idx] = 1.0

    # Plane 23: seat wind tile one-hot (27..30).
    seat_wind = context.get("seat_wind") or seat_wind_key(
        seat_index,
        int(context.get("dealer_seat", 0)),
    )
    seat_wind_idx = int(ROUND_WIND_TO_INDEX.get(seat_wind, 0.0))
    planes[23, 27 + seat_wind_idx] = 1.0

    return planes


def encode_discard_sequence(context: dict[str, Any], tile_to_index: dict[str, int]) -> np.ndarray:
    sequence = np.zeros(
        (DISCARD_SEQUENCE_LENGTH, DISCARD_EVENT_FEATURE_COUNT),
        dtype=np.float32,
    )
    history = context.get("discard_history", [])
    seat_index = int(context.get("seat_index", 0))
    seat_count = max(1, int(context.get("seat_count", 4)))
    retained = history[-DISCARD_SEQUENCE_LENGTH:]
    start = DISCARD_SEQUENCE_LENGTH - len(retained)
    for offset, event in enumerate(retained):
        slot = start + offset
        tile_index_value = tile_to_index.get(str(event.get("tile_key", "")))
        if tile_index_value is not None:
            sequence[slot, tile_index_value] = 1.0
        event_seat = int(event.get("seat_index", seat_index))
        relative_seat = (event_seat + seat_count - seat_index) % seat_count
        if 0 <= relative_seat < 4:
            sequence[slot, TILE_KIND_COUNT + relative_seat] = 1.0
        sequence[slot, 38] = float(slot + 1) / float(DISCARD_SEQUENCE_LENGTH)
        sequence[slot, 39] = 1.0 if offset == len(retained) - 1 else 0.0
    return sequence


def encode_scalar_features(context: dict[str, Any]) -> np.ndarray:
    features = np.zeros((SCALAR_FEATURE_COUNT,), dtype=np.float32)
    seat_index = int(context["seat_index"])
    features[0] = seat_index / 3.0
    features[1] = int(context.get("dealer_seat", 0)) / 3.0
    features[2] = max(0, int(context.get("wall_tiles_remaining", 0))) / 84.0
    features[3] = len(context["player"].get("meld_tile_key_groups", [])) / 4.0
    features[4] = int(context["player"].get("flower_count", 0)) / 8.0
    features[5] = 1.0 if context.get("restricted_discard_tile_key") is not None else 0.0
    features[6] = 1.0 if context.get("drawn_tile_id") is not None else 0.0
    features[7] = len(context.get("self_kong_candidates", [])) / 4.0
    features[8] = len(context.get("claim_options", [])) / 4.0
    scores = context.get("cumulative_scores", [])
    features[9] = float(scores[seat_index]) / 100.0 if seat_index < len(scores) else 0.0
    
    round_wind = context.get("round_wind", "east")
    round_wind_val = ROUND_WIND_TO_INDEX.get(round_wind, 0.0)
    features[10] = round_wind_val / 3.0
    seat_wind = context.get("seat_wind") or seat_wind_key(
        seat_index,
        int(context.get("dealer_seat", 0)),
    )
    seat_wind_val = ROUND_WIND_TO_INDEX.get(seat_wind, 0.0)
    features[11] = 1.0 if seat_wind == round_wind else 0.0
    features[12] = int(context.get("minimum_hu_fan", 8)) / 16.0

    meld_groups = context["player"].get("meld_tile_key_groups", [])
    meld_open_flags = context["player"].get("meld_open_flags", [])
    open_meld_count = 0
    chow_count = 0
    pung_or_kong_count = 0
    for idx, meld in enumerate(meld_groups):
        if idx >= len(meld_open_flags) or bool(meld_open_flags[idx]):
            open_meld_count += 1
        if len(meld) >= 3 and _is_identical_meld(meld):
            pung_or_kong_count += 1
        elif meld:
            chow_count += 1
    features[13] = 1.0 if open_meld_count == 0 else 0.0
    features[14] = min(4, open_meld_count) / 4.0
    features[15] = min(4, chow_count) / 4.0
    features[16] = min(4, pung_or_kong_count) / 4.0
    features[17] = seat_wind_val / 3.0

    return features


def encode_tile_planes_v4(context: dict[str, Any], tile_to_index: dict[str, int]) -> np.ndarray:
    planes = np.zeros((TILE_PLANE_COUNT_V4, TILE_KIND_COUNT), dtype=np.float32)
    planes[:TILE_PLANE_COUNT] = encode_tile_planes(context, tile_to_index)

    seat_index = int(context["seat_index"])
    seat_count = max(1, int(context.get("seat_count", 4)))

    # Planes 24..27: opponent +1/+2/+3 hand-cut (手切) discard counts (count / 4.0)
    for event in context.get("table_events", []):
        if int(event.get("event_kind", 0)) != TABLE_EVENT_HAND_CUT:
            continue
        event_seat = int(event.get("seat_index", seat_index))
        rel = (event_seat + seat_count - seat_index) % seat_count
        if 1 <= rel <= 3:
            ti = tile_to_index.get(str(event.get("tile_key", "")))
            if ti is not None:
                planes[24 + rel - 1, ti] = min(1.0, planes[24 + rel - 1, ti] + 0.25)

    # Planes 27..30: opponent +1/+2/+3 chow meld tile counts (count / 4.0)
    melds_by_seat = context.get("opponent_melds_by_seat", [])
    for offset in range(1, 4):
        seat = (seat_index + offset) % seat_count
        if seat < len(melds_by_seat):
            for meld in melds_by_seat[seat]:
                if meld and not _is_identical_meld(meld):
                    add_normalized_count_plane(planes, 27 + offset - 1, meld, tile_to_index)

    # Planes 30..34: exact Guobiao >=8-fan tactical planes unpacked from Rust sparse export
    for entry in context.get("tactical_entries_v4", []):
        if len(entry) < 4:
            continue
        ti = int(entry[0])
        if 0 <= ti < TILE_KIND_COUNT:
            planes[30, ti] = 1.0
            planes[31, ti] = float(entry[1]) / 1000.0
            planes[32, ti] = float(entry[2]) / 1000.0
            planes[33, ti] = float(entry[3]) / 1000.0

    return planes


def encode_scalar_features_v4(context: dict[str, Any]) -> np.ndarray:
    features = np.zeros((SCALAR_FEATURE_COUNT_V4,), dtype=np.float32)
    features[:SCALAR_FEATURE_COUNT] = encode_scalar_features(context)

    seat_index = int(context["seat_index"])
    seat_count = max(1, int(context.get("seat_count", 4)))
    melds_by_seat = context.get("opponent_melds_by_seat", [])
    table_events = context.get("table_events", [])

    for offset in range(1, 4):
        seat = (seat_index + offset) % seat_count
        opp_melds = len(melds_by_seat[seat]) if seat < len(melds_by_seat) else 0
        features[18 + offset - 1] = min(4, opp_melds) / 4.0

        recent_total = 0
        recent_hand_cut = 0
        for event in reversed(table_events):
            if int(event.get("seat_index", -1)) != seat:
                continue
            kind = int(event.get("event_kind", 0))
            if kind in (TABLE_EVENT_HAND_CUT, TABLE_EVENT_TSUMOGIRI):
                recent_total += 1
                if kind == TABLE_EVENT_HAND_CUT:
                    recent_hand_cut += 1
                if recent_total >= 6:
                    break
        features[21 + offset - 1] = (
            float(recent_hand_cut) / float(recent_total) if recent_total > 0 else 0.0
        )

    features[24] = 1.0 if bool(context.get("self_tenpai_reachable", False)) else 0.0
    event_len = len(table_events) if table_events else len(context.get("discard_history", []))
    features[25] = float(min(event_len, EVENT_SEQUENCE_LENGTH_V4)) / float(EVENT_SEQUENCE_LENGTH_V4)
    return features


def _resolved_table_events(context: dict[str, Any]) -> list[dict[str, Any]]:
    events = context.get("table_events")
    if events:
        return events
    return [
        {
            "seat_index": e.get("seat_index", 0),
            "tile_key": e.get("tile_key", ""),
            "event_kind": TABLE_EVENT_HAND_CUT,
        }
        for e in context.get("discard_history", [])
    ]


def encode_event_sequence_v4_compact(
    context: dict[str, Any],
    tile_to_index: dict[str, int],
) -> np.ndarray:
    compact = np.zeros((EVENT_SEQUENCE_LENGTH_V4, 4), dtype=np.uint8)
    events = _resolved_table_events(context)
    seat_index = int(context.get("seat_index", 0))
    seat_count = max(1, int(context.get("seat_count", 4)))
    retained = events[-EVENT_SEQUENCE_LENGTH_V4:]
    retained_len = len(retained)
    start = EVENT_SEQUENCE_LENGTH_V4 - retained_len
    for offset, event in enumerate(retained):
        slot = start + offset
        event_seat = int(event.get("seat_index", seat_index))
        event_kind = int(event.get("event_kind", TABLE_EVENT_HAND_CUT))
        hide_tile = event_kind == TABLE_EVENT_CONCEALED_KONG and event_seat != seat_index
        if not hide_tile:
            ti = tile_to_index.get(str(event.get("tile_key", "")))
            if ti is not None:
                compact[slot, 0] = ti + 1
        rel = (event_seat + seat_count - seat_index) % seat_count
        if 0 <= rel < 4:
            compact[slot, 1] = rel + 1
        if 1 <= event_kind <= 7:
            compact[slot, 2] = event_kind
        if offset + 1 == retained_len:
            compact[slot, 3] = 1
    return compact


def encode_event_sequence_v4(
    context: dict[str, Any],
    tile_to_index: dict[str, int],
) -> np.ndarray:
    sequence = np.zeros((EVENT_SEQUENCE_LENGTH_V4, EVENT_FEATURE_COUNT_V4), dtype=np.float32)
    events = _resolved_table_events(context)
    seat_index = int(context.get("seat_index", 0))
    seat_count = max(1, int(context.get("seat_count", 4)))
    retained = events[-EVENT_SEQUENCE_LENGTH_V4:]
    retained_len = len(retained)
    start = EVENT_SEQUENCE_LENGTH_V4 - retained_len
    for offset, event in enumerate(retained):
        slot = start + offset
        event_seat = int(event.get("seat_index", seat_index))
        event_kind = int(event.get("event_kind", TABLE_EVENT_HAND_CUT))
        hide_tile = event_kind == TABLE_EVENT_CONCEALED_KONG and event_seat != seat_index
        if not hide_tile:
            ti = tile_to_index.get(str(event.get("tile_key", "")))
            if ti is not None:
                sequence[slot, ti] = 1.0
        rel = (event_seat + seat_count - seat_index) % seat_count
        if 0 <= rel < 4:
            sequence[slot, TILE_KIND_COUNT + rel] = 1.0
        if 1 <= event_kind <= 7:
            sequence[slot, 38 + event_kind - 1] = 1.0
        sequence[slot, 45] = float(slot + 1) / float(EVENT_SEQUENCE_LENGTH_V4)
        if offset + 1 == retained_len:
            sequence[slot, 46] = 1.0
        sequence[slot, 47] = 1.0
    return sequence


def seat_wind_key(seat_index: int, dealer_seat: int) -> str:
    return STANDARD_WIND_ORDER[(seat_index + 4 - dealer_seat) % 4]


def encode_discard_mask(row: dict[str, Any], tile_to_index: dict[str, int]) -> np.ndarray:
    mask = np.zeros((TILE_KIND_COUNT,), dtype=np.bool_)
    for action in row.get("legal_actions", []):
        if action.startswith("discard:"):
            tile_key = action.split(":", 1)[1]
            if tile_key in tile_to_index:
                mask[tile_to_index[tile_key]] = True
    return mask


def encode_claim_mask(
    row: dict[str, Any],
    claim_to_index: dict[str, int],
    tile_to_index: dict[str, int],
) -> np.ndarray:
    mask = np.zeros((len(claim_to_index),), dtype=np.bool_)
    last_discard = row.get("context", {}).get("last_discard_tile_key")
    for action in row.get("legal_actions", []):
        if action == "pass":
            mask[claim_to_index["pass"]] = True
        elif action.startswith("claim:"):
            claim_name = claim_name_from_action_id(action, last_discard, tile_to_index)
            if claim_name in claim_to_index:
                mask[claim_to_index[claim_name]] = True
    return mask


def encode_self_kong_mask(row: dict[str, Any], self_kong_to_index: dict[str, int]) -> np.ndarray:
    mask = np.zeros((len(self_kong_to_index),), dtype=np.bool_)
    for action in row.get("legal_actions", []):
        if action == "pass":
            mask[self_kong_to_index["pass"]] = True
        elif action.startswith("self_kong:"):
            kind = action.split(":", 2)[1]
            if kind in self_kong_to_index:
                mask[self_kong_to_index[kind]] = True
    return mask


def encode_hu_mask(row: dict[str, Any]) -> np.ndarray:
    legal_actions = row.get("legal_actions", [])
    return np.asarray([True, any(action == "claim:hu" or action == "hu" for action in legal_actions)])


def discard_target(row: dict[str, Any], tile_to_index: dict[str, int]) -> int:
    label = row["label"]
    if label["type"] != "discard":
        return IGNORE_INDEX
    return tile_to_index[label["tile_key"]]


def claim_target(
    row: dict[str, Any],
    claim_to_index: dict[str, int],
    tile_to_index: dict[str, int],
) -> int:
    label_type = row["label"]["type"]
    if label_type == "pass":
        if row["decision_kind"] in {"claim_window", "rob_kong"}:
            return claim_to_index["pass"]
        return IGNORE_INDEX
    if label_type == "hu":
        if row["decision_kind"] in {"claim_window", "rob_kong"}:
            return claim_to_index["hu"]
        return IGNORE_INDEX
    if label_type == "claim_pung":
        return claim_to_index["pung"]
    if label_type == "claim_kong":
        return claim_to_index["kong"]
    if label_type == "claim_chow":
        claim_name = chow_claim_name(
            row.get("context", {}).get("last_discard_tile_key"),
            row["label"].get("middle_tile_key"),
            tile_to_index,
        )
        return claim_to_index[claim_name]
    return IGNORE_INDEX


def self_kong_target(row: dict[str, Any], self_kong_to_index: dict[str, int]) -> int:
    label = row["label"]
    if label["type"] == "pass" and any(
        action.startswith("self_kong:") for action in row.get("legal_actions", [])
    ):
        return self_kong_to_index["pass"]
    if label["type"] != "self_kong":
        return IGNORE_INDEX
    return self_kong_to_index[label["kind"]]


def hu_target(row: dict[str, Any]) -> int:
    label_type = row["label"]["type"]
    if label_type == "hu":
        return 1
    legal_actions = row.get("legal_actions", [])
    if any(action == "claim:hu" or action == "hu" for action in legal_actions):
        return 0
    return IGNORE_INDEX


def score_bucket_target(row: dict[str, Any]) -> int:
    delta = float(row.get("outcome", {}).get("score_delta", 0.0))
    if delta <= -24.0:
        return 0
    if delta < 0.0:
        return 1
    if delta == 0.0:
        return 2
    if delta < 32.0:
        return 3
    return 4


def fan_family_target(row: dict[str, Any]) -> np.ndarray:
    raw = row.get("outcome", {}).get("fan_families")
    if isinstance(raw, list) and len(raw) == FAN_FAMILY_COUNT:
        return np.asarray(raw, dtype=np.float32)
    return np.zeros((FAN_FAMILY_COUNT,), dtype=np.float32)


def fan_target(row: dict[str, Any]) -> np.ndarray:
    fan_count = max(0.0, float(row.get("outcome", {}).get("fan_count", 0.0)))
    return np.asarray([fan_count / FAN_TARGET_SCALE], dtype=np.float32)


def qualifying_fan_target(row: dict[str, Any]) -> np.ndarray:
    fan_count = max(0.0, float(row.get("outcome", {}).get("fan_count", 0.0)))
    return np.asarray([min(fan_count, QUALIFYING_FAN_TARGET) / QUALIFYING_FAN_TARGET], dtype=np.float32)


def sample_weight(row: dict[str, Any]) -> np.ndarray:
    weight = float(row.get("sample_weight", 1.0))
    return np.asarray([max(0.0, weight)], dtype=np.float32)


def decision_kind_index(decision_kind: str) -> int:
    return {"active_turn": 0, "claim_window": 1, "rob_kong": 2}.get(decision_kind, -1)


def claim_name_from_action_id(
    action: str,
    last_discard: str | None,
    tile_to_index: dict[str, int],
) -> str:
    parts = action.split(":")
    if len(parts) < 2:
        return action
    if parts[1] != "chow":
        return parts[1]
    middle_tile_key = parts[2] if len(parts) > 2 else None
    return chow_claim_name(last_discard, middle_tile_key, tile_to_index)


def chow_claim_name(
    last_discard: str | None,
    middle_tile_key: str | None,
    tile_to_index: dict[str, int],
) -> str:
    if last_discard not in tile_to_index or middle_tile_key not in tile_to_index:
        return "chow_mid"
    discard_index = tile_to_index[last_discard]
    middle_index = tile_to_index[middle_tile_key]
    if discard_index >= 27 or middle_index >= 27 or discard_index // 9 != middle_index // 9:
        return "chow_mid"
    if discard_index == middle_index - 1:
        return "chow_left"
    if discard_index == middle_index + 1:
        return "chow_right"
    return "chow_mid"


def add_count_plane(
    planes: np.ndarray,
    plane: int,
    tile_keys: list[str],
    tile_to_index: dict[str, int],
) -> None:
    for tile_key in tile_keys:
        index = tile_to_index.get(tile_key)
        if index is not None:
            planes[plane, index] = min(4.0, planes[plane, index] + 1.0)


def add_normalized_count_plane(
    planes: np.ndarray,
    plane: int,
    tile_keys: Sequence[str],
    tile_to_index: dict[str, int],
) -> None:
    for tile_key in tile_keys:
        index = tile_to_index.get(tile_key)
        if index is not None:
            planes[plane, index] = min(1.0, planes[plane, index] + 0.25)


def flatten(groups: list[list[str]]) -> list[str]:
    return [tile_key for group in groups for tile_key in group]
