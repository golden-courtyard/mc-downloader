# Agent Note: ArtCraft 的签名目录（描述符哈希链 · 信任根在哪 · 哪部分不能借）

Status: proposed

## Problem

要回答的三个问题：`storytold/craft-launcher-assets` 的**内容寻址命名**、**构建期签名 TOML catalog**、
**清单与资产分离**，有没有能借到本仓的东西。

先说清读到的边界，因为它直接改变结论：

- **assets 仓本身不含签名。** README：它是 "Canonical metadata and assets"，ArtCraft Services
  **在网站构建时**消费它、补上发布元数据、"signs the published TOML"，而 "The signing key remains
  in the website's build environment, **not here**"。仓里躺着的是未签的 `catalog.toml` 与
  `app-icons/<app-id>-<sha256>.png`。
- **签名与校验的设计说明在消费方仓**：`storytold/craft-launcher` 的 `docs/hosted-catalog.md`。
  读它是必要的（否则「构建期签名」这句话没有落点），但它不是派发单点的那个仓 —— **标出来**，
  引用强度按「相邻仓的公开文档」算，不按「被指派仓的 README」算。

读的范围：两个仓的 README 与 `docs/hosted-catalog.md`；**没有读 Rust 实现**
（与 issue #17 §九 同一纪律）。

来源：

- `https://github.com/storytold/craft-launcher-assets`
- `https://github.com/storytold/craft-launcher/blob/main/docs/hosted-catalog.md`

## Proposal

它做的是一件事：**一份小目录 + 一堆按哈希命名的字节；目录在发布时被签名，客户端用二进制里钉死的
公钥验，而且验字节在解析之前。**

三个方面的结论：

| 方面 | 它的做法 | 我们的位置 | 结论 |
|---|---|---|---|
| 内容寻址 | `app-icons/<id>-<sha256>.png`，清单里再写一遍 `icon_sha256` | 原版资源已是 `assets/objects/<前2位>/<hash>` | 不采纳（已在用） |
| 签名目录 | Ed25519 over 精确字节，**验完再解析**，单把钉死公钥 | 无 | **部分采纳**：搬「验字节再解析」，不搬「签名」 |
| 清单 / 资产分离 | 源仓未签、发布时签；资产不可变、按 tag 固定 | `versions/<id>/<id>.json` + `assets/indexes/<id>.json` 已落盘 | 不采纳（形态已有） |

### 一、把上游已经给的哈希接下去（采纳）

**读到的事实**：客户端拿到 TOML 与 `.sig` 后，「Verification uses the SPKI PEM public key …
**before parsing**」。顺序不是细节：先验字节、再喂给解析器。

**我们的现状**（这条最值得写，因为它是白拿的）：

- `src/manifest.rs:10-15` 的 `Ver` 只解析 `id / url / type`，**丢掉了上游每个版本的 `sha1`**
  （`version_manifest_v2.json` 的每个 version 条目带 `sha1`，见下「字段形状的依据」）。
- `src/version.rs:134` 的 `fetch()` 拿到文本就 `serde_json::from_str`，**没有任何校验**；随后
  `src/vanilla.rs:23` 把这段**未校验的字节直接写到** `versions/<id>/<id>.json`。
- `src/version.rs:61-64` 的 `AssetIndex` 只留 `url` + `id`，同样丢掉上游的 `sha1` / `size`
  （版本 JSON 的 `assetIndex` 对象带 `sha1`、`size`、`totalSize`）；于是
  `src/version.rs:224-230` 把索引以 `sha1: None` 入队。

**字段形状的依据**（只取别人对**公开格式**的类型声明，不取任何逻辑）：
`https://docs.rs/opys-mojang/0.3.1/src/opys_mojang/version.rs.html`（清单条目 `sha1: String`）、
`https://docs.rs/interpulse/1.0.2/interpulse/api/minecraft/struct.AssetIndex.html` 与
`https://pkg.go.dev/github.com/minepkg/minepkg@v0.1.11/internals/minecraft`（`assetIndex` 的
`sha1` / `size` / `totalSize`，两份互不相关的实现说法一致）。

也就是说：**上游在每一层都给了哈希，我们在每一层都丢掉了**；偏偏资源对象那一层
（`src/version.rs:239-251`）用得最好 —— 路径、`sha1` 字段、URL 末段三处写同一个值。链是断的，
而且断在**描述符**上。描述符恰恰最该验：字节错了消息会响，**描述符错了会静默少下一半文件**。

