#!/usr/bin/env python3
"""Headless auto-polling Google Colab GPU trainer for Guobiao Mahjong PPO v4.

Polls for Colab Pro GPU capacity (default: L4) via `google-colab-cli`, prevents
orphaned runtimes on ReadTimeout, runs `colab_v4_remote_worker.py` unattended
(no Google Drive OAuth prompt required), periodically syncs checkpoints back to
local disk, auto-resumes across disconnects, runs a final 800-deal duplicate
evaluation, downloads all artifacts, and cleanly terminates the Colab VM.

Run with the colab-cli venv Python:
    /root/.colab-venv/bin/python backend/bot_trainer/v2/rl/colab_autopoll_train.py
"""

from __future__ import annotations

import argparse
import json
import os
import random
import re
import signal
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

REMOTE_OUT_DIR = "/content/ppo_v4_out"
SYNC_FILES = [
    "ppo_metrics.jsonl",
    "latest_ppo.pt",
    "best_ppo.pt",
    "best_ppo.onnx",
    "best_ppo.onnx.data",
    "best_ppo.onnx.manifest.json",
    "final_ppo.onnx",
    "final_ppo.onnx.data",
    "final_ppo.onnx.manifest.json",
    "final_eval800_summary.json",
    "final_eval_best_ppo_rw0.90.json",
    "final_eval_final_ppo_rw0.90.json",
    "final_eval_final_ppo_rw0.00.json",
]


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


class Logger:
    def __init__(self, log_path: Path, status_path: Path) -> None:
        self.log_path = log_path
        self.status_path = status_path
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()

    def log(self, msg: str) -> None:
        line = f"[{utc_now()}] {msg}"
        with self._lock:
            print(line, flush=True)
            with self.log_path.open("a", encoding="utf-8") as fh:
                fh.write(line + "\n")

    def write_raw(self, text: str) -> None:
        with self._lock:
            sys.stdout.write(text)
            sys.stdout.flush()
            with self.log_path.open("a", encoding="utf-8") as fh:
                fh.write(text)

    def update_status(self, **kwargs: Any) -> None:
        payload = {"updated_at": utc_now(), **kwargs}
        tmp = self.status_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
        tmp.replace(self.status_path)


def _colab_state():
    """Return initialized colab_cli state module when running inside colab venv."""
    try:
        from colab_cli.common import state

        return state
    except Exception:
        return None


def list_server_assignments() -> list[Any]:
    state = _colab_state()
    if state is None:
        return []
    try:
        return list(state.client.list_assignments())
    except Exception:
        return []


def adopt_assignment_into_store(session_name: str, assignment: Any) -> bool:
    """Register an orphaned server assignment into local colab-cli store so CLI can drive it."""
    state = _colab_state()
    if state is None:
        return False
    try:
        from colab_cli.client import Shape
        from colab_cli.state import SessionState

        rpi = assignment.runtime_proxy_info
        s = SessionState(
            name=session_name,
            token=rpi.token,
            url=rpi.url,
            endpoint=assignment.endpoint,
            token_expires_at=rpi.expires_at(),
            variant=assignment.variant.name,
            accelerator=assignment.accelerator.value,
            machine_shape=(
                Shape.HIGH_RAM.name if assignment.machine_shape == Shape.HIGH_RAM else Shape.STANDARD.name
            ),
        )
        state.store.add(s)
        return True
    except Exception:
        return False


def unassign_endpoint_directly(endpoint: str) -> None:
    state = _colab_state()
    if state is None:
        return
    try:
        state.client.unassign(endpoint)
    except Exception:
        pass


def get_cu_balance(colab_bin: str) -> float | None:
    try:
        out = subprocess.check_output([colab_bin, "usage"], text=True, stderr=subprocess.STDOUT, timeout=30)
        m = re.search(r"Current balance:\s*([0-9.]+)", out)
        return float(m.group(1)) if m else None
    except Exception:
        return None


def stop_session_clean(
    colab_bin: str,
    session_name: str,
    initial_endpoints: set[str],
    logger: Logger,
) -> None:
    try:
        subprocess.run(
            [colab_bin, "stop", "-s", session_name],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=30,
            check=False,
        )
    except Exception as exc:
        logger.log(f"Warning: colab stop raised {exc}")

    # Double-check server side to ensure zero newly created orphan endpoints remain
    for a in list_server_assignments():
        if a.endpoint not in initial_endpoints:
            logger.log(f"Cleaning up newly created server assignment {a.endpoint} ({a.accelerator.value})")
            unassign_endpoint_directly(a.endpoint)


