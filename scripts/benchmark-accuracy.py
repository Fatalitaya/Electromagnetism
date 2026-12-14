"""Compare one accepted window from each capture with a converged full-transient reference."""
import argparse
import json
import math
import os
from pathlib import Path
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "native/crates/em-ffi/examples/fixtures"
BINARY = ROOT / "native/target/release/examples" / ("scale_benchmark.exe" if os.name == "nt" else "scale_benchmark")

# Absolute floor in the field's units, then relative allowance against the reference.
LIMITS = {
    "start": (1e-10, 0), "end": (1e-7, 0), "time": (1e-7, 0),
    "mean_V": (.01, .01), "rms_V": (.01, .01), "end_V": (.01, .01), "peak_V": (.01, .05),
    "mean_A": (1e-6, .01), "rms_A": (1e-6, .01), "end_A": (1e-6, .01), "peak_A": (1e-6, .05),
    "power_W": (1e-5, .01), "torque_Nm": (4e-6, .01), "temperature_K": (.01, 1e-5),
    "absorbed_J": (1e-9, .01), "returned_J": (1e-9, .01),
    "dissipated_J": (1e-9, .01), "stored_J": (1e-9, .01),
}
EVENT_FIELDS = {"time", "temperature_K", "stored_J"}
READING_FIELDS = LIMITS.keys() - {"start", "end", "time", "stored_J"}
WINDOW_FIELDS = {"start", "end", "supplied_J", "absorbed_J", "dissipated_J", "storage_change_J",
                 "damping_J", "parameter_work_J", "removed_J", "balance_change_J"}
ENERGY_TRANSFERS = WINDOW_FIELDS - {"start", "end", "damping_J", "balance_change_J"}
LIMITS.update(dict.fromkeys(WINDOW_FIELDS - LIMITS.keys(), LIMITS["stored_J"]))
# The post-event probe reports flux linkage of the plant's 0.4 H choke.
LIMITS["flux_Wb"] = (0.4 * LIMITS["end_A"][0], LIMITS["end_A"][1])


def observations(output, shafts=None):
    values = {}
    window = None
    readings = events = 0
    for line in output.splitlines():
        row = json.loads(line)
        if shafts is not None and "shaft" in row:
            if row["shaft"] in shafts or not math.isfinite(row["omega"]):
                raise ValueError("duplicate or invalid shaft input")
            shafts[row["shaft"]] = row["owner"], row["omega"]
            continue
        if "window" in row:
            outcome = row.pop("window")
            if window is not None or outcome not in ("complete", "protection_event"):
                raise ValueError("invalid or duplicate window")
            window = outcome
            key, fields = ("window", outcome), WINDOW_FIELDS
        elif "event" in row:
            key, fields = ("event", row.pop("event")), EVENT_FIELDS
            events += 1
        elif "plant_choke" in row:
            key, fields = ("plant_choke", row.pop("plant_choke")), {"flux_Wb"}
        else:
            key, fields = ("reading", row.pop("reading")), READING_FIELDS
            readings += 1
        if row.keys() != fields:
            raise ValueError(f"{key}: unexpected or missing fields {row.keys() ^ fields}")
        for field, value in row.items():
            index = (*key, field)
            optional = key[0] == "reading" and field in ("torque_Nm", "temperature_K")
            if index in values or not (optional and value is None or
                    type(value) in (float, int) and math.isfinite(value)):
                raise ValueError(f"duplicate or invalid {index}: {value}")
            values[index] = value
    if window is None or (window == "protection_event") != bool(events):
        raise ValueError("incomplete window or inconsistent protection events")
    duration = values["window", window, "end"] - values["window", window, "start"]
    if duration < 0 or (duration == 0 and not events) or (duration > 0 and not readings):
        raise ValueError("missing accepted interval or readings")
    return values


def check_energy_balance(values):
    window = next(key[1] for key in values if key[0] == "window")
    energy_scale = max(abs(values["window", window, field]) for field in ENERGY_TRANSFERS)
    floor, relative = LIMITS["balance_change_J"]
    residual = values["window", window, "balance_change_J"]
    if abs(residual) > floor + relative * energy_scale:
        raise ValueError(f"window energy imbalance {residual:g} J with {energy_scale:g} J exchanged")


