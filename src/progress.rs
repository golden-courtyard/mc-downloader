//! 传输速度统计（内置记速器）。
//!
//! 用原子变量而非锁 —— 16 个并发任务每写一块都更新，加锁会成为新瓶颈。

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const STATE_RUNNING: u8 = 0;
const STATE_DONE: u8 = 1;
const STATE_FAILED: u8 = 2;

static JSON_PROGRESS: AtomicBool = AtomicBool::new(false);

/// 开/关逐行 JSON 进度输出。
///
/// 这是进程级 CLI 开关：`main` 解析全局参数后设置一次。下载引擎本身只拿到
/// `DownloadOpts`，而参数层与 `download::run` 之间还隔着不允许本 issue 改动的
/// `commands`；用原子量传这一个只影响展示的开关，避免把编排层搬进本期。
pub fn set_json_progress(enabled: bool) {
    JSON_PROGRESS.store(enabled, Ordering::Relaxed);
}

pub(crate) fn json_progress_enabled() -> bool {
    JSON_PROGRESS.load(Ordering::Relaxed)
}

/// 令牌桶限速。
///
/// **只在设了 `max_speed` 时才存在**（`Progress::throttle` 为 `Some`），
/// 未设时 `Progress::add_throttled` 只多一次 `Option` 分支就返回 —— 不给
/// 「没设限速」的路径引入每 chunk 的锁开销。
///
/// 令牌上限取 **1 秒的量**：否则长时间空闲后 `tokens` 攒满，恢复的第一秒会跑 2 倍速。
#[derive(Debug)]
pub struct Throttle {
    rate: u64, // 字节/秒
    state: Mutex<ThrottleState>,
}

#[derive(Debug)]
struct ThrottleState {
    tokens: f64,
    last: Instant,
}

impl Throttle {
    pub fn new(rate: u64) -> Self {
        Self {
            rate: rate.max(1),
            state: Mutex::new(ThrottleState {
                tokens: rate as f64,
                last: Instant::now(),
            }),
        }
    }

    /// 消费 `n` 个令牌；不够就等到够。
    ///
    /// 用 `std::sync::Mutex` 而不是 async mutex：临界区只有几微秒（算数 + 赋值），
    /// async mutex 的调度开销反而更大。**不要在持锁期间 await** —— 上面那个
    /// `wait` 是算完就放锁，sleep 在锁外。
    pub async fn acquire(&self, n: u64) {
        loop {
            let wait_secs = {
                let mut st = self.state.lock().expect("throttle 锁中毒");
                let now = Instant::now();
                let elapsed = now.duration_since(st.last).as_secs_f64();
                let cap = self.rate as f64; // 最多攒 1 秒的量
                st.tokens = (st.tokens + elapsed * self.rate as f64).min(cap);
                st.last = now;

                if st.tokens >= n as f64 {
                    st.tokens -= n as f64;
                    return;
                }
                (n as f64 - st.tokens) / self.rate as f64
            };
            // 锁已释放，再 sleep
            tokio::time::sleep(Duration::from_secs_f64(wait_secs)).await;
        }
    }
}

/// 解析 `5M` / `500K` / `1048576` 这类写法（纯数字 = 字节/秒）。
///
/// 单位用 1024 进制（和磁盘/网络的常见口径一致）。**非法输入返回 None**，
/// 由调用方决定报错 —— 这里不 panic。
pub fn parse_speed(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (num, mult) = match t.chars().last()? {
        'k' | 'K' => (&t[..t.len() - 1], 1024u64),
        'm' | 'M' => (&t[..t.len() - 1], 1024 * 1024),
        'g' | 'G' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    let v: f64 = num.trim().parse().ok()?;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some((v * mult as f64) as u64)
}

/// 某一时刻的原始进度数据。
///
/// 数值保持字节原值，不经过 [`human`] / [`rate`] 的显示层舍入；
/// `total == 0` 表示长度未知。`task` 由调用方传入，单任务恒为 0，
/// 批次内多任务使用该 job 在批次里的下标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressSnapshot {
    pub task: usize,
    pub done: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub state: &'static str,
}

