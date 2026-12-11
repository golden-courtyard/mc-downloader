//! `run` —— 按脚本执行任务（串行或并行）。
//!
//! **参数合并（CLI > 配置文件 > 默认）不在这里**，它留在 `main.rs`：
//! 那一段要同时用 `Args`（clap 类型）和 `DownloadOpts::default()`，
//! 搬进来要么把 `Args` 也搬走、要么把默认值一路传进来，两种都比"留在入口层"更绕。
//!
//! **分界**：`main` 负责"参数怎么解读"，本文件负责"任务怎么调度"。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use sha2::Sha256;
use tokio::sync::Mutex;

use crate::config::Tune;
use crate::download::DownloadOpts;
use crate::settings::{SourceSettings, Sources};
use crate::summary::{self, SummaryConfig};
use crate::version::SizeHint;
use crate::{config, download, fabric, forge, neoforge, pack, url_list, vanilla, version};

const RESUME_VERSION: u32 = 1;
const RESUME_ID_HEX_LEN: usize = 16;
/// 完成标记最多攒够这么多条就落盘。
const RESUME_FLUSH_EVERY: usize = 32;
/// 完成标记最长攒这么久就落盘；后台 ticker 与完成回调都会检查。
const RESUME_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

/// 任务级续跑开关。`Off` 完全不读、不写 `.resume.json`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeMode {
    Auto,
    Off,
}

/// `run` 的完整执行参数。
///
/// 用结构体而不是继续加函数参数：`execute` 原本已有 7 个参数，且
/// clippy 的 `too_many_arguments` 会在第 8 个时报警。
pub struct RunOptions<'a> {
    pub parallel: bool,
    pub continue_on_error: bool,
    pub opts: &'a DownloadOpts,
    pub src_cfg: &'a SourceSettings,
    pub cfg_path: Option<&'a Path>,
    pub summary_cfg: &'a SummaryConfig,
    pub resume: ResumeMode,
    pub resume_path: Option<&'a Path>,
}

/// 与脚本相邻的任务续跑记录：`jobs.toml` -> `jobs.toml.resume.json`。
pub fn resume_path_for_script(script: &Path) -> PathBuf {
    let mut name = script.as_os_str().to_os_string();
    name.push(".resume.json");
    PathBuf::from(name)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ResumeFile {
    version: u32,
    #[serde(default)]
    tasks: BTreeMap<String, ResumeTask>,
}

impl Default for ResumeFile {
    fn default() -> Self {
        Self {
            version: RESUME_VERSION,
            tasks: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ResumeTask {
    outputs: Vec<ResumeOutput>,
}

/// 一个任务产出的文件。`out` 必须是相对任务 `dir` 的安全路径。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ResumeOutput {
    out: String,
    bytes: u64,
    #[serde(default)]
    sha1: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Clone)]
struct OutputSpec {
    out: String,
    sha1: Option<String>,
    sha256: Option<String>,
}

struct ResumeStore {
    path: PathBuf,
    data: ResumeFile,
    write_warned: bool,
    dirty: bool,
    completed_since_flush: usize,
    last_flush: Instant,
}

impl ResumeStore {
    fn load(path: &Path, active: &BTreeSet<String>) -> Self {
        Self::load_at(path, active, Instant::now())
    }

    fn load_at(path: &Path, active: &BTreeSet<String>, now: Instant) -> Self {
        let mut data = match load_resume_file(path) {
            Ok(data) => data,
            Err(e) => {
                eprintln!(
                    "[!] 任务续跑记录损坏或不可读，按全量执行（{}）: {e}",
                    path.display()
                );
                ResumeFile::default()
            }
        };
        // `active` 在一次 run 内固定，只需在加载时剪一次。旧实现每完成一个
        // 任务都 clone 整个集合并扫描记录，1000 任务时是 O(n²) 的无谓开销。
        data.tasks.retain(|id, _| active.contains(id));
        Self {
            path: path.to_path_buf(),
            data,
            write_warned: false,
            dirty: false,
            completed_since_flush: 0,
            last_flush: now,
        }
    }

    fn record_completed(&mut self, identity: String, outputs: Vec<ResumeOutput>) {
        self.record_completed_at(identity, outputs, Instant::now());
    }

    /// `now` 只由测试注入：生产路径使用 [`Instant::now`]，便于确定性地验证节流。
    fn record_completed_at(&mut self, identity: String, outputs: Vec<ResumeOutput>, now: Instant) {
        if outputs.is_empty() {
            return;
        }
        self.data.tasks.insert(identity, ResumeTask { outputs });
        self.dirty = true;
        self.completed_since_flush = self.completed_since_flush.saturating_add(1);
        self.flush_if_due(now);
    }

    fn flush_if_due(&mut self, now: Instant) {
        if self.dirty
            && (self.completed_since_flush >= RESUME_FLUSH_EVERY
                || now.saturating_duration_since(self.last_flush) >= RESUME_FLUSH_INTERVAL)
        {
            self.flush_at(now);
        }
    }

    /// 正常退出必须调用；不清空 `data`，只把当前内存快照原子落盘。
    fn flush(&mut self) {
        self.flush_at(Instant::now());
    }

    fn flush_at(&mut self, now: Instant) {
        if !self.dirty {
            return;
        }
        match self.persist() {
            Ok(()) => {
                self.dirty = false;
                self.completed_since_flush = 0;
                self.last_flush = now;
            }
            Err(e) if !self.write_warned => {
                self.write_warned = true;
                eprintln!("[!] 任务续跑记录写入失败（不影响下载结果，后续也不再重复提示）: {e}");
            }
            Err(_) => {}
        }
    }

    fn persist(&self) -> std::io::Result<()> {
        let mut json = serde_json::to_vec_pretty(&self.data).map_err(std::io::Error::other)?;
        json.push(b'\n');
        atomic_write(&self.path, &json)
    }
}

fn load_resume_file(path: &Path) -> Result<ResumeFile> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ResumeFile::default()),
        Err(e) => return Err(e).with_context(|| format!("读取 {} 失败", path.display())),
    };
    let data: ResumeFile =
        serde_json::from_slice(&raw).with_context(|| format!("解析 {} 失败", path.display()))?;
    if data.version != RESUME_VERSION {
        anyhow::bail!(
            "不支持的续跑记录版本 {}（只支持 {}）",
            data.version,
            RESUME_VERSION
        );
    }
    if let Some(id) = data.tasks.keys().find(|id| !valid_resume_id(id)) {
        anyhow::bail!("续跑记录里有非法任务身份: {id}");
    }
    Ok(data)
}

