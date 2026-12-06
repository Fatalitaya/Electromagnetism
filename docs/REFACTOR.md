# 电路求解器性能与分层重构决策

## 优先处理哪条路径

**先改短路恢复时的换相重试，再改正常带载时的步长验收。** 两个捕获都很慢，但原因有明显区别。恢复次级相间短路时，21,056 次拒步中有 20,872 次按整流器换相候选点重新求解，占 99.1%。正常带载只有 3 次这样的重试，却要用 6,159 个接受步走完一个游戏 tick。直接更换 LU 后端或统一改用分段线性二极管，都无法同时解释这两组数据。[步长控制](../native/crates/em-core/src/session/circuit.rs) · [换相与观测误差](../native/crates/em-core/src/solver/transient/game.rs)

## 同一整流桥，两种工作负载

Windows x86-64，Ryzen 9 9950X。使用默认特性的 release 原生程序，清除继承的 `EM_*` 环境变量，每次启动独立进程，重放录制的输入和接线编辑。两组各测三次。下表的耗时和切片相关计数取各自第一轮，便于把同一请求中的计数和耗时对应起来。原生回放在保护动作需要世界确认时结束。计时不包括 Java 捕获、排队或世界交付。[回放实现](../native/crates/em-core/examples/scale_benchmark.rs) · [捕获目录](../native/crates/em-core/examples/fixtures)

| 一个请求的实测值 | 正常带载 `full-wave-loaded-baseline.tick` | 次级相间短路恢复 `full-wave-restore-secondary-line-to-line.tick` |
|---|---:|---:|
| 已接受的物理时间 | 50.000 ms，完成 | 0.1355585 ms，到达保护事件 |
| 原生请求墙钟 | 1,921.02 ms | 32,607.33 ms |
| 接受步 / 拒绝步 | 6,159 / 359 | 950 / 21,056 |
| 接受与拒绝合计 | 6,518 | 22,006 |
| 协议尝试总数 / discarded | 6,706 / 188 | 25,256 / 3,250 |
| 最小外层试步 / 最小接受步 | 均为 59.60 ns | 均为 56.84 fs |
| 换相候选点触发的重试 | 3 | 20,872 |
| Newton 总迭代 / 单个完成试算最多迭代 | 14,005 / 28 | **127,828 / 158** |
| 向外层返回错误的试算 / 其中 Radau Newton 错误 | 0 / 0 | 0 / 0 |
| 数值分解次数 | **21,878** | **212,770** |
| 拓扑布局编译次数 / 耗时 | 1 / 0.34 ms | 2 / 0.58 ms |
| 矩阵装配 / 数值分解 / 线性代入 | 7.42 / 585.38 / 553.20 ms | 233.52 / 8,287.95 / 13,844.21 ms |
| 已计数 Newton 循环体耗时 | 341.52 ms | 1,450.81 ms |
| 时间积分请求轮询累计 | 1,919.94 ms | 32,605.47 ms |
| 换相扫描 / 保护定位耗时 | 1.12 / 0 ms | 4.28 / 14.70 ms |
| 保护定位试算数 | 0 | 16 |

三轮的接受步、拒步、Newton 次数、分解次数和换相重试次数均一致。带载请求耗时为 1.916–1.935 秒，短路恢复请求为 32.607–34.403 秒。使用的分析程序 SHA-256 为 `FF8B22C2375EDAE6F6FF06CD22F9B85CB719AD956C5AC3D5E6D41DB38E33C021`。此次复测限于原生回放。

**总步数有两种读法。** 带载时物理状态前进了 6,159 步。协议的 `attempted_steps = accepted_steps + rejected_steps + discarded_steps`，其中包含切片让出与恢复造成的尝试记账，随机器负载波动。一次外层试算还可包含多个隐式阶段、半步或内部细分。不能拿切片数当 Newton 次数，也不能用 158 推断某一次 LU 或单个 Newton 循环迭代了 158 次。[事务计数](../native/crates/em-core/src/session/circuit.rs)

**耗时列覆盖的边界不同。** 拓扑列覆盖原生 `Layout::compile_layout`，包含该调用内的符号排序。积分列覆盖实际执行的 `poll`，包括其中的矩阵、非线性和事件工作。Newton 列累计已埋点的迭代循环体在轮询中的时间。矩阵列沿用对应内核的计时，漏过未埋点工作；分解计数也不单独统计失败主元。事件列分开测量整流器边界扫描和保护括区定位。重新求解的成本落在后续积分、Newton 和矩阵调用中。这些列有包含关系，不能相加或用墙钟减法反推缺项。[阶段计时](../native/crates/em-core/src/solver/progress.rs) · [原生回放计时边界](../native/crates/em-core/src/solver/replay_profile.rs)

## 五个瓶颈的判断与验证顺序

