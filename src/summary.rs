//! 运行摘要：一次 `run` 结束后的本地结构化结果。
//!
//! 设计约束（issue #22）：
//! - **不联网、不上报**：只写本地 JSON；
//! - **失败也写**：`ok=false` + `error_class`，否则事后无法区分"没跑"和"跑挂了"；
//! - **隐私红线**：摘要里不得出现 URL、文件系统路径、用户名、机器名/主机名。
//!   所有对外字符串统一过 [`RunSummary::sanitize`]；源 id 只允许配置文件里的
//!   `[source]` 键名（metadata/assets/...），认不出的源一律落成 `other`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::settings::SourceSettings;
use crate::source::{SourcePool, SourceStat};

/// 摘要格式版本。字段形状变化时加一，读旧文件的人能明确知道不兼容。
pub const SUMMARY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 一次 `run` 的结构化结果。字段按 issue #22 固定，不随运行分支增减。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunSummary {
    pub version: String,
    pub ok: bool,
    pub error_class: Option<String>,
    pub bytes: u64,
    pub pieces: u64,
    pub sources: Vec<SourceSummary>,
    pub retries: u64,
    pub resume: ResumeSummary,
    pub timings_ms: TimingsMs,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceSummary {
    pub id: String,
    pub pieces: u64,
    pub failures: u64,
    pub ewma_bps: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResumeSummary {
    pub attempted: bool,
    pub skipped_pieces: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimingsMs {
    pub metadata: u64,
    pub transfer: u64,
}

/// 摘要落盘配置。`enabled=false` 时 [`Self::write`] 是 no-op（`--no-summary`）。
#[derive(Debug, Clone)]
pub struct SummaryConfig {
    pub enabled: bool,
    pub path: PathBuf,
}

impl SummaryConfig {
    /// 默认写到**脚本所在目录**的 `.mc-run-summary.json`。
    ///
    /// `run` 可以包含多个任务、各自指向不同 `dir`，没有唯一的目标根；
    /// 脚本目录是这条运行唯一的共同位置。`--summary` 可以显式改掉。
    pub fn for_script(script: &Path, override_path: Option<&Path>, no_summary: bool) -> Self {
        let path = override_path.map_or_else(
            || {
                let dir = script
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                dir.join(".mc-run-summary.json")
            },
            Path::to_path_buf,
        );
        Self {
            enabled: !no_summary,
            path,
        }
    }

    pub fn enabled_at(path: impl Into<PathBuf>) -> Self {
        Self {
            enabled: true,
            path: path.into(),
        }
    }

    pub fn disabled_at(path: impl Into<PathBuf>) -> Self {
        Self {
            enabled: false,
            path: path.into(),
        }
    }

    /// 写 JSON。禁用时直接返回 `Ok(())`，**不碰文件系统**。
    ///
    /// 返回值由调用方决定怎么处理：`run` 的契约是"写失败只警告，不影响退出码"。
    pub fn write(&self, summary: &RunSummary) -> std::io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        // 最后一道闸：即使调用方忘了带 aliases，`write` 也不会把原始 URL 写出去。
        let safe = summary.clone().sanitize(&SourceAliases::default());
        let mut json = serde_json::to_string_pretty(&safe).map_err(std::io::Error::other)?;
        json.push('\n');
        std::fs::write(&self.path, json)
    }
}

/// 源地址 -> `[source]` 键名。只在内存里用，**绝不序列化**。
///
/// 认不出归属的下载（例如版本 JSON 里给的官方 client jar / libraries URL）
/// 落成 `other` —— 诚实地说"这不是用户配置的源"，而不是编一个主机名出来。
#[derive(Debug, Default, Clone)]
pub struct SourceAliases {
    /// (配置里的地址前缀, 键名)，按前缀长度降序，保证最长匹配优先
    entries: Vec<(String, String)>,
}

impl SourceAliases {
    pub fn from_settings(cfg: &SourceSettings) -> Self {
        let candidates = [
            ("metadata", cfg.metadata.as_deref()),
            ("assets", cfg.assets.as_deref()),
            ("fabric", cfg.fabric.as_deref()),
            ("forge_meta", cfg.forge_meta.as_deref()),
            ("forge_maven", cfg.forge_maven.as_deref()),
            ("neoforge", cfg.neoforge.as_deref()),
        ];
        let mut entries: Vec<(String, String)> = candidates
            .into_iter()
            .filter_map(|(key, value)| {
                let value = value?.trim().trim_end_matches(['/', '\\']);
                (!value.is_empty()).then(|| (value.to_string(), key.to_string()))
            })
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
        Self { entries }
    }

    /// 把原始 id（通常是 URL 或路径）换成可公开的键名。
    ///
    /// 已经是安全 id 的原样返回，因此 [`RunSummary::sanitize`] 可以重复调用。
    pub fn resolve(&self, raw: &str) -> String {
        if is_safe_id(raw) {
            return raw.to_string();
        }
        for (prefix, key) in &self.entries {
            if let Some(rest) = raw.strip_prefix(prefix)
                && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
            {
                return key.clone();
            }
        }
        "other".to_string()
    }
}

/// 失败摘要：配置/脚本在进入 `download::run` 之前就挂了时也能落一份。
pub fn write_failure(
    cfg: &SummaryConfig,
    aliases: &SourceAliases,
    error: &anyhow::Error,
) -> std::io::Result<()> {
    if !cfg.enabled {
        return Ok(());
    }
    let summary = RunSummary {
        version: SUMMARY_VERSION.to_string(),
        ok: false,
        error_class: Some(classify_error(error).to_string()),
        bytes: 0,
        pieces: 0,
        sources: Vec::new(),
        retries: 0,
        resume: ResumeSummary::default(),
        timings_ms: TimingsMs::default(),
    }
    .sanitize(aliases);
    cfg.write(&summary)
}

impl RunSummary {
    /// 集中隐私清洗。**所有写盘路径都必须经过这里**。
    ///
    /// 做的事：源 id 解析成 `[source]` 键名或 `other`；version / error_class
    /// 过同一套禁用模式（URL、路径、用户名、机器名）；最后按 id 合并重复源。
    pub fn sanitize(mut self, aliases: &SourceAliases) -> Self {
        self.version = scrub_text(&self.version);
        self.error_class = self.error_class.map(|class| {
            let cleaned = scrub_text(&class);
            if cleaned.is_empty() {
                "unknown".to_string()
            } else {
                cleaned
            }
        });

        for source in &mut self.sources {
            let resolved = aliases.resolve(&source.id);
            let cleaned = scrub_text(&resolved);
            source.id = if cleaned.is_empty() || cleaned == "redacted" {
                "other".to_string()
            } else {
                cleaned
            };
        }
        self.sources = merge_sources(std::mem::take(&mut self.sources));
        self
    }
}

/// 一次 `execute` 的收集器。单进程一次 `run` 只用一个，`download::run`
///（以及 split worker）在热路径上只做很小的原子/锁操作。
#[derive(Default)]
struct Collector {
    active: bool,
    run_start: Option<Instant>,
    bytes: u64,
    pieces: u64,
    retries: u64,
    resume_attempted: bool,
    resume_skipped_pieces: u64,
    sources: BTreeMap<String, SourceMeter>,
    /// 每个 `download::run` 的 [起, 止] 毫秒（相对 run_start）。并行任务下取并集。
    transfer_intervals: Vec<(u64, u64)>,
    first_error_class: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct SourceMeter {
    pieces: u64,
    failures: u64,
    bytes: u64,
    ewma_bps: f64,
}

fn collector() -> &'static Mutex<Collector> {
    static COLLECTOR: OnceLock<Mutex<Collector>> = OnceLock::new();
    COLLECTOR.get_or_init(|| Mutex::new(Collector::default()))
}

fn lock_collector() -> MutexGuard<'static, Collector> {
    collector()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `run` 开始时调用：清空上一轮状态并开始计时。
pub fn begin_run() {
    let mut g = lock_collector();
    *g = Collector {
        active: true,
        run_start: Some(Instant::now()),
        ..Collector::default()
    };
}

/// 标记一段 `download::run` 的墙钟区间；Drop 时记录（含早退路径）。
pub struct TransferTimer {
    start: Option<Instant>,
}

impl TransferTimer {
    pub fn start() -> Self {
        let active = lock_collector().active;
        Self {
            start: active.then(Instant::now),
        }
    }
}

impl Drop for TransferTimer {
    fn drop(&mut self) {
        let Some(start) = self.start else {
            return;
        };
        let now = Instant::now();
        let mut g = lock_collector();
        if !g.active {
            return;
        }
        let Some(run_start) = g.run_start else {
            return;
        };
        let begin = millis_since(start, run_start);
        let end = millis_since(now, run_start);
        g.transfer_intervals.push((begin, end.max(begin)));
    }
}

/// 一个分片池的生命周期快照。Drop 时记录，**包括失败早退**；
/// 服务器回 200 降级重下时调用 [`Self::discard`]，避免把作废的字节算两遍。
pub struct PoolGuard {
    pool: Arc<SourcePool>,
    armed: bool,
}

pub fn watch_pool(pool: Arc<SourcePool>) -> PoolGuard {
    // 非 `run` 路径（fetch / vanilla / pack）没有摘要收集器，别为它们算快照。
    let armed = lock_collector().active;
    PoolGuard { pool, armed }
}

impl PoolGuard {
    pub fn discard(&mut self) {
        self.armed = false;
    }
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        if self.armed {
            record_source_stats(self.pool.stats());
        }
    }
}