#[derive(Debug)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    start: Instant,
    /// `None` = 不限速。设了才走令牌桶。
    throttle: Option<Arc<Throttle>>,
    /// 批次里的单任务进度会把字节同时记到批次汇总；汇总自身没有 parent。
    parent: Option<Arc<Progress>>,
    state: AtomicU8,
    /// 终态行与 reporter 的 running 行互斥，避免终态之后又挤进一行 running。
    output_lock: Mutex<()>,
}

impl Progress {
    fn allocate(
        total: u64,
        throttle: Option<Arc<Throttle>>,
        parent: Option<Arc<Progress>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
            start: Instant::now(),
            throttle,
            parent,
            state: AtomicU8::new(STATE_RUNNING),
            output_lock: Mutex::new(()),
        })
    }

    pub fn new(total: u64) -> Arc<Self> {
        Self::allocate(total, None, None)
    }

    /// 带总带宽上限（字节/秒）。
    pub fn with_limit(total: u64, bytes_per_sec: u64) -> Arc<Self> {
        Self::allocate(total, Some(Arc::new(Throttle::new(bytes_per_sec))), None)
    }

    /// 批次中单个 job 的进度；字节同时累加到批次汇总，并共享同一个限速桶。
    pub(crate) fn new_task(total: u64, batch: &Arc<Self>) -> Arc<Self> {
        Self::allocate(total, batch.throttle.clone(), Some(batch.clone()))
    }

    /// 限速版：先等令牌，再记账。**未设限速时只有一次 `Option` 分支**。
    pub async fn add_throttled(&self, n: u64) {
        if let Some(t) = &self.throttle {
            t.acquire(n).await;
        }
        self.add(n);
    }

    pub fn is_limited(&self) -> bool {
        self.throttle.is_some()
    }

    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
        if let Some(parent) = &self.parent {
            parent.add(n);
        }
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// 当前原始快照。`task` 只做标识，不参与计数。
    pub fn snapshot(&self, task: usize) -> ProgressSnapshot {
        let done = self.done();
        let total = self.total.load(Ordering::Relaxed);
        let state = self.state();
        let elapsed = self.start.elapsed();
        let speed_bps = if done == 0 || elapsed.is_zero() {
            0
        } else {
            let scaled = u128::from(done) * 1_000_000_000;
            let bps = scaled / elapsed.as_nanos();
            bps.min(u128::from(u64::MAX)) as u64
        };
        let eta_secs = if state == "done" && total != 0 {
            Some(0)
        } else if state == "running" && total > done && speed_bps != 0 {
            Some((total - done).div_ceil(speed_bps))
        } else {
            None
        };
        ProgressSnapshot {
            task,
            done,
            total,
            speed_bps,
            eta_secs,
            state,
        }
    }

    /// 一行稳定 JSON；字段名是前端契约，数值为原始 `u64`。
    pub fn json_line(&self, task: usize) -> String {
        let snapshot = self.snapshot(task);
        serde_json::json!({
            "v": 1,
            "task": snapshot.task,
            "done": snapshot.done,
            "total": snapshot.total,
            "speed": snapshot.speed_bps,
            "eta": snapshot.eta_secs,
            "state": snapshot.state,
        })
        .to_string()
    }

    /// 标记成功并输出一次终态 JSON。重复调用返回 `false` 且不会重复输出。
    pub fn finish(&self, task: usize) -> bool {
        self.finish_with(task, STATE_DONE)
    }

    /// 标记失败并输出一次终态 JSON。重复调用返回 `false` 且不会重复输出。
    pub fn fail(&self, task: usize) -> bool {
        self.finish_with(task, STATE_FAILED)
    }

    fn state(&self) -> &'static str {
        match self.state.load(Ordering::Acquire) {
            STATE_DONE => "done",
            STATE_FAILED => "failed",
            _ => "running",
        }
    }

    fn finish_with(&self, task: usize, next: u8) -> bool {
        if self
            .state
            .compare_exchange(STATE_RUNNING, next, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        if json_progress_enabled() {
            let _guard = self
                .output_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            println!("{}", self.json_line(task));
        }
        true
    }

    /// 把已计字节**拨回**某个值。
    ///
    /// 只有一个用途：分片路径降级成单流（服务器对 Range 回 200）时，本次分片尝试
    /// 已计的字节要作废 —— 否则 `one_stream` 从 0 重下会把总数算超，进度条走到 120%。
    /// 只影响展示与完成判定，不动令牌桶（限速按真实下发字节记账，重下本来就该再扣一次）。
    pub fn reset_to(&self, v: u64) {
        let old = self.done.swap(v, Ordering::Relaxed);
        if let Some(parent) = &self.parent {
            if v > old {
                parent.add(v - old);
            } else if old > v {
                parent.done.fetch_sub(old - v, Ordering::Relaxed);
            }
        }
    }

    /// 起一个每秒打印的后台任务；调用方结束时 abort 即可。
    ///
    /// `task` 会写进 JSON；默认人类可读模式不使用它。终态由调用方通过
    /// [`Progress::finish`] / [`Progress::fail`] 宣布，保证只输出一次。
    pub fn spawn_reporter(self: &Arc<Self>, task: usize) -> tokio::task::JoinHandle<()> {
        let p = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await; // 第一次立即返回，跳过
            loop {
                tick.tick().await;
                if json_progress_enabled() {
                    // 终态行与 running 行共用这把锁：先拿到锁的赢；终态先置位时，
                    // reporter 在锁内重新看状态，不会再补一行 running。
                    let _guard = p
                        .output_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if p.state() != "running" {
                        return;
                    }
                    println!("{}", p.json_line(task));
                } else if let Some(l) = p.line() {
                    println!("{l}");
                }
            }
        })
    }
    /// 格式化一行（可单独调用，便于测试）
    pub fn line(&self) -> Option<String> {
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let secs = self.start.elapsed().as_secs_f64();
        if secs < 0.2 || done == 0 {
            return None;
        }

        let speed = done as f64 / secs;

        if total == 0 {
            // 总长未知（如 `Transfer-Encoding: chunked`）。
            // ⚠️ 不能只写 `[ 7.2 MB ]` —— 那会被读成"总共才 7.2 MB"，
            // 看起来像卡住了（2026-10-27 实测时的误读）。必须把"未知"说出来。
            return Some(format!(
                "[ 已下载 {} · 总长未知 ]  {}/s",
                human(done),
                rate(speed)
            ));
        }
        if done >= total {
            // 字节搬完了 ≠ 下载成功。`lying-large` 那类响应（发够字节但不关连接）
            // 会把 done 推到 total，而失败要等读超时才出现 —— 实测这里原来每秒打一次
            // 「完成」，紧接着下游报「下载中断」，同一屏自相矛盾。
            // ⇒ 完成与否只由**知道结果的人**宣布：`run` 的汇总行 / `fetch` 的 `[+] 完成`。
            return None;
        }
        let eta = (total - done) as f64 / speed.max(1.0);
        Some(format!(
            "[ {} / {} ]  {}/s  ETA {}",
            human(done),
            human(total),
            rate(speed),
            mmss(eta)
        ))
    }
}