1. **步长控制，证据最强。** 当前整流器使用连续伏安曲线。游戏步在旧点、Radau 中间点和终点之间查找正向电压零点和反向击穿段边界。试步误差超过 1 且发现内部边界时，从同一个接受状态重算到最早候选点。短路恢复的最小外步已到该存档绝对物理时刻附近的浮点时间间距。现有数据足以定位这条重试分支，尚不能证明物理器件真的通断了两万次。先记录同一接受时刻上的器件 ID、边界、方向、候选时间和原始误差限制量。用同一故障输入比较现行插值切步与保存括区、按局部相对时间定位、确认跨越后才解除该边界记录的方案。若多个器件在同一可表示时刻换相，要一起检查。保护越限仍独立括区并验证最早时刻。[重试决策](../native/crates/em-core/src/solver/transient/game.rs) · [保护与最小步处理](../native/crates/em-core/src/solver/transient.rs)

   带载场景应走另一组实验。此前逐试步诊断中，平均电压和 RMS 电压分别限制了 2,069 和 1,727 个接受步。按实际交付前缀分别约束电压、电流积分与平方积分，同时对峰值、采样、热量和磁通保留局部约束。以独立半步轨迹检查相位和阻尼误差。已有窗口积分与细化特性可做对照；它们在部分捕获中减少步数，但从未通过整套精度及耗时验收。[窗口积分预算](../native/crates/em-core/src/state/mod.rs) · [实验特性](../native/crates/em-core/Cargo.toml)

2. **重复分解和代入，优先级第二。** 短路恢复的一轮中，两者合计超过 22 秒。先减少重试产生的线性系统，再比较每个必要系统的成本。连接、未知量映射和导数可能出现的位置决定符号结构；步长、离散方法、温度反馈和器件工作点可改变数值系数。只有完整左矩阵相同时才复用数值因子。仅右端项变化时直接代入；结构相同而系数变化时复用排序并重新数值分解，主元质量下降时重新选主元。当前已有系数键、固定块和按实际步长缓存的两阶段因子。可对高频出现的分段状态设置有界缓存，避免枚举玩家网络中所有开关组合。回收支路量后检查原方程残差。[系数键](../native/crates/em-core/src/solver/coefficients.rs) · [线性阶段缓存](../native/crates/em-core/src/solver/transient/linear_storage.rs) · [局部重分解](../native/crates/em-core/src/solver/sparse/refactor.rs)

3. **二极管模型，适合受控试验。** 游戏整流器正向采用 Shockley 型曲线，反向击穿平滑接入线性斜率，结功率还驱动温升和损坏。指数调用的独立 CPU 占比尚未测量。理想二极管会消除正向压降；恒压降模型无法独立表达斜率；分段线性模型有机会让同一段复用导数，但增加了边界切换。L2 原型应同时拟合正向损耗、漏电和反向击穿，量化换相附近的斜率误差，并比较桥臂导通顺序、峰值、热量和跳闸时间。原曲线保留为参照。在缺相、旁路和短路恢复也通过之前，继续使用当前默认器件。[整流器方程](../native/crates/em-core/src/model/rectifier.rs)

4. **短路后病态，物理上可行，证据尚不充分。** 极小步长、大尺度差异、理想源约束冲突及割断带电流绕组是不同问题。外层收到零个 Newton 错误，仍可能有内部阻尼、端口法回退或重分解。后续在失败或重试密集区采集缩放后主元与行范数之比、LU 失败与回退原因、Newton 前后残差和阻尼系数；抽样估算缩放矩阵的倒条件数。以实际元件 ID 标出矛盾或冗余的电压源环、储能支路割集，用原方程残差、磁通、电荷和能量检查修复。不得靠放宽容差或静默添加串联电阻取得验收结果。[电压约束环诊断](../native/crates/em-core/src/topology/voltage_loop.rs) · [绕组割集](../native/crates/em-core/src/solver/transient/inductor_cutsets.rs)

5. **整电路重建，在这两个原生请求中占比很小。** 一次布局编译和两次布局编译分别只占约 0.34 和 0.58 ms。原生快照回放不能回答 Java 每 tick 的扫描、捕获和绑定成本。继续分开维护静态连接、模型参数、动态储能、可丢弃的求解缓存和待确认事件。改线重建受影响域；轴速或激励改变时刷新输入并按依赖失效缓存；普通 tick 从已接受状态建立候选。用游戏内稳定运行、单线重接、域合并和读档四种操作分别统计捕获、布局重建、等待及交付时间。[布局编译](../native/crates/em-core/src/topology/mod.rs) · [域调度](../src/main/java/com/electromagnetism/simulation/FaultDomainManager.java)

## 分层求解的适用边界

| 层级与建议预算 | 准入条件与路径 | 升级或退出条件 |
|---|---|---|
| L1 稳态，1–2 ms | 已证明电气量恒定的直流域，或输入频率、幅相及储能符合周期解的交流域。固定发热仍推进温度并检查保护。 | 源、负载、接线或频率改变；周期误差、能量误差或保护裕量超出限制。 |
| L2 简化动态，2–5 ms | 周期稳定的带载整流桥可以试用带纹波重建的平均模型；变压器或启动电机须保留决定磁通和转矩的动态状态。 | 波形订阅、瞬态峰值或方向变化无法可靠重建；相线断开、轨道接触变化、二极管旁路、预测接近保护边界。 |
| L3 精细瞬态，5–20 ms | 使用完整器件方程、自适应积分和事件定位，从最近已接受边界推进。 | 连续周期的电流有效值、分支功、储能变化、转矩与保护裕量全部稳定后，才可试用较快路径。 |