/// 记录一次真正的重试（文件级或分片级，调用方在 `attempt += 1` 处调用）。
pub fn record_retry() {
    let mut g = lock_collector();
    if g.active {
        g.retries = g.retries.saturating_add(1);
    }
}

pub fn record_resume_attempt() {
    let mut g = lock_collector();
    if g.active {
        g.resume_attempted = true;
    }
}

pub fn record_resume_skipped(pieces: u64) {
    let mut g = lock_collector();
    if g.active {
        g.resume_attempted = true;
        g.resume_skipped_pieces = g.resume_skipped_pieces.saturating_add(pieces);
    }
}

/// 单流下载成功：一个文件算一片（分片下载按真实片数由 [`record_source_stats`] 记）。
pub fn record_stream_success(raw_url: &str, bytes: u64, secs: f64) {
    let mut g = lock_collector();
    if !g.active {
        return;
    }
    g.bytes = g.bytes.saturating_add(bytes);
    g.pieces = g.pieces.saturating_add(1);
    let meter = g.sources.entry(raw_url.to_string()).or_default();
    meter.pieces = meter.pieces.saturating_add(1);
    meter.bytes = meter.bytes.saturating_add(bytes);
    if secs > 0.0 && bytes > 0 {
        let sample = bytes as f64 / secs;
        meter.ewma_bps = if meter.ewma_bps > 0.0 {
            0.3 * sample + 0.7 * meter.ewma_bps
        } else {
            sample
        };
    }
}

