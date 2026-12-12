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


def replay(binary, capture, env, timeout):
    tick = capture.suffix == ".tick"
    command = [binary, "--replay-tick" if tick else "--replay", capture]
    if not tick:
        command.append("1")
    result = subprocess.run(command, capture_output=True, timeout=timeout, env=env)
    result.check_returncode()
    rows = [json.loads(line) for line in result.stdout.splitlines() if line.startswith(b"{")]
    if tick:
        if not rows or "outcome" not in rows[-1]:
            raise ValueError("missing completed request")
        ms = next(row["elapsed_ms"] for row in reversed(rows) if "slice" in row)
    else:
        ms = next(row["ms"] for row in rows if "tick" in row)
    if not isinstance(ms, (float, int)) or not math.isfinite(ms) or ms < 0:
        raise ValueError("invalid elapsed time")
    return ms


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", nargs="*", type=Path, help="capture paths (default: all captures)")
    parser.add_argument("--reduced-bridge", action="store_true", help="enable loaded six-pulse bridge reduction")
    parser.add_argument("--binary", type=Path, default=ROOT / "native/target/release/examples" /
                        ("scale_benchmark.exe" if os.name == "nt" else "scale_benchmark"))
    parser.add_argument("--timeout", type=int, default=300, help="Wall-clock limit per capture, in seconds")
    parser.add_argument("--repeat", type=int, default=3, help="independent processes per capture")
    args = parser.parse_args()
    if not args.binary.is_file() or min(args.timeout, args.repeat) <= 0:
        parser.error("Provide an existing release benchmark and positive timeout and repeat counts")
    captures = args.fixtures or sorted(p for p in FIXTURES.iterdir() if p.suffix in (".bin", ".tick"))
    env = {k:v for k,v in os.environ.items() if not k.startswith("EM_")}
    if args.reduced_bridge:
        env["EM_BRIDGE_REDUCED"] = "1"
    totals = {"within":0, "over":0, "incomplete":0}
    for capture in captures:
        times = []
        for repeat in range(1, args.repeat + 1):
            try:
                times.append(replay(args.binary.resolve(), capture, env, args.timeout))
            except (OSError, StopIteration, KeyError, ValueError, subprocess.SubprocessError) as error:
                print(f"{capture.name} run {repeat} incomplete ({type(error).__name__}: {error})", flush=True)
        if len(times) < args.repeat:
            status = "incomplete"
        else:
            status = "over" if max(times) > 20 else "within"
        if times:
            print(f"{capture.name} {status} max={max(times):.3f} ms runs="
                  + ",".join(f"{ms:.3f}" for ms in times), flush=True)
        totals[status] += 1
    print(json.dumps(totals))
    return int(not captures or totals["incomplete"] > 0 or totals["over"] > 0)


if __name__ == "__main__":
    sys.exit(main())
