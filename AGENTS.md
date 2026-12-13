# Repository Guidelines

## Project Structure & Module Organization

- `src/main/java/com/electromagnetism/`: NeoForge mod code, device implementations, client UI, CEE integration, and simulation coordination.
- `src/main/resources/`: assets, translations, data, and mixin configuration; `src/main/templates/` contains mod metadata templates.
- `src/verification/java/`: long-term JNI bridge, backend and packaged-library checks.
- `native/`: Rust workspace containing `em-core` (models and solvers), `em-protocol` (contracts and wire encoding), and `em-ffi` (JNI/native bridge).
- `docs/`: architecture and audit material. Recheck audit claims against current code.

## Build, Test, and Development Commands

Run builds only when the user requests a build. Otherwise make the requested source or documentation changes.

Use JDK 21 and a Rust toolchain supporting edition 2024. Set `JAVA_HOME` as needed; put Cargo on `PATH` or set `CARGO` to its executable path. Native packaging currently targets Windows x86-64 DLLs.

- `./gradlew.bat build`: build the mod and run checks.
- `./gradlew.bat check`: run the JNI bridge and packaged-library checks.
- `./gradlew.bat runClient` / `runServer`: launch the development client or server.
- `./gradlew.bat runData`: generate resources under `src/generated/resources/`.

## Coding Style & Naming Conventions

Use four-space indentation. Follow nearby Java conventions: `UpperCamelCase` types, `lowerCamelCase` methods, and lowercase packages. Rust uses `snake_case` functions/modules and `UpperCamelCase` types; use `cargo fmt --all -- --check` to inspect formatting. Avoid unrelated mass reformatting of existing compact code. Include physical units in numerical names and document model parameter ordering.

## Testing Guidelines

Validate player-visible behaviour through the normal interaction in a running game using AutoJS. Report the script, scenario, expected behaviour and observation in the task response or PR. Identify which build was running. If a change received only source review, describe it as such.

Use spark for in-game performance profiling and standalone Rust native runs for native performance measurements. Report workload, configuration, and results separately for each.

Do not add new tests. Delete existing tests that conflict with these requirements; retain nonconflicting tests. Keep build task wiring consistent when removing tests. Use existing scripts and benchmark entry points for validation.

Keep reusable AutoJS scenes and benchmark inputs in the repository. Keep one-off probes, transcripts, profiles and per-run acceptance records out of the source tree. Clean up temporary scripts and measurement outputs when the task ends. Retain a run report only when the user requests it. Preserve game saves and reusable benchmark fixtures during cleanup.

Run AutoJS scenes with `scripts/cee-basic-autojs.ps1 -Scene NAME`. Electrical scenes are `devices`, `machines` and `radio`. Rail scenes are `track`, `motor-control`, `rail-contacts` and `train`. Use `timing`, `audit` and `runtime` for diagnostics. Start with `-Action observe` for an existing component or machine scene. For a new scene, choose an empty loaded site, run `setup`, then `connect` on a later tick and observe after each change. The creative plant benchmark runs through `scripts/cee-creative-power-plant.py`.

Run multiple game workloads in PowerShell, for example `./scripts/cee-benchmark.ps1 -Scenario plant,half-wave-short,full-wave,machines,radio,train-conventional,train-power-loss -RadioOrigin 200,-59,8 -ConventionalTrainId $plainTrain -ElectricTrainId $electricTrain`. Select only the desired scenarios. Prepare and start the machine fixture first. Choose an empty loaded site or an existing radio fixture for the radio origin. Use assembled trains on level track. Accelerate the conventional train from rest during its sampling window. For power loss, begin with overhead traction and no onboard source, disconnect at rest after the initial powered sample, then accelerate with Create controls. Each scenario emits its measurements and a failure stops the run.

Run the rectifier wiring faults with `./scripts/cee-benchmark.ps1 -Scenario full-wave-phase-open,full-wave-load-open -FullWaveOrigin X,Y,Z`. Both reuse the same full-wave bridge. They sample 20 healthy ticks, disconnect one live wire for 100 ticks, reconnect it and observe at least 20 recovery ticks. Reports include sampled domain solve times, effective TPS, spark TPS and the conducting bridge legs.

Run the full wiring sweep with `python scripts/cee-creative-power-plant.py --scenario wiring-faults --origin X Y Z --max-solve-ms 50`. The full-wave bridge uses the given origin and the two-source DC bench sits 16 blocks east. Use loaded empty volumes or matching fixtures. The sweep observes a powered baseline, each verified fault for 100 ticks and each restored circuit for 20 ticks. Electrical or timing failures remain in the result while independent cases continue. A failed wire operation stops that fixture.

For standalone native measurements, run `cargo run --release --locked -p em-ffi --example scale_benchmark -- --scenario-suite` from `native/`. The suite replays the checked-in train, rail contact, motor, rectifier and plant captures in order. Each fixture name precedes its measurements. Tick captures replay recorded edits through completion. Snapshot fixtures request one 50 ms window. Use `--replay-tick` or `--replay` for an individual capture.

For result accuracy, use a release `scale_benchmark` executable built with `--accuracy-result` support. Build it when requested with `cargo build --release --locked -p em-ffi --example scale_benchmark` from `native/`. From the repository root run `python scripts/benchmark-accuracy.py` for all captures, or append paths such as `native/crates/em-ffi/examples/fixtures/train-power-loss.tick`. Use `--reference-binary PATH` to compare against a separately built benchmark implementing the same output format. The runner replays one accepted window from identical inputs, enables the full transient reference path, and quarters its six numerical tolerances at each refinement. It requires two consecutive changes below 10% of each observable's error allowance. The candidate uses its default solver settings. Physical quantities use absolute floors plus a relative allowance listed in the script. Window boundaries and protection event times use absolute seconds. Missing observations, changed event identities, unconverged references, and out-of-tolerance results fail the run. This benchmark measures numerical agreement between solvers sharing a physical model.

## Commit & Pull Request Guidelines

Use Conventional Commits: `type(scope): description`, for example `fix(solver): reject time-varying AC sources` or `docs: clarify validation requirements`. Use `!` for breaking changes. Keep commits focused. PRs should describe behavior changes, AutoJS validation results, relevant spark/native measurements, and remaining limitations; link related issues and include screenshots for visible UI changes.

## Architecture Boundaries

Java owns the Minecraft world, Create and CEE integration, and device lifecycle. Capture device identities, terminal bindings, topology and mechanical inputs on the server thread. Rust owns the electrical and thermal state, numerical integration, protection decisions and calculated mechanical outputs. Create owns train movement. Java passes train motion to the solver and delivers accepted traction to Create.

Independent electrical domains can solve on workers using captured inputs. The server thread waits for participating domains and delivers accepted results within the same tick. A slow solve can extend the tick. Keep candidate state separate from accepted state. Check the transaction revision and current world bindings before delivery. Apply world effects to their intended owners and explicitly acknowledge the effects actually delivered. Preserve this sequence across retries, topology changes and save/load.

Keep Java and Rust wire layouts synchronized, including field order, units, parameter order and bounds. Mod metadata is the sole compatibility authority. Schema, protocol and snapshot version fields and equivalent internal compatibility counters are prohibited. Transaction revisions identify the state a request applies to and retain that role.
