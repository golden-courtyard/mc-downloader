# 变更记录

本文件记录用户可见的变化。格式参考 Keep a Changelog，版本号遵循语义化版本。

## [Unreleased]

（下一次发布前的新增改动记在这里；发布时整体改标题为 `[x.y.z] - YYYY-MM-DD`，内容不洗。）

## [0.8.0-alpha.2] - 2026-12-11

### 修复

- **熔断器区分失败类型**：`Transport`（连接/超时/读流中断）才计入熔断；`Protocol`
  （分片长度不符、Content-Range 不符、编码拒绝、416/412）只降 EWMA，不再让一个"长度撒谎"
  的源把整批分片拖进「无可用源」。
- **全熔断兜底**：所有源都在 `Open` 时，临时放行最早恢复的那个并打警告，单源场景不会因
  一次失败整批失败；兜底尊重 `skip`，不迁移状态。

CI 在 alpha.1 的 ubuntu 上暴露了第一条（Windows 因分片顺序侥幸通过）；本版把
`http_semantics::lying_small_length_is_not_accepted` 锁成稳定通过。

## [0.8.0-alpha.1] - 2026-12-11

`0.7.0` 之后的三组新能力（DS 基础设施模式落地）。按版本政策 0.x 的**可选功能**进 minor，
契约在 alpha 段仍可调整。

### 新增

- **慢源 half-open 回归探测**：源连续失败后熔断，冷却到期只放行一个探测；成功回 `Closed`，
  失败按 2s → 4s → 8s 退避（封顶 60s）。每源 epoch 隔离旧请求的结果，RAII 守卫保证探测权
  不会因早退或 panic 泄漏。新参数 `--source-probe-threshold`（默认 1）、`--source-cooldown-secs`
  （默认 2）。
  实测（E10b）：阈值 1/2/3 无差别；冷却 2s 的最坏是多一次探测，5s 的最坏是整段失去该源。
  **已知限制**：片数 ≤ 并发（单波次）时探测不可达，小文件的 half-open 不生效。
- **按份额分配多源**：源的在飞请求按 EWMA 份额分配，未测源只探索一次；修掉了「初始值
  8 MiB/s 被当实测值、越慢的源拿得越多」的反向挑选。3:1:1 实测份额偏差 ≤2.5 个百分点，
  总吞吐从聚合上限的 32% 提到 **95.9%**。新参数 `--source-share auto|off`（默认 `auto`）；
  `off` 保持旧行为。
- **任务级续跑**：批量 `run` 把完成标记原子写到脚本旁的 `<script>.resume.json`，重跑时
  只有任务身份、输出大小与可得分片校验和全部匹配才跳过。记录损坏时警告并全量执行。
  新参数 `--resume auto|off`（默认 `auto`）。
- **编排层公开**：`mc_downloader::commands::{fetch, run, pack, probe, vanilla}` 可从 lib 调用，
  供宿主进程复用编排；API 随 CLI 演进，不承诺跨大版本稳定。

### 变更

- **多源分配的默认行为变了**：从「每次挑 EWMA 最高的源」改为「按份额分配」，同一组源
  的字节分布会明显不同。需要旧行为时用 `--source-share off`。
- 依赖：rstest 0.23 → 0.29（dev）、actions/upload-artifact 4 → 7、softprops/action-gh-release 2 → 3。



## [0.7.0-rc.3] - 2026-12-11

### 修复

- 发布流程补 `SHA256SUMS.txt`：作为资产上传，并在 Release 正文末尾附哈希列表。
  此前只有两个二进制资产，Arke 无法从发布页核对"这份二进制是不是被测过的构建"。
  清单用 `sha256sum --text` 生成（两空格格式），`overwrite_files: true` 保证同 tag 重跑幂等。
  二进制内容与 rc.2 相同，仅发布物多一个哈希文件。

## [0.7.0-rc.2] - 2026-12-11

### 修复

- CI 在 ubuntu 上红：`classify_disk` 只在 Windows 的盘型探测路径被调用，
  Linux 的 lib target 判成 `dead_code`，被 `clippy -D warnings` 拒绝。
  改为 `cfg_attr(not(windows), allow(dead_code))`——单测仍在两端执行，
  不因此把函数裁掉。功能无变化。

