// Offline companion to benchmark-klu.py. Link against SuiteSparse KLU (real, 32-bit indices).
#include <algorithm>
#include <chrono>
#include <cmath>
#include <iomanip>
#include <iostream>
#include <vector>
#include <klu.h>

using Clock = std::chrono::steady_clock;

static double microseconds(Clock::time_point begin, Clock::time_point end) {
    return std::chrono::duration<double, std::micro>(end - begin).count();
}

int main() {
    int n, nz, btf;
    if (!(std::cin >> n >> nz >> btf) || n <= 0 || nz <= 0) return 1;
    std::vector<int> columns(n + 1), rows(nz);
    std::vector<double> values(nz), rhs(n);
    for (auto& a : columns) std::cin >> a;
    for (auto& a : rows) std::cin >> a;
    for (auto& a : values) std::cin >> a;
    for (auto& a : rhs) std::cin >> a;
    if (!std::cin || columns.front() != 0 || columns.back() != nz ||
        !std::is_sorted(columns.begin(), columns.end()) ||
        std::any_of(rows.begin(), rows.end(), [n](int row) { return row < 0 || row >= n; })) return 1;

    klu_common common;
    klu_defaults(&common);
    common.btf = btf;
    const auto start = Clock::now();
    auto* symbolic = klu_analyze(n, columns.data(), rows.data(), &common);
    const auto analyzed = Clock::now();
    if (!symbolic) return 2;
    auto* numeric = klu_factor(columns.data(), rows.data(), values.data(), symbolic, &common);
    const auto factored = Clock::now();
    if (!numeric) return 3;
    const int solved = klu_solve(symbolic, numeric, n, 1, rhs.data(), &common);
    const auto end = Clock::now();
    if (!solved || std::any_of(rhs.begin(), rhs.end(), [](double x) { return !std::isfinite(x); })) return 4;
    // Count the shared diagonal once and include off-block coefficients.
    const auto entries = static_cast<long long>(numeric->lnz) + numeric->unz - n + numeric->nzoff;
    std::cout << std::setprecision(17) << microseconds(start, analyzed) << ' '
              << microseconds(analyzed, factored) << ' ' << microseconds(factored, end) << ' '
              << entries << ' ' << symbolic->nblocks << ' ' << symbolic->maxblock;
    for (double x : rhs) std::cout << ' ' << x;
    std::cout << '\n';
    klu_free_numeric(&numeric, &common);
    klu_free_symbolic(&symbolic, &common);
}