**提议**：把这条链接上 —— `Ver.sha1` 验版本 JSON 的字节，验过再解析；`AssetIndex.sha1` 验索引的
字节，验过再解析。失败时的动作按现有语义：有下一源就换源（`SourcePool`），没有就报错，
**绝不「照常解析」**。

**为什么这对我们不是纸面洁癖**：`[source]` 可以是镜像（`mirrors = [...]`），而**镜像正是内容哈希
要防的那一方** —— 它可能滞后、可能截断、可能被替换。现在这一层完全没有检查；`Content-Range`
那条（2026-10-28）只在 `SizeHint::Exact` 时参与，且只管「总长对不对」，不管「内容对不对」。

**成本**：1–1.5 人天（`manifest.rs` 加字段、`version::fetch` 改成收字节再验、`AssetIndex` 加 `sha1`、
两条失败路径与单测）。

**边界（必须写进实现，也必须写进 note）**：这条只防**传输 / 镜像 / 截断**，
**不防「源头本身被换成恶意内容」** —— 根节点 `version_manifest_v2.json` 没有任何我们能验的东西。
**不要把它当安全特性宣传**，它是完整性检查。

### 二、目录级签名（不采纳，本轮）

**它的形态**：单把钉死的公钥（SPKI PEM，编进二进制），私钥只在网站构建环境；Ed25519 over 精确
TOML 字节；桌面端把 TOML 与签名同存成一份原子缓存，**每次读缓存都重新验签**；降级顺序是
「保留已验证缓存 → 内置列表」，内置列表在后台检查时就可见；目录对进程生命周期不可变。

三条不采纳的理由，按强度排：

1. **我们没有「谁来签」的答案。** 它的信任根是**随二进制发布的公钥**，语义是「我们认可这个发布者」。
   我们的对端是**用户配置的源**（铁律 1：不内置任何下载源）。没有一个主体能被我们钉进二进制；
   造一个出来，等于本仓开始给下载源背书。
2. **签名若覆盖 URL，等于从后门绕过铁律 1。** 这一点它们是明确处理过的：
   「A signature cannot add an unapproved community app or change an existing install identity」
   「unknown fields ignored … do not change installation behavior」—— 也就是说，**签过的数据
   不等于被授权的动作**，代码自己决定签名能授权什么。我们如果照抄「签过的目录里写着 URL」，
   那句 URL 就成了自动认可的下载源，而 CI 的零命中检查只看 `src/`，**看不出一份 TOML 里的地址**。
3. **签名只认证内容，不认证新鲜度。** 同一份文档原话："The signature authenticates content,
   not freshness"，并自认「no manifest-authorized next key, signed expiry or rollback counter」。
   回放到一份旧的合法签名是可行的。要它真有用，还得额外解决过期、单调计数器、密钥轮换 —— 三件事，
   不是一件。

**重开的条件**（写下来，免得下一轮重新讨论）：出现一个**愿意用自己的密钥签自己索引**的镜像运营者，
且签名**只覆盖完整性元数据（路径 / 大小 / 哈希）、不覆盖来源基址**。那时它是「运维者自证」，
不是「我们背书」，与铁律 1 不冲突。

### 三、内容寻址命名（不采纳，已在用且落点不同）

- **原版资源已经是内容寻址**：`src/version.rs:239-251` 把对象落到 `assets/objects/<hash 前 2 位>/<hash>`，
  并把 `sha1` 设成同一个 hash。这与它们的「名字里带哈希 + 清单里再写一遍」是同一手法，而且我们的
  版本是**三处**写同一事实（路径、`sha1`、URL 末段），交叉校验面更大。
- **对模组 / 整合包不适用**：游戏按人类可读的名字读 `mods/*.jar`，装到盘上的名字不能变成哈希。
  内容寻址只该出现在**传输与缓存层**，不该出现在安装树里 —— 它们的图标只被启动器读，所以能随便
  命名，场景不同。

### 四、清单与资产分离（不采纳，形态已有）

我们已经是两层：描述符落盘（`versions/<id>/<id>.json`、`assets/indexes/<id>.json`），
`collect()`（`src/version.rs:164`）把它展开成 `Vec<Job>`。

它们多出来的一件是**已发布产物的不可变性**：截图按 tag 固定（"a published tag must never change"），
老客户端按自己认识的 tag 读；内容寻址的图标也要求「Leave previously published … available for
cached catalogs」。**这一条我们承诺不了**：源是用户配的镜像，改不改不由我们决定。
诚实地说：不是不借，是**借不到**。

### 五、「解析成功但一条有效行都没有」要判失败（待评估）