## [0.7.0-rc.1] - 2026-12-11

`0.6.0` 之后的一批**只加可选能力**的改动，契约按版本政策进入冻结：rc 段只接受修复。
目标版本 `0.7.0`；用完一轮没有问题，再打 `mc-v0.7.0`。

### 新增

- **`--json-progress`**（#25）：结构化进度流。每行一个 JSON 对象写到 stdout，
  字段 `v/task/done/total/speed/eta/state`，数值为原始字节；该模式下不再输出人类进度行，
  错误仍走 stderr；默认输出逐字不变。`0.7.0` 起 Arke 以此对接（哈希定能力，版本只做展示）。
- **`verify` 子命令**（#11）：MotW（`Zone.Identifier` 三态）、SHA1/SHA256 哈希复核、文件名风险
  （双扩展名/Windows 保留名/控制字符/尾点空格）；退出码 `0` 全过 / `1` 发现问题 / `2` 用法错误。
  不调用杀软、不联网。
- **多哈希并存**（#20）：描述符与 Job 支持可选 `sha256`，声明哪个验哪个，两个都给就都验；
  `fetch` 新增 `--sha1` / `--sha256`；未知算法标签拒绝。`SECURITY.md` 补「威胁模型」：
  哈希保证字节与清单一致，不保证清单来自谁。
- **运行摘要**（#22）：`run` 结束写 `.mc-run-summary.json`（可用 `--summary` 改路径，
  `--no-summary` 关闭）；失败也写，`error_class` 为固定集合；不含 URL、路径、用户名。
- **整合包解压上限**（#23）：单条目 2 GiB / 总量 8 GiB / 压缩比 1000:1，均可通过 CLI 调整；
  超限拒绝整包并报「疑似压缩炸弹」；流式累计，头撒谎也会中止。
- **错误分类与头上限**（#24）：`classify()` 返回 `dns`/`connect`/`tls`/`timeout`/`other`；
  HTTP/1 响应头显式限制为 100 个。

### 变更

- **机械盘默认按片序写 + 写背压**（#8）：按盘类型自动选择；同会话 c16/c1 墙钟由 2.13× 降到 1.07×，
  c16 写放大由 1.61 降到 1.00；SSD 路径不变；探测失败退回旧行为并打印原因。
  显式开关 `--write-order sorted|arrival`、`--write-queue <n>`。
- **模块拆分**：`download.rs` → `download/{mod,piece,split,transfer}.rs`；
  `curseforge.rs` → `pack/curseforge/*`；`pub` 面不变，行为不变。

### 依赖

- `reqwest` 0.13.5（rustls 默认后端，crypto provider 为 aws-lc；平台信任库默认启用）
- `toml` 1.2.3（含畸形输入栈溢出修复）
- `sha1` 0.11 + `sha2` 0.11（共用 `digest` 0.11，无重复 major）

### 已知

- #8 的「新旧交错复核」尚未完成：实现者的自测数据受盘状态影响（c1 比 11-22 基线快近一倍），
  同会话旧/新对照待补。功能已合入，判据以 #8 的后续复核为准。


版本号怎么跳、标签长什么样，见 [docs/dev/versioning.md](docs/dev/versioning.md)。

## [0.6.0-rc.1] - 2026-11-23

这是**首个公开版本的预发布**：契约（`[source]` 六项、脚本 `schema`）已经冻结，接下来只修不改。用完一轮没有问题，再打 `mc-v0.6.0`。

### 破坏性变更

- **不再内置任何下载源**（官方或第三方都不内置，也不做自动探测）。
  `vanilla` / `run` / `pack` 现在必须在配置文件的 `[source]` 段提供六个键：
  `metadata` / `assets` / `fabric` / `forge_meta` / `forge_maven` / `neoforge`。
  缺哪项报哪项，并说明该填在哪个文件里（`mc-downloader --print-config` 会打印它读的是哪个文件）。
  `fetch <url>` 不受影响 —— 你给地址，它只做传输。
  理由见 README 的「为什么源要你自己配」与 `.agents/notes/implemented/feature/2026-11-23-user-sources-cd-and-script-v2.md`。