fn valid_resume_id(id: &str) -> bool {
    id.len() == RESUME_ID_HEX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with_hook(path, bytes, |_| Ok(()))
}

fn atomic_write_with_hook<F>(path: &Path, bytes: &[u8], before_rename: F) -> std::io::Result<()>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut temp_name = OsString::from(".");
    if let Some(name) = path.file_name() {
        temp_name.push(name);
    }
    temp_name.push(format!(".{}.{seq}.{nanos}.tmp", std::process::id()));
    let temp = path.with_file_name(temp_name);

    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        before_rename(&temp)?;
        replace_file(&temp, path)
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn replace_file(temp: &Path, path: &Path) -> std::io::Result<()> {
    match std::fs::rename(temp, path) {
        Ok(()) => Ok(()),
        // 某些 Windows 文件系统 / 旧 Rust 后端不会自动替换已有目标。
        // 删除后改名仍保证“任何可见文件都是完整 JSON”；最坏只会暂时没有记录。
        Err(first) if path.exists() => {
            std::fs::remove_file(path)?;
            std::fs::rename(temp, path).map_err(|second| {
                std::io::Error::new(
                    second.kind(),
                    format!("首次 rename 失败: {first}; 替换后 rename 失败: {second}"),
                )
            })
        }
        Err(e) => Err(e),
    }
}

fn task_identity(index: usize, task: &config::TaskSpec) -> String {
    let mut h = Sha256::new();
    hash_field(&mut h, b"mc-downloader-task-resume-v1");
    hash_field(&mut h, &(index as u64).to_le_bytes());
    hash_field(&mut h, task_dir(task).as_bytes());

    match task {
        config::TaskSpec::Mc {
            version, loader, ..
        } => {
            hash_field(&mut h, b"mc");
            hash_field(&mut h, version.as_bytes());
            hash_option(&mut h, loader.as_deref());
        }
        config::TaskSpec::Generic {
            url,
            urls_file,
            name,
            size,
            mirrors,
            ..
        } => {
            hash_field(&mut h, b"generic");
            if let Some(url) = url {
                hash_field(&mut h, b"url");
                hash_field(&mut h, url.as_bytes());
                hash_option(&mut h, name.as_deref());
                hash_option(&mut h, size.map(|s| s.to_string()).as_deref());
                hash_field(&mut h, &(mirrors.len() as u64).to_le_bytes());
                for mirror in mirrors {
                    hash_field(&mut h, mirror.as_bytes());
                }
            } else if let Some(list) = urls_file {
                hash_field(&mut h, b"urls_file");
                hash_field(&mut h, list.as_bytes());
            }
        }
        config::TaskSpec::Pack { file, .. } => {
            hash_field(&mut h, b"pack");
            hash_field(&mut h, file.as_bytes());
        }
    }

    let digest = hex::encode(h.finalize());
    digest[..RESUME_ID_HEX_LEN].to_string()
}

fn hash_field(h: &mut Sha256, value: &[u8]) {
    h.update((value.len() as u64).to_le_bytes());
    h.update(value);
}

fn hash_option(h: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            h.update([1]);
            hash_field(h, value.as_bytes());
        }
        None => h.update([0]),
    }
}

fn task_dir(task: &config::TaskSpec) -> &str {
    match task {
        config::TaskSpec::Mc { dir, .. }
        | config::TaskSpec::Generic { dir, .. }
        | config::TaskSpec::Pack { dir, .. } => dir,
    }
}

fn collect_outputs(root: &Path, specs: &[OutputSpec]) -> Result<Vec<ResumeOutput>> {
    let mut seen = BTreeSet::new();
    let mut outputs = Vec::new();
    for spec in specs {
        let full = crate::pathsafe::under_root(root, Path::new(&spec.out))
            .with_context(|| format!("续跑记录输出路径不安全: {}", spec.out))?;
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("读取输出元数据失败: {}", full.display()));
            }
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let out = normalized_relative(root, &spec.out)?;
        if !seen.insert(out.clone()) {
            continue;
        }
        outputs.push(ResumeOutput {
            out,
            bytes: meta.len(),
            sha1: spec.sha1.clone(),
            sha256: spec.sha256.clone(),
        });
    }
    Ok(outputs)
}

fn collect_tree_outputs(root: &Path) -> Result<Vec<ResumeOutput>> {
    let mut stack = vec![root.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("扫描任务输出目录失败: {}", dir.display()))?
        {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() && !is_ephemeral_output(&entry.path()) {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .map_err(|_| {
                        anyhow::anyhow!("输出路径不在任务目录内: {}", entry.path().display())
                    })?
                    .to_path_buf();
                paths.push(rel);
            }
        }
    }
    paths.sort();
    let specs: Vec<OutputSpec> = paths
        .into_iter()
        .map(|out| OutputSpec {
            out: path_to_resume_string(&out),
            sha1: None,
            sha256: None,
        })
        .collect();
    collect_outputs(root, &specs)
}

fn is_ephemeral_output(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".part")
        || name.ends_with(".part.state")
        || name.ends_with(".tmp")
        || name.ends_with(".resume.json")
        || name == ".mc-run-summary.json"
}

fn normalized_relative(root: &Path, raw: &str) -> Result<String> {
    let full = crate::pathsafe::under_root(root, Path::new(raw))?;
    let rel = full.strip_prefix(root).unwrap_or(Path::new(raw));
    Ok(path_to_resume_string(rel))
}