**它的规则**：坏行跳过、未知字段忽略、**没有一条有效行就整份拒绝**（"a document with no valid rows
is rejected"）。这是「宽容解析」与「必须有用」的分界 —— 宽容是为了向前兼容，拒空是为了不让
空文档冒充成功。

**我们的现状**：`collect()` 里全是 `if let Some`（`src/version.rs:181-253`），缺 `libraries` /
缺 `assetIndex` 就静默少下。一份结构合法、内容为空的版本 JSON 会**成功**装出一个只有 client jar
的版本 —— 而「成功」是脚本唯一能看见的信号。

**为什么是待评估而不是采纳**：得先定「哪些字段是必须的」，否则会把某个合法但极简的老版本误拒。
判据先写：三份真实版本 JSON（正式版 / 老版本 / 快照）必须全过；再构造一份 `libraries: []` +
`assetIndex: null` 的，必须被拒、或至少警告并以非 0 退出。**成本 1 人天。** 风险在判据本身
要按真实数据校准，不能拍。

## Alternatives considered

| 方案 | 为什么不选 |
|---|---|
| **什么都不做** | 第一条是白拿的：上游给了哈希、我们已经在解析同一份 JSON，只差把字段接下去。不做等于主动放弃一层完整性 |
| **先引入 Ed25519 验签依赖「把接口留好」** | 没有密钥主体，接口无处落；`cargo deny` 还会多一个依赖面。先把链接上，等真有人要签再说 |
| **把描述符缓存改成「验过就永久信」** | 它们的做法相反（每次读缓存都重新验签）；我们连「验过」都还没有，先别设计缓存策略 |
| **用文件大小代替哈希做描述符校验** | `Content-Range` 已经教过一次：长度对、内容错是可能的。缺哈希时宁可显式标 `unhashed`，也不拿大小冒充哈希 |
| **把内容寻址用到安装树（`mods/<sha1>.jar`）** | 游戏按文件名加载模组；改名等于装了个不生效的模组 |

## Acceptance criteria

1. **先红后绿**：Kali 侧做镜像注入，对 version JSON 与 asset index 各注入两种坏法 ——
   （a）**保持 JSON 合法但改一个字符**（例如某条的 `url` 或 `sha1`）：现状必须能复现「照常解析
   并继续用错数据」（这是最该红的一条）；（b）破坏 JSON 语法：现状报的是语法错、不换源、错误文本
   指向解析而不是来源。改后必须：不 panic；错误文本点名是哪一层哈希不符；有下一源则换源；
   **未通过校验的字节不落盘**（`src/vanilla.rs:23` 现在是直接写的）。
2. **正对照**：不注入时同一路径照常成功，且**不增加网络往返**（哈希来自父层描述符，不需要额外 HEAD）。
3. 缺哈希的上游（例如只给 URL 的旧镜像）必须**显式**标成 `unhashed` 并继续，不得静默当通过 ——
   与 `SizeHint` 的三档真值同一做法（`src/version.rs:90-100`）。
4. `cargo fmt --check` / `clippy -D warnings` / `test --lib` / 集成测试全绿；新增单测覆盖：
   字段缺失、哈希不符、换源后成功、落盘被拒。
5. 注释层面：在 `src/manifest.rs` 与 `src/version.rs` 写清「验字节再解析」的顺序理由 ——
   否则下一次重构会把顺序调回来，而功能测试不会红。

## Risks

| 风险 | 说明 | 缓解 |
|---|---|---|
| 被当成安全特性 | 根节点无签名，链再长也只防传输与镜像 | 正文与注释都写「完整性，不是真实性」；不写进 README 的安全承诺 |
| 上游字段形状变了 | 只有 v2 清单才有 `sha1`；更老的清单没有 | 字段设为 `Option`，缺了就标 `unhashed` 继续（判据 3） |
| 验签顺序被重构掉 | 「先解析后验」在功能上看起来一样，测试也不会红 | 判据 1 的「未验字节不落盘」钉死它；注释写理由 |
| 换源逻辑被拉进元数据层 | `manifest` / `version` 现在没有 `SourcePool`，硬塞会把多源原则扩散到所有模块 | 第一版只做「失败即报错」，换源由调用方决定；不引入新耦合 |
| 待评估项被当成结论 | 第五条的判据要按真实数据校准 | note 保持 proposed；判据先写后测 |
| 引用强度被高估 | 签名设计出自**消费方仓**的文档，不是被指派仓 | Problem 里已标明；本 note 不把它的实现细节当规范 |
