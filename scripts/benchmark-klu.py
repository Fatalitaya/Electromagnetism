"""Compare exported --matrix-samples JSON lines with SuiteSparse KLU, BTF off and on.

Compile benchmark-klu.cpp with a C++17 compiler, KLU headers and library,
then supply its executable via --helper. Shared KLU libraries must be on PATH.
Each output row describes one matrix, including any original solve failure.
"""
import argparse
import json
import math
from pathlib import Path
import subprocess


def samples(path):
    with path.open("rb") as stream:
        bom = stream.read(2)
    encoding = "utf-16" if bom in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig"
    with path.open(encoding=encoding) as stream:
        for line in stream:
            if line.startswith("{"):
                record = json.loads(line)
                if "matrix_sample" in record:
                    yield record


def residuals(entries, rhs, x):
    sums = [[] for _ in rhs]
    for i, j, value in entries:
        sums[i].append(value * x[j])
    errors = [abs(math.fsum([*row, -value])) for row, value in zip(sums, rhs)]
    scales = [abs(value) + math.fsum(map(abs, row)) for row, value in zip(sums, rhs)]
    return max(errors), max((err / scale if scale else 0.0) for err, scale in zip(errors, scales))


def evaluate(helper, sample, path, btf):
    rhs, entries = sample["rhs"], sample["entries"]
    n = len(rhs)
    entries = sorted(entries, key=lambda entry: (entry[1], entry[0]))
    pointers = [0] * (n + 1)
    for _, col, _ in entries:
        pointers[col + 1] += 1
    for col in range(n):
        pointers[col + 1] += pointers[col]
    fields = [[n, len(entries), int(btf)], pointers, [i for i, _, _ in entries],
              [v for _, _, v in entries], rhs]
    data = "\n".join(" ".join(map(str, row)) for row in fields)
    result = subprocess.run([helper], input=data, text=True, capture_output=True)
    output = dict(capture=path.name, sample=sample["matrix_sample"], n=n,
                  nnz=len(entries), btf=btf, reduced=sample["reduced"],
                  cached=sample["cached"], custom_total_us=sample["custom_ns"] / 1000)
    if result.returncode:
        return dict(output, klu_failure=result.returncode)
    analyze, factor, solve, fill, blocks, largest, *x = result.stdout.split()
    x = list(map(float, x))
    if len(x) != n:
        raise ValueError("incomplete KLU solution")
    absolute, relative = residuals(entries, rhs, x)
    output.update(analyze_us=float(analyze), factor_us=float(factor), solve_us=float(solve),
                  factor_nnz=int(fill), blocks=int(blocks), largest_block=int(largest),
                  max_abs_residual=absolute, max_componentwise_backward_error=relative)
    custom = sample["solution"]
    if custom is not None:
        abs_error, backward = residuals(entries, rhs, custom)
        norm = max(map(abs, custom))
        delta = max(abs(a - b) for a, b in zip(x, custom))
        output.update(custom_abs_residual=abs_error, custom_backward_error=backward,
                      max_abs_difference=delta, relative_inf_difference=delta / norm if norm else None)
    else:
        output["custom_failed"] = True
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--helper", required=True, type=Path)
    parser.add_argument("inputs", type=Path, nargs="+")
    args = parser.parse_args()
    failed = False
    for path in args.inputs:
        count = 0
        for sample in samples(path):
            count += 1
            for btf in (False, True):
                row = evaluate(args.helper.resolve(), sample, path, btf)
                print(json.dumps(row, allow_nan=False), flush=True)
                failed |= "klu_failure" in row
        if count == 0:
            raise ValueError(f"{path} contains no matrix samples")
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
