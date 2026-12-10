# Agent Note: checkpoint-engine 的刷新过程（阶段计时 · 重叠的退路 · 已被覆盖的集合级就绪）

Status: proposed

## Problem

`MoonshotAI/checkpoint-engine` 做的是「把权重原地换进成千上万个推理引擎」。要回答的是**设计逻辑**里有
哪些能借到这个单机 HTTP 下载器，哪些只是别人的物理条件。

先校准两件事，因为派发单里的数与 README 不符（`https://github.com/MoonshotAI/checkpoint-engine`）：

1. 派发单写「Kimi-K2 级模型约 2 分钟完成」。README 原文是 "updating our Kimi-K2 model
   (1 Trillion parameters) across thousands of GPUs takes about **20s**"；benchmark 表里
   Kimi-K2-Instruct（FP8，256×H20 TP16）是 GatherMetas **1.22 s** + Update(Broadcast) **16.04 s**，
   bucket 8.00 GiB。**20 s 有出处，2 分钟没有出处。** 这一条本身是这轮调研的产出：再过一轮，
   「2 分钟」很可能被当成事实引下去。
2. README 的 Limitations 自述：「The perfect three-stage pipeline mentioned in our paper is
   currently **not implemented**」。所以不能照着一个**它自己还没落地**的三段流水线去设计。

读的范围只有 README 与其间的 SGLang 集成一节；**没有读 `checkpoint_engine/` 下的实现代码**
（与 issue #17 §九 同一纪律）。

## Proposal

把它做的事压成一句：**一次刷新是「先算计划、再传字节、最后才说能用」的过程，不是一堆并发传输。**

派发单关注的五个方面，先给结论再给理由与判据：

| 方面 | 它的形态 | 我们的位置 | 结论 |
|---|---|---|---|
| 进度可观测 | GatherMetas 与 Update **分开计时** | `download::run` 末尾只有一行汇总 | **采纳** |
| 重叠 | 流水线重叠通信与拷贝；显存不够则退回串行 | `AdaptiveGate` + write-locality 候选① | 待评估 |
| 版本/一致性 | 整套权重换一次；「准备好」与「能用」分开 | 逐文件 SHA1；无集合级记录 | 不采纳（已被覆盖） |
| 失败恢复 | P2P：新实例从已有实例拿，不动正在服务的 | `one_with_retry` + `SourcePool` 降权 | 不采纳（无 peer 通道） |
| 分块 | bucket 由显存预算派生（默认 8 GiB） | `piece.rs::with_conns` 由并发数派生片大小 | 不采纳（形态已有） |

### 一、把元数据阶段单独计时（采纳）

**它的形态**：benchmark 表把 GatherMetas（0.12–1.33 s）与 Update（3.47–16.04 s）**并列给两个数**。
这不是排版偏好：计划阶段与传输阶段是两件事，混在一行里就看不见。

**我们的位置**：`src/commands/vanilla.rs:14` 取清单 → `:18` 取版本 JSON（`src/version.rs:134`
立刻解析）→ `:26` `collect()`（再发一次请求取 asset index，1.21.1 有 3983 个对象）→
`:29` `download::run`。元数据全在 `run` **之外**，而 `run` 的结尾（`src/download.rs:370-374`）
只打印「新下载 N 个，已存在 M 个」。于是「元数据占了多少」现在只能靠外部仪器测，不能从运行里读。

**提议**：在这条链上记三段墙钟 —— 元数据（清单 + 版本 JSON + 索引 + collect）、传输（`run` 主体）、
校验（`sha1_file` 的总和），批末打一行。

这不是性能改动，是**把一个已经写在册的开问题变成每次运行都有的数**：2026-11-28 的
[DeepSeek 基础设施模式](./2026-11-28-deepseek-infra-patterns.md) §六（元数据与传输重叠）写的正是
「需要先测元数据阶段占总时长多少」，而那个数现在每次都能读，不必再起一次 Kali。

**成本**：0.5 人天（三处计时点 + 一行汇总；`fetch` 单文件路径的元数据段接近 0，天然是对照组）。