按独立电气域选择层级；同域中的热状态、同一绕组的端口或有反馈的机械输入需要共同推进。切换时继承电容电荷、电感及耦合绕组磁通、温度、源相位、采样时钟和待确认事件，在新模型上求一致的代数初态。先用完整模型对照一个候选前缀；资格失败就从原接受状态重算。保护提前发生时按实际前缀交付观测并确认世界效果。连续稳定周期与进入故障的阈值分别设置，可避免在每次过零时来回切层。现有恒定电路、相量、周期与全时域路径可承载这些试验。预算用于衡量结果，不能作为跳过物理事件的理由。[现有路径选择](../native/crates/em-core/src/solver/transient.rs) · [相量资格](../native/crates/em-core/src/solver/transient/harmonic.rs) · [周期资格](../native/crates/em-core/src/solver/transient/cycle.rs)

## 对照项目给出的实现依据

- CircuitJS1 的电阻直接装配节点导纳，理想电压源保留约束与辅助电流。可据此继续减少全局未知量，同时恢复玩家可读的支路电流和耗散。[CircuitJS1 装配](circuitjs1-master/cxx/src/core/SimulationManager.cpp)
- Xyce 将器件静态方程与储存量的导数分别装配，在时间积分层根据方法系数合成 Jacobian。步长或阶数变化时应更新对应系数，拒绝的步不能推进多步历史。[Xyce 器件槽位](Xyce-master/src/DeviceModelPKG/OpenModels/N_DEV_Diode.C) · [Gear 积分](Xyce-master/src/TimeIntegrationPKG/N_TIA_Gear12.C)
- DPsim 区分矩阵预处理、值更新、数值分解和多右端求解。PowerGrid 的开关导线按状态增减导纳。这两种做法适用于依赖明确的矩阵项，非线性结的 Jacobian 仍须按工作点更新。[DPsim KLU 适配](dpsim-master/dpsim/src/KLUAdapter.cpp) · [PowerGrid 开关导线](PowerGrid-architectury-1.20.1-dev/src/main/java/org/patryk3211/powergrid/electricity/sim/SwitchedWire.java)

## 复现与验收

从仓库根目录运行以下命令。每条 `--profile` 输出一个请求的 JSON 统计；`.bin` 恢复快照并请求一个 50 ms 窗口，`.tick` 应用录制的编辑。逐个捕获用独立进程运行。需要按物理毫秒、支路和误差量定位时另跑 `--trial-limits`，避免将详细诊断的输出开销计入正式耗时。

```powershell
$bench = '.\native\target\release\examples\scale_benchmark.exe'
$fixtures = '.\native\crates\em-core\examples\fixtures'
& $bench --profile "$fixtures\full-wave-loaded-baseline.tick"
& $bench --profile "$fixtures\full-wave-restore-secondary-line-to-line.tick"
& $bench --trial-limits "$fixtures\full-wave-restore-secondary-line-to-line.tick"
python scripts/benchmark-solve-times.py --binary $bench
python scripts/benchmark-accuracy.py --binary $bench --reference-binary .\native\target\refactor-reference-b170abcc.exe
```

1. 固定模型、容差与线性后端，单独替换换相重试策略。用两项主捕获及缺相、负载断开、首次和第二次跳闸、故障恢复作对照。检查拒步、切步、Newton、分解次数和最终可接受边界是否一起改善。
2. 单独评估窗口观测、矩阵缓存与 L2 模型。逐支路比对均值、RMS、峰值、能量、转矩和温度；保护事件的身份、数量、动作和时间都须匹配。模型切换还要核查电荷、磁通和累计量连续。参考未收敛或超时列为未通过。上轮冻结参考对照为 9 项通过、3 项确认超差、14 项无法判定，暂不能提升实验模型为默认。[精度脚本及物理容差](../scripts/benchmark-accuracy.py)
3. 用默认 release 对全部 26 个捕获各跑三次，每次均须在 20 ms 内完成。此前仅列车失电满足该门槛。游戏内另用 AutoJS 经正常交互验证接线、负载、故障和恢复，配合 spark 分别报告 TPS、成功交付延迟、超时、退避和未交付数。服务端仍在同 tick 校验 revision 与世界绑定，向实际所有者交付后确认效果。40 ms 运行时截止时间独立于 20 ms 验收目标。[原生计时](../scripts/benchmark-solve-times.py) · [游戏内审计](../scripts/cee-solve-audit.js) · [事务交付](../src/main/java/com/electromagnetism/simulation/SimulationCoordinator.java)