def difference(reference, actual, game_steady, zero_floors, endpoint_relative=.001, window_relative=.001, game=False, server=False):
    if reference.keys() != actual.keys():
        key = min(reference.keys() ^ actual.keys())
        return math.inf, f"{key} missing from {'actual' if key in reference else 'reference'}"
    if [k for k in reference if k[0] == "event"] != [k for k in actual if k[0] == "event"]:
        return math.inf, "protection event order changed"
    worst = (0.0, "identical")
    for key, expected in reference.items():
        value = actual[key]
        if value == expected:
            continue
        if expected is None or value is None:
            return math.inf, f"{key} reference={expected} actual={value}"
        floor, relative = LIMITS[key[-1]]
        if server and key[0] == "reading":
            if key[-1] == "temperature_K":
                floor, relative = .5, 0
            elif key[-1] in ("mean_V", "rms_V", "end_V", "mean_A", "rms_A", "end_A", "power_W", "torque_Nm"):
                floor, relative = max(floor, .01 * abs(expected)), 0
        elif (game_steady or game) and key[0] == "reading":
            if key[-1] == "temperature_K":
                floor, relative = .1, 0
            elif key[-1] in ("mean_V", "rms_V", "end_V", "mean_A", "rms_A", "end_A", "power_W"):
                relative = endpoint_relative if key[-1] in ('end_V', 'end_A') else window_relative
                if game:
                    floor, relative = max(floor, relative * abs(expected)), 0
                elif expected == 0 or zero_floors and abs(expected) <= floor:
                    relative = 0
                else:
                    floor = 0
        delta = abs(value - expected)
        scale = abs(expected)
        if key[0] == "window" and key[-1] in ("damping_J", "balance_change_J"):
            # Integration damping and roundoff approach zero under refinement.
            # Measure their size against the physical work in this window.
            scale = max(abs(reference[key[0], key[1], field]) for field in ENERGY_TRANSFERS)
        allowance = floor + relative * scale
        ratio = delta / allowance if allowance else math.inf
        if ratio > worst[0]:
            worst = ratio, f"{key} reference={expected:.10g} actual={value:.10g} abs_error={delta:.6g}"
    return worst


def shaft_error(reference, actual, shafts, torque_per_base_stress):
    # Match ShaftExchange. Sum all signed phases before rounding to integer SU.
    groups = {}
    for key, torque in reference.items():
        if key[-1] != "torque_Nm" or torque is None:
            continue
        owner, omega = shafts[key[1]]
        speed, phases = groups.setdefault(owner, (omega, []))
        if speed != omega:
            raise ValueError(f"inconsistent shaft speed for {owner}")
        phases.append(key)

    def stress(values, keys, omega):
        torque = math.fsum(values[key] for key in keys)
        su = torque / torque_per_base_stress * abs(omega) * 30 / math.pi
        return math.copysign(math.floor(abs(su) + .5), su) if abs(su) <= 2147483647 else su

    worst = (0., "identical")
    for owner, (omega, keys) in groups.items():
        expected = stress(reference, keys, omega)
        value = stress(actual, keys, omega)
        worst = max(worst, (abs(value - expected), f"{owner} stress_SU reference={expected} actual={value}"))
    return worst


def replay(binary, options, env, timeout, shafts=None):
    if shafts is not None:
        env = dict(env, EM_REPLAY_SHAFTS="1")
    output = subprocess.check_output([binary, *options], env=env, text=True, timeout=timeout)
    return observations(output, shafts)


EXPERIMENTS = "ABCDEFGHIJKLMNOP"