/// 一个源的一次失败尝试（分片或单流）。失败次数由传输层直接报，
/// 不从 `SourcePool::record_failure` 反推 —— 后者只覆盖部分 HTTP 错误。
pub fn record_source_failure(raw_url: &str) {
    let mut g = lock_collector();
    if !g.active {
        return;
    }
    let meter = g.sources.entry(raw_url.to_string()).or_default();
    meter.failures = meter.failures.saturating_add(1);
}

/// 分片池结束时的每源统计（成功片数 / 字节 / ewma）。
pub fn record_source_stats(stats: Vec<SourceStat>) {
    let mut g = lock_collector();
    if !g.active {
        return;
    }
    for stat in stats {
        let SourceStat {
            url,
            ewma_bps,
            pieces,
            bytes,
        } = stat;
        g.bytes = g.bytes.saturating_add(bytes);
        g.pieces = g.pieces.saturating_add(pieces);
        let meter = g.sources.entry(url).or_default();
        meter.pieces = meter.pieces.saturating_add(pieces);
        meter.bytes = meter.bytes.saturating_add(bytes);
        if ewma_bps.is_finite() && ewma_bps > 0.0 {
            meter.ewma_bps = ewma_bps;
        }
    }
}

/// 记下**第一个**真实错误分类。后续汇总错误只剩"第 N 个任务失败"，
/// 不再包含根因；所以分类必须在错误刚发生时抓。
pub fn note_error(error: &anyhow::Error) {
    let class = classify_error(error).to_string();
    let mut g = lock_collector();
    if g.active && g.first_error_class.is_none() {
        g.first_error_class = Some(class);
    }
}