fn path_to_resume_string(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn resume_task_complete(root: &Path, record: &ResumeTask) -> bool {
    if record.outputs.is_empty() {
        return false;
    }
    for output in &record.outputs {
        let Ok(path) = crate::pathsafe::under_root(root, Path::new(&output.out)) else {
            return false;
        };
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            return false;
        };
        if !meta.file_type().is_file() || meta.len() != output.bytes {
            return false;
        }

        let sha1 = output.sha1.as_deref();
        let sha256 = output.sha256.as_deref();
        if sha1.is_some_and(|h| !valid_hex(h, 40)) || sha256.is_some_and(|h| !valid_hex(h, 64)) {
            return false;
        }
        if sha1.is_none() && sha256.is_none() {
            continue;
        }

        let digest_path = path.clone();
        let Ok(Ok((actual_sha1, actual_sha256))) =
            tokio::task::spawn_blocking(move || digest_file(&digest_path)).await
        else {
            return false;
        };
        if sha1.is_some_and(|expected| !expected.eq_ignore_ascii_case(&actual_sha1))
            || sha256.is_some_and(|expected| !expected.eq_ignore_ascii_case(&actual_sha256))
        {
            return false;
        }
    }
    true
}

async fn remove_recorded_outputs(root: &Path, record: &ResumeTask) {
    for output in &record.outputs {
        let Ok(path) = crate::pathsafe::under_root(root, Path::new(&output.out)) else {
            continue;
        };
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if let Err(e) = tokio::fs::remove_file(&path).await {
            eprintln!(
                "[!] 续跑记录对应的旧输出无法删除，可能阻止重新下载（{}）: {e}",
                path.display()
            );
        }
    }
}

fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn digest_file(path: &Path) -> std::io::Result<(String, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut sha1 = sha1::Sha1::new();
    let mut sha256 = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha1.update(&buf[..n]);
        sha256.update(&buf[..n]);
    }
    Ok((hex::encode(sha1.finalize()), hex::encode(sha256.finalize())))
}

fn collect_outputs_or_warn(root: &Path, specs: &[OutputSpec]) -> Vec<ResumeOutput> {
    collect_outputs(root, specs).unwrap_or_else(|e| {
        eprintln!("[!] 任务已完成，但续跑输出记录失败（下次将重新执行该任务）: {e:#}");
        Vec::new()
    })
}

fn collect_tree_outputs_or_warn(root: &Path) -> Vec<ResumeOutput> {
    collect_tree_outputs(root).unwrap_or_else(|e| {
        eprintln!("[!] 任务已完成，但续跑输出记录失败（下次将重新执行该任务）: {e:#}");
        Vec::new()
    })
}

/// 执行脚本里的全部任务。
///
/// `continue_on_error` 是**脚本级**开关（`continue_on_error = true`）：某个任务失败时是否继续。
/// 为 true 时末尾汇总失败任务并以非零退出 —— 绝不"跳过失败还报成功"。
/// 参数语义由 CLI 决定；这是给前端复用编排的入口。
pub async fn execute(
    tasks: &[config::TaskSpec],
    parallel: bool,
    continue_on_error: bool,
    opts: &DownloadOpts,
    src_cfg: &SourceSettings,
    cfg_path: Option<&std::path::Path>,
    summary_cfg: &SummaryConfig,
) -> Result<()> {
    execute_with_options(
        tasks,
        RunOptions {
            parallel,
            continue_on_error,
            opts,
            src_cfg,
            cfg_path,
            summary_cfg,
            resume: ResumeMode::Off,
            resume_path: None,
        },
    )
    .await
}

/// 带任务级续跑参数的执行入口。CLI 走这里；旧 [`execute`] 保持原签名与
/// “不读不写续跑记录”的语义，方便现有前端平滑迁移。
pub async fn execute_with_options(
    tasks: &[config::TaskSpec],
    options: RunOptions<'_>,
) -> Result<()> {
    if options.summary_cfg.enabled {
        summary::begin_run();
    }
    let started = std::time::Instant::now();
    let resume_store = if options.resume == ResumeMode::Auto {
        options.resume_path.map(|path| {
            let active = tasks
                .iter()
                .enumerate()
                .map(|(index, task)| task_identity(index, task))
                .collect();
            Arc::new(Mutex::new(ResumeStore::load(path, &active)))
        })
    } else {
        None
    };
    // 250 ms 窗口不能只靠“下一条完成”触发；任务恰好卡住时也要把已积累的
    // 完整标记落盘。ticker 只读内存快照，真正写盘仍是原子临时文件 + rename。
    let resume_flusher = resume_store.as_ref().map(|store| {
        let store = Arc::clone(store);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(RESUME_FLUSH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // interval 的第一次 tick 立即返回，不是 250 ms 到期。
            loop {
                ticker.tick().await;
                store.lock().await.flush_if_due(Instant::now());
            }
        })
    });

    // 一次 run 的所有任务共用同一连接池。`client()` 只读取批次级的 proxy 与
    // timeout_secs；重试、限速、并发、分片等逐任务参数不参与客户端构造。
    // 逐任务 timeout 仍用于停滞检测，但 TLS/建连/读超时统一按批次级设置。
    let result = match download::client(options.opts) {
        Ok(client) => execute_inner(tasks, &options, resume_store.clone(), &client).await,
        Err(e) => Err(e),
    };

    // 成功和失败返回前都必须 flush；先停 ticker，避免它与最后一次写盘抢锁。
    if let Some(flusher) = resume_flusher {
        flusher.abort();
        let _ = flusher.await;
    }
    if let Some(store) = &resume_store {
        store.lock().await.flush();
    }

    let total_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    // 失败也要写：ok=false + error_class 才是"事后能回答哪类错误多"的前提。
    // 写失败只警告，绝不覆盖原始结果 —— 摘要不是下载正确性的一部分。
    if options.summary_cfg.enabled {
        let aliases = summary::SourceAliases::from_settings(options.src_cfg);
        let run_summary =
            summary::finish_run(total_ms, result.is_ok(), result.as_ref().err(), &aliases);
        if let Err(e) = options.summary_cfg.write(&run_summary) {
            eprintln!("[!] 运行摘要写入失败（不影响下载结果）: {e}");
        }
    }
    result
}

