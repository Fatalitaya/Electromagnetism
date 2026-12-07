"""Screen loaded-bridge cuts using held-out samples of the accepted baseline trajectory."""
import argparse
import bisect
import csv
import math
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "native/target/ringing/release/examples" / ("scale_benchmark.exe" if os.name == "nt" else "scale_benchmark")
FIXTURE = ROOT / "native/crates/em-ffi/examples/fixtures/full-wave-loaded-baseline.tick"
PERIOD_SECONDS = 1 / 130570


def nearest(times, target):
    right = bisect.bisect_left(times, target)
    if right == len(times):
        return right - 1
    if right and target - times[right - 1] < times[right] - target:
        return right - 1
    return right


def windows(times, cycles):
    """Use recorded knots with resolved samples across the entire macro step."""
    left = 0
    while left < len(times):
        target = times[left] + cycles * PERIOD_SECONDS
        if target > times[-1]:
            return
        right = nearest(times, target)
        middle = nearest(times, times[left] + (times[right] - times[left]) / 3)
        if (right - left >= 8 and abs(times[right] - target) <= PERIOD_SECONDS / 16
                and left < middle < right
                and max(times[k + 1] - times[k] for k in range(left, right)) <= PERIOD_SECONDS / 8):
            yield left, middle, right
            left = right
        else:
            left += 1


def compare(times, samples, knots, peaks):
    left, middle, right = knots
    t0 = times[left]
    length = times[right] - t0
    middle_fraction = (times[middle] - t0) / length

    def basis(index):
        q = (times[index] - t0) / length
        angle = math.tau * (times[index] - t0) / PERIOD_SECONDS
        middle_weight = q * (1 - q) / (middle_fraction * (1 - middle_fraction))
        end_weight = q * (q - middle_fraction) / (1 - middle_fraction)
        return middle_weight, end_weight, math.sin(angle), math.cos(angle)

    _, _, sm, cm = basis(middle)
    _, _, sr, cr = basis(right)
    first, mid, last = (samples[i] for i in knots)
    values = []
    for i in range(left + 1, right):
        if i == middle:
            continue
        wm, wr, sine, cosine = basis(i)
        # Both oscillatory basis functions vanish at the measured macro knots.
        a = sine - wm * sm - wr * sr
        b = cosine - 1 - wm * (cm - 1) - wr * (cr - 1)
        predicted = [first[j] + wm * (mid[j] - first[j]) + wr * (last[j] - first[j])
                     for j in (0, 2)]
        voltage, local, exterior = samples[i]
        values.append((a, b, predicted[0] - voltage, predicted[1] - exterior, local + exterior))

    # Give the harmonic model measured interior training samples. Reserve the
    # same alternating samples for scoring both representations.
    train = values[::2]
    aa = sum(a * a for a, b, *_ in train)
    ab = sum(a * b for a, b, *_ in train)
    bb = sum(b * b for a, b, *_ in train)
    det = aa * bb - ab * ab
    if det <= 1e-12 * aa * bb:
        return False
    fit = []
    for j in (2, 3):
        ay = sum(v[0] * v[j] for v in train)
        by = sum(v[1] * v[j] for v in train)
        fit.append(((bb * ay - ab * by) / det, (aa * by - ab * ay) / det))
    for a, b, dv, di, measured_kcl in values[1::2]:
        harmonic_v = dv - a * fit[0][0] - b * fit[0][1]
        harmonic_i = di - a * fit[1][0] - b * fit[1][1]
        for model, (voltage_error, current_error) in enumerate(((dv, di), (harmonic_v, harmonic_i))):
            for j, error in enumerate((voltage_error, current_error, measured_kcl + current_error)):
                peaks[model][j] = max(peaks[model][j], abs(error))
    return True


def screen(path, boundary):
    ports = {}
    with path.open(newline="") as trace:
        for t, node, voltage, local, exterior, nlocal, nouter in csv.reader(trace):
            point = (float(voltage), float(local), float(exterior))
            ports.setdefault(int(node), []).append((float(t), point))
    if not ports:
        raise ValueError("capture contains no interface samples")
    print(f"{boundary} rows_local={nlocal} rows_exterior={nouter} cut_nodes={len(ports)}")
    for low, high in ((0.028, 0.031), (0.032, 0.035)):
        region = {r: [(t, v) for t, v in series if low <= t < high] for r, series in ports.items()}
        times = [t for t, _ in next(iter(region.values()))]
        raw_kcl = max((abs(local + exterior) for series in region.values()
                       for _, (_, local, exterior) in series), default=None)
        print(f"  {low*1000:.0f}-{high*1000:.0f} ms accepted_samples={len(times)} measured_peak_KCL_A={raw_kcl}")
        for cycles in (1, 2, 4, 8):
            knots = list(windows(times, cycles))
            peaks = [[0.0] * 3 for _ in range(2)]
            evaluated = 0
            for series in region.values():
                if [t for t, _ in series] != times:
                    raise ValueError("interface nodes have different sample times")
                samples = [v for _, v in series]
                evaluated += sum(compare(times, samples, k, peaks) for k in knots)
            if evaluated:
                print(f"  {low*1000:.0f}-{high*1000:.0f} ms cycles={cycles} windows={len(knots)} "
                      f"node_windows={evaluated} quadratic(V,A,KCL_A)={peaks[0]} harmonic(V,A,KCL_A)={peaks[1]}")
            else:
                print(f"  {low*1000:.0f}-{high*1000:.0f} ms cycles={cycles} insufficient resolved samples")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BINARY)
    args = parser.parse_args()
    env = {k: v for k, v in os.environ.items() if not k.startswith("EM_")}
    with tempfile.TemporaryDirectory(prefix="bridge-ports-") as directory:
        for boundary in ("meters", "secondary-local"):
            path = Path(directory) / (boundary + ".csv")
            subprocess.run([args.binary, "--ringing-ports", "0", FIXTURE, "--boundary", boundary, path],
                           env=env, check=True, stdout=subprocess.DEVNULL)
            screen(path, boundary)


if __name__ == "__main__":
    main()
