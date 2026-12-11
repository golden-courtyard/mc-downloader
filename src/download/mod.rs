use anyhow::{Context, Result};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::progress::Progress;
use crate::source::{SourcePool, SourceShare};

mod piece;
mod split;
mod transfer;

pub use transfer::{run, run_with_client};

/// 默认：同时下载的文件数
pub const DEFAULT_CONCURRENCY: usize = 16;
/// 默认：单文件分片时的并发连接数
pub const DEFAULT_PIECE_CONNS: usize = 4;
/// 默认：按片序写时，最多允许同时等写盘的分片数
pub const DEFAULT_WRITE_QUEUE: usize = 8;
/// 低于此大小不分片
const SPLIT_THRESHOLD: u64 = 8 * 1024 * 1024;
/// 默认超时（秒）：只作用于建连与单次读，**不是**整请求总时限
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// 分片落盘顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteOrder {
    /// 自动：机械盘用 `Sorted`，SSD 用 `Arrival`；探测失败退回 `Arrival`
    #[default]
    Auto,
    /// 按分片起点排序后再写，牺牲一点并发换顺序写局部性
    Sorted,
    /// 保持旧行为：哪片先下载完就哪片先写
    Arrival,
}

impl WriteOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Sorted => "sorted",
            Self::Arrival => "arrival",
        }
    }
}

/// 一次下载的全部参数。
///
/// 收成一个结构体是因为这 5 个值原本要在
/// `run → one_with_retry → one → one_split` 四层里手工搬运，
/// 每加一个参数要改 4~5 个签名（clippy 报过两次 `too many arguments`）。
#[derive(Debug, Clone)]
pub struct DownloadOpts {
    /// `None` = 直连（不走系统代理）
    pub proxy: Option<String>,
    /// 单个文件失败后的重试次数
    pub retries: u32,
    /// 同时下载的文件数
    pub concurrency: usize,
    /// 单文件分片时的并发连接数
    pub piece_conns: usize,
    /// AIMD 自适应连接数
    pub adaptive: bool,
    /// 分片落盘顺序；`Auto` 按目标盘类型选择
    pub write_order: WriteOrder,
    /// 按片序写的队列容量：最多允许多少片已完成但仍在等自己的写轮次
    ///
    /// 只对 `Sorted` 生效；`Arrival` 本来就是 worker 下载完立即写，worker 数即内存上界。
    pub write_queue: usize,
    /// 建连超时 + 读超时（秒）
    pub timeout_secs: u64,
    /// 单个文件失败时是否继续下其余的。
    ///
    /// **默认 `false`**：MC 场景（原版 / 整合包 / 加载器）要求"全有或全无"——
    /// 少一个文件游戏就坏了，中断比"下完了但缺东西"更好。
    ///
    /// `urls_file`（批量独立文件）设 `true`：100 个文件里第 5 个挂了，
    /// 不该让后面 95 个白等。**仍然返回 Err（退出码非 0）+ 列出失败项**，
    /// 只是其余文件都已下完。
    pub continue_on_error: bool,
    /// 全局总带宽上限（字节/秒）。`None` = 不限速。
    ///
    /// **是全局的，不是每连接一份** —— 所有 chunk 都过同一个令牌桶
    /// （位置在 `Progress::add_throttled`）。
    pub max_speed: Option<u64>,
    /// 下载完是否给可执行文件打 Mark-of-the-Web（见 `src/motw.rs`）。
    ///
    /// 默认 `true`：浏览器下载会给文件打 MotW，我们 `fs::write` 出来的文件没有它，
    /// 等于让 SmartScreen 在用户双击时不报警。非 Windows 上是 no-op。
    pub motw: bool,
    /// 分片请求是否带 `If-Range`（默认关）。
    ///
    /// 打开后对**同一个源**的后续分片带上首个响应的强验证器：
    /// 远端若在中途换掉，服务器会回 200（整份）⇒ 我们按既有逻辑降级成单流重下，
    /// 而不是把两代内容拼成一个坏文件。**默认关**：多镜像 ETag 不一致会误判死（见 #7 的讨论）。
    pub if_range: bool,
    /// 要求每个文件都必须有 SHA1（默认关）。
    ///
    /// 打开后，"清单里没给校验和"就**拒绝下载** —— 用在你不信任清单本身、
    /// 或想让"完整性有保证"成为硬前提的场合。`fetch` 默认没有 sha1，所以它一定会被拒。
    pub require_sha1: bool,
    /// 源连续失败多少次后熔断（进入 `Open`）。
    ///
    /// 默认 1；`SourcePool` 会把 0 夹到 1。阈值只作用于**同一个源**的连续失败，
    /// 任意一次成功（Closed 时）都会清零。
    pub source_probe_threshold: u32,
    /// 源首次熔断的基础冷却秒数（默认 2）。
    ///
    /// 探测失败后按 2 倍指数退避（2s -> 4s -> 8s ...），封顶 60s。
    pub source_cooldown_secs: u64,
    /// 多源份额分配模式（默认 `auto`）。
    ///
    /// `off` 用于对照/回退：选源序列与改动前逐字一致。
    pub source_share: SourceShare,
}

