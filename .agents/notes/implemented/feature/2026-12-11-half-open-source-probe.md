# Agent Note: 慢源 half-open 回归探测

Status: implemented — 2026-12-11；结构对、单测与本机端口开闭冒烟通过，真实间歇故障尚无长时验证

## Problem

多源下载里，坏源进入熔断后不能永久删除：冷却到期必须允许它重新证明自己。反向风险是
一次恢复又立刻挂掉形成抖动，因此探测必须满足三条：

1. 冷却到期只放行一个探测；
2. 探测成功才回到 `Closed`，失败继续指数退避；
3. 熔断前已经发出的慢请求，不能在探测放行后冒充探测结果。

上一轮审查对最初实现的 `probe_in_flight: AtomicBool + record_success/record_failure(idx)`
给出 REJECT。原因是探测领走后，旧请求仍带着同一个源下标返回：旧成功可提前把源置回
`Closed`，旧失败可把真实探测误判为失败。仅凭“现在有一个探测在飞”无法区分结果属于
哪一次选源。

## Decision

`SourceState` 增加每源 `epoch: u64`。`pick_excluding` 返回 `(idx, epoch)`；只有真正放行
HalfOpen 探测时递增 epoch，普通 `Closed` 选源返回当前 epoch。`record_success` 与
`record_failure` 都携带该 token，epoch 不匹配时整个记录被忽略，不更新 EWMA、失败计数、
统计，也不迁移熔断状态或释放探测权。

探测权从 `pick_excluding` 返回后立即转交给 `ProbeGuard`。守卫持 `Weak<SourcePool>`、
源下标和 epoch；正常完成调用 `settle()`，`RangeUnsupported` 早退、任务 abort、panic
等未结算路径由 `Drop` 释放。释放时再次核对 `HalfOpen`、epoch 和 `probe_in_flight`，
避免旧守卫清掉下一轮探测。

HTTP 读流中断/长度不符的失败只由具体失败出口记录一次；新增 fake origin 单测直接调用
`fetch_piece`，断言 `fail_streak == 1`，不靠最终 SHA1 兜底，也不把同一个坏响应重复计为
两次连续失败。

本机手工冒烟使用主源 3 秒后断流、目标镜像端口先关后开、健康备份源保底。目标源日志为
`Closed -> Open -> HalfOpen（放行 epoch 1）-> Closed`，64 MiB 成品 SHA1 通过。该冒烟证明
状态迁移可达，不等价于真实公网间歇故障的长时验证。

默认 `threshold = 1`、`cooldown = 2s` 暂保持不变，但它们是**未实测值，待 issue #32**。
代码注释不再声称“阈值 3 永远触发不了”；单源高并发在飞请求时，阈值 3 存在可触发反例。

## Alternatives considered

- **只用 `probe_in_flight` + 源下标**：审查 P0 证明不足。旧请求与本轮探测共享下标，
  无法区分结果代际。这是本次 REJECT 的直接原因。
- **旧请求继续更新 EWMA，仅禁止迁移状态**：看似保留样本，实际会让旧失败继续降权、
  旧成功继续清零失败计数，仍会污染调度和后续阈值判断。决定是 epoch 不匹配时整个忽略。
- **只用锁而不加 RAII 守卫**：早退和 panic 的清理路径容易漏，尤其是 `RangeUnsupported`
  在响应头阶段直接返回。延迟清理或手动 `store(false)` 都不能覆盖 abort。
- **让守卫持 `Arc<SourcePool>`**：会延长池生命周期；使用 `Weak` 足够在池仍存活时释放，
  池已销毁则无需清理。
- **用日志或最终 SHA1 证明 HTTP 层只记一次失败**：两者都看不到 `SourcePool` 内部计数。
  改为最小 fake origin 直测 `fetch_piece` 和 `fail_streak`。

## Consequences

- HalfOpen 的探测成功/失败现在只接受同一 epoch 的结果；旧请求只能影响它自己已经完成的
  网络 I/O，不再改变熔断状态。
- `ProbeGuard` 让所有未结算出口都能释放探测权，代价是每个分片多一次弱引用升级尝试；
  只有 Drop 路径会升级，正常成功路径 settle 后不升级。
- **状态不跨文件**：`SourcePool` 每次 `one_split` 新建。同一文件内可以学习 EWMA 和熔断，
  不同文件之间不共享源健康状态。这是当前已知限制。
- 何时提升：如果后续改为按 job/批次复用 `SourcePool`，或把源状态持久化到任务级 resume
  记录，应重新评估 epoch、冷却起点和跨文件统计口径；在那之前不要把当前状态描述成全局源池。
- 默认阈值和冷却已有实测（E10 / E10b：`docs/reports/quant-report-20261211-e10b-halfopen-multiwave.md`）：
  阈值 1/2/3 在多波次下无差别（一次杀源会让多条在飞连接同毫秒失败）；冷却 2s 的最坏结果是
  多一次探测，5s 的最坏结果是一轮首探测落在停源期、退避到 10s、整段失联。故保留 `1 / 2s`，
  但只把证据写到「不比 5s 差」，不声称是通用最优值（每格仅 2 轮）。
- **单波次下探测不可达**：文件片数 ≤ 并发时，所有片在 t=0 被一次领完；失败片的重试用
  `tried` 排除该源，熔断后没有新片可领，`Open -> HalfOpen` 不会发生。E10 第一轮 18 轮里
  放行探测为 0 就是这个原因；E10b 把文件放到 32 片 / 4 波后，12/12 轮都放行 1–2 次探测。
  这意味着：小文件的 half-open 实际不生效，恢复只能发生在下一个文件或下一次作业重试；
  它不是 bug（状态不跨文件是已知限制），但描述行为时不能把它当成「单文件内一定能恢复」。
