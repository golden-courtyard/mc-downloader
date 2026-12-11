# Agent Note: 小文件固定开销的两处定点收口

Status: implemented

## Problem

E11 在 1000 个 1 KiB 文件上测得：`--resume off` 5.02 s，默认 `--resume auto` 10.27 s；理想单连接路径 1.82 s。
拆解显示主要固定成本不是切片，而是每个任务各建一次 HTTP 客户端，以及每完成一个任务就 `atomic_write` + `sync_all`。
报告明确否定了新建“小文件引擎”的必要性，本次只处理这两个已归因的固定开销。

## Decision

- `run` 批次入口 `execute_with_options` 构造一次 `download::client(options.opts)`，把 `&reqwest::Client` 传给每个任务。
- `download::transfer::run_with_client` 接受调用方客户端；generic 单 URL 的 HEAD 和 GET、`urls_file` 的批量 GET 都复用它。
  `fetch` 仍走原来的 `download::run`（自己构造客户端），不改变单文件命令边界。
- `client()` 只读取 `proxy` 与 `timeout_secs`：`proxy` 本来就是批次级全局值；client 级建连/读超时统一到批次级。
  `retries`、`max_speed`、`concurrency`、`piece_conns` 等逐任务参数不参与客户端构造，仍按任务生效；任务级 `timeout_secs` 仍控制停滞检测。
- HEAD 响应读完 `Content-Length` 后显式走完空 body 再发 GET。只共享 `reqwest::Client` 不够：不归还 HEAD 的空响应会让同一连接上的后续 GET 明显变慢。
- `ResumeStore` 只记录已经成功完成的任务。完成标记在内存累计，每 32 个或每 250 ms（先到者为准）落一次盘；
  250 ms ticker 负责“任务卡住、没有下一条完成”的窗口。成功和失败返回前都先停 ticker，再强制 flush。
- 每次落盘保留临时文件 + `sync_all` + rename；加载时一次性剪掉不活跃身份，避免旧实现每个完成项都 clone 活跃集合并扫描全表。

## Alternatives considered

- 新建“小文件引擎”：E11 已证明切片对 1 KiB 是空操作，且合并请求只值 0.13 ms/文件；新增分流会和现有大文件/镜像/续传语义形成第二套正确性面，否决。
- 去掉无 `size` 时的 HEAD：本次要求保留现状，且它不是主要收益来源；本次只修复 HEAD 后连接归还。
- 每个任务继续自己建客户端以保留任务级 client 超时：会把连接池切成 N 份，正好抵消要修的固定开销；接受客户端级超时统一到批次级，逐任务停滞检测不变。
- 每个任务继续 `sync_all`：1000 次落盘在 Windows 上测得约 4.1 ms/文件，否决。
- 批写直接覆盖目标文件：崩溃时可能留下半个 JSON，重新把“损坏记录按全量”当常态，否决；仍使用临时文件 + rename。

## Consequences

- 硬杀最多丢掉上次成功落盘后最近 32 个已完成任务的标记（数量阈值；250 ms 阈值会更早落盘）。重跑只会重下这些任务。
  标记只在任务成功后进入内存，缓存文件存在与否仍要再过身份/大小/可选校验和检查；不会把未完成任务误判成完成。
- 客户端级 `timeout_secs` 变为批次级；任务级 `timeout_secs` 仍影响该任务的停滞窗口，但不能为每个任务单独定制建连/读超时。
- E11 复跑结果受本机并发负载影响明显（采样期间安全进程持续占用约 200% CPU/多核）。同一诊断装置的交错 A/B：
  正式 `e11_run.py --count 1000 --rep 3` 的最后一次完整复跑为 off 中位 6.362 s、auto 6.639 s；同轮 Python 单连接理想路径 3.161 s，而 E11 原报告是 1.82 s，说明整机 I/O/调度已明显漂移，不能把这组绝对值当成代码单独回归。
  改动前 off 中位 5.056 s、auto 中位 10.525 s；改动后 off 中位 3.335 s、auto 中位 4.811 s。
- 本次没有达到判据的 off ≤ 2.5 s、auto ≤ 3.2 s。剩余大头是仍按默认串行语义执行每个 generic task 的 HEAD/GET、
  每任务一次 `download::run` 的进度/任务初始化，以及本机 fsync 波动；这些不在“客户端共享 / 续跑批写”两项边界内。
  按 E11 的 off 最低单次 2.99 s、auto 最低单次 3.37 s 记录，目标在当前串行任务模型下仍差约 0.5–1.0 s；没有用扩大范围或修改测量脚本掩盖。