async fn execute_inner(
    tasks: &[config::TaskSpec],
    options: &RunOptions<'_>,
    resume_store: Option<Arc<Mutex<ResumeStore>>>,
    client: &reqwest::Client,
) -> Result<()> {
    let total = tasks.len();
    // (第几个任务, 错误)；只在 continue_on_error 时收集
    let mut failed: Vec<(usize, String)> = Vec::new();

    let records = match &resume_store {
        Some(store) => Some(store.lock().await.data.tasks.clone()),
        None => None,
    };
    let mut skipped = 0usize;
    let mut pending: Vec<(usize, &config::TaskSpec, String)> = Vec::with_capacity(total);
    for (index, task) in tasks.iter().enumerate() {
        let identity = task_identity(index, task);
        let root = Path::new(task_dir(task));
        let complete = if let Some(record) = records.as_ref().and_then(|r| r.get(&identity)) {
            let complete = resume_task_complete(root, record).await;
            if !complete {
                // 下载引擎自身会在“文件已存在且没有 sha1”时当作缓存命中。
                // 任务级记录已经证明这个输出坏了，必须先删掉旧产物，否则
                // 重跑会在下载层被错误地当成成功。
                remove_recorded_outputs(root, record).await;
            }
            complete
        } else {
            false
        };
        if complete {
            skipped = skipped.saturating_add(1);
        } else {
            pending.push((index, task, identity));
        }
    }
    if skipped > 0 {
        println!("[+] 跳过 {skipped} 个已完成任务（任务级续跑）");
    }

    if options.parallel && !pending.is_empty() {
        // 并行时把总并发均分，避免 N × concurrency 条连接炸掉
        let per = options.opts.split_for(pending.len());
        println!(
            "[*] 并行模式：{total} 个任务，每任务并发 {}（总并发 {}）",
            per.concurrency, options.opts.concurrency
        );
        let futs: Vec<_> = pending
            .into_iter()
            .map(|(index, task, identity)| {
                let per = per.clone();
                let resume_store = resume_store.clone();
                async move {
                    let result = run_one_task(
                        task,
                        &per,
                        client,
                        options.src_cfg,
                        options.cfg_path,
                        resume_store.is_some(),
                    )
                    .await;
                    if let (Ok(outputs), Some(store)) = (&result, resume_store) {
                        store
                            .lock()
                            .await
                            .record_completed(identity, outputs.clone());
                    }
                    (index + 1, result)
                }
            })
            .collect();
        for (idx, r) in futures::future::join_all(futs).await {
            if let Err(e) = r {
                summary::note_error(&e);
                if !options.continue_on_error {
                    return Err(e);
                }
                eprintln!("[!] 第 {idx} 个任务失败（continue_on_error 已跳过）: {e:#}");
                failed.push((idx, format!("{e:#}")));
            }
        }
    } else {
        for (index, task, identity) in pending {
            let result = run_one_task(
                task,
                options.opts,
                client,
                options.src_cfg,
                options.cfg_path,
                resume_store.is_some(),
            )
            .await;
            if let (Ok(outputs), Some(store)) = (&result, &resume_store) {
                store
                    .lock()
                    .await
                    .record_completed(identity, outputs.clone());
            }
            if let Err(e) = result {
                summary::note_error(&e);
                if !options.continue_on_error {
                    return Err(e);
                }
                eprintln!(
                    "[!] 第 {} 个任务失败（continue_on_error 已跳过）: {e:#}",
                    index + 1
                );
                failed.push((index + 1, format!("{e:#}")));
            }
        }
    }
    if !failed.is_empty() {
        anyhow::bail!(
            "{}/{} 个任务失败（第 {} 个起；首个错误见上面）",
            failed.len(),
            total,
            failed[0].0
        );
    }
    println!("\n[+] 脚本执行完成：{total} 个任务");
    Ok(())
}