fn human(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / (K * K))
    } else {
        format!("{:.2} GB", f / (K * K * K))
    }
}

fn rate(bps: f64) -> String {
    const K: f64 = 1024.0;
    if bps < K {
        format!("{bps:.0} B")
    } else if bps < K * K {
        format!("{:.1} KB", bps / K)
    } else {
        format!("{:.2} MB", bps / (K * K))
    }
}

fn mmss(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_speed_units() {
        assert_eq!(parse_speed("5M"), Some(5 * 1024 * 1024));
        assert_eq!(parse_speed("500K"), Some(500 * 1024));
        assert_eq!(parse_speed("1048576"), Some(1048576));
        assert_eq!(parse_speed("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_speed(" 2m "), Some(2 * 1024 * 1024), "要容忍空白");
        assert_eq!(parse_speed("0"), None, "0 无意义");
        assert_eq!(parse_speed(""), None);
        assert_eq!(parse_speed("abc"), None);
        assert_eq!(parse_speed("5X"), None, "未知单位要拒绝，不能当字节");
        assert_eq!(parse_speed("-5M"), None);
    }

    #[tokio::test]
    async fn throttle_allows_initial_burst_then_blocks() {
        // 速率 1000 B/s，初始令牌 1000 ⇒ 先给 1000 不该等
        let t = Throttle::new(1000);
        let t0 = Instant::now();
        t.acquire(1000).await;
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "初始桶内不该等: {:?}",
            t0.elapsed()
        );

        // 再要 500 ⇒ 桶空了，要等约 0.5s
        let t1 = Instant::now();
        t.acquire(500).await;
        let waited = t1.elapsed();
        assert!(
            waited >= Duration::from_millis(400),
            "应该等约 0.5s，实际 {waited:?}"
        );
    }

    #[tokio::test]
    async fn unlimited_add_does_not_block() {
        let p = Progress::new(1000);
        assert!(!p.is_limited());
        let t0 = Instant::now();
        for _ in 0..1000 {
            p.add_throttled(1024).await;
        }
        assert!(t0.elapsed() < Duration::from_millis(50), "未限速不该有等待");
        assert_eq!(p.done(), 1000 * 1024);
    }

    #[test]
    fn human_units() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(2048), "2.0 KB");
        assert_eq!(human(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human(3 * 1024 * 1024 * 1024), "3.00 GB");
    }

    #[test]
    fn mmss_formats() {
        assert_eq!(mmss(0.0), "00:00");
        assert_eq!(mmss(65.0), "01:05");
        assert_eq!(mmss(3661.0), "61:01");
    }

    #[test]
    fn line_needs_some_progress() {
        let p = Progress::new(1000);
        // 刚创建、还没数据 -> None
        assert!(p.line().is_none());
    }

    #[test]
    fn line_when_done() {
        let p = Progress::new(100);
        p.add(100);
        // 仍在 0.2s 内 -> None（避免抖动）
        // 用 sleep 太慢，这里只验证 add 后 done 正确
        assert_eq!(p.done(), 100);
    }

    /// 字节搬完 ≠ 下载成功：`lying-large` 那种「发够字节但保持连接」的响应会把
    /// done 推到 total，而失败要等读超时才出现。进度行**不许**宣布「完成」。
    #[test]
    fn line_never_announces_completion() {
        let p = Progress::new(100);
        p.add(100);
        // 先越过 0.2s 的防抖门槛，这样 None 只可能来自「完成不由进度行宣布」这条规则
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(
            p.line().is_none(),
            "done >= total 时不该再打印进度行（完成与否由调用方宣布）"
        );
    }

    /// 降级路径（回 200 → 单流）要把本次分片尝试的字节拨回去，
    /// 否则单流重下会把进度算超（120% 那种）。
    #[test]
    fn reset_to_rewinds_the_counter() {
        let p = Progress::new(1000);
        p.add(900);
        assert_eq!(p.done(), 900);
        p.reset_to(400);
        assert_eq!(p.done(), 400, "reset_to 之后 done 必须是它给的值");
        p.reset_to(0);
        assert_eq!(p.done(), 0);
        // 拨回到 0 之后还能继续累加（不是"冻结"）
        p.add(10);
        assert_eq!(p.done(), 10);
    }

    #[test]
    fn total_unknown() {
        let p = Progress::new(0);
        p.add(4096);
        assert_eq!(p.done(), 4096);

        // 措辞判据：必须出现「总长未知」，且**不能**出现 "/" 那样像"7.2/7.2"的分式
        // （line() 在秒数 <0.2 时返回 None，这里用循环等到它可读）
        let mut line = None;
        for _ in 0..40 {
            if let Some(l) = p.line() {
                line = Some(l);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let l = line.expect("0.4 秒内应该有可读的进度行");
        assert!(l.contains("总长未知"), "要明确说出未知: {l}");
        assert!(!l.contains(" / "), "不能出现分式（会被读成 7.2/7.2）: {l}");
    }

    fn progress_with(done: u64, total: u64, age: Duration) -> Progress {
        Progress {
            done: AtomicU64::new(done),
            total: AtomicU64::new(total),
            start: Instant::now().checked_sub(age).expect("测试时钟应能回拨"),
            throttle: None,
            parent: None,
            state: AtomicU8::new(STATE_RUNNING),
            output_lock: Mutex::new(()),
        }
    }

    #[test]
    fn snapshot_preserves_raw_values_and_state() {
        let p = progress_with(3_145_728, 10_485_760, Duration::from_secs(2));
        let running = p.snapshot(12);
        assert_eq!(running.task, 12);
        assert_eq!(running.done, 3_145_728, "done 必须是原始字节数");
        assert_eq!(running.total, 10_485_760, "total 必须是原始字节数");
        assert_eq!(running.state, "running");
        assert!(
            (1_500_000..1_600_000).contains(&running.speed_bps),
            "speed 应约为 1.57 MB/s，实际 {}",
            running.speed_bps
        );
        assert!(
            matches!(running.eta_secs, Some(4 | 5)),
            "ETA 应约为 5 秒，实际 {:?}",
            running.eta_secs
        );

        assert!(p.finish(12), "第一次宣布完成应成功");
        assert!(!p.finish(12), "重复宣布完成必须被忽略");
        let finished = p.snapshot(12);
        assert_eq!(finished.state, "done");
        assert_eq!(finished.eta_secs, Some(0));

        let failed = progress_with(7, 100, Duration::from_secs(1));
        assert!(failed.fail(3));
        let failed = failed.snapshot(3);
        assert_eq!(failed.task, 3);
        assert_eq!(failed.done, 7);
        assert_eq!(failed.total, 100);
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.eta_secs, None);
    }

    #[test]
    fn json_line_is_deserializable_and_has_every_contract_field() {
        let p = progress_with(1_234_567, 9_876_543, Duration::from_secs(2));
        let line = p.json_line(7);
        let value: serde_json::Value = serde_json::from_str(&line).expect("进度行必须是合法 JSON");
        let object = value.as_object().expect("进度行必须是 JSON 对象");
        assert_eq!(object.len(), 7, "字段只允许契约里的七个: {line}");
        for key in ["v", "task", "done", "total", "speed", "eta", "state"] {
            assert!(object.contains_key(key), "缺字段 {key}: {line}");
        }
        assert_eq!(value["v"], serde_json::json!(1));
        assert_eq!(value["task"], serde_json::json!(7));
        assert_eq!(value["done"], serde_json::json!(1_234_567));
        assert_eq!(value["total"], serde_json::json!(9_876_543));
        assert!(
            value["speed"].as_u64().is_some(),
            "speed 必须是 u64: {line}"
        );
        assert!(
            value["eta"].as_u64().is_some(),
            "eta 必须是数字或 null: {line}"
        );
        assert_eq!(value["state"], serde_json::json!("running"));

        assert!(p.finish(7));
        let terminal: serde_json::Value =
            serde_json::from_str(&p.json_line(7)).expect("终态行也必须是 JSON");
        assert_eq!(terminal["state"], serde_json::json!("done"));
        assert_eq!(terminal["eta"], serde_json::json!(0));
    }

    #[test]
    fn default_line_text_is_byte_for_byte_stable() {
        let p = progress_with(2 * 1024, 4 * 1024, Duration::from_secs(1));
        assert_eq!(
            p.line().as_deref(),
            Some("[ 2.0 KB / 4.0 KB ]  2.0 KB/s  ETA 00:01")
        );
    }
}