/// 结束一轮并产出**已清洗**的摘要。
pub fn finish_run(
    total_ms: u64,
    ok: bool,
    error: Option<&anyhow::Error>,
    aliases: &SourceAliases,
) -> RunSummary {
    let mut collected = {
        let mut g = lock_collector();
        g.active = false;
        std::mem::take(&mut *g)
    };

    let transfer_ms = union_ms(std::mem::take(&mut collected.transfer_intervals));
    let mut merged: BTreeMap<String, AggSource> = BTreeMap::new();
    for (raw, meter) in std::mem::take(&mut collected.sources) {
        let id = aliases.resolve(&raw);
        merged.entry(id).or_default().add_meter(&meter);
    }
    let sources = merged
        .into_iter()
        .map(|(id, agg)| SourceSummary {
            id,
            pieces: agg.pieces,
            failures: agg.failures,
            ewma_bps: agg.ewma_bps(),
        })
        .collect();

    let error_class = if ok {
        None
    } else {
        Some(
            collected
                .first_error_class
                .take()
                .or_else(|| error.map(|e| classify_error(e).to_string()))
                .unwrap_or_else(|| "unknown".to_string()),
        )
    };

    RunSummary {
        version: SUMMARY_VERSION.to_string(),
        ok,
        error_class,
        bytes: collected.bytes,
        pieces: collected.pieces,
        sources,
        retries: collected.retries,
        resume: ResumeSummary {
            attempted: collected.resume_attempted,
            skipped_pieces: collected.resume_skipped_pieces,
        },
        timings_ms: TimingsMs {
            metadata: total_ms.saturating_sub(transfer_ms),
            transfer: transfer_ms,
        },
    }
    .sanitize(aliases)
}

/// 错误分类：**只输出固定集合里的短标签**，绝不把错误原文写进摘要。
pub fn classify_error(error: &anyhow::Error) -> &'static str {
    let mut text = String::new();
    for cause in error.chain() {
        text.push_str(&cause.to_string().to_ascii_lowercase());
        text.push('\n');
    }
    let has = |needle: &str| text.contains(needle);

    if has("sha1 不匹配") {
        "hash_mismatch"
    } else if has("未配置下载源") || has("[source]") {
        "source_config"
    } else if has("路径不安全") {
        "unsafe_path"
    } else if has("超时") || has("timed out") || has("timeout") {
        "timeout"
    } else if has("无可用源") || has("所有源都试过了") {
        "sources_exhausted"
    } else if has("401")
        || has("403")
        || has("404")
        || has("416")
        || has("429")
        || has("500")
        || has("502")
        || has("503")
    {
        "http_status"
    } else if has("connect")
        || has("connection")
        || has("dns")
        || has("tcp")
        || has("tls")
        || has("network")
        || has("连接")
        || has("网络")
    {
        "network"
    } else if has("http") {
        "http_status"
    } else if has("解析") || has("toml") || has("配置") || has("个任务") || has("字段") {
        "config"
    } else if has("任务失败") {
        "task_failed"
    } else {
        "unknown"
    }
}