def try_acquire_gpu(
    colab_bin: str,
    session_name: str,
    gpu: str,
    assign_timeout: int,
    initial_endpoints: set[str],
    logger: Logger,
) -> tuple[bool, str]:
    """Attempt to allocate a Colab GPU session; adopt newly created orphan on ReadTimeout."""
    pre_endpoints = {a.endpoint for a in list_server_assignments()}
    env = os.environ.copy()
    env["COLAB_CLI_ASSIGN_RETRIES"] = "0"
    env["COLAB_CLI_REQUEST_TIMEOUT"] = str(assign_timeout)

    cmd = [colab_bin, "new", "-s", session_name, "--gpu", gpu]
    if gpu.upper() == "T4":
        cmd.append("--high-mem")

    logger.log(f"Trying to acquire Colab GPU '{gpu}' (timeout={assign_timeout}s)...")
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=assign_timeout + 20,
            check=False,
        )
        out = (proc.stdout or "").strip()
        if proc.returncode == 0 and "Session READY" in out:
            logger.log(f"SUCCESS: Acquired Colab GPU '{gpu}' as session '{session_name}'.")
            return True, f"acquired:{gpu}"

        # Summarize error cleanly
        last_lines = " | ".join(line.strip() for line in out.splitlines()[-4:] if line.strip())
        logger.log(f"GPU '{gpu}' attempt failed (rc={proc.returncode}): {last_lines[:240]}")
    except subprocess.TimeoutExpired:
        logger.log(f"GPU '{gpu}' subprocess hit outer timeout ({assign_timeout + 20}s).")

    # Orphan check: if backend finished provisioning right after ReadTimeout, adopt or clean it!
    time.sleep(8)
    post_assignments = list_server_assignments()
    for a in post_assignments:
        if a.endpoint not in pre_endpoints and a.endpoint not in initial_endpoints:
            if a.accelerator.value.upper() == gpu.upper():
                if adopt_assignment_into_store(session_name, a):
                    logger.log(
                        f"ADOPTED late-allocated '{gpu}' assignment {a.endpoint} into session '{session_name}'!"
                    )
                    return True, f"adopted:{gpu}"
            logger.log(f"Terminating unexpected orphan assignment {a.endpoint} ({a.accelerator.value})")
            unassign_endpoint_directly(a.endpoint)

    return False, f"unavailable:{gpu}"


def download_remote_artifacts(
    colab_bin: str,
    session_name: str,
    local_out: Path,
    logger: Logger,
    *,
    quiet: bool = False,
) -> list[str]:
    local_out.mkdir(parents=True, exist_ok=True)
    downloaded: list[str] = []
    for fname in SYNC_FILES:
        remote = f"{REMOTE_OUT_DIR}/{fname}"
        dst = local_out / fname
        tmp = local_out / f".{fname}.tmp"
        proc = subprocess.run(
            [colab_bin, "download", "-s", session_name, remote, str(tmp)],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=180,
            check=False,
        )
        if proc.returncode == 0 and tmp.is_file() and tmp.stat().st_size > 0:
            tmp.replace(dst)
            downloaded.append(fname)
        else:
            tmp.unlink(missing_ok=True)
    if downloaded and not quiet:
        logger.log(f"Synced {len(downloaded)} files to {local_out}: {', '.join(downloaded)}")
    return downloaded