impl Default for DownloadOpts {
    fn default() -> Self {
        Self {
            proxy: None,
            retries: 3,
            concurrency: DEFAULT_CONCURRENCY,
            piece_conns: DEFAULT_PIECE_CONNS,
            adaptive: false,
            write_order: WriteOrder::Auto,
            write_queue: DEFAULT_WRITE_QUEUE,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            continue_on_error: false,
            max_speed: None,
            motw: true,
            if_range: false,
            require_sha1: false,
            source_probe_threshold: crate::source::DEFAULT_PROBE_THRESHOLD,
            source_cooldown_secs: crate::source::DEFAULT_COOLDOWN_SECS,
            source_share: SourceShare::Auto,
        }
    }
}

impl DownloadOpts {
    /// 任务级并行时按任务数均分总并发，避免 N × concurrency 条连接把对端打爆。
    pub fn split_for(&self, n: usize) -> Self {
        let mut o = self.clone();
        o.concurrency = (self.concurrency / n.max(1)).max(1);
        o
    }
}

/// 批量任务的 opts：**继续下、最后汇总失败项**（仍然返回 Err）。
///
/// 为什么要这个：`continue_on_error = false` 时，**一个文件超时就中断整批**。
/// 实测代价：1.21.1 原版 3983 个 asset，网络差时第 2000 多个挂掉 ⇒
/// 其余白下 + 整批报错（`3051s` 那次）。而"全有或全无"的本意是
/// **最终要下全**，不是**中途不许失败** —— 所以继续下、最后检查，两者都满足。
///
/// ⚠️ `forge` / `neoforge` 用它是安全的：失败会在 `run` 末尾 `bail`，
/// **根本走不到 installer `--offline`**（那一步要求库全齐）。
pub fn batch_opts(opts: &DownloadOpts) -> DownloadOpts {
    let mut o = opts.clone();
    o.continue_on_error = true;
    o
}

/// 把人可读的速率格式化出来（`5M` → `5.0 MB/s`）。
pub fn human_rate(bytes_per_sec: u64) -> String {
    let f = bytes_per_sec as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.1} KB", f / 1024.0)
    } else {
        format!("{bytes_per_sec} B")
    }
}

/// 统一构造 HTTP 客户端。
///
/// **默认直连**：Mojang CDN / Fabric meta / Modrinth CDN 在国内均直连可达。
/// 只有显式配 `proxy` 时才走代理。
///
/// 超时用 `connect_timeout` + `read_timeout`，**刻意不用 `ClientBuilder::timeout`**——
/// 后者的语义是「从开始连接到响应体读完的总时限」，拿它当下载超时会让
/// 任何超过该时长的文件（3 GB ISO 实测分钟级）在传输途中被掐断。
pub fn client(opts: &DownloadOpts) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(concat!("mc-downloader/", env!("CARGO_PKG_VERSION")))
        // 100 与 reqwest 0.13.5 / hyper 1.x 的当前默认一致，也是常规 CDN、代理响应头的
        // 宽松上界。显式钉住而不是吃默认值：响应头洪泛防护的边界不应随依赖升级悄悄漂移。
        .http1_max_headers(100)
        .connect_timeout(Duration::from_secs(opts.timeout_secs))
        .read_timeout(Duration::from_secs(opts.timeout_secs));
    b = match &opts.proxy {
        Some(p) => {
            // SOCKS **必须**在这里拦：本 build 的 reqwest 没开 `socks` feature，
            // 而 `Proxy::all("socks5://…")` 不会报错 —— 它会被静默忽略，于是流量**直连**。
            // 2026-11-23 实测：配 `socks5://127.0.0.1:1080` 后错误是「连接目标 127.0.0.1:1 被拒」，
            // 也就是根本没走那个代理。用户以为在走代理，实际裸奔 —— 比报错危险得多。
            if is_socks(p) {
                anyhow::bail!(
                    "本 build 不支持 SOCKS 代理（reqwest 未启用 `socks` feature）：`{p}`\n\
                     \x20 现状下它会被**静默忽略**、流量直连 —— 所以这里直接拒绝，而不是假装走代理。\n\
                     \x20 可用方案：① 改用一个 HTTP(S) 代理；② 自行用 `--features reqwest/socks` 重新编译。"
                );
            }
            b.proxy(reqwest::Proxy::all(p).with_context(|| format!("代理地址无效: {p}"))?)
        }
        None => b.no_proxy(),
    };
    Ok(b.build()?)
}