#[derive(Debug, Default)]
struct AggSource {
    pieces: u64,
    failures: u64,
    ewma_sum: f64,
    ewma_weight: u64,
    last_ewma: f64,
}

impl AggSource {
    fn add_meter(&mut self, meter: &SourceMeter) {
        self.pieces = self.pieces.saturating_add(meter.pieces);
        self.failures = self.failures.saturating_add(meter.failures);
        if meter.ewma_bps.is_finite() && meter.ewma_bps > 0.0 {
            self.ewma_sum += meter.ewma_bps * meter.pieces as f64;
            self.ewma_weight = self.ewma_weight.saturating_add(meter.pieces);
            self.last_ewma = meter.ewma_bps;
        }
    }

    fn add_summary(&mut self, source: &SourceSummary) {
        self.pieces = self.pieces.saturating_add(source.pieces);
        self.failures = self.failures.saturating_add(source.failures);
        let bps = source.ewma_bps as f64;
        if bps > 0.0 {
            self.ewma_sum += bps * source.pieces as f64;
            self.ewma_weight = self.ewma_weight.saturating_add(source.pieces);
            self.last_ewma = bps;
        }
    }

    fn ewma_bps(&self) -> u64 {
        let value = if self.ewma_weight > 0 {
            self.ewma_sum / self.ewma_weight as f64
        } else {
            self.last_ewma
        };
        round_bps(value)
    }
}

fn merge_sources(sources: Vec<SourceSummary>) -> Vec<SourceSummary> {
    let mut merged: BTreeMap<String, AggSource> = BTreeMap::new();
    for source in sources {
        merged
            .entry(source.id.clone())
            .or_default()
            .add_summary(&source);
    }
    merged
        .into_iter()
        .map(|(id, agg)| SourceSummary {
            id,
            pieces: agg.pieces,
            failures: agg.failures,
            ewma_bps: agg.ewma_bps(),
        })
        .collect()
}

