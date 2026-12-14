"""Replay one recorded request per fixture and audit its whole-window native elapsed time."""
import argparse
import json
import math
import os
from pathlib import Path
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "native/crates/em-ffi/examples/fixtures"


def replay(binary, capture, env, timeout, windows):
    tick = capture.suffix == ".tick"
    command = [binary, "--replay-tick" if tick else "--replay", capture]
    if not tick:
        command.append(str(windows))
    result = subprocess.run(command, capture_output=True, timeout=timeout, env=env)
    result.check_returncode()
    rows = [json.loads(line) for line in result.stdout.splitlines() if line.startswith(b"{")]
    if tick:
        if not rows or "outcome" not in rows[-1]:
            raise ValueError("missing completed request")
        times = [next(row["elapsed_ms"] for row in reversed(rows) if "slice" in row)]
        balances = [rows[-1]["energy_residual_change_joules"]]
    else:
        completed = [row for row in rows if "tick" in row]
        if [row["tick"] for row in completed] != list(range(windows)):
            raise ValueError(f"only {len(completed)} of {windows} requested windows completed")
        times = [row["ms"] for row in completed]
        balances = [row["energy_residual_change_joules"] for row in completed if "event_time" not in row]
    if any(not isinstance(ms, (float, int)) or not math.isfinite(ms) or ms < 0 for ms in times):
        raise ValueError("invalid elapsed time")
    if any(not math.isfinite(value) for value in balances):
        raise ValueError("non-finite energy residual")
    update = rows[-1]["circuit_update"] if tick else False
    if not isinstance(update, bool):
        raise ValueError("missing update classification")
    return max(times), update, math.fsum(balances)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", nargs="*", type=Path, help="capture paths (default: all captures)")
    parser.add_argument("--reduced-bridge", action="store_true", help="enable loaded six-pulse bridge reduction")
    parser.add_argument("--binary", type=Path, default=ROOT / "native/target/release/examples" /
                        ("scale_benchmark.exe" if os.name == "nt" else "scale_benchmark"))
    parser.add_argument("--timeout", type=int, default=300, help="Wall-clock limit per capture, in seconds")
    parser.add_argument("--repeat", type=int, default=3, help="independent processes per capture")
    parser.add_argument("--windows", type=int, default=1,
                        help="consecutive 50 ms windows per snapshot, reporting worst time and net energy residual")
    parser.add_argument("--experiment", choices=[*"ABCDEFGHIJKLMNOP", "all"],
                        help="standalone solver policy, all runs A through P separately. "
                             "M uses window budgets, N uses bridge and choke predictors, "
                             "O combines M and N with magnetic prediction, P adds wired AM to N")
    parser.add_argument("--trajectory-worker", action="store_true", help="allow one trajectory helper")
    args = parser.parse_args()
    if not args.binary.is_file() or min(args.timeout, args.repeat, args.windows) <= 0:
        parser.error("Provide an existing release benchmark and positive timeout and repeat counts")
    captures = args.fixtures or sorted(p for p in FIXTURES.iterdir() if p.suffix in (".bin", ".tick"))
    if args.windows > 1 and any(capture.suffix != ".bin" for capture in captures):
        parser.error("--windows > 1 requires explicit snapshot captures")
    if args.experiment == "all":
        results = [audit(args, captures, group) for group in "ABCDEFGHIJKLMNOP"]
        return int(any(results))
    return audit(args, captures, args.experiment)


def audit(args, captures, group):
    env = {k:v for k,v in os.environ.items() if not k.startswith("EM_")}
    if group:
        print(f"experiment {group}", flush=True)
        env["EM_SOLVER_EXPERIMENT"] = group
    if args.trajectory_worker:
        env["EM_TRAJECTORY_WORKER"] = "1"
    if args.reduced_bridge:
        env["EM_BRIDGE_REDUCED"] = "1"
    totals = {"within":0, "over":0, "incomplete":0}
    for capture in captures:
        times = []
        residuals = []
        update = None
        for repeat in range(1, args.repeat + 1):
            try:
                ms, kind, residual = replay(args.binary.resolve(), capture, env, args.timeout, args.windows)
                if update is not None and kind != update:
                    raise ValueError("inconsistent update classification")
                update = kind
                times.append(ms)
                residuals.append(residual)
            except (OSError, StopIteration, KeyError, ValueError, subprocess.SubprocessError) as error:
                print(f"{capture.name} run {repeat} incomplete ({type(error).__name__}: {error})", flush=True)
        limit = 20 if update else 5
        if len(times) < args.repeat:
            status = "incomplete"
        else:
            status = "over" if max(times) > limit else "within"
        if times:
            print(f"{capture.name} {status} limit={limit}ms max={max(times):.3f} ms runs="
                  + ",".join(f"{ms:.3f}" for ms in times)
                  + (f" windows={args.windows} net_residual_J=" + ",".join(f"{r:.6g}" for r in residuals)
                     if args.windows > 1 else ""), flush=True)
        totals[status] += 1
    print(json.dumps(totals))
    return int(not captures or totals["incomplete"] > 0 or totals["over"] > 0)


if __name__ == "__main__":
    sys.exit(main())