/// 把请求错误归一为运行摘要可消费的稳定类别。
///
/// 这是纯函数：不打印、不读配置/全局状态，也不消耗或改写 `err`。同一个错误在日志、
/// 重试决策与将来的运行摘要里必须得到同一个类别，因此分类逻辑不能再夹带 I/O。
///
/// 判定顺序有意为 DNS → timeout → TLS → connect。`reqwest::Error::is_connect()`
/// 会覆盖建连阶段的 TLS 握手与超时；先查后两者，才能避免把它们吞成笼统的 `connect`。
pub fn classify(err: &reqwest::Error) -> &'static str {
    if err.is_dns() {
        return "dns";
    }
    if err.is_timeout() {
        return "timeout";
    }
    if source_chain_has_tls(std::error::Error::source(err)) {
        return "tls";
    }
    if err.is_connect() {
        return "connect";
    }
    "other"
}

/// 沿 `source()` 链找 TLS 特征。
///
/// 刻意从 `err.source()` 开始、不检查 reqwest 顶层错误的 `Display`：后者包含完整 URL，
/// 拿它做字符串匹配会让 URL 里的 `https` 或查询参数制造假阳性。rustls 的 `Error`
/// 自身没有下层 source，所以也必须检查链上的当前节点，而不只是最终根因。
fn source_chain_has_tls(mut source: Option<&(dyn std::error::Error + 'static)>) -> bool {
    const TLS_MARKERS: &[&str] = &[
        "rustls",
        "tls",
        "webpki",
        "certificate",
        "handshake",
        "received fatal alert",
        "peer sent no certificates",
    ];

    while let Some(err) = source {
        let text = err.to_string().to_ascii_lowercase();
        if TLS_MARKERS.iter().any(|marker| text.contains(marker)) {
            return true;
        }
        source = err.source();
    }
    false
}

/// 这个代理串是不是 SOCKS 系（`socks4` / `socks4a` / `socks5` / `socks5h`，大小写不敏感）。
fn is_socks(p: &str) -> bool {
    let lower = p.trim().to_ascii_lowercase();
    lower.starts_with("socks")
}

/// 在 blocking 线程池里算文件 SHA1，避免阻塞 tokio worker
async fn sha1_file(path: &Path) -> Result<String> {
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(&p)?;
        let mut h = Sha1::new();
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(hex::encode(h.finalize()))
    })
    .await?
}

/// 从响应头读 `Content-Length`。
///
/// ⚠️ **不要用 `Response::content_length()`**：它取的是 **body 的 size_hint**，
/// 而 HEAD 响应没有 body ⇒ 稳定返回 `Some(0)`。拿它当文件大小会让「不带 --size 的
/// 探测」永远得到 0，于是静默退化成单连接不分片。
pub fn header_content_length(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
}

