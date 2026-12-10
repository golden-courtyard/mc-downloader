use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use crate::piece::{PieceState, PieceTable};
use crate::progress::Progress;
use crate::scheduler::{PieceJob, PieceScheduler};
use crate::source::SourcePool;
use crate::version::Job;

use super::piece::{FetchedPiece, fetch_piece, write_piece_at};
use super::transfer::one_stream;
use super::{
    DownloadOpts, PieceCtx, RangeUnsupported, SourcesExhausted, WriteOrder, backoff_delay,
    backoff_seed, part_path, sha1_file,
};

/// 一组后台任务，**`Drop` 时逐个 abort**。
///
/// 为什么不用裸 `Vec<JoinHandle<_>>`：`JoinHandle::drop` 是 **detach**，不是 abort。
/// 收尾时 `pop()` 拿到一个失败的 worker 就 `break`，余下的 handle 一 drop 就变成孤儿 ——
/// 它们会继续往 `.part` 里写、继续记进度；而 `one_with_retry` 会再进一次 `one_split`，
/// 于是**两代 worker 同时写同一个文件**（默认 retries=3 ⇒ 最多 4 代）。
///
/// 收尾循环用 [`TaskGroup::pop`] 取出的 handle 不再受本结构保护（由调用方负责 await），
/// 只有"没人管的"才会在 Drop 里被 abort —— 这正是要的语义。
struct TaskGroup<T> {
    handles: Vec<tokio::task::JoinHandle<T>>,
}

impl<T> TaskGroup<T> {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
        }
    }

    fn push(&mut self, h: tokio::task::JoinHandle<T>) {
        self.handles.push(h);
    }

    /// 取出一个由调用方 await；取出的不再被 Drop abort。
    fn pop(&mut self) -> Option<tokio::task::JoinHandle<T>> {
        self.handles.pop()
    }

    /// 显式掐掉余下的（**顺序敏感**的地方必须调它，别指望 Drop 的时机）。
    fn abort_all(&self) {
        for h in &self.handles {
            h.abort();
        }
    }
}

impl<T> Drop for TaskGroup<T> {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// AIMD 闸门：`acquire()` 给出一个 permit，**drop 时释放槽位**。
///
/// 手写 `fetch_add`/`fetch_sub` 的版本只有一个释放点（worker 循环末尾），一旦 worker 在
/// `acquire` 的自旋里被 abort（`inflight` 已 +1 却没人减），存活 worker 会全部卡在自旋里 ——
/// 这不是理论问题：只要收尾路径改成"任何错误都 abort 余下 worker"，它立刻可触发。
struct AdaptiveGate {
    budget: AtomicUsize,
    inflight: AtomicUsize,
}

impl AdaptiveGate {
    fn new(cap: usize) -> Self {
        Self {
            budget: AtomicUsize::new(cap),
            inflight: AtomicUsize::new(0),
        }
    }

    /// tuner 写、worker 只读
    fn set_budget(&self, v: usize) {
        self.budget.store(v, Ordering::Relaxed);
    }

    fn budget(&self) -> usize {
        self.budget.load(Ordering::Relaxed)
    }

    fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Relaxed)
    }

    async fn acquire(self: &Arc<Self>) -> GatePermit {
        loop {
            let cap = self.budget();
            if self.inflight.fetch_add(1, Ordering::Relaxed) < cap {
                return GatePermit { gate: self.clone() };
            }
            self.inflight.fetch_sub(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// 闸门槽位。**唯一**的释放途径是 `Drop` —— 任何提前 return / abort / panic 都会走到它。
struct GatePermit {
    gate: Arc<AdaptiveGate>,
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        self.gate.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 按片序写的协调器：同一时刻只允许一片真正落盘，其余片按 `start` 的序号等待。
///
/// 为什么不是普通 channel：读端只按 FIFO 收包时，若它要等第 0 片，就会把后面的片
/// 全部收进内存；这个内存池没有上界。这里让每个 worker 拿着自己的 buffer 等轮到它，
/// 队列满时后来的 worker 在 `write` 里等待，不再继续堆积。
struct OrderedWriter {
    max_waiting: usize,
    state: StdMutex<OrderedState>,
    /// 状态版本号。用 watch 而不是裸 Notify：subscribe 后先查状态再 await，
    /// 即使通知发生在两步之间也不会丢唤醒。
    changed: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct OrderedState {
    next: usize,
    writing: bool,
    waiting: BTreeSet<usize>,
    failed: Option<String>,
}

struct ActiveWrite<'a> {
    writer: &'a OrderedWriter,
    order: usize,
    armed: bool,
}

impl Drop for ActiveWrite<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.writer.abort_current(self.order);
        }
    }
}

impl OrderedWriter {
    fn new(max_waiting: usize) -> Self {
        let (changed, _) = tokio::sync::watch::channel(0u64);
        Self {
            max_waiting: max_waiting.max(1),
            state: StdMutex::new(OrderedState::default()),
            changed,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, OrderedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn fail(&self, why: impl Into<String>) {
        let mut st = self.lock_state();
        if st.failed.is_none() {
            st.failed = Some(why.into());
        }
        drop(st);
        self.wake();
    }

    fn finish(&self, order: usize, result: &Result<()>) {
        let mut st = self.lock_state();
        st.writing = false;
        st.waiting.remove(&order);
        if st.next == order {
            st.next = st.next.saturating_add(1);
        }
        if let Err(e) = result
            && st.failed.is_none()
        {
            st.failed = Some(format!("{e:#}"));
        }
        drop(st);
        self.wake();
    }

    fn abort_current(&self, order: usize) {
        let mut st = self.lock_state();
        if st.writing && st.next == order {
            st.writing = false;
            st.next = st.next.saturating_add(1);
        }
        if st.failed.is_none() {
            st.failed = Some("按片序写任务被中断".to_string());
        }
        drop(st);
        self.wake();
    }

    async fn write<F, Fut>(&self, order: usize, write: F) -> Result<()>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        loop {
            let mut changed = self.changed.subscribe();
            let is_turn = {
                let mut st = self.lock_state();
                if let Some(why) = &st.failed {
                    return Err(anyhow::anyhow!("按片序写已停止: {why}"));
                }
                if !st.writing && st.next == order {
                    st.writing = true;
                    true
                } else {
                    if st.waiting.len() < self.max_waiting {
                        st.waiting.insert(order);
                    }
                    false
                }
            };
            if is_turn {
                let mut guard = ActiveWrite {
                    writer: self,
                    order,
                    armed: true,
                };
                let result = write().await;
                self.finish(order, &result);
                guard.armed = false;
                return result;
            }
            let _ = changed.changed().await;
        }
    }

    #[cfg(test)]
    async fn waiting_len(&self) -> usize {
        self.lock_state().waiting.len()
    }
}

/// 写阶段：`sorted` 走单写者协调器；`arrival` 保持旧行为，worker 下载完就直接写。
///
/// `arrival` 没有额外写队列：worker 数本身就是内存上界，立即写不会产生
/// 「已完成但无限堆积」的问题。把这条路径改成限并发写，会让 SSD 上凭空多一个拐点。
struct WriteStage {
    ordered: Option<Arc<OrderedWriter>>,
    /// sorted：取下一片前先占一个槽，限制内存中已完成/在途的片数
    fetch_slots: Option<Arc<tokio::sync::Semaphore>>,
}

impl WriteStage {
    fn new(order: WriteOrder, queue: usize) -> Self {
        let n = queue.max(1);
        match order {
            WriteOrder::Sorted => Self {
                ordered: Some(Arc::new(OrderedWriter::new(n))),
                fetch_slots: Some(Arc::new(tokio::sync::Semaphore::new(n))),
            },
            WriteOrder::Arrival | WriteOrder::Auto => Self {
                ordered: None,
                fetch_slots: None,
            },
        }
    }

    async fn admit_fetch(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        match &self.fetch_slots {
            Some(s) => s.clone().acquire_owned().await.ok(),
            None => None,
        }
    }

    async fn write(&self, order: usize, path: &Path, offset: u64, bytes: Vec<u8>) -> Result<()> {
        if let Some(writer) = &self.ordered {
            let p = path.to_path_buf();
            return writer
                .write(order, move || async move {
                    write_piece_at(&p, offset, bytes).await
                })
                .await;
        }
        // arrival：保持旧路径，不额外串行化，也不占第二个信号量。
        write_piece_at(path, offset, bytes).await
    }

    fn fail(&self, why: impl Into<String>) {
        if let Some(writer) = &self.ordered {
            writer.fail(why);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskKind {
    Hdd,
    Ssd,
}

impl DiskKind {
    fn cache_str(self) -> &'static str {
        match self {
            Self::Hdd => "hdd",
            Self::Ssd => "ssd",
        }
    }

    fn from_cache_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hdd" => Some(Self::Hdd),
            "ssd" => Some(Self::Ssd),
            _ => None,
        }
    }
}

static DISK_KIND_MEMORY: OnceLock<StdMutex<HashMap<String, DiskKind>>> = OnceLock::new();
static DISK_PROBE_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();

fn disk_memory() -> &'static StdMutex<HashMap<String, DiskKind>> {
    DISK_KIND_MEMORY.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn probe_lock() -> std::sync::MutexGuard<'static, ()> {
    DISK_PROBE_LOCK
        .get_or_init(|| StdMutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn disk_kind_cache_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MC_DISK_CACHE") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("mc-downloader").join("disk-kind.tsv")
}

fn cached_disk_kind(key: &str) -> Option<DiskKind> {
    let text = std::fs::read_to_string(disk_kind_cache_path()).ok()?;
    let mut found = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('\t') else {
            continue;
        };
        if k.trim() == key {
            found = DiskKind::from_cache_str(v);
        }
    }
    found
}

fn remember_disk_kind(key: &str, kind: DiskKind) {
    {
        let mut mem = disk_memory().lock().unwrap_or_else(|e| e.into_inner());
        mem.insert(key.to_string(), kind);
    }
    let path = disk_kind_cache_path();
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{key}\t{}", kind.cache_str());
    }
}