fn millis_since(now: Instant, start: Instant) -> u64 {
    now.saturating_duration_since(start)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn union_ms(mut intervals: Vec<(u64, u64)>) -> u64 {
    intervals.sort_unstable();
    let mut total = 0u64;
    let mut current: Option<(u64, u64)> = None;
    for (start, end) in intervals {
        match current {
            None => current = Some((start, end)),
            Some((cur_start, cur_end)) if start <= cur_end => {
                current = Some((cur_start, cur_end.max(end)));
            }
            Some((cur_start, cur_end)) => {
                total = total.saturating_add(cur_end.saturating_sub(cur_start));
                current = Some((start, end));
            }
        }
    }
    if let Some((start, end)) = current {
        total = total.saturating_add(end.saturating_sub(start));
    }
    total
}

fn round_bps(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= u64::MAX as f64 {
        u64::MAX
    } else {
        value.round() as u64
    }
}

/// `[source]` 的键名是固定集合；只有它们可以原样出现在摘要里。
/// 其它任何字符串（URL、路径、主机名、用户名）都必须先解析成键名或 `other`。
const SOURCE_KEYS: &[&str] = &[
    "metadata",
    "assets",
    "fabric",
    "forge_meta",
    "forge_maven",
    "neoforge",
    "other",
];

fn is_safe_id(value: &str) -> bool {
    SOURCE_KEYS.contains(&value)
}

/// 单一字符串清洗闸门：URL、路径、用户名、机器名一律变 `redacted`。
fn scrub_text(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let bytes = value.as_bytes();
    let drive_path = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let bad = value.contains("://")
        || value.contains('\\')
        || value.contains('/')
        || value.contains('@')
        || value.chars().any(char::is_control)
        || Path::new(value).is_absolute()
        || drive_path
        || contains_identity(value);
    if bad {
        "redacted".to_string()
    } else {
        value.chars().take(64).collect()
    }
}

fn contains_identity(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    ["USERNAME", "USER", "COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .any(|candidate| {
            let candidate = candidate.trim().to_ascii_lowercase();
            candidate.len() >= 4 && lower == candidate
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_summary() -> RunSummary {
        RunSummary {
            version: SUMMARY_VERSION.to_string(),
            ok: false,
            error_class: Some("hash_mismatch".to_string()),
            bytes: 1_073_741_824,
            pieces: 1024,
            sources: vec![SourceSummary {
                id: "metadata".to_string(),
                pieces: 1024,
                failures: 3,
                ewma_bps: 5_242_880,
            }],
            retries: 12,
            resume: ResumeSummary {
                attempted: true,
                skipped_pieces: 0,
            },
            timings_ms: TimingsMs {
                metadata: 812,
                transfer: 21_400,
            },
        }
    }

    #[test]
    fn summary_serde_round_trip() {
        let summary = sample_summary();
        let json = serde_json::to_string_pretty(&summary).expect("serialize");
        let back: RunSummary = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(summary, back);
        for field in [
            "version",
            "ok",
            "error_class",
            "bytes",
            "pieces",
            "sources",
            "retries",
            "resume",
            "timings_ms",
        ] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "缺字段 {field}: {json}"
            );
        }
    }

    #[test]
    fn sanitize_removes_urls_and_windows_paths() {
        let cfg = SourceSettings {
            metadata: Some("http://mirror.invalid/meta".to_string()),
            assets: Some(r"C:\Temp\alice\assets".to_string()),
            ..SourceSettings::default()
        };
        let aliases = SourceAliases::from_settings(&cfg);
        let summary = RunSummary {
            version: r"C:\Temp\alice\version".to_string(),
            ok: false,
            error_class: Some("http://leak.invalid/error".to_string()),
            bytes: 7,
            pieces: 2,
            sources: vec![
                SourceSummary {
                    id: "http://mirror.invalid/meta/version.json".to_string(),
                    pieces: 2,
                    failures: 1,
                    ewma_bps: 1024,
                },
                SourceSummary {
                    id: r"C:\Temp\alice\assets\ab\cd".to_string(),
                    pieces: 3,
                    failures: 0,
                    ewma_bps: 2048,
                },
                SourceSummary {
                    id: "https://unknown.invalid/file".to_string(),
                    pieces: 1,
                    failures: 2,
                    ewma_bps: 512,
                },
            ],
            retries: 4,
            resume: ResumeSummary::default(),
            timings_ms: TimingsMs::default(),
        };

        let json = serde_json::to_string(&summary.sanitize(&aliases)).expect("serialize");
        assert!(!json.contains("http://"), "URL 泄漏: {json}");
        assert!(!json.contains(r"C:\"), "绝对路径泄漏: {json}");
        assert!(!json.contains("alice"), "用户名泄漏: {json}");
        assert!(json.contains("\"metadata\""), "应解析成配置键名: {json}");
        assert!(json.contains("\"assets\""), "应解析成配置键名: {json}");
        assert!(json.contains("\"other\""), "未知源应落成 other: {json}");
    }

    #[test]
    fn no_summary_does_not_write_file() {
        let dir = std::env::temp_dir().join(format!(
            "mc-summary-disabled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join(".mc-run-summary.json");
        let cfg = SummaryConfig::disabled_at(path.clone());
        cfg.write(&sample_summary()).expect("disabled write is ok");
        assert!(!path.exists(), "--no-summary 不应创建文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enabled_summary_writes_json() {
        let dir = std::env::temp_dir().join(format!(
            "mc-summary-enabled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("summary.json");
        let cfg = SummaryConfig::enabled_at(path.clone());
        cfg.write(&sample_summary()).expect("write summary");
        let text = std::fs::read_to_string(&path).expect("read summary");
        let parsed: RunSummary = serde_json::from_str(&text).expect("valid json");
        assert_eq!(parsed, sample_summary());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn union_handles_overlap_and_gaps() {
        assert_eq!(union_ms(vec![(0, 10), (5, 15), (20, 30)]), 25);
        assert_eq!(union_ms(vec![]), 0);
        assert_eq!(union_ms(vec![(5, 5)]), 0);
    }
}
