# Agent Note: 多源按份额分配在飞请求

Status: implemented — 2026-12-11；auto 本机 3:1:1 复跑通过，off 逐字复现改动前行为

## Problem

issue #19 的直方图显示：三个源按 3:1:1 聚合限速，客户端却把 B 源（1 MiB/s）分到 10/16 片，
字节份额 18.75 / 62.5 / 18.75，总吞吐只有聚合上限的 32%（256 MiB 用了 160s）。

根因有三条，缺一不可：

1. `INITIAL_BPS = 8 MiB/s` 被当作**已测量值**参与选源。没测过的源天然拿最高分；
   慢源即使 8 条连接分 1 MiB/s、单片要 50~90s，也因为没有片完成而一直保持 8 分。
2. `record_success` 只在**整片完成**时更新 EWMA。慢源在片完成前没有任何反馈，
   形成「越慢越没样本、越没样本越被选中」的正反馈。
3. `pick_excluding_at` 只看 EWMA，不看该源此刻有几条在飞；N 个 worker 会同时压向
   同一个源，没有每源的并发上界。

## Decision

### 1. 读流过程中的渐进 EWMA

`SourcePool::record_progress(idx, epoch, bytes_delta, secs)` 由 `fetch_piece` 的读循环调用：
本地累计字节，达到 256 KiB 或 100 ms 才提交一次，避免每读一个 chunk 就抢锁。
`record_success` 保留，负责成功片统计、最终采样与 half-open 状态迁移；epoch 不匹配的
旧请求增量整条忽略。低于 10 ms 的样本直接丢弃：残块 + 微秒级间隔会算出几百 MiB/s 的
假峰值（实测把 A 容量推到 535 MiB/s）。

### 2. 未测源只探索一次

选择方案 2（`measured: bool`），不选「只把初始值降到 1 MiB/s」。理由：降初值不能保证
未测源不长期压过已测源；而 `measured` 直接消灭了「没完成就一直是 8 分」的语义。

- 未测源每轮只获得一次探索机会，保证每个源都会被真实尝试；
- 试过一次后，没有真实样本的已测源用 `UNMEASURED_BPS = MIN_BPS` 排序，不再享受初始先验；
- 第一个真实样本**直接替换**初始值，不把 `INITIAL_BPS` 混进 EWMA；
- `off` 模式继续保留 `INITIAL_BPS = 8 MiB/s` 的旧混合公式，保证与改动前逐字一致。

### 3. 每源在飞份额与硬上界

`SourceState.inflight` 是独立计数：`pick*` 返回 `SourcePick` 时 +1，`SourcePick` Drop 时 -1。
它与 half-open 的 `probe_in_flight` 分开；探测权仍由 `ProbeGuard + epoch` 管理。

份额用**单源聚合吞吐**，不是单连接 EWMA。`piece.rs` 仍按连接提交增量，`SourcePool` 把
同一源所有连接的增量先攒进 100 ms 墙钟窗口，再用「窗口字节 / 窗口时长」作为一次样本。
这样 A 的 3 条连接各 1 MiB/s 会得到 3 MiB/s，而不是把单连接 1 MiB/s 当成源容量；
B/C 各 2~3 条连接时也稳定在 1 MiB/s。第一个真实窗口直接替换初始先验，之后按 ALPHA 平滑。
窗口在源从 0 条在飞变为 1 条时重置，避免把空闲时间算进首个样本。

`record_success` 只在「本片没有近期聚合样本」时用「整片字节 / 整片墙钟」兜底（小片、
无进度片）；有近期聚合样本时不重复采样。

选择时按 `target = total_after × share` 算目标在飞数，取 `target - (inflight + 1)` 最大的源；
硬上界为 `ceil(2 × target)`。并列时按游标扫描顺序，健康同速源仍轮转。

### 4. 开关与 off 对照

新增 `--source-share auto|off`，默认 `auto`。`off` 时：

- 选源回到「全扫描取最大 + 游标轮转」；
- `record_progress` 直接返回，不产生额外 EWMA 样本；
- `record_success` / `record_failure` 使用旧的 `INITIAL_BPS` 混合与失败乘 0.5 公式；
- `inflight` 仍计数但不参与选择，因此选源序列与改动前一致。

## Alternatives considered

- **只降低 `INITIAL_BPS` 到 1 MiB/s**：慢源仍可能在没有任何样本时压过 0.5 MiB/s 的已测源；
  且 `off` 需要保留旧初值，改常量会破坏逐字一致。
- **沿用单连接 EWMA 作为目标份额**：实测份额 56.25/18.75/25（63.99s）和 68.75/18.75/12.5
  （58.71s），慢源多拿连接、A 少拿一片，尾部仍有空转。
- **用 `ewma × inflight` 估计聚合容量**：比单连接好，但连接数变化时乘子会放大尚未收敛的
  EWMA（实测容量被推到 535 MiB/s），在 10/3/3 与 11/3/2 之间抖动；最终改为源级墙钟窗口。
- **用归一化比率 `(inflight+1)/target` 而不是目标缺口**：在按比例恰好打平时会继续给慢源，
  32s 时 C 多拿一片；目标缺口按绝对连接数分配，能优先补齐高容量源。
- **给每个源加全局信号量**：会引入阻塞点，worker 被慢源占满时无法回头；在飞份额是软目标 +
  硬上界，不新增等待。

## Consequences

- auto 本机 3:1:1 复跑两次：A/B/C = 10/3/3 片，字节份额 62.5/18.75/18.75%（目标 60/20/20，
  最大偏差 2.5 个百分点）；256 MiB 墙钟 53.38 / 53.40s，总吞吐 4.80 MiB/s，
  为聚合上限 5.00 MiB/s 的 95.9%。
- off 对照：18.75/62.5/18.75，1.60 MiB/s，159.99s（32%），与改动前两次实测逐字一致。
- 代价：窗口采样依赖「一个源的多条连接速率可相加」这一常见但非普遍的口径；若源端按连接
  限速，聚合吞吐会随连接数上升，但那正是容量份额要跟随的量。
- 诊断：`MC_SOURCE_TRACE=1` 时每次 auto 选源打印各源 inflight/capacity/target/deficit，
  只写 stderr，默认零输出。
- 证据：`scripts/quant/raw/e9b-source-share-20261211.csv`（auto）、
  `scripts/quant/raw/e9b-source-share-20261211-rep4.csv`（auto 复跑）、
  `scripts/quant/raw/e9b-source-share-off-20261211.csv`（off）、对应日志目录。