/// 介质判定优先级：显式 MediaType > BusType 的保守启发。
///
/// USB 外置盘在 Windows 上常把 MediaType 报成 `Unspecified`；这里把未知的 USB
/// 盘按机械盘处理（更慢但更安全的顺序写）。NVMe 明确按 SSD。
///
/// Linux 上没有调用者（盘型探测只在 Windows 有意义），但单测在两端都跑；
/// 不加下面这行，CI 的 `clippy -D warnings` 会把它判成 dead_code（2026-12-11 红过一次）。
#[cfg_attr(not(windows), allow(dead_code))]
fn classify_disk(bus: &str, media: &str) -> Option<DiskKind> {
    let media = media.trim().to_ascii_lowercase();
    if media.contains("ssd") {
        return Some(DiskKind::Ssd);
    }
    if media.contains("hdd") {
        return Some(DiskKind::Hdd);
    }
    match bus.trim().to_ascii_uppercase().as_str() {
        "NVME" => Some(DiskKind::Ssd),
        "USB" => Some(DiskKind::Hdd),
        _ => None,
    }
}

#[cfg(windows)]
fn volume_key(path: &Path) -> std::result::Result<String, String> {
    use std::path::{Component, Prefix};
    let abs = std::path::absolute(path).map_err(|e| format!("无法把目标路径转成绝对路径: {e}"))?;
    for c in abs.components() {
        if let Component::Prefix(prefix) = c {
            return match prefix.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                    Ok(format!("{}:", char::from(d).to_ascii_uppercase()))
                }
                _ => Err(format!("目标不是本地盘符路径: {}", abs.display())),
            };
        }
    }
    Err(format!("无法从目标路径解析盘符: {}", abs.display()))
}

#[cfg(not(windows))]
fn volume_key(path: &Path) -> std::result::Result<String, String> {
    Err(format!("当前平台未实现盘型探测（目标 {}）", path.display()))
}