### 二、重叠的退路是「停止重叠」，不是「阻塞」（待评估）

**它的形态**：原文「Pipelining naturally requires more GPU memory. When memory is not enough,
checkpoint-engine will **fallback to serial execution**」。重叠的代价被明确记成内存，且预算不够时
**退回串行**，不是把生产者堵住。

**我们的位置**：`src/download.rs:556` 的 `AdaptiveGate`（AIMD 管并发）、`src/download.rs:237` 的
`StallGuard`（停顿判死）。2026-11-22 的 `2026-11-22-write-locality.md` 候选① 要按片序重排写缓冲，
窗口满时**阻塞取片** —— 那是同一个「重叠要不要额外内存」的问题，只是选了另一条退路。

**为什么是待评估而不是采纳**：阻塞取片会让一个 worker 停在网络读上，`StallGuard` 的计时照常走 ⇒
可能触发不必要的重试换源。这个副作用没测过，不能照抄。

判据先写，测完再定：

- 对照组：窗口满 ⇒ 阻塞取片；实验组：窗口满 ⇒ 暂停重叠（退回逐片直写）。
- 合格线：实验组端到端 ≤ 对照组的 **1.05×**，且 `StallGuard` 触发次数**下降**（不是「不上升」——
  它本来就该少）。
- 前提：候选① 先落地，否则没有窗口可谈。**所以这条不单独排期。**

### 三、集合级「就绪」（不采纳为独立条目，已被 2026-11-28 §二 覆盖）

**它的形态**：整套权重换完才算一次 update；推理侧有 `--wait-for-initial-weights`
（"Wait for checkpoint engine before becoming ready"）与 `--load-format dummy`
（"Enable overlapping initialization tasks"）—— **初始化可以并行做，但「能用」要等数据齐**。
另外新实例 `--load-metas-file` 读一份描述符就能复用已有权重，不必问源头再要一遍。

**我们的位置**：`Job` 带 `sha1: Option<String>`（`src/version.rs:83`），逐文件校验（铁律 5），
但**没有一处记录「这套文件齐了且都校验过」**。

**结论：不采纳为独立条目** —— 2026-11-28 §二（任务级续跑）已经提了「每个 task 的完成标记与
产物校验和」。只留两条**增量**，供 §二 落地时用：

1. **第二份独立先例**：§二 当时只引了 3FS / smallpond；checkpoint-engine 的 metas 文件是
   **可跨进程交换**的描述符，说明「小描述符 + 大字节」在两套完全不同的系统里都成立。
   按 research-process §六，这只提高置信、不改变结论。（仓库提交记录里有一条
   `fix: write metas file atomically`，属**提交信息**而非文档，强度低，仅作旁证。）
2. **照 `.part.state` 抄两条纪律，但不抄它的编码**：`src/piece.rs:255` 的 `save()` 已经是
   「先写 `.tmp` 再 rename」，`load_with_conns` 对任何不匹配一律返回 `None`（宁可重下）——
   **原子写**与**不匹配即拒**这两条要照抄，不要引入「部分可用就修补」的语义（那样一来
   「记录说好了」和「真的好了」会分家）。但**定长二进制格式别抄**：`.part.state` 是给本进程
   自己读的，任务级记录会被用户脚本和下一版工具读，必须自描述。它自己也走过这一步 —— 提交
   `feat: expose ParameterServer metas via HTTP for cross-process join (#90)` 的正文写明
   "serialize metas as JSON instead of pickle … makes the metas self-describing for
   cross-language consumers"，并且把 metas 挂成了 HTTP 端点。（这是**提交信息**、不是文档，
   强度低，仅作方向旁证。）

## 明确不借（同属证据）

1. **分块大小作为显式内存预算**：我们的片大小由并发数派生（`src/piece.rs:67` `with_conns`），
   上下界 1–16 MiB 与理由写在 `src/piece.rs:9-14`，契约还有 Lean 机检
   （`proofs/Proofs/Pieces.lean` 的 `total_ge_conns`）。它用 8 GiB 预算派生 bucket 是因为
   显存是硬约束；我们的硬约束是每片的握手开销，已经在做，且本地证据（E1 并发曲线）比它的
   默认值更贴我们的场景。