/// 执行单个任务（抽出来是为了能 join_all 并行）
async fn run_one_task(
    task: &config::TaskSpec,
    opts: &DownloadOpts,
    client: &reqwest::Client,
    src_cfg: &SourceSettings,
    cfg_path: Option<&std::path::Path>,
    collect_resume_outputs: bool,
) -> Result<Vec<ResumeOutput>> {
    // **按需解析**：generic 任务（url / urls_file）不需要任何源，
    // 没有配置的机器上它们必须照常能跑（issue #15 的验收之一）
    let need_src = || Sources::resolve(src_cfg, cfg_path);
    // 逐任务覆盖：只影响这一个任务（优先级 CLI > 逐任务 > 脚本全局 > 用户配置 > 默认）
    let tuned = apply_tune(opts, &task.tune())?;
    let opts = &tuned;
    let outputs = match task {
        config::TaskSpec::Mc {
            version,
            dir,
            loader,
            ..
        } => {
            println!("[mc] {version} -> {dir}");
            let src = need_src()?;
            let root = Path::new(dir);
            vanilla::install(version, root, opts, &src).await?;
            let mut loader_id = None;

            // 加载器：复用 fabric.rs，不在这里重写安装逻辑
            if let Some(spec) = loader.as_deref() {
                let (kind, want_ver) = match spec.split_once(':') {
                    Some((k, v)) => (k.trim(), Some(v.trim().to_string())),
                    None => (spec.trim(), None),
                };
                let id = match kind {
                    "fabric" => {
                        let lv = match want_ver {
                            Some(v) if !v.is_empty() => v,
                            _ => fabric::latest_stable_loader(version, opts, &src.fabric).await?,
                        };
                        fabric::install(version, &lv, root, opts, &src.fabric).await?
                    }
                    // Forge：下载归我们（install_profile 的 libraries），构建归官方 installer（--offline）
                    "forge" => {
                        let fv = match want_ver {
                            Some(v) if !v.is_empty() => v,
                            _ => forge::latest_forge(version, opts, &src.forge_meta).await?,
                        };
                        forge::install(version, &fv, root, opts, &src).await?
                    }
                    // NeoForge：同一个思路（下载归我们、构建归官方 installer），
                    // 但 installer URL 与版本映射都不同（见 neoforge.rs 文件头）
                    "neoforge" => {
                        let nv = match want_ver {
                            Some(v) if !v.is_empty() => v,
                            _ => neoforge::latest(version, opts, &src.neoforge).await?,
                        };
                        neoforge::install(version, &nv, root, opts, &src).await?
                    }
                    other => anyhow::bail!(
                        "未知的 loader: \"{other}\"（支持：fabric / forge / neoforge）"
                    ),
                };
                loader_id = Some(id.clone());
                println!("[+] 加载器装好 -> versions/{id}/");
                println!("[i] 用启动器选 {id} 即可（本工具只保证目录结构，未验证能否启动）");
            }

            let mut specs = vec![
                OutputSpec {
                    out: format!("versions/{version}/{version}.json"),
                    sha1: None,
                    sha256: None,
                },
                OutputSpec {
                    out: format!("versions/{version}/{version}.jar"),
                    sha1: None,
                    sha256: None,
                },
            ];
            if let Some(id) = loader_id {
                specs.push(OutputSpec {
                    out: format!("versions/{id}/{id}.json"),
                    sha1: None,
                    sha256: None,
                });
            }
            if collect_resume_outputs {
                collect_outputs_or_warn(root, &specs)
            } else {
                Vec::new()
            }
        }
        config::TaskSpec::Generic {
            url,
            urls_file,
            dir,
            name,
            size,
            mirrors,
            ..
        } => {
            let root = Path::new(dir);
            // 配置层已校验过「url / urls_file 二选一」，这里按存在哪个走
            if let Some(list_path) = urls_file {
                let content = tokio::fs::read_to_string(list_path)
                    .await
                    .with_context(|| format!("读列表文件失败: {list_path}"))?;
                let parsed = url_list::parse(&content)
                    .with_context(|| format!("解析列表文件失败: {list_path}"))?;
                if parsed.skipped > 0 {
                    println!(
                        "[!] 跳过 {} 行：非 URL 内容（aria2 的 dir=/out= 之类）/ 推不出文件名 / 重名。逐行原因见上面的警告",
                        parsed.skipped
                    );
                }
                println!(
                    "[generic:list] {} 个 URL <- {list_path}",
                    parsed.entries.len()
                );
                // 一个进程内并发：连接池 / DNS / TLS 只建一次（这是 urls_file 相对
                // shell 循环的根本优势）
                let jobs: Vec<version::Job> = parsed
                    .entries
                    .into_iter()
                    .map(|e| version::Job {
                        url: e.url,
                        path: e.file_name,
                        sha1: None,
                        sha256: None,
                        size: SizeHint::Unknown, // 未知 ⇒ 走单流；不为此多发 N 次 HEAD
                        mirrors: Vec::new(),
                    })
                    .collect();
                // 批量独立文件：一个挂了不该拖累其余
                download::run_with_client(&jobs, root, &download::batch_opts(opts), client).await?;
                if collect_resume_outputs {
                    let specs: Vec<OutputSpec> = jobs
                        .iter()
                        .map(|job| OutputSpec {
                            out: job.path.clone(),
                            sha1: job.sha1.clone(),
                            sha256: job.sha256.clone(),
                        })
                        .collect();
                    collect_outputs_or_warn(root, &specs)
                } else {
                    Vec::new()
                }
            } else {
                let url = url.as_ref().expect("校验已保证 url 或 urls_file 有一个");
                println!("[generic] {url}");
                // 同 fetch：长度只决定分片与否；没有就走单流（chunked 也没问题）
                let size = match size {
                    Some(s) => Some(*s),
                    None => {
                        let resp = client.head(url).send().await?;
                        let size = download::header_content_length(&resp);
                        // 显式走完 HEAD 的空 body，确保连接立刻归还连接池。
                        resp.bytes().await?;
                        size
                    }
                };
                // 与 `fetch` 共用同一份推导（审查 A2）：不剥 query / 不 percent-decode 的旧实现在这里
                let (job, fell_back) = url_list::job_from_url(
                    url,
                    name.as_deref(),
                    size.map_or(version::SizeHint::Unknown, version::SizeHint::Hint),
                    mirrors.clone(),
                );
                if fell_back {
                    eprintln!(
                        "[!] 这个 URL 推不出文件名，落地名回落为 out.bin —— 要指定名字请给任务加 name"
                    );
                }
                let spec = OutputSpec {
                    out: job.path.clone(),
                    sha1: job.sha1.clone(),
                    sha256: job.sha256.clone(),
                };
                download::run_with_client(std::slice::from_ref(&job), root, opts, client).await?;
                if collect_resume_outputs {
                    collect_outputs_or_warn(root, &[spec])
                } else {
                    Vec::new()
                }
            }
        }
        config::TaskSpec::Pack { file, dir, .. } => {
            let src = need_src()?;
            println!("[pack] {file} -> {dir}");
            let root = Path::new(dir);
            pack::install(Path::new(file), root, opts, &src).await?;
            if collect_resume_outputs {
                collect_tree_outputs_or_warn(root)
            } else {
                Vec::new()
            }
        }
    };
    Ok(outputs)
}

/// 把逐任务覆盖叠到全局参数上。`max_speed` 在启动期解析，非法写法直接报错（不静默当"不限速"）。
fn apply_tune(base: &DownloadOpts, t: &Tune<'_>) -> Result<DownloadOpts> {
    let mut o = base.clone();
    if let Some(r) = t.retries {
        o.retries = r;
    }
    if let Some(s) = t.timeout_secs {
        o.timeout_secs = s;
    }
    if let Some(s) = t.max_speed {
        o.max_speed = Some(crate::progress::parse_speed(s).ok_or_else(|| {
            anyhow::anyhow!("任务里的 max_speed 解析失败：`{s}`（例：5M / 500K / 1048576）")
        })?);
    }
    Ok(o)
}

#[cfg(test)]
mod summary_tests {
    use super::*;
    use crate::config::TaskSpec;
    use crate::summary::RunSummary;

    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mc-run-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn failing_task(dir: &std::path::Path) -> TaskSpec {
        TaskSpec::Mc {
            version: "1.0".to_string(),
            dir: dir.join("mc").display().to_string(),
            loader: None,
            retries: Some(0),
            timeout_secs: Some(1),
            max_speed: None,
        }
    }