- 下载脚本新增 `schema` 字段：省略按 `1` 处理，写别的数值会明确报「太新 / 太旧」。

### 新增

- 新子命令 `mc-downloader init`：建好平台配置目录（Windows `%APPDATA%\mc-downloader\`，Linux/macOS `~/.config/mc-downloader/`）并写入带注释的配置模板；六项源留空（工具不内置源）。
  已存在时默认不覆盖，`--force` 才覆盖；`--dir` 可指定别处。
- `fetch` 认 `Content-Disposition` 当落地名（过 `pathsafe`）。优先级：
  `--name` > `Content-Disposition` > URL 末段 > `out.bin`。`--no-content-disposition` 可关。
- `--if-range`：分片带 `If-Range`，远端中途被换时当场降级成单流重下（默认关）。
- `--require-sha1`：没有校验和的文件拒绝下载（默认关）。
- `--print-config`：打印生效值与**来源层**（CLI / 配置文件 / 默认）。
- `--conns` / `--jobs`：`--piece-conns` / `--concurrency` 的别名。
- 脚本 v2：任意 `[[task]]` 可写 `retries` / `timeout_secs` / `max_speed` 覆盖全局；
  脚本级 `continue_on_error`（失败后继续，末尾汇总并以非零退出）。
- 416 的错误里带出**远端当前长度**（读 `Content-Range: bytes */N`）。
- 停滞检测：窗口内推进不足 4 KiB 即中断，不再被「每 0.5 秒吐 1 字节」的服务器挂死。
- Windows：给 `.exe` / `.dll` 打 Mark-of-the-Web（`--no-motw` 可关）。
- 拒绝「未经请求的压缩」响应（`Content-Encoding: gzip/br/...`）：本工具不解压，
  直接写盘会得到内容错误的文件，所以宁可报错。

### 修复

- 重试退避加抖动（`[0,500ms)`）：此前 `1 << attempt` 是固定值，多分片同时失败会在同一秒一起重试，
  瞬时并发翻倍（issue #17）。现在退避是纯函数 `backoff_delay(attempt, seed)`，可测。
- `--if-range` 打开时，服务器回 412 不再报成「服务器不支持 Range」，而是
  「远端文件在下载期间被替换 —— 我们发的验证器已过期」。

- `fetch --force` 会在校验输入**之前**删除文件，导致 `--name` 越界时删掉 `--dir` 之外的文件。
- `urls_file` 里一行坏 URL 会让整批中止（现在跳过并计数）。
- `run` 与 `fetch` 对同一个 URL 推出不同文件名（`run` 不剥 `?query`、不 percent-decode）。
- `--piece-conns` 与续传判据不一致时静默从头重下。
- SOCKS 代理被静默忽略并直连（现在启动期拒绝并给出两种替代方案）。

### 安全

- **TLS 后端换成 rustls**（`reqwest` 关闭默认特性、启用 `rustls-tls`）：
  此前是 native-tls（Windows 走 schannel、Linux 走 OpenSSL），依赖树里带着 `openssl-sys`。
- 新增 `cargo-deny` 门禁（`deny.toml` + CI 步骤）：许可证白名单、RustSec 公告、只从 crates.io 取。
  它当场抓到两条：`url 2.5.8` 有 RUSTSEC-2026-0592（已升 2.5.9）、`openssl-sys` 在树里（见上）。

- 依赖更新：`zip` 9.8.1（修 "Zip Cloaking"）、`tokio` 1.54.1（Dependabot 告警 #1–#4）。
- 路径安全：URL 末段、整合包清单、zip 条目名三处来源统一过 `pathsafe`，
  `PathBuf::join` 遇绝对路径整体替换这条也已被单测钉住。

### 已知残留

- `urls_file` 模式不读 `Content-Disposition`（给 N 个文件各发一次 HEAD 的账没算清）。
- 停滞会像普通失败一样进入重试，慢滴场景总耗时约为 3 倍窗口。
- 下载**中途**换对象（206 → 302 → 不同长度）未测；四种畸形 `Content-Length` 未重跑。
- `--if-range` 的「ETag 变了 ⇒ 200」目前只有手工端到端验证，未进 `FaultServer` 常驻用例。