/// 服务器未经请求就压缩了响应 ⇒ 必须**拒绝**，因为本 build 不解压。
///
/// 我们从不发 `Accept-Encoding`（reqwest 的 gzip/brotli/deflate feature 全没开），
/// 所以正常情况下收到的就是原始字节。但有的 CDN/反代会把 `Content-Encoding: br/gzip` 硬塞过来
/// —— 那时 body 是**压缩后的字节**，直接写盘就得到一个"大小对、内容全错"的文件；
/// 更糟的是：`fetch` 没有 sha1 时，**没有任何东西会发现它坏了**（#10 的第 2 项）。
///
/// 所以宁可当场报错。`identity` 或没有这个头 = 正常。
fn reject_unrequested_encoding(resp: &reqwest::Response) -> Result<()> {
    let Some(v) = resp.headers().get(reqwest::header::CONTENT_ENCODING) else {
        return Ok(());
    };
    let enc = v.to_str().unwrap_or("?").trim().to_ascii_lowercase();
    if enc.is_empty() || enc == "identity" {
        return Ok(());
    }
    anyhow::bail!(
        "服务器未经请求就压缩了响应（Content-Encoding: {enc}），而本 build 不解压 —— \
         直接写盘会得到内容错误的文件。\n\
         \x20 处理办法：换一个不压缩的源，或让它对 Range 请求返回未压缩的字节。"
    );
}

/// 停滞检测：`read_timeout` 只管"**单次**读不返回"，挡不住"每 0.5 秒吐 1 字节"的慢滴。
///
/// 2026-11-23 实测：服务器每 0.5s 发 1 字节、`--timeout 2`，下载进程挂了 **7 分钟以上仍未退出**
/// （最后手工杀掉）。`read_timeout` 每次都"按时返回了 1 字节"，所以永不触发。
///
/// 判据：在 `limit` 窗口内推进不足 `MIN_BYTES` 就算停滞。
/// 窗口取 `max(10s, 2×timeout)`：默认 30s ⇒ 60s，正常慢链路（哪怕 100 B/s，4 KiB 也只要 41s）不会误杀。
struct StallGuard {
    last: std::time::Instant,
    bytes: u64,
    limit: std::time::Duration,
}

impl StallGuard {
    /// 窗口内至少要推进这么多字节，否则判停滞
    const MIN_BYTES: u64 = 4096;

    fn new(timeout_secs: u64) -> Self {
        Self {
            last: std::time::Instant::now(),
            bytes: 0,
            limit: std::time::Duration::from_secs(timeout_secs.saturating_mul(2).max(10)),
        }
    }

    /// 每收到一个 chunk 调一次。推进够量就重置窗口；窗口到期还不足量 ⇒ 报停滞。
    fn note(&mut self, n: u64) -> Result<()> {
        self.bytes += n;
        if self.bytes >= Self::MIN_BYTES {
            self.bytes = 0;
            self.last = std::time::Instant::now();
            return Ok(());
        }
        if self.last.elapsed() > self.limit {
            anyhow::bail!(
                "传输停滞：{:?} 内只收到 {} 字节（判据：{:?} 内至少 {} 字节）。\
                 服务器在慢慢喂而不是断开 —— `--timeout` 的单次读超时管不到这种",
                self.last.elapsed(),
                self.bytes,
                self.limit,
                Self::MIN_BYTES
            );
        }
        Ok(())
    }
}

/// 退避时长：`2^attempt` 秒 + `[0, 500ms)` 抖动。
///
/// 为什么要有抖动：`1 << attempt` 是**固定值**，多个分片同时失败时会在同一秒一起重试
/// （issue #17 指出的正反馈），瞬时并发翻倍 → 服务器更慢 → 更多失败。抖动把重试时刻打散。
///
/// 为什么不用 `rand`：这里要的只是"彼此错开"，不需要密码学随机；系统时间的纳秒位当熵源就够，
/// 也省一个依赖。`seed` 由调用方给（混入分片序号），于是 `backoff_delay(a, s)` 是纯函数、可测。
fn backoff_delay(attempt: u32, seed: u64) -> Duration {
    // 2^attempt 秒；attempt 很大时封顶 60s，避免移位溢出或睡到天荒地老
    let base = 1u64.checked_shl(attempt).unwrap_or(u64::MAX).min(60);
    let jitter_ms = seed % 500;
    Duration::from_secs(base) + Duration::from_millis(jitter_ms)
}

/// 给某次重试取一个熵源：纳秒低位再混入分片序号。
fn backoff_seed(piece: usize) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (piece as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn part_path(dst: &Path) -> PathBuf {
    let ext = dst
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!("{e}."))
        .unwrap_or_default();
    dst.with_extension(format!("{ext}part"))
}

/// 所有源都试过了 —— 不可恢复，退避重试只会原地再撞一次。
///
/// 用它当标记类型而不是匹配错误文案：文案会改，类型不会。
#[derive(Debug)]
struct SourcesExhausted;