    #[tokio::test]
    async fn no_summary_does_not_write_file() {
        let _guard = TEST_LOCK.lock().await;
        let dir = temp_dir("no-summary");
        let path = dir.join(".mc-run-summary.json");
        let cfg = SummaryConfig::disabled_at(path.clone());
        let opts = DownloadOpts {
            retries: 0,
            timeout_secs: 1,
            ..DownloadOpts::default()
        };
        let src = SourceSettings::default();
        let result = execute(&[failing_task(&dir)], false, false, &opts, &src, None, &cfg).await;
        assert!(result.is_err(), "无源任务必须失败");
        assert!(!path.exists(), "--no-summary 不应创建文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failure_run_writes_sanitized_summary() {
        let _guard = TEST_LOCK.lock().await;
        let dir = temp_dir("failure-summary");
        let path = dir.join(".mc-run-summary.json");
        let cfg = SummaryConfig::enabled_at(path.clone());
        let opts = DownloadOpts {
            retries: 0,
            timeout_secs: 1,
            ..DownloadOpts::default()
        };
        let src = SourceSettings {
            metadata: Some("http://mirror.invalid/meta".to_string()),
            assets: Some(r"C:\Temp\alice\assets".to_string()),
            ..SourceSettings::default()
        };
        let result = execute(&[failing_task(&dir)], false, false, &opts, &src, None, &cfg).await;
        assert!(result.is_err(), "无完整源配置必须失败");
        let text = std::fs::read_to_string(&path).expect("失败运行也必须写摘要");
        let parsed: RunSummary = serde_json::from_str(&text).expect("摘要是合法 JSON");
        assert!(!parsed.ok, "失败运行 ok 必须是 false");
        assert!(
            parsed.error_class.as_deref().is_some_and(|c| !c.is_empty()),
            "失败运行 error_class 不能为空: {text}"
        );
        assert!(!text.contains("http://"), "URL 泄漏: {text}");
        assert!(!text.contains(r"C:\"), "绝对路径泄漏: {text}");
        assert!(!text.contains("alice"), "用户名泄漏: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use crate::config::TaskSpec;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mc-resume-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn generic_task(dir: &Path, url: &str) -> TaskSpec {
        TaskSpec::Generic {
            url: Some(url.to_string()),
            urls_file: None,
            dir: dir.display().to_string(),
            name: Some("a.bin".to_string()),
            size: Some(3),
            mirrors: Vec::new(),
            retries: None,
            timeout_secs: None,
            max_speed: None,
        }
    }

    fn generic_task_named(dir: &Path, url: &str, name: &str) -> TaskSpec {
        let mut task = generic_task(dir, url);
        if let TaskSpec::Generic {
            name: task_name, ..
        } = &mut task
        {
            *task_name = Some(name.to_string());
        }
        task
    }

    fn resume_identity(i: usize) -> String {
        format!("{i:016x}")
    }

    fn one_byte_output(i: usize) -> Vec<ResumeOutput> {
        vec![ResumeOutput {
            out: format!("f{i}.bin"),
            bytes: 1,
            sha1: None,
            sha256: None,
        }]
    }

    fn active_identities(n: usize) -> BTreeSet<String> {
        (0..n).map(resume_identity).collect()
    }

    /// 极简 keep-alive HTTP 服务器：返回 URL、接受连接数、已服务请求数。
    fn serve_keep_alive(
        expected_requests: usize,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 keep-alive 测试服务器");
        listener.set_nonblocking(true).expect("设置非阻塞 accept");
        let addr = listener.local_addr().expect("读取 keep-alive 服务器地址");
        let accepted = Arc::new(AtomicUsize::new(0));
        let served = Arc::new(AtomicUsize::new(0));
        let accepted_for_thread = Arc::clone(&accepted);
        let served_for_thread = Arc::clone(&served);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while served_for_thread.load(AtomicOrdering::SeqCst) < expected_requests
                && Instant::now() < deadline
            {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
                        let served = Arc::clone(&served_for_thread);
                        std::thread::spawn(move || serve_keep_alive_conn(stream, &served));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), accepted, served)
    }

    fn serve_keep_alive_conn(
        mut stream: std::net::TcpStream,
        served: &Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering as AtomicOrdering;

        // 非阻塞 listener 在 Windows 上可能把该标志传给 accepted socket；
        // handler 必须用阻塞 read，否则首包还没到就会 WouldBlock 并关连接。
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut request = [0u8; 4096];
        while served.load(AtomicOrdering::SeqCst) < 2 {
            match stream.read(&mut request) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    served.fetch_add(1, AtomicOrdering::SeqCst);
                    if stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: keep-alive\r\n\r\nabc",
                        )
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }

    /// 只处理一次 GET 的最小 HTTP 服务器；用于验证真实退出路径的 flush。
    async fn serve_body_once(body: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定测试服务器");
        let addr = listener.local_addr().expect("读取测试服务器地址");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("接受一次连接");
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request).await.expect("读取请求头");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.expect("写响应头");
            stream.write_all(body).await.expect("写响应体");
        });
        format!("http://{addr}/a.bin")
    }

    fn fast_opts() -> DownloadOpts {
        DownloadOpts {
            retries: 0,
            timeout_secs: 1,
            ..DownloadOpts::default()
        }
    }

    fn write_record(path: &Path, identity: String, output: ResumeOutput) {
        let mut record = ResumeFile::default();
        record.tasks.insert(
            identity,
            ResumeTask {
                outputs: vec![output],
            },
        );
        atomic_write(path, &serde_json::to_vec_pretty(&record).unwrap()).expect("write record");
    }