2. **P2P 恢复**：它的前提有两条 ——（i）有 `mooncake-transfer-engine` 的 RDMA peer 通道；
   （ii）「健康路径」是一个正在服务的推理实例、不能被扰动（README 明写 "to avoid affecting
   the workloads on existing instances"）。我们没有 peer；我们的「健康路径」是无状态 GET，
   重试的代价是一条连接，不是扰动别人的服务。**物理条件与逻辑条件都不同。**
3. **CUDA IPC / NCCL / NVLink / ZeroMQ 控制引擎 / trainer 与 inference 的分片范式转换 /
   H2D 拷贝 / 8 GiB bucket**：全部为 GPU 与集群服务。抄来的是复杂度，不是能力。
4. **「两套实现统一在一个接口下」**（Broadcast / P2P）：我们已经有 `one_split` / `one_stream`
   按「服务器是否支持 Range + 文件大小」分流 —— 同一个问题已经答过，不必再答一遍。

## Alternatives considered

| 方案 | 为什么不选 |
|---|---|
| **不写这份记录** | 下一轮会重读一遍 README，并且很可能把「20 s」再写成「2 分钟」——这一轮就发生了 |
| **照抄三段流水线** | 它自己写 "perfect three-stage pipeline ... currently not implemented"；抄一个未落地的设计，等于把别人的 TODO 变成本仓的技术债 |
| **把阶段计时做成开关（默认关）** | 默认关的功能等于没做，又退回「需要外部仪器的一次性实验」；我们要的是每次运行都产出这个数 |
| **用 benchmark 的比例外推我们的元数据占比** | 不可比：它的 GatherMetas 是集群内 RPC 拿元数据，我们的是三次公网 GET 加一次 JSON 解析。比例必须自己量 |
| **为「就绪」单独造一个格式与文件** | 与 §二 重复；两个文件记同一件事，迟早不一致 |

## Acceptance criteria

**一、阶段计时（采纳项）**

1. `run 1.21.1` 结束打印三段耗时；**三段之和 ≤ 进程墙钟 × 1.05**（余量只给计时点之间的缝隙，
   不掩盖「传输段含排队」）。
2. **负对照**：把元数据源限速（Kali 侧延时注入）后，元数据段必须同步变长。若三段中元数据段
   纹丝不动，说明它是个占位常数 —— 这一条专门防「打印了但是假的」。
3. `fetch` 单文件路径：元数据段应接近 0（只发一个 GET），与 `run` 构成对照。
4. 既有进度行的格式与顺序不变（`progress.rs` 已有单测，别为了加一行把其它行挤掉）。

**二、重叠退路（待评估项）**

5. 判据见 Proposal 二；**候选① 未落地前不开测**，避免测一个不存在的窗口。

## Risks

| 风险 | 说明 | 缓解 |
|---|---|---|
| 计时点插在 await 边界外，把排队时间算进传输段 | 并发下 `run` 的墙钟含调度等待，不等于「传输」 | 只在三个阶段边界取 `Instant`，不细分到 worker；报告里写明「传输段含排队」 |
| 三段之和与墙钟对不上就改判据 | 判据是 ≤1.05×，超了就是超了 | 超了先查计时点位置，不改阈值（见 research-process §二） |
| 「待评估」被当成「已采纳」排进迭代 | 它依赖另一个未落地的提案 | 本 note 保持 proposed，条目二明确不排期 |
| 外部结论被当作已验证 | 20 s 是他们在 256×H20 上测的 | 本 note 只用它的**形态**，不用它的数；我们的数自己测 |
| 「不采纳」被读成「没读过」 | 五条里有三条是不采纳 | 每条都写了对应模块与不可搬的物理/逻辑条件；读的范围也写在 Problem 里 |
