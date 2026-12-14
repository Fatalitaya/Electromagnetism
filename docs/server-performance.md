# 服务器电气模拟与性能验收

## 单刻执行顺序

服务器线程采集设备、端子、接线与机械输入。Java 的 `CapturedTickInputs` 在不可变帧之间复用支路索引和区间输入，`NativeWireCodec` 按模型保留参数顺序和名称集合。拓扑、参数、订阅和区间输入仍按事务顺序提交。交付前重新检查修订号及实际世界绑定。独立域可在工作线程计算，主线程等候参与域的结果，按实际交付的效果确认。请求从入队起计时，保留 40 ms 超时。

JNI 最多管理 512 个活动会话，可容纳三个各有 128 个域的维度和恢复期间的临时会话。一次重分区的源和目标各最多 256 个，累计支路数仍受原有上限约束。Java 工作队列容量为 512。没有新增玩家可选的精度或性能档位。

## 共享结构与状态边界

Rust 的 [coefficients.rs](../native/crates/em-core/src/solver/coefficients.rs) 使用 16 个分片，每片按 16 MiB 预算执行时钟淘汰。摘要只用于选槽，命中要求类型和完整键均相同。按端子首次出现次序编号，并记录电气连边、行映射、紧缩路径、方程参数。端口计算追加步长和配点，谐波计算追加所需的相位差、增益和温度修正。仅改变右端项的输入可复用矩阵。空间传播保留在广播路由中。

拓扑装配表、消元顺序、固定系数、相量、端口响应和相同导通矩阵的分解可跨会话复用。发生冲突时在锁外编译，发布时复查。淘汰只释放缓存持有的引用。活动电路持有自己的引用。缓存按键和结构的容量以及稀疏填充、延迟构造对象的预估空间计费。256 MiB 是共享池的计费上限，进程还会占用活动引用、会话状态和线程工作区的内存。并发冷启动可能重复编译同一计划。

温度、电荷、磁通、时钟、待确认保护事件、能量账本和周期资格均留在本域。端口工作区在异步挂起前移出线程槽，成功时归还，下一次使用前重新初始化。快照只保存恢复物理状态和事务所需的数据。

## 求解路径

每个已接受边界重新判断静止、直流平衡、交流候选、已验证周期、动态或故障定位状态。静止和直流平衡时仍推进热状态、时钟、仪表积分和能量。交流候选要经过相量路径的独立适用性检查。端口模型消去线性内部节点，使用单位载荷响应重建各支路，通过局部配点检查换相、双向功和保护。旧结点方程在恢复时重新协调，首段可能需要极细的时间步。快速路径缩短区间后，先接受有效前缀，再从该边界细分。

参见[周期资格及回放](periodic-reuse.md)和[设备参数与保护](device-models.md)。当前的器件特性预计算覆盖分段整流响应及部分解析系数。尚未为全部发电机、电机、变压器、稳压器建立通用效率、损耗和转矩插值表。复杂电厂仍依赖局部瞬态求解。

示波器的注册、界面、订阅、推送和资源打包已停用。旧存档中的示波器方块和物品可能消失。原始实现及底层波形协议仍保留。恢复旧 CEE 数据时过滤该设备，清理失去端点的连线，并通过常规事务撤销旧观测。更改前应保留旧存档备份。

## 可重复的验收

在仓库根目录使用 JDK 21 和 Windows x86-64 release。以下命令沿用原有基准入口。

```powershell
./gradlew.bat build
Push-Location native
cargo build --release --locked -p em-ffi --example scale_benchmark
cargo fmt --all -- --check
Pop-Location
py scripts/benchmark-solve-times.py --plant-window --repeat 3
py scripts/benchmark-accuracy.py
py scripts/benchmark-accuracy.py --game switching
py scripts/benchmark-accuracy.py --game switching --plant-after-event
$benchmark = 'native/target/release/examples/scale_benchmark.exe'
foreach ($count in 32,64,128) { & $benchmark --domains $count 1000 }
& $benchmark --replay-tick native/crates/em-ffi/examples/fixtures/full-wave-loaded-baseline.tick 1000
```

原生多域基准使用最多 16 个常驻工作线程，等量混合零输入、直流、正弦交流和三相电机。每刻所有会话必须完成 50 ms 窗口才进入下一刻。输出含冷启动、P99、超 5 ms 次数、共享池计费字节和命中统计。命中率的分母仅含访问共享池的次数。会话内直接复用计划不访问共享池。可通过 PowerShell 的进程 CPU 时间另计总开销。实际服务器验收还需 AutoJS 场景和 spark，分别记录采集至交付的整刻延迟、进程 CPU 时间和 TPS。

游戏内使用 `./scripts/cee-basic-autojs.ps1 -Scene mixed-grids -GridCount 64 -Origin -120,-59,8 -Action observe`。示例坐标需替换成已加载的空场地。首次使用依次执行 `setup`、`observe`、`connect`、`observe`，确保放置和接线分属不同刻。确认各电网都产生独立读数后执行 `start`，100 刻后用 `observe` 查看结果。场地可从 32 个电网逐次扩展到 64 和 128 个，使用 `-ExistingGrids` 指定原有数量。四组负载分别为 0 V 和 120 Ω、12 V 直流和 120 Ω、12 V 峰值的 20 Hz 交流和 120 Ω、12 V 直流和 240 Ω。该场景用于测量独立电网的调度开销，电机、桥式整流器和电厂另行验收。

精度脚本同时输出服务器目标和原有模式的结果。服务器电压、电流、RMS、平均功率和转矩采用 1% 与原绝对下限中的较大者，温度允许 0.5 K。峰值、能量、事件身份、次序与定位沿用原约束。事件定位另列最大绝对时间差。独立参考必须连续两次细化收敛，未收敛或超时仍算失败。旧计时脚本使用 5 ms 和 20 ms 两档历史门槛，单域和完整服务器目标须另行对照。