    async fn run_with_resume(
        task: &TaskSpec,
        resume_path: &Path,
        resume: ResumeMode,
    ) -> Result<()> {
        let opts = fast_opts();
        let src = SourceSettings::default();
        let summary = SummaryConfig::disabled_at(resume_path.with_extension("summary.json"));
        execute_with_options(
            std::slice::from_ref(task),
            RunOptions {
                parallel: false,
                continue_on_error: false,
                opts: &opts,
                src_cfg: &src,
                cfg_path: None,
                summary_cfg: &summary,
                resume,
                resume_path: Some(resume_path),
            },
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_batch_reuses_one_http_client_connection() {
        let dir = temp_dir("shared-client");
        let (base, accepted, served) = serve_keep_alive(2);
        let tasks = vec![
            generic_task_named(&dir, &format!("{base}/a.bin"), "a.bin"),
            generic_task_named(&dir, &format!("{base}/b.bin"), "b.bin"),
        ];
        let opts = fast_opts();
        let src = SourceSettings::default();
        let summary = SummaryConfig::disabled_at(dir.join("summary.json"));
        let result = execute_with_options(
            &tasks,
            RunOptions {
                parallel: false,
                continue_on_error: false,
                opts: &opts,
                src_cfg: &src,
                cfg_path: None,
                summary_cfg: &summary,
                resume: ResumeMode::Off,
                resume_path: None,
            },
        )
        .await;
        assert!(result.is_ok(), "两个任务都应下载成功: {result:?}");
        for _ in 0..100 {
            if served.load(std::sync::atomic::Ordering::SeqCst) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 2);
        // 给可能发生的第二次 accept 一点时间；若每个 task 各建客户端，这里会是 2。
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "同一批次的两个任务应复用同一个 keep-alive 连接"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_load_prunes_inactive_records_once() {
        let dir = temp_dir("prune-at-load");
        let path = dir.join("jobs.toml.resume.json");
        let mut data = ResumeFile::default();
        for i in 0..2 {
            data.tasks.insert(
                resume_identity(i),
                ResumeTask {
                    outputs: one_byte_output(i),
                },
            );
        }
        atomic_write(&path, &serde_json::to_vec_pretty(&data).unwrap()).unwrap();
        let active = BTreeSet::from([resume_identity(1)]);
        let store = ResumeStore::load_at(&path, &active, Instant::now());
        assert_eq!(store.data.tasks.len(), 1);
        assert!(store.data.tasks.contains_key(&resume_identity(1)));
        assert!(!store.data.tasks.contains_key(&resume_identity(0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_batch_flushes_on_32nd_completion() {
        let dir = temp_dir("batch-count");
        let path = dir.join("jobs.toml.resume.json");
        let now = Instant::now();
        let mut store = ResumeStore::load_at(&path, &active_identities(40), now);

        for i in 0..31 {
            store.record_completed_at(
                resume_identity(i),
                one_byte_output(i),
                now + Duration::from_millis(i as u64),
            );
        }
        assert!(!path.exists(), "31 条完成标记不应提前落盘");
        assert_eq!(store.completed_since_flush, 31);

        store.record_completed_at(
            resume_identity(31),
            one_byte_output(31),
            now + Duration::from_millis(31),
        );
        let loaded = load_resume_file(&path).expect("第 32 条完成时必须落盘");
        assert_eq!(loaded.tasks.len(), 32);
        assert_eq!(store.completed_since_flush, 0);
        assert!(!store.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_batch_flushes_after_250ms_ticker_window() {
        let dir = temp_dir("batch-time");
        let path = dir.join("jobs.toml.resume.json");
        let now = Instant::now();
        let mut store = ResumeStore::load_at(&path, &active_identities(40), now);

        for i in 0..24 {
            store.record_completed_at(
                resume_identity(i),
                one_byte_output(i),
                now + Duration::from_millis(10 * i as u64),
            );
        }
        assert!(!path.exists(), "未满 32 条且未到 250 ms 时不应落盘");

        store.flush_if_due(now + RESUME_FLUSH_INTERVAL);
        let loaded = load_resume_file(&path).expect("250 ms ticker 到期必须落盘");
        assert_eq!(loaded.tasks.len(), 24);
        assert_eq!(store.completed_since_flush, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exit_flushes_pending_resume_marker() {
        let dir = temp_dir("exit-flush");
        let url = serve_body_once(b"abc").await;
        let task = generic_task(&dir, &url);
        let resume_path = dir.join("jobs.toml.resume.json");

        let result = run_with_resume(&task, &resume_path, ResumeMode::Auto).await;
        assert!(result.is_ok(), "单任务下载应成功: {result:?}");
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"abc");

        let loaded =
            load_resume_file(&resume_path).expect("只有一个完成项时也必须由退出 flush 写入记录");
        assert_eq!(loaded.tasks.len(), 1);
        assert!(loaded.tasks.contains_key(&task_identity(0, &task)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failure_return_flushes_completed_markers() {
        let dir = temp_dir("failure-flush");
        let url = serve_body_once(b"abc").await;
        let tasks = [
            generic_task_named(&dir, &url, "a.bin"),
            generic_task_named(&dir, "http://127.0.0.1:9/b.bin", "b.bin"),
        ];
        let resume_path = dir.join("jobs.toml.resume.json");
        let opts = fast_opts();
        let src = SourceSettings::default();
        let summary = SummaryConfig::disabled_at(dir.join("summary.json"));
        let result = execute_with_options(
            &tasks,
            RunOptions {
                parallel: false,
                continue_on_error: false,
                opts: &opts,
                src_cfg: &src,
                cfg_path: None,
                summary_cfg: &summary,
                resume: ResumeMode::Auto,
                resume_path: Some(&resume_path),
            },
        )
        .await;
        assert!(result.is_err(), "第二个任务必须失败");
        let loaded = load_resume_file(&resume_path).expect("失败返回前也必须 flush 已成功的第一项");
        assert_eq!(loaded.tasks.len(), 1);
        assert!(loaded.tasks.contains_key(&task_identity(0, &tasks[0])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn crash_loses_only_unflushed_markers_never_false_completions() {
        let dir = temp_dir("crash-window");
        for i in 0..3 {
            std::fs::write(dir.join(format!("f{i}.bin")), b"x").unwrap();
        }
        let path = dir.join("jobs.toml.resume.json");
        let active = active_identities(3);
        let now = Instant::now();
        let mut store = ResumeStore::load_at(&path, &active, now);

        store.record_completed_at(resume_identity(0), one_byte_output(0), now);
        store.flush_at(now + Duration::from_millis(1));
        store.record_completed_at(
            resume_identity(1),
            one_byte_output(1),
            now + Duration::from_millis(2),
        );
        store.flush_at(now + Duration::from_millis(3));
        store.record_completed_at(
            resume_identity(2),
            one_byte_output(2),
            now + Duration::from_millis(4),
        );
        assert!(store.dirty);
        drop(store); // 模拟进程在退出 flush 前被杀。

        let loaded = ResumeStore::load_at(&path, &active, now + Duration::from_millis(5));
        assert_eq!(loaded.data.tasks.len(), 2);
        assert!(
            resume_task_complete(&dir, loaded.data.tasks.get(&resume_identity(0)).unwrap()).await
        );
        assert!(
            resume_task_complete(&dir, loaded.data.tasks.get(&resume_identity(1)).unwrap()).await
        );
        assert!(
            !loaded.data.tasks.contains_key(&resume_identity(2)),
            "未落盘的完成任务没有标记，重跑必须重新执行，不能误跳"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn corrupt_record_is_empty_run_and_rewritten() {
        let dir = temp_dir("corrupt-full-run");
        let url = serve_body_once(b"abc").await;
        let task = generic_task(&dir, &url);
        let resume_path = dir.join("jobs.toml.resume.json");
        std::fs::write(&resume_path, b"{not-json").unwrap();

        let result = run_with_resume(&task, &resume_path, ResumeMode::Auto).await;
        assert!(result.is_ok(), "损坏记录不能让整批下载失败: {result:?}");
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"abc");
        let loaded = load_resume_file(&resume_path).expect("全量跑完后应重写合法记录");
        assert_eq!(loaded.tasks.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_path_is_appended_to_script_name() {
        assert_eq!(
            resume_path_for_script(Path::new("jobs.toml")),
            PathBuf::from("jobs.toml.resume.json")
        );
        assert_eq!(
            resume_path_for_script(Path::new("cfg/jobs.toml")),
            PathBuf::from("cfg/jobs.toml.resume.json")
        );
    }

    #[test]
    fn task_identity_tracks_order_and_content() {
        let dir = temp_dir("identity");
        let a = generic_task(&dir, "https://example.invalid/a.bin");
        let b = generic_task(&dir, "https://example.invalid/b.bin");
        assert_eq!(task_identity(0, &a), task_identity(0, &a.clone()));
        assert_ne!(task_identity(0, &a), task_identity(1, &a));
        assert_ne!(task_identity(0, &a), task_identity(0, &b));
        let other_dir = temp_dir("identity-other");
        assert_ne!(
            task_identity(0, &a),
            task_identity(
                0,
                &generic_task(&other_dir, "https://example.invalid/a.bin")
            )
        );
        let _ = std::fs::remove_dir_all(&other_dir);
        assert_eq!(task_identity(0, &a).len(), RESUME_ID_HEX_LEN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn matching_record_skips_without_network() {
        let dir = temp_dir("skip");
        let task = generic_task(&dir, "http://127.0.0.1:9/a.bin");
        std::fs::write(dir.join("a.bin"), b"abc").unwrap();
        let resume_path = dir.join("jobs.toml.resume.json");
        write_record(
            &resume_path,
            task_identity(0, &task),
            ResumeOutput {
                out: "a.bin".to_string(),
                bytes: 3,
                sha1: None,
                sha256: None,
            },
        );

        let result = run_with_resume(&task, &resume_path, ResumeMode::Auto).await;
        assert!(
            result.is_ok(),
            "命中续跑记录时不该访问不可达 URL: {result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resized_output_is_removed_before_rewrite() {
        let dir = temp_dir("resized");
        let task = generic_task(&dir, "http://127.0.0.1:9/a.bin");
        std::fs::write(dir.join("a.bin"), b"wrong-size").unwrap();
        let resume_path = dir.join("jobs.toml.resume.json");
        write_record(
            &resume_path,
            task_identity(0, &task),
            ResumeOutput {
                out: "a.bin".to_string(),
                bytes: 3,
                sha1: None,
                sha256: None,
            },
        );

        let result = run_with_resume(&task, &resume_path, ResumeMode::Auto).await;
        assert!(result.is_err(), "坏输出必须触发执行，而不是继续跳过");
        assert!(!dir.join("a.bin").exists(), "坏输出应被删掉后重新下载");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn checksum_mismatch_does_not_skip() {
        let dir = temp_dir("checksum");
        std::fs::write(dir.join("a.bin"), b"abc").unwrap();
        let record = ResumeTask {
            outputs: vec![ResumeOutput {
                out: "a.bin".to_string(),
                bytes: 3,
                sha1: None,
                sha256: Some("00".repeat(32)),
            }],
        };
        assert!(!resume_task_complete(&dir, &record).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn matching_checksum_allows_skip() {
        let dir = temp_dir("checksum-match");
        std::fs::write(dir.join("a.bin"), b"abc").unwrap();
        let record = ResumeTask {
            outputs: vec![ResumeOutput {
                out: "a.bin".to_string(),
                bytes: 3,
                sha1: None,
                sha256: Some(
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string(),
                ),
            }],
        };
        assert!(resume_task_complete(&dir, &record).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_empty_record_is_rejected() {
        let dir = temp_dir("corrupt");
        let path = dir.join("jobs.toml.resume.json");
        for raw in [b"".as_slice(), b"{".as_slice()] {
            std::fs::write(&path, raw).unwrap();
            assert!(load_resume_file(&path).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_keeps_previous_record_before_rename() {
        let dir = temp_dir("atomic");
        let path = dir.join("jobs.toml.resume.json");
        std::fs::write(&path, b"old-complete-json").unwrap();
        let result = atomic_write_with_hook(&path, b"new-complete-json", |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "simulated kill before rename",
            ))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old-complete-json");
        assert!(
            std::fs::read_dir(&dir).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")),
            "中断后不能留下临时文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_off_does_not_touch_record() {
        let dir = temp_dir("off");
        let task = generic_task(&dir, "http://127.0.0.1:9/a.bin");
        let resume_path = dir.join("jobs.toml.resume.json");
        std::fs::write(&resume_path, b"broken-and-must-stay").unwrap();
        let result = run_with_resume(&task, &resume_path, ResumeMode::Off).await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(&resume_path).unwrap(),
            b"broken-and-must-stay"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serialized_record_has_no_url_or_absolute_path() {
        let dir = temp_dir("privacy");
        let task = generic_task(&dir, "https://example.invalid/private/file.bin");
        let mut record = ResumeFile::default();
        record.tasks.insert(
            task_identity(0, &task),
            ResumeTask {
                outputs: vec![ResumeOutput {
                    out: "file.bin".to_string(),
                    bytes: 3,
                    sha1: None,
                    sha256: None,
                }],
            },
        );
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("https://"));
        assert!(!json.contains("example.invalid"));
        assert!(!json.contains(&dir.display().to_string()));
        assert!(json.contains("\"out\":\"file.bin\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