def check(args, label, options, env):
    previous = None
    stable = 0
    for level in range(args.max_level + 1):
        settings = dict(env, EM_GAME_REFERENCE="1", EM_RADAU="1", EM_REPLAY_REFINEMENT=str(level))
        reference = replay(args.reference_binary or args.binary, options, settings, args.timeout)
        if previous is not None:
            ratio, detail = difference(reference, previous, args.game_steady, args.zero_floors)
            stable = stable + 1 if ratio < .1 else 0
            print(f"{label} reference level={level} tolerance_multiple={ratio:.6g} {detail}", flush=True)
            if stable == 2:
                break
        previous = reference
    else:
        raise ValueError("reference did not converge")
    check_energy_balance(reference)
    if args.ringing_cycles is not None:
        options = ["--ringing-accuracy", str(args.ringing_cycles), options[1]]
        if args.ringing_boundary is not None:
            options.extend(["--boundary", args.ringing_boundary])
    candidate_env = dict(env, EM_BRIDGE_REDUCED="1") if args.reduced_bridge else env
    if args.choke_predict is not None:
        candidate_env = dict(candidate_env, EM_CHOKE_PREDICT=str(int(args.choke_predict)))
    # Each candidate gets a fresh process. Share only the converged observations,
    # so no policy, factor cache or accepted state can leak between experiments.
    experiments = EXPERIMENTS if args.experiment == "all" else [args.experiment]
    passed = True
    for group in experiments:
        name = f"{label} [{group}]" if group else label
        settings = dict(candidate_env, EM_SOLVER_EXPERIMENT=group) if group else candidate_env
        try:
            shafts = {} if args.game else None
            actual = replay(args.binary, options, settings, args.timeout, shafts)
            check_energy_balance(actual)
            server, reason = difference(reference, actual, False, False, server=True)
            events = [key for key in reference if key[0] == "event" and key[-1] == "time"]
            actual_events = [key for key in actual if key[0] == "event" and key[-1] == "time"]
            location = (max((abs(reference[k] - actual[k]) for k in events), default=0.)
                        if events == actual_events else math.inf)
            print(f"{name} server {'PASS' if server <= 1 else 'FAIL'} tolerance_multiple={server:.6g} "
                  f"events={len(events)} max_event_error_s={location:.9g} {reason}", flush=True)
            ratio, detail = difference(reference, actual, args.game_steady, args.zero_floors,
                                       args.endpoint_relative, args.window_relative, args.game is not None)
            if shafts is not None and math.isfinite(ratio):
                ratio, detail = max((ratio, detail), shaft_error(reference, actual, shafts, args.torque_per_base_stress))
            print(f"{name} {'PASS' if ratio <= 1 else 'FAIL'} tolerance_multiple={ratio:.6g} {detail}", flush=True)
            passed &= ratio <= 1 and server <= 1
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            print(f"{name} ERROR {error}", file=sys.stderr, flush=True)
            passed = False
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", nargs="*", type=Path, help="capture paths (default: non-radio captures)")
    bridge_mode = parser.add_mutually_exclusive_group()
    bridge_mode.add_argument("--ringing-cycles", type=int, choices=(1, 2, 4, 8),
                             help="use the candidate macro solver on the loaded bridge tick")
    bridge_mode.add_argument("--reduced-bridge", action="store_true",
                             help="enable loaded six-pulse bridge reduction only for candidate runs")
    parser.add_argument("--ringing-boundary", choices=("meters", "secondary-local"),
                        help="partition for the candidate ringing replay")
    parser.add_argument("--experiment", choices=[*EXPERIMENTS, "all"],
                        help="candidate-only solver experiment, or all A-P sharing one reference per interval. "
                             "M uses window budgets, N uses bridge and choke predictors, "
                             "O combines M and N with magnetic prediction, P adds wired AM to N")
    parser.add_argument("--binary", type=Path, default=BINARY, help="candidate benchmark executable")
    parser.add_argument("--reference-binary", type=Path, help="reference executable (default: candidate in full-transient mode)")
    parser.add_argument("--plant-after-event", action="store_true",
                        help="check both intervals of the 560.1 s plant snapshot, including protection acknowledgement")
    parser.add_argument("--choke-predict", action=argparse.BooleanOptionalAction,
                        help="override pre-Newton choke step prediction for candidate runs")
    # Some motor and rail captures first stabilize at level six. Allow
    # subsequent refinements to independently confirm that observation.
    parser.add_argument("--max-level", type=int, default=8, help="last reference refinement level")
    parser.add_argument("--timeout", type=float, default=300, help="maximum seconds per replay")
    parser.add_argument("--game-steady", action="store_true",
                        help="use 0.1%% relative V/A/RMS/power and 0.1 K on explicitly selected steady captures")
    parser.add_argument("--zero-floors", action="store_true",
                        help="with --game-steady use absolute error below 10 mV, 1 uA or 10 uW")
    parser.add_argument("--game", choices=("steady", "switching"),
                        help="candidate limits with absolute floors, 0.5%% window and 1%% or 2%% endpoint")
    parser.add_argument("--window-relative", type=float, help="candidate mean, RMS and power fraction")
    parser.add_argument("--endpoint-relative", type=float, help="candidate endpoint voltage and current fraction")
    parser.add_argument("--torque-per-base-stress", type=float, default=1.,
                        help="server torque scale in Nm per base stress unit for the 1 SU game check")
    args = parser.parse_args()
    if not math.isfinite(args.torque_per_base_stress) or not 1e-6 <= args.torque_per_base_stress <= 1e6:
        parser.error("torque scale must be between 1e-6 and 1e6")
    if args.game and args.game_steady:
        parser.error("choose --game or legacy --game-steady")
    for name, default in (("window_relative", .005), ("endpoint_relative", .02 if args.game == "switching" else .01)):
        value = getattr(args, name)
        if value is None:
            setattr(args, name, default if args.game else .001)
        elif not (args.game or args.game_steady) or not math.isfinite(value) or value <= 0:
            parser.error(f"--{name.replace('_', '-')} requires game mode and a finite positive fraction")
    if args.zero_floors and not args.game_steady:
        parser.error("--zero-floors requires --game-steady")
    if args.game_steady and (not args.fixtures or args.plant_after_event):
        parser.error("--game-steady needs explicit steady captures")
    if args.game_steady:
        print(f"game steady, {args.window_relative:.4%} mean/RMS/power, {args.endpoint_relative:.4%} endpoint, 0.1 K, " +
              ("absolute floors near zero" if args.zero_floors else "relative for every nonzero signal"))
    if args.ringing_boundary is not None and args.ringing_cycles is None:
        parser.error("--ringing-boundary requires --ringing-cycles")
    if args.max_level < 2 or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("require max-level >= 2 and a finite positive timeout")
    for name in ("binary", "reference_binary"):
        path = getattr(args, name)
        if path is not None:
            if not path.is_file():
                parser.error(f"missing executable: {path}")
            setattr(args, name, path.resolve())
    if args.plant_after_event and args.fixtures:
        parser.error("--plant-after-event selects its own plant snapshot")
    fixtures = [FIXTURES / "plant-560.1s.bin"] if args.plant_after_event else (
        args.fixtures or sorted(p for p in FIXTURES.iterdir() if p.suffix in (".bin", ".tick") and not p.name.startswith("radio-")))
    if args.ringing_cycles is not None and any(p.name != "full-wave-loaded-baseline.tick" for p in fixtures):
        parser.error("--ringing-cycles requires the loaded bridge tick capture")
    if not fixtures:
        parser.error("no benchmark fixtures found")
    env = {k: v for k, v in os.environ.items() if not k.startswith("EM_")}
    passed = 0
    cases = [(fixture.name, ["--accuracy-result", fixture]) for fixture in fixtures]
    if args.plant_after_event:
        cases.append(("plant-560.1s.bin after protection", ["--plant-window", "--accuracy-after-event"]))
    for label, options in cases:
        try:
            passed += check(args, label, options, env)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            print(f"{label} ERROR {error}", file=sys.stderr, flush=True)
    print(f"{passed}/{len(cases)} intervals passed")
    return int(passed != len(cases))


if __name__ == "__main__":
    raise SystemExit(main())