impl std::fmt::Display for SourcesExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("所有源都试过了")
    }
}

impl std::error::Error for SourcesExhausted {}

/// 服务器对 `Range` 请求回了 **200 整份**（而不是 206）。
///
/// 这是**可降级**的错误：`one_split` 抓到它就退回 `one_stream` —— 200 的 body 本来就是整份，
/// 单流照样能下完。别的非 206 状态码仍然照常 `record_failure` + 报错。
///
/// 用类型而不是文案当标记：文案会改，类型不会（同 `SourcesExhausted`）。
///
/// ⚠️ 已知边界：退回前会 abort 掉其余 worker，但**已经在 `spawn_blocking` 里落盘的那一次写
/// 停不下来**。真实触发场景（服务器一律回 200）里一片都写不出去（每片都在 `send()` 拿到状态码后
/// 就退出），所以这条竞态只在"同一个源时而 206 时而 200"的畸形服务器上才可能露出；
/// 代价写成注释留在这里，而不是假装它不存在。
#[derive(Debug)]
struct RangeUnsupported {
    url: String,
}

impl std::fmt::Display for RangeUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "服务器对 Range 回 200（整份），无法分片: {}", self.url)
    }
}

impl std::error::Error for RangeUnsupported {}

/// 拉一个分片并写到指定偏移。
///
/// `expect_total` 是**权威**总长：只有它参与 `Content-Range` 比对，抓"远端对象中途被换掉"。
/// 用户给的提示（`--size`）不该走到这里 —— 它就是 C1 那条 bug 的来源。
///
/// 入参收进 [`PieceCtx`] 是因为到这里已经是 7 个（clippy 上限），
/// 再加 `If-Range` 需要的验证器缓存必然爆表 —— 先重构再塞功能，顺序不能反。
struct PieceCtx<'a> {
    client: &'a reqwest::Client,
    /// 权威总长；`None` = 不知道原本多大，只校验格式不比对
    expect_total: Option<u64>,
    pg: &'a Arc<Progress>,
    pool: &'a Arc<SourcePool>,
    /// 停滞检测的窗口基准（秒），见 [`StallGuard`]
    stall_secs: u64,
    /// `--if-range` 打开时才是 `Some`：按**源**缓存强验证器（`source_idx -> ETag/Last-Modified`）。
    ///
    /// 为什么按源存：多镜像各自算 ETag，拿 A 的 ETag 去请求 B 必然不匹配 ⇒ 服务器回 200 ⇒
    /// 我们会按既有逻辑降级成单流，等于把"能用但慢"的镜像判死。所以只对**同一个源**发条件。
    validators: Option<&'a Arc<tokio::sync::Mutex<std::collections::HashMap<usize, String>>>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_opts_are_sane() {
        let o = DownloadOpts::default();
        assert_eq!(o.concurrency, DEFAULT_CONCURRENCY);
        assert_eq!(o.piece_conns, DEFAULT_PIECE_CONNS);
        assert_eq!(o.retries, 3);
        assert_eq!(o.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert!(!o.adaptive);
        assert_eq!(o.write_order, WriteOrder::Auto);
        assert_eq!(o.write_queue, DEFAULT_WRITE_QUEUE);
        assert_eq!(o.source_probe_threshold, 1);
        assert_eq!(o.source_cooldown_secs, 2);
        assert_eq!(o.source_share, SourceShare::Auto);
        assert!(o.proxy.is_none());
    }

    // `split_for` 的用例已迁到 `tests/params_split_for.rs`（rstest 参数化）：
    //   边界 0 / 1 / 4 / 16 / 17 / 32 / usize::MAX 等 9 个 case，外加两个属性断言
    //   （每任务至少 1 条、且不超过原并发）。原来这里两个手写函数做的事完全同构，
    //   加一个边界就要再写一个函数 —— 迁移的目的不是"少写几行"，是让加用例变成加一行。

    #[test]
    fn client_builds_with_default_opts() {
        assert!(client(&DownloadOpts::default()).is_ok());
    }

    /// 关闭端口必须落到 `connect`，而不是 DNS/TLS/other。
    ///
    /// 任务指定的探针是 `127.0.0.1:1`；Linux 上它稳定返回 ECONNREFUSED。
    /// 本机 Windows 沙箱会把未监听的回环端口黑洞成 timeout，所以 Windows 分支改用
    /// 无效广播地址，在同一个 hyper-util connector 层稳定制造 connect 失败。
    #[tokio::test]
    async fn classify_connection_refused() {
        let url = if cfg!(windows) {
            "https://255.255.255.255:1/"
        } else {
            "https://127.0.0.1:1/"
        };
        let c = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .expect("测试客户端应能构建");
        let err = c.get(url).send().await.expect_err("端口 1 应当拒绝连接");
        let class = classify(&err);
        println!("closed port {url} => {class}");
        assert_eq!(class, "connect", "{err:#?}");
    }

    /// `.invalid` 是保留 TLD，正常解析器必须给 NXDOMAIN；但不同 CI 的 resolver
    /// 可能把解析失败包装成别的错误，所以默认忽略，只在有稳定 DNS 环境时手工跑。
    #[tokio::test]
    #[ignore = "依赖系统 DNS，默认测试必须离线可复现"]
    async fn classify_dns_for_invalid_domain() {
        let c = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .expect("测试客户端应能构建");
        let err = c
            .get("https://issue-24.invalid/")
            .send()
            .await
            .expect_err(".invalid 域名不应解析成功");
        let class = classify(&err);
        println!("nonexistent domain issue-24.invalid => {class}");
        assert_eq!(class, "dns", "{err:#?}");
    }

    /// 总超时必须落到 `timeout`。`is_connect()` 对连接阶段超时也可能为真，
    /// 因而这个用例同时钉住 `classify` 里 timeout 先于 connect 的顺序。
    #[tokio::test]
    async fn classify_timeout_against_slow_local_server() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("应能监听回环临时端口");
        let addr = listener.local_addr().expect("应能读取监听地址");
        let slow_server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("应能接受测试连接");
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        });

        let c = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(1))
            .build()
            .expect("测试客户端应能构建");
        let err = c
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("慢响应必须触发 1ms 总超时");
        assert_eq!(classify(&err), "timeout", "{err:#?}");
        slow_server.abort();
    }

    /// 真实 TLS 握手用例待 CI 有受控坏证书/本地 TLS 服务再补。
    /// 这里先用合成错误链钉住“沿 source 链识别”的纯逻辑，避免 TLS 分支永远零覆盖。
    #[test]
    fn tls_is_detected_by_walking_source_chain() {
        #[derive(Debug)]
        struct ChainError {
            message: &'static str,
            source: Option<Box<ChainError>>,
        }

        impl std::fmt::Display for ChainError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.message)
            }
        }

        impl std::error::Error for ChainError {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.source.as_deref().map(|err| err as _)
            }
        }

        let inner = ChainError {
            message: "invalid peer certificate: UnknownIssuer",
            source: None,
        };
        let outer = ChainError {
            message: "connection failed",
            source: Some(Box::new(inner)),
        };
        assert!(source_chain_has_tls(Some(&outer)));

        let non_tls = ChainError {
            message: "connection reset by peer",
            source: None,
        };
        assert!(!source_chain_has_tls(Some(&non_tls)));
    }

    #[test]
    fn client_rejects_malformed_proxy() {
        let o = DownloadOpts {
            proxy: Some("这不是一个 URL".into()),
            ..Default::default()
        };
        assert!(client(&o).is_err(), "非法代理地址应当报错，而不是静默直连");
    }

    /// SOCKS 必须**启动期**拒绝。
    ///
    /// 本 build 的 reqwest 没开 `socks` feature，而 `Proxy::all("socks5://…")` 不报错、
    /// 那个代理会被静默忽略 ⇒ 流量直连。2026-11-23 实测：配 `socks5://127.0.0.1:1080`
    /// 后错误是"连接目标 127.0.0.1:1 被拒"，说明根本没走代理。用户以为在走代理，
    /// 实际裸奔 —— 这比直接报错危险得多，所以这里钉死"必须报错"。
    #[test]
    fn client_rejects_socks_because_feature_is_off() {
        for p in [
            "socks5://127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
            "SOCKS4://127.0.0.1:1080",
        ] {
            let o = DownloadOpts {
                proxy: Some(p.into()),
                ..Default::default()
            };
            let e = client(&o).expect_err("SOCKS 代理必须被拒绝，绝不能静默直连");
            let msg = format!("{e:#}");
            assert!(msg.contains("不支持 SOCKS"), "{p}: {msg}");
        }
        // 反向：http 代理不能被这条误伤
        let ok = DownloadOpts {
            proxy: Some("http://127.0.0.1:7897".into()),
            ..Default::default()
        };
        assert!(client(&ok).is_ok());
    }

    /// 停滞检测：窗口内推进不够量 ⇒ 报错；推进够量 ⇒ 重置窗口。
    ///
    /// 用**极短窗口**单测（`new(5)` 的窗口是 `max(10, 2×5) = 10s`，太久）——
    /// 所以这里直接构造 `StallGuard` 的字段，不走 `new()`。
    /// 退避：基数按 2^attempt 增长，抖动落在 [0,500ms)；同一 (attempt, seed) 结果确定。
    #[test]
    fn backoff_grows_and_jitters_within_500ms() {
        // 0..6 档按 2^attempt 增长；再往上就封顶 60s（否则 2^n 很快就是天数级）
        for attempt in 0..6u32 {
            let base = Duration::from_secs(1u64 << attempt);
            let d = backoff_delay(attempt, 42);
            assert!(d >= base, "attempt={attempt}: {d:?} < {base:?}");
            assert!(d < base + Duration::from_millis(500), "抖动超界: {d:?}");
            assert_eq!(d, backoff_delay(attempt, 42), "纯函数：同样输入同样输出");
        }
        // 封顶之后：底数不再增长，但抖动仍在
        for attempt in 6..10u32 {
            let d = backoff_delay(attempt, 42);
            assert_eq!(d - Duration::from_secs(60), Duration::from_millis(42));
        }
        // attempt 很大时封顶 60s：不该 panic，也不该睡到天荒地老
        assert_eq!(backoff_delay(64, 0), Duration::from_secs(60));
    }

    /// 抖动的**目的**是打散：不同 seed 落在 500ms 内至少 10 个 50ms 桶里。
    /// 只测"有 500ms 上界"是不够的 —— 全落在 0 也算通过，那就等于没抖动。
    #[test]
    fn jitter_actually_spreads_across_buckets() {
        let buckets: std::collections::BTreeSet<u64> = (0..1000u64)
            .map(|seed| {
                let ms = (backoff_delay(0, seed) - Duration::from_secs(1)).as_millis() as u64;
                ms / 50
            })
            .collect();
        assert!(
            buckets.len() >= 10,
            "1000 个 seed 只落在 {} 个 50ms 桶里，抖动形同虚设: {:?}",
            buckets.len(),
            buckets
        );
    }

    #[test]
    fn stall_guard_trips_only_when_nothing_moves() {
        let mut g = StallGuard {
            last: std::time::Instant::now(),
            bytes: 0,
            limit: std::time::Duration::from_millis(50),
        };
        // 推进够量 ⇒ 重置，不报错
        assert!(g.note(StallGuard::MIN_BYTES).is_ok());
        assert_eq!(g.bytes, 0, "够量之后计数应清零");
        // 不到量、且窗口没过 ⇒ 也不报错
        assert!(g.note(10).is_ok());
        // 真的不动了 ⇒ 报停滞
        std::thread::sleep(std::time::Duration::from_millis(80));
        let e = g.note(10).unwrap_err().to_string();
        assert!(e.contains("传输停滞"), "{e}");
        assert!(e.contains("4096"), "要说清判据: {e}");
    }

    /// 窗口的默认值：默认 30s 超时 ⇒ 60s 窗口；`--timeout 2` ⇒ 10s（有下限，别退到 4s）
    #[test]
    fn stall_window_is_twice_the_timeout_with_a_floor() {
        assert_eq!(StallGuard::new(30).limit.as_secs(), 60);
        assert_eq!(StallGuard::new(2).limit.as_secs(), 10, "下限 10s");
        assert_eq!(StallGuard::new(0).limit.as_secs(), 10);
    }

    #[test]
    fn sources_exhausted_survives_context() {
        let e = anyhow::Error::new(SourcesExhausted).context("分片 7");
        assert!(
            e.downcast_ref::<SourcesExhausted>().is_some(),
            "套了 context 之后仍要能 downcast —— 否则不可恢复错误会被误当可重试"
        );
        let other: anyhow::Error = anyhow::anyhow!("别的错");
        assert!(other.downcast_ref::<SourcesExhausted>().is_none());
    }
}