#[cfg(windows)]
fn probe_disk_sync(key: &str) -> std::result::Result<DiskKind, String> {
    use std::process::Command;
    let letter = key
        .chars()
        .next()
        .filter(char::is_ascii_alphabetic)
        .ok_or_else(|| format!("无效盘符: {key}"))?;
    let script = format!(
        "$d = Get-Partition -DriveLetter '{letter}' -ErrorAction Stop | Get-Disk -ErrorAction Stop | Select-Object -First 1; \
         $p = $d | Get-PhysicalDisk -ErrorAction SilentlyContinue | Select-Object -First 1; \
         Write-Output (\"{{0}}|{{1}}|{{2}}\" -f $d.BusType, $p.MediaType, $d.FriendlyName)"
    );
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| format!("启动 PowerShell 失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("PowerShell 退出 {}: {}", out.status, stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.matches('|').count() >= 2)
        .ok_or_else(|| {
            format!(
                "PowerShell 没有返回 BusType|MediaType|Model: {}",
                stdout.trim()
            )
        })?;
    let mut fields = line.splitn(3, '|');
    let bus = fields.next().unwrap_or_default();
    let media = fields.next().unwrap_or_default();
    classify_disk(bus, media).ok_or_else(|| format!("无法判断介质: {line}"))
}

#[cfg(not(windows))]
fn probe_disk_sync(_key: &str) -> std::result::Result<DiskKind, String> {
    Err("盘型探测只在 Windows 实现".to_string())
}

async fn detect_disk_kind(path: &Path) -> std::result::Result<DiskKind, String> {
    if std::env::var_os("MC_DISK_PROBE")
        .is_some_and(|v| v.to_string_lossy().eq_ignore_ascii_case("off"))
    {
        return Err("MC_DISK_PROBE=off（强制退化）".to_string());
    }
    let key = volume_key(path)?;
    if let Ok(mem) = disk_memory().lock()
        && let Some(k) = mem.get(&key).copied()
    {
        return Ok(k);
    }
    if let Some(k) = cached_disk_kind(&key) {
        if let Ok(mut mem) = disk_memory().lock() {
            mem.insert(key, k);
        }
        return Ok(k);
    }

    let probe_key = key.clone();
    let detected = tokio::task::spawn_blocking(move || {
        let _guard = probe_lock();
        if let Some(k) = cached_disk_kind(&probe_key) {
            return Ok(k);
        }
        let kind = probe_disk_sync(&probe_key)?;
        remember_disk_kind(&probe_key, kind);
        Ok::<_, String>(kind)
    })
    .await
    .map_err(|e| format!("盘型探测线程异常: {e}"))??;
    if let Ok(mut mem) = disk_memory().lock() {
        mem.insert(key, detected);
    }
    Ok(detected)
}

fn auto_order_for(detected: &std::result::Result<DiskKind, String>) -> WriteOrder {
    match detected {
        Ok(DiskKind::Hdd) => WriteOrder::Sorted,
        Ok(DiskKind::Ssd) | Err(_) => WriteOrder::Arrival,
    }
}

async fn choose_write_order(dst: &Path, opts: &DownloadOpts) -> WriteOrder {
    match opts.write_order {
        WriteOrder::Sorted | WriteOrder::Arrival => return opts.write_order,
        WriteOrder::Auto => {}
    }
    let detected = detect_disk_kind(dst).await;
    let order = auto_order_for(&detected);
    match detected {
        Ok(DiskKind::Hdd) => println!("[*] 写序：{} 探测为机械盘，自动使用 sorted", dst.display()),
        Ok(DiskKind::Ssd) => {
            println!("[*] 写序：{} 探测为 SSD，自动使用 arrival", dst.display());
        }
        Err(why) => println!(
            "[!] 写序：自动探测 {} 失败（{why}），退回 arrival（当前行为）",
            dst.display()
        ),
    }
    order
}

/// 分片下载：Range GET + 按偏移写同一临时文件。
///
/// Windows 没有 `pwrite`，所以每个分片**独立打开一次文件句柄**再 seek+write
/// —— 独立句柄的写指针互不干扰，跨平台安全。
pub(super) async fn one_split(
    client: &reqwest::Client,
    job: &Job,
    dst: &Path,
    size: u64,
    // 只有**权威**总长才拿来比对 Content-Range（`--size` 是提示，见 SizeHint）
    expect_total: Option<u64>,
    opts: &DownloadOpts,
    pg: &Arc<Progress>,
) -> Result<()> {
    // 降级（服务器回 200 → 退回单流）时要把进度拨回这个值：那次分片尝试的字节不算数。
    let done_before = pg.done();
    let mut table = PieceTable::with_conns(size, opts.piece_conns);
    if !table.is_split() {
        return one_stream(client, job, dst, pg, opts.timeout_secs).await;
    }

    let tmp = part_path(dst);

    // 续传：`.part` 与 `.part.state` 同时有效才认这份进度。
    // 只有 `.part` 没有状态文件时无法知道哪些片段完整（稀疏文件的空洞读出来是 0），
    // 只能从头下 —— 宁可重下，不要拼出坏文件。
    if tmp.exists() {
        crate::summary::record_resume_attempt();
        // 必须用**实际** piece_conns 重建判据：片大小是 size/conns 的函数，
        // 用默认 4 去对照会让 `--piece-conns 8` 这类配置的续传永远失效（静默重下）。
        match PieceState::load_with_conns(&tmp, size, opts.piece_conns) {
            Some(t) => {
                if t.done_count() > 0 {
                    crate::summary::record_resume_skipped(t.done_count() as u64);
                    println!(
                        "[*] 续传：已完成 {}/{} 片，只补缺口",
                        t.done_count(),
                        t.total()
                    );
                    pg.add(t.done_bytes());
                }
                table = t;
            }
            None => println!("[*] 有 .part 但无有效进度记录，从头下载"),
        }
    }

    // 预分配（稀疏文件），保证后续按偏移写不越界。
    // `truncate(false)` 是**刻意**的：续传时文件里已有已下好的内容，
    // 截断会把它清掉，接下来只写缺口就会拼出一个前段全零的坏文件。
    {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&tmp)
            .with_context(|| format!("打开临时文件失败: {}", tmp.display()))?;
        if f.metadata()?.len() != size {
            f.set_len(size)?;
        }
    }

    // 多源：job.mirrors 非空时用它，否则只用 job.url
    let mirrors: Vec<String> = if job.mirrors.is_empty() {
        vec![job.url.clone()]
    } else {
        let mut m = job.mirrors.clone();
        if !m.contains(&job.url) {
            m.insert(0, job.url.clone());
        }
        m
    };
    let pool = Arc::new(SourcePool::with_share(
        &mirrors,
        opts.source_probe_threshold,
        Duration::from_secs(opts.source_cooldown_secs),
        opts.source_share,
    ));
    let mut summary_pool = crate::summary::watch_pool(pool.clone());
    if mirrors.len() > 1 {
        println!("[*] 多源: {} 个", mirrors.len());
    }

    let sched = Arc::new(PieceScheduler::new());
    // 只排未完成的片段：位图在这里第一次被真正读到。
    // 排序是**写队列的判据**：续传时 pending 可能是一个个洞，不能拿 piece_idx 当偏移序号；
    // 这里统一按 `start` 排，后面的 ordinal 也只在这个有序序列里有意义。
    let mut jobs: Vec<PieceJob> = table
        .pending()
        .into_iter()
        .filter_map(|i| {
            let (s, e) = table.range(i)?;
            Some(PieceJob {
                file_idx: 0,
                piece_idx: i,
                start: s,
                end: e,
            })
        })
        .collect();
    jobs.sort_unstable_by_key(|j| j.start);
    let write_positions: Arc<HashMap<u32, usize>> = Arc::new(
        jobs.iter()
            .enumerate()
            .map(|(ordinal, job)| (job.piece_idx, ordinal))
            .collect(),
    );
    let n_pieces = jobs.len();
    sched.push_many(jobs).await;
    sched.close(); // 不会再有新分片

    // 单片大小只在这里取一次（tuner 闭包里不能 await 锁）；仅 adaptive 会用到它
    let piece_size = table.piece_size();
    let table = Arc::new(tokio::sync::Mutex::new(table));

    let conns = opts.piece_conns.min(n_pieces).max(1);
    // 关键观测点：片数由 `PieceTable::with_conns` 按 size/conns 算，夹逼后仍可能少于 conns
    // （小文件受 MIN_PIECE 限制）。这里如实打印"实际并发"，别让用户以为配了 32 就真开了 32。
    println!(
        "[*] 分片：{n_pieces} 片 · 实际并发 {conns}（配置 {}；片大小 {piece_size} 字节）",
        opts.piece_conns
    );
    let write_order = choose_write_order(dst, opts).await;
    if write_order == WriteOrder::Sorted {
        println!(
            "[*] 写盘：sorted · 等待队列容量 {}",
            opts.write_queue.max(1)
        );
    } else {
        println!("[*] 写盘：arrival（旧路径）");
    }
    let write_stage = Arc::new(WriteStage::new(write_order, opts.write_queue));
    // 自适应模式：worker 数按上限开，实际并发由闸门控制
    let workers_n = if opts.adaptive {
        (conns * 2).min(n_pieces).max(1)
    } else {
        conns
    };
    // adaptive：并发上限放在 budget 里（tuner 可写、worker 只读），不用固定容量的 Semaphore
    // —— tokio 的 `forget_permits` 只能减「空闲」许可（`batch_semaphore.rs:411` 饱和相减），
    //    而稳态下 workers(2×conns) > permits(conns) 使 avail 恒为 0，减半分支因此永远减不动。
    // 非 adaptive：路径保持原样，仍用 Semaphore。
    let gate = opts.adaptive.then(|| Arc::new(AdaptiveGate::new(conns)));
    let sem = (!opts.adaptive).then(|| Arc::new(tokio::sync::Semaphore::new(conns)));

    // `--if-range` 才建验证器缓存；默认 None ⇒ 连一次加锁都没有
    let validators: Option<Arc<tokio::sync::Mutex<std::collections::HashMap<usize, String>>>> =
        opts.if_range
            .then(|| Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())));
    let retries = opts.retries;
    let stall_secs = opts.timeout_secs;
    // 后台任务一律交给 `TaskGroup`：早退（含 `?`）时余下的 worker 会被 Drop 逐个 abort，
    // 不会变成孤儿继续写 `.part`。
    let mut workers: TaskGroup<Result<()>> = TaskGroup::new();
    let mut bg: TaskGroup<()> = TaskGroup::new();
    for _ in 0..workers_n {
        let s = sched.clone();
        let c = client.clone();
        let t = tmp.clone();
        let pg = pg.clone();
        let pool = pool.clone();
        let sem = sem.clone();
        let gate = gate.clone();
        let tbl = table.clone();
        let validators = validators.clone();
        let stage = write_stage.clone();
        let positions = write_positions.clone();
        workers.push(tokio::spawn(async move {
            loop {
                // sorted 模式先占写通道槽位再取片：队列满时这里等待，
                // 而不是把更多已完成分片留在内存里。
                let _fetch_slot = stage.admit_fetch().await;
                let Some(pj) = s.next().await else {
                    break;
                };
                // adaptive：先在闸门里占一个槽（budget 由 tuner 动态调整）；非 adaptive 走 Semaphore。
                // 两者都是 RAII：无论成功、失败还是被 abort，槽位都会在本次迭代结束时释放。
                let _gate_permit = match &gate {
                    Some(g) => Some(g.acquire().await),
                    None => None,
                };
                let _sem_permit = match &sem {
                    Some(sm) => sm.clone().acquire_owned().await.ok(),
                    None => None,
                };
                // 本分片已试过的源：**每片一份**，重试时据此换源（不能提到 one_split 里共享）
                let mut tried: Vec<usize> = Vec::new();
                let mut attempt = 0u32;
                let mut fatal: Option<anyhow::Error> = None;
                // 上一个真实病因。`SourcesExhausted` 只表示"没有源可试了"，它本身不含原因；
                // 不留档的话最终报错只剩"无可用源"，用户会以为是网络（审查 D1）。
                let mut prev: Option<String> = None;
                let mut fetched: Option<FetchedPiece> = None;
                loop {
                    let pctx = PieceCtx {
                        client: &c,
                        expect_total,
                        stall_secs,
                        pg: &pg,
                        pool: &pool,
                        validators: validators.as_ref(),
                    };
                    match fetch_piece(&pj, &pctx, &mut tried).await {
                        Ok(piece) => {
                            fetched = Some(piece);
                            break;
                        }
                        Err(e) => {
                            // 源级失败：两个标记类型不是"源坏了"——
                            // RangeUnsupported 是源不支持分片（降级即可），
                            // SourcesExhausted 是已经没有源可试。其余错误都记到
                            // 本次实际用过的那个源上（含连接超时这类 SourcePool 不记的）。
                            if e.downcast_ref::<RangeUnsupported>().is_none()
                                && e.downcast_ref::<SourcesExhausted>().is_none()
                                && let Some(idx) = tried.last().copied()
                                && let Some(url) = pool.url_of(idx)
                            {
                                crate::summary::record_source_failure(&url);
                            }
                            // 服务器回 200（整份）：重试只会再撞一次，直接把标记抛上去让
                            // `one_split` 降级成单流。
                            if e.downcast_ref::<RangeUnsupported>().is_some() {
                                fatal = Some(e);
                                break;
                            }
                            // 无源可用 = 不可恢复：退避只会原地再撞一次，别白等
                            if e.downcast_ref::<SourcesExhausted>().is_some() {
                                let msg = match &prev {
                                    Some(p) => {
                                        format!("分片 {} 无可用源（上一个错误: {p}）", pj.piece_idx)
                                    }
                                    None => format!("分片 {} 无可用源", pj.piece_idx),
                                };
                                fatal = Some(e.context(msg));
                                break;
                            }
                            if attempt >= retries {
                                fatal = Some(e.context(format!("分片 {} 重试耗尽", pj.piece_idx)));
                                break;
                            }
                            prev = Some(format!("{e:#}"));
                            tokio::time::sleep(backoff_delay(
                                attempt,
                                backoff_seed(pj.piece_idx as usize),
                            ))
                            .await;
                            crate::summary::record_retry();
                            attempt += 1;
                        }
                    }
                }
                // 闸门槽与信号量许可都由 RAII 在本次迭代结束时释放（见 _gate_permit / _sem_permit）
                if let Some(e) = fatal {
                    stage.fail(format!("{e:#}"));
                    return Err(e);
                }
                let Some(piece) = fetched else {
                    return Err(anyhow::anyhow!("分片 {} 没有拿到响应体", pj.piece_idx));
                };
                let ordinal = positions
                    .get(&pj.piece_idx)
                    .copied()
                    .unwrap_or(pj.piece_idx as usize);
                if let Err(e) = stage.write(ordinal, &t, pj.start, piece.bytes).await {
                    stage.fail(format!("{e:#}"));
                    return Err(e);
                }
                tbl.lock().await.mark_done(pj.piece_idx);
            }
            Ok::<_, anyhow::Error>(())
        }));
    }
    // 同上：不是有/无闸门两种分支，而是有 gate 才派调参任务；它和 flusher 同属 bg 组，由 abort_all 一起收
    if let Some(g) = gate.as_ref() {
        let g = g.clone();
        let pg2 = pg.clone();
        bg.push(tokio::spawn(async move {
            // 3 个 tick 内下不来一片 ⇒ AIMD 的调节粒度已大于响应窗口。
            // 改 TICK 必须同步改这里（`Duration::as_secs_f64` 不是 const fn，故写字面量）。
            const TICK: Duration = Duration::from_secs(2);
            const COARSE_SECS: f64 = 3.0 * 2.0;
            let mut budget = conns;
            let mut zero_ticks = 0u32;
            let mut checked = false;
            let mut last_cut = 0u32;
            let mut t = 0u32;
            let mut last = pg2.done();
            let mut last_delta = 0u64;
            let mut tick = tokio::time::interval(TICK);
            tick.tick().await;
            loop {
                tick.tick().await;
                t += 1;
                let now = pg2.done();
                let delta = now.saturating_sub(last);
                last = now;

                // ① 一次性判定：必须排在任何 add/cut 之前 —— 否则退回时 budget 已不在初始值，
                //    "退回固定并发"退回的就是个被调过的数。
                if !checked {
                    let piece_secs = if delta == 0 {
                        zero_ticks += 1;
                        if zero_ticks < 3 {
                            continue;
                        }
                        f64::INFINITY // 连续 3 个 tick 一个字节都没动
                    } else {
                        piece_size as f64 * conns as f64 * 2.0 / delta as f64
                    };
                    checked = true;
                    if piece_secs > COARSE_SECS {
                        let reason = if delta == 0 { "no_data" } else { "coarse_grain" };
                        if delta == 0 {
                            eprintln!(
                                "[adaptive] 连续 3 个 2s tick 无数据（piece={piece_size}B × {conns} 连）：AIMD 无从调节，已退回固定并发 {conns}；请先确认链路可用"
                            );
                        } else {
                            eprintln!(
                                "[adaptive] 单片预计 {piece_secs:.0}s（piece={piece_size}B × {conns} 连），超过 3 个 2s tick：AIMD 的调节粒度大于响应窗口，已退回固定并发 {conns}；如需自适应请提高带宽或降低 --piece-conns"
                            );
                        }
                        if std::env::var_os("MC_TUNE_LOG").is_some() {
                            eprintln!("[tune] act=disabled reason={reason}");
                        }
                        // 任务就此结束：不再 add/cut，并发停在 conns。
                        // 收尾处的 `bg.abort_all()` 对已结束任务是 no-op（harness.rs:118
                        // `remote_abort` 的状态迁移失败即返回），这里并没有"取消"逻辑。
                        return;
                    }
                }
                if delta == 0 {
                    continue;
                }

                let mut act: &str = "hold";
                let mut take = 0usize;
                if delta > last_delta && budget < workers_n {
                    budget += 1;
                    act = "add";
                } else if delta * 4 < last_delta * 3 && budget > 1 && t - last_cut >= 2 {
                    // 只有「掉幅 > 25%」才算拥塞信号：`delta*4 < last_delta*3` ⇔ `delta < 0.75×last`。
                    // 不设阈值时 delta 掉 0.2%（本身就是噪声）就会腰斩并发 —— 批次 5 的 add/cut
                    // 锯齿（cut=4 / add=22）很可能就是它自己抖出来的。整数乘避免浮点。
                    // 另外仍保留「减半后两个 tick 内不再减」的防抖：阈值管"单次掉幅"，防抖管"频率"。
                    take = (budget / 2).max(1);
                    budget -= take;
                    last_cut = t;
                    act = "cut";
                }
                g.set_budget(budget);
                // 诊断输出（design §1.3 D6）：只读，不参与任何判断，无环境变量时零行为差异
                if std::env::var_os("MC_TUNE_LOG").is_some() {
                    eprintln!(
                        "[tune] act={act} budget={budget} take={take} inflight={} delta={delta} last={last_delta}",
                        g.inflight()
                    );
                }
                last_delta = delta;
            }
        }));
    }

    // 位图落盘：每 2 秒快照一次。
    // 崩溃最多丢 2 秒的进度（重下几片），不值得为每一片做一次同步写。
    {
        let p = tmp.clone();
        let tbl = table.clone();
        bg.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            // 观察型 tick：一次落盘卡过 2 秒时别"补发"一串（Burst 会自己放大自己）
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                let snap = tbl.lock().await.clone();
                let p = p.clone();
                match tokio::task::spawn_blocking(move || PieceState::save(&p, &snap)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => eprintln!("[!] 进度状态写入失败: {e}"),
                    Err(e) => eprintln!("[!] 进度状态任务失败: {e}"),
                }
            }
        }));
    }

    // 逐个收 worker。用 `pop()` 而不是 `for`：**取出**的 handle 由这里负责 await，
    // 仍在 `workers` 里的则在 `break` 后由 `TaskGroup::drop` 逐个 abort
    // （裸 `JoinHandle::drop` 是 detach 不是 abort —— 那些 worker 会继续往 `.part` 里写，
    //   而降级分支正要截断这个文件重下）。
    let mut worker_err: Option<anyhow::Error> = None;
    while let Some(h) = workers.pop() {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                // `RangeUnsupported` 是唯一允许降级的错误，必须优先保留到下面。
                // 普通错误可能是排序队列被 fail 后其它 worker 的次生错误；继续收完，
                // 但不覆盖已经记下的第一现场。
                if e.downcast_ref::<RangeUnsupported>().is_some() {
                    worker_err = Some(e);
                    break;
                }
                if worker_err.is_none() {
                    worker_err = Some(e);
                }
            }
            Err(join_err) => {
                let msg = format!("分片 worker 异常退出: {join_err}");
                write_stage.fail(msg.clone());
                if worker_err.is_none() {
                    worker_err = Some(anyhow::anyhow!(msg));
                }
            }
        }
    }
    bg.abort_all();
    if let Some(e) = worker_err {
        // 降级：服务器对 Range 回 200（整份）⇒ 退回单流，而不是把整批判失败。
        //
        // 顺序不能换：先把还在跑的 worker 掐掉，再让 `one_stream` 去 `File::create`
        // 截断 `.part`（它从头写）；否则晚到的分片写会把新流搅坏。
        // 已计的字节要拨回去（本次下载从 0 重来），否则进度会超过总量。
        if e.downcast_ref::<RangeUnsupported>().is_some() {
            // 显式 abort：`return one_stream(...).await` 会**先**把 future 跑完再 drop 本地变量，
            // 所以这里不能指望 `TaskGroup::drop` 的时机。
            workers.abort_all();
            summary_pool.discard();
            pg.reset_to(done_before);
            PieceState::remove(&tmp);
            println!("[*] 服务器对 Range 回 200（整份），已退回单流下载");
            return one_stream(client, job, dst, pg, opts.timeout_secs).await;
        }
        return Err(e);
    }
    // 收尾再落一次：此刻位图应是全 done，供下次直接跳过
    {
        let snap = table.lock().await.clone();
        let p = tmp.clone();
        let _ = tokio::task::spawn_blocking(move || PieceState::save(&p, &snap)).await;
    }

    // 整文件校验（SHA1 是全文件的，不是分片的）
    if let Some(expect) = &job.sha1 {
        let got = sha1_file(&tmp).await?;
        if got != *expect {
            let _ = tokio::fs::remove_file(&tmp).await;
            PieceState::remove(&tmp);
            anyhow::bail!("sha1 不匹配 {}: got {} expect {}", job.path, got, expect);
        }
    }

    tokio::fs::rename(&tmp, dst)
        .await
        .with_context(|| format!("落盘失败: {}", dst.display()))?;
    // 成品已落地，状态文件不再有意义；留着会和下次的 .part 配错
    PieceState::remove(&tmp);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TaskGroup` 的 Drop 必须 **abort**，不是 detach。
    ///
    /// 这条防的是审查里的 E2：收尾时 `pop()` 拿到失败的 worker 就 `break`，余下的 handle
    /// 一 drop 就 detach ⇒ 孤儿 worker 继续写 `.part`，而重试会再进一次 `one_split`，
    /// 两代 worker 同时写同一个文件。
    #[tokio::test]
    async fn task_group_aborts_on_drop() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let mut g: TaskGroup<()> = TaskGroup::new();
        {
            let t = ticks.clone();
            g.push(tokio::spawn(async move {
                loop {
                    t.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(ticks.load(Ordering::Relaxed) > 0, "任务应当已经跑起来");
        drop(g);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let after_drop = ticks.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            after_drop,
            ticks.load(Ordering::Relaxed),
            "Drop 之后任务必须停 —— 计数还在涨说明它被 detach 了"
        );
    }

    /// 闸门槽位必须在 `Drop` 与**被 abort** 两种情况下都还回来。
    ///
    /// 后一种是手写 `fetch_add`/`fetch_sub` 版本漏掉的：worker 挂在 `acquire` 的自旋里被 abort 时
    /// `inflight` 已经 +1，没人减 ⇒ 存活 worker 全部卡死。改成 RAII 之后它结构上不可能发生。
    #[tokio::test]
    async fn gate_permit_is_released_on_drop_and_on_abort() {
        let gate = Arc::new(AdaptiveGate::new(1));
        let p = gate.acquire().await;
        assert_eq!(gate.inflight(), 1);
        drop(p);
        assert_eq!(gate.inflight(), 0, "正常释放");

        let g2 = gate.clone();
        let h = tokio::spawn(async move {
            let _p = g2.acquire().await;
            std::future::pending::<()>().await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(gate.inflight(), 1, "任务已占住槽位");
        h.abort();
        let _ = h.await;
        assert_eq!(gate.inflight(), 0, "被 abort 之后槽位也必须还回来");
    }

    #[test]
    fn auto_order_uses_rotational_heuristic_and_falls_back_to_arrival() {
        assert_eq!(classify_disk("USB", "Unspecified"), Some(DiskKind::Hdd));
        assert_eq!(classify_disk("NVMe", "SSD"), Some(DiskKind::Ssd));
        assert_eq!(classify_disk("SATA", "Unspecified"), None);

        assert_eq!(auto_order_for(&Ok(DiskKind::Hdd)), WriteOrder::Sorted);
        assert_eq!(auto_order_for(&Ok(DiskKind::Ssd)), WriteOrder::Arrival);
        let failed: std::result::Result<DiskKind, String> = Err("probe failed".into());
        assert_eq!(
            auto_order_for(&failed),
            WriteOrder::Arrival,
            "探测失败必须退回当前行为"
        );
    }

    /// 乱序完成的片必须在写端重新排成 0,1,2,3。
    #[tokio::test]
    async fn sorted_writer_reorders_completion_to_offset_order() {
        let w = Arc::new(OrderedWriter::new(8));
        let trace = Arc::new(StdMutex::new(Vec::<usize>::new()));
        let mut hs = Vec::new();
        for (order, delay) in [(3u64, 5u64), (1, 20), (0, 40), (2, 10)] {
            let ww = w.clone();
            let tt = trace.clone();
            hs.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                ww.write(order as usize, move || async move {
                    tt.lock().unwrap().push(order as usize);
                    Ok::<(), anyhow::Error>(())
                })
                .await
                .unwrap();
            }));
        }
        for h in hs {
            h.await.unwrap();
        }
        assert_eq!(*trace.lock().unwrap(), vec![0, 1, 2, 3]);
    }

    /// 队列满后后来的 worker 必须停住；前一片到达后所有片仍按序完成。
    #[tokio::test]
    async fn sorted_writer_caps_waiting_and_never_deadlocks_on_next_piece() {
        let w = Arc::new(OrderedWriter::new(2));
        let trace = Arc::new(StdMutex::new(Vec::<usize>::new()));
        let mut hs = Vec::new();
        for order in [1usize, 2, 3] {
            let ww = w.clone();
            let tt = trace.clone();
            hs.push(tokio::spawn(async move {
                ww.write(order, move || async move {
                    tt.lock().unwrap().push(order);
                    Ok::<(), anyhow::Error>(())
                })
                .await
                .unwrap();
            }));
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(w.waiting_len().await, 2, "最多只允许两片进入等待队列");
        assert!(!hs[2].is_finished(), "队列满之后第三片必须被挡住");

        let w0 = w.clone();
        let t0 = trace.clone();
        let h0 = tokio::spawn(async move {
            w0.write(0, move || async move {
                t0.lock().unwrap().push(0);
                Ok::<(), anyhow::Error>(())
            })
            .await
            .unwrap();
        });
        let _ = tokio::time::timeout(Duration::from_secs(1), h0)
            .await
            .expect("第 0 片不能被容量耗尽死锁");
        for h in hs {
            tokio::time::timeout(Duration::from_secs(1), h)
                .await
                .expect("等待队列必须继续前进")
                .unwrap();
        }
        assert_eq!(*trace.lock().unwrap(), vec![0, 1, 2, 3]);
    }
}