def upload_resume_state(
    colab_bin: str,
    session_name: str,
    local_out: Path,
    logger: Logger,
) -> None:
    latest = local_out / "latest_ppo.pt"
    if not latest.is_file():
        return
    logger.log(f"Found existing local checkpoint {latest} ({latest.stat().st_size / 1e6:.1f} MB); uploading to resume...")
    # Ensure remote directory exists first
    subprocess.run(
        [colab_bin, "exec", "-s", session_name, "--timeout", "60"],
        input=f"import os; os.makedirs('{REMOTE_OUT_DIR}', exist_ok=True); print('READY_DIR')\n",
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=90,
        check=True,
    )
    for fname in ("latest_ppo.pt", "ppo_metrics.jsonl", "best_ppo.pt", "best_ppo.onnx", "best_ppo.onnx.data", "best_ppo.onnx.manifest.json"):
        src = local_out / fname
        if src.is_file():
            proc = subprocess.run(
                [colab_bin, "upload", "-s", session_name, str(src), f"{REMOTE_OUT_DIR}/{fname}"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=300,
                check=False,
            )
            if proc.returncode == 0:
                logger.log(f"  Uploaded {fname} for resume")
            else:
                logger.log(f"  Warning: failed uploading {fname}: {(proc.stdout or '').strip()}")


def read_last_logged_iter(local_out: Path) -> int:
    metrics = local_out / "ppo_metrics.jsonl"
    if not metrics.is_file():
        return 0
    last_iter = 0
    try:
        for line in metrics.read_text(encoding="utf-8").splitlines():
            if line.strip():
                last_iter = int(json.loads(line).get("iteration", last_iter))
    except Exception:
        pass
    return last_iter


def parse_args() -> argparse.Namespace:
    default_worker = Path(__file__).resolve().parent / "colab_v4_remote_worker.py"
    p = argparse.ArgumentParser(description="Auto-poll Colab Pro GPU and run PPO v4 training unattended")
    p.add_argument("--gpus", default="L4", help="Comma-separated GPU priority list (e.g. L4 or L4,A100)")
    p.add_argument("--session", default="ppo4", help="Colab CLI session name")
    p.add_argument("--colab-bin", default="/usr/local/bin/colab", help="Path to colab CLI binary")
    p.add_argument("--worker-script", type=Path, default=default_worker)
    p.add_argument("--local-out", type=Path, default=Path("/root/mahjong/runs/ppo_v4_main"))
    p.add_argument("--iterations", type=int, default=200)
    p.add_argument("--hands-per-iter", type=int, default=2048)
    p.add_argument("--final-eval-deals", type=int, default=800)
    p.add_argument("--poll-interval", type=int, default=120, help="Base seconds between failed GPU polls")
    p.add_argument("--assign-timeout", type=int, default=90, help="HTTP timeout (s) per GPU assign request")
    p.add_argument("--sync-interval", type=int, default=480, help="Seconds between live checkpoint syncs")
    p.add_argument("--max-wait-hours", type=float, default=24.0)
    p.add_argument("--min-cu", type=float, default=15.0, help="Stop polling if CU balance falls below this")
    p.add_argument("--dry-run", action="store_true", help="Verify config/auth/assignments and exit")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    gpus = [g.strip().upper() for g in args.gpus.split(",") if g.strip()]
    assert gpus, "--gpus cannot be empty"
    assert args.worker_script.is_file(), f"Missing worker script: {args.worker_script}"

    args.local_out.mkdir(parents=True, exist_ok=True)
    logger = Logger(args.local_out / "autopoll.log", args.local_out / "autopoll_status.json")

    stop_requested = threading.Event()
    initial_endpoints = {a.endpoint for a in list_server_assignments()}

    def _handle_signal(signum: int, _frame: Any) -> None:
        logger.log(f"Received signal {signum}; shutting down cleanly...")
        stop_requested.set()

    signal.signal(signal.SIGINT, _handle_signal)
    signal.signal(signal.SIGTERM, _handle_signal)

    balance = get_cu_balance(args.colab_bin)
    logger.log(
        f"Auto-poll PPO v4 started | gpus={gpus} session={args.session} "
        f"iters={args.iterations} hands/iter={args.hands_per_iter} "
        f"local_out={args.local_out} balance={balance} CU initial_endpoints={len(initial_endpoints)}"
    )
    logger.update_status(
        phase="initialized",
        gpus=gpus,
        balance_cu=balance,
        last_iter=read_last_logged_iter(args.local_out),
    )

    if args.dry_run:
        logger.log("Dry-run checks passed cleanly.")
        return 0

    deadline = time.monotonic() + args.max_wait_hours * 3600.0
    attempt = 0

    while not stop_requested.is_set():
        final_summary = args.local_out / "final_eval800_summary.json"
        if final_summary.is_file():
            logger.log(f"Found completed {final_summary}; nothing left to train!")
            logger.update_status(
                phase="completed",
                balance_cu=get_cu_balance(args.colab_bin),
                last_iter=read_last_logged_iter(args.local_out),
                summary_path=str(final_summary),
            )
            return 0

        if time.monotonic() > deadline:
            logger.log(f"Reached max wait window ({args.max_wait_hours}h) without completion. Exiting.")
            logger.update_status(phase="timeout", attempt=attempt)
            return 2

        balance = get_cu_balance(args.colab_bin)
        if balance is not None and balance < args.min_cu:
            logger.log(f"CU balance {balance:.2f} < safety floor {args.min_cu:.2f}; aborting safely.")
            logger.update_status(phase="low_balance", balance_cu=balance)
            return 3

        attempt += 1
        acquired_gpu: str | None = None
        for gpu in gpus:
            if stop_requested.is_set():
                break
            logger.update_status(
                phase="polling",
                attempt=attempt,
                trying_gpu=gpu,
                balance_cu=balance,
                last_iter=read_last_logged_iter(args.local_out),
            )
            ok, reason = try_acquire_gpu(
                args.colab_bin,
                args.session,
                gpu,
                args.assign_timeout,
                initial_endpoints,
                logger,
            )
            if ok:
                acquired_gpu = gpu
                break

        if acquired_gpu is None:
            if stop_requested.is_set():
                break
            jitter = random.uniform(-15.0, 15.0)
            sleep_s = max(30.0, args.poll_interval + jitter)
            logger.log(
                f"Attempt #{attempt} found no free {gpus} (balance={balance} CU). "
                f"Sleeping {sleep_s:.0f}s before next poll..."
            )
            logger.update_status(
                phase="sleeping",
                attempt=attempt,
                next_poll_in_s=round(sleep_s),
                balance_cu=balance,
                last_iter=read_last_logged_iter(args.local_out),
            )
            stop_requested.wait(timeout=sleep_s)
            continue

        # We have a live GPU session! Run training with periodic local checkpoint sync & guaranteed cleanup.
        sync_stop = threading.Event()

        def _sync_worker() -> None:
            while not sync_stop.wait(timeout=args.sync_interval):
                try:
                    download_remote_artifacts(args.colab_bin, args.session, args.local_out, logger)
                    logger.update_status(
                        phase="training",
                        gpu=acquired_gpu,
                        attempt=attempt,
                        balance_cu=get_cu_balance(args.colab_bin),
                        last_iter=read_last_logged_iter(args.local_out),
                    )
                except Exception as exc:
                    logger.log(f"Background sync warning: {exc}")

        sync_thread = threading.Thread(target=_sync_worker, name="ckpt-sync", daemon=True)
        try:
            logger.update_status(
                phase="training",
                gpu=acquired_gpu,
                attempt=attempt,
                balance_cu=balance,
                last_iter=read_last_logged_iter(args.local_out),
            )
            upload_resume_state(args.colab_bin, args.session, args.local_out, logger)
            sync_thread.start()

            exec_cmd = [
                args.colab_bin,
                "exec",
                "-s",
                args.session,
                "--timeout",
                "0",
                "--env",
                f"PPO_V4_ITERATIONS={args.iterations}",
                "--env",
                f"PPO_V4_HANDS_PER_ITER={args.hands_per_iter}",
                "--env",
                f"PPO_V4_FINAL_EVAL_DEALS={args.final_eval_deals}",
                "-f",
                str(args.worker_script),
            ]
            logger.log(f"Launching remote training on {acquired_gpu}: {' '.join(exec_cmd)}")
            proc = subprocess.Popen(
                exec_cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                bufsize=1,
            )
            assert proc.stdout is not None
            saw_done_marker = False
            for line in proc.stdout:
                logger.write_raw(line)
                if "PPO_V4_ALL_DONE" in line:
                    saw_done_marker = True
                if stop_requested.is_set():
                    proc.terminate()
                    break
            rc = proc.wait()
            logger.log(f"Remote worker exited with rc={rc}, saw_done_marker={saw_done_marker}")
        except Exception as exc:
            logger.log(f"Exception during remote execution: {exc}")
        finally:
            sync_stop.set()
            sync_thread.join(timeout=10.0)
            logger.log("Performing final artifact sync before stopping Colab GPU...")
            download_remote_artifacts(args.colab_bin, args.session, args.local_out, logger)
            stop_session_clean(args.colab_bin, args.session, initial_endpoints, logger)
            logger.log(f"Colab session '{args.session}' stopped. Balance now: {get_cu_balance(args.colab_bin)} CU")

        if (args.local_out / "final_eval800_summary.json").is_file():
            logger.log("==================== PPO v4 COMPLETE ====================")
            logger.log((args.local_out / "final_eval800_summary.json").read_text(encoding="utf-8"))
            logger.update_status(
                phase="completed",
                gpu=acquired_gpu,
                balance_cu=get_cu_balance(args.colab_bin),
                last_iter=read_last_logged_iter(args.local_out),
            )
            return 0

        if not stop_requested.is_set():
            logger.log("Run ended before completion (preempted/disconnected). Will re-poll and auto-resume...")
            stop_requested.wait(timeout=60.0)

    logger.log("Stopped by user signal.")
    logger.update_status(phase="stopped", last_iter=read_last_logged_iter(args.local_out))
    return 130


if __name__ == "__main__":
    raise SystemExit(main())
