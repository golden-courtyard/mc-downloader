# Agent Note: 仓库迁移到 SHA-256 对象格式

Status: implemented

## Problem

GitHub 于 2026-12-03 公开预览 SHA-256 对象格式仓库。本仓原为 SHA-1（公开、0 star/0 fork）；哈希算法建仓时固定、Git 不能跨格式 push/fetch，因此迁到 SHA-256 需要新建仓并重写全部对象 ID。公开仓还带着用户可见的状态：26 个 issues、38 条评论、9 个 Dependabot PR（2 个 open）、6 个 releases（15 个资产，含 SHA256SUMS.txt 与可供 Arke 钉哈希的二进制）、CI/CodeQL/Release workflows 与 8 个 topics。迁移要决定哪些跟着走、哪些留在归档仓，以及怎样保住已发布资产的哈希与公开下载链接。

## Decision

- **同名接管**：旧仓改名为 `golden-courtyard/mc-downloader-sha1`（public、归档只读；保留旧对象 ID、9 个 PR 与历史）；新仓 `golden-courtyard/mc-downloader`（public、SHA-256）承接主线与 tags。旧仓 2 个 open Dependabot PR 已关闭并随旧仓归档；新仓用 GitHub 自动重建的 Dependabot PR #11 / #15 继续跟踪。
- **历史**：`fast-export --branches --tags` → 新建 `--object-format=sha256` → `fast-import`。290 个提交、18 个本地分支（17 个已并入 main 的特性分支）、6 个轻量标签全部转换；提交元数据序列一致、247 个受跟踪文件的 blob 逐字节一致、fsck 通过。main 由 `b8151d0f…` 变为 `b1183e02d260b88ef6cf150a828f88f08e4d2b28393b9035688450e4ed216c2e`；轻量标签 `mc-v0.8.0-alpha.2` 由 `f5b9c7db…` 变为 `10b659c39124eb318a0927ceef333ec5a25b0424635015c1a61ea3d146461348`。远端只推 main 与 tags；17 个已并入的本地特性分支不推远端。
- **Issues 与编号**：26 个 issues 升序直接转移（open/closed 都可转，状态、state_reason、时间、标签、评论作者/时间/正文保留），38 条评论逐项核对一致。GitHub 在新仓自动创建了两个 Dependabot PR（#11 `ci: bump actions/download-artifact from 4 to 8`、#15 `deps: bump the patch-and-minor group with 3 updates`），占用了编号，因此最终映射为：旧 1–10 不变；旧 11→12、旧 14→13、旧 15→14；旧 16–26 不变；旧 31→27、旧 32→28。GitHub 自动把迁移 issue 正文/评论里的 42 处裸 `#N` 引用改写为对应的新编号；仓库内受控文件的 22 处引用同步更新（#11→#12、#14→#13、#15→#14、#32→#28；#31 无引用）。
- **Releases**：6 个 release 在新仓逐个重建：tag、name、正文、prerelease=true 标记一致；15 个资产（36.23 MB）按下载快照原字节重传，新仓 API 的 SHA-256 digest 与原仓逐个一致（含 3 份 SHA256SUMS.txt）。`published_at` 变为重建时间，原发布时间只留在归档仓。
- **Actions 与设置**：推 tags 前先以 `PUT /repos/.../actions/permissions enabled=false` 关闭 Actions，避免 6 个旧 tag 触发 `release.yml` 重新编译并覆盖按原字节重建的资产；release 重建完成后重新启用。仓库设置对齐旧仓：public、原 description、8 个 topics、issues/projects/discussions 开、wiki/downloads 关；无规则集、分支保护、repo secrets 或 variables。
- **本地**：新仓重新 clone 到原工作目录路径；旧仓库目录改名保留（旧 `.git` 与 17 个已合并分支的 worktree 指针改指向旧 gitdir，仍为 SHA-1、全部干净）。主工作树 399 个未跟踪研究文件（`scripts/quant/raw` 等）原样保留；27 个旧 CRLF 工作文件按新索引 checkout 为 LF（内容与 blob 相同，`git status` 干净）。

## Alternatives considered

- **旧仓保留原名、另建 `mc-downloader-sha256`**：能完全保住旧链接与 issue/PR，但 canonical 仓仍是 SHA-1，不符合目标；否（lmq 选同名正式接管）。
- **让新仓 `release.yml` 重打旧 tag 生成资产**：可能产出不同二进制与 SHA256SUMS，让已钉哈希的消费者失效；否，改为原字节重传并临时禁用 Actions。
- **不迁 issues、不重建 releases**：会丢掉公开仓可见历史与下载物；否，issues 可无损转移、releases 可原字节重建。
- **把旧 worktrees 指向新仓或删除**：新仓本地没有那些特性分支，删除则丢历史工作目录；否，保留旧 gitdir 与 17 个 worktree。

## Consequences

- 新仓从空仓起步了 issues/PR 计数：原 stars/forks/subscribers 均为 0，无损失；旧 PR 与旧 issue 编号（40 位哈希同理）只在归档仓 `mc-downloader-sha1` 下可查，外部旧链接若复用同一 slug 会指向新编号，应以本文映射为准。
- Git 不能在新旧仓之间 push/fetch：旧本地 clone 不可再对新远端 fetch/push；新 clone 自动使用 SHA-256。
- 已发布 release 的公开下载 URL 仍为 `golden-courtyard/mc-downloader/releases/download/<tag>/<asset>`，资产字节与 SHA-256 digest 不变；Release workflow 对未来的新 tag 仍按原流程构建并上传。
- 2026-12-24 迁移时 GitHub 仍标注 SHA-256 仓库为 public preview；第三方客户端的兼容性未在本仓范围重新验证。
- 验证（2026-12-24）：Actions 重新启用后，推送迁移文档提交 `da829be82531e3b078403850d73fcb68c5b8bf3ed9a44cd67a6021eb05589a38` 触发了 CI（run 51433097741：check、check-windows、msrv 全部 success）与 CodeQL（run 51433097778：analyze success）；没有生成旧 tag 的 Release 运行，已重建的资产未被覆盖。
