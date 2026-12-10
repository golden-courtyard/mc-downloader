//! 多源分配（EPLB 思路的简化版）。
//!
//! 每个源维护一个 ewma 吞吐估计；分配时优先给吞吐最高的源。
//! 连续失败的源会被降权（吞吐按比例衰减），恢复后会自动回升。
//!
//! 在此之上加一层熔断状态机（Closed / Open / HalfOpen）：
//! 连续失败到阈值后短期摘除，冷却到期只放一个探测，探测成功才重新参与分配。
//! EWMA 仍然负责「健康源之间选谁」，状态机只负责「这个源现在能不能被选」。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// ewma 平滑系数（越大越灵敏）
const ALPHA: f64 = 0.3;
/// 初始吞吐估计（MB/s），给所有源一个相同的起点
const INITIAL_BPS: f64 = 8.0 * 1024.0 * 1024.0;
/// 失败一次，吞吐估计乘这个系数
const FAIL_PENALTY: f64 = 0.5;
/// 吞吐下限，避免被压到 0 后永不复用
const MIN_BPS: f64 = 64.0 * 1024.0;

/// 连续失败多少次后熔断（默认值）。
///
/// **默认值未实测，待 #32**。不要把「阈值 3 永远触发不了」当定理：单源并发在飞
/// 请求很多时，坏源可能在 EWMA 降到非最高前积累更多失败，阈值 3 也可能触发。
/// 防抖现阶段仍交给冷却与指数退避（2s -> 4s -> 8s ...）。
pub const DEFAULT_PROBE_THRESHOLD: u32 = 1;
/// 首次熔断的基础冷却时长（秒，默认值）。**未实测，待 #32**。
pub const DEFAULT_COOLDOWN_SECS: u64 = 2;
/// 指数退避的冷却上限
const MAX_COOLDOWN: Duration = Duration::from_secs(60);

/// 一个源的熔断状态。三态互斥，由 `SourcePool::sources` 的互斥锁保护。
///
/// - `Closed`：正常参与调度；
/// - `Open { until }`：冷却中，不参与调度；
/// - `HalfOpen`：冷却到期，允许放行**一个**探测。
///
/// `Open` 只带 `until`；退避时长存在 `SourceState::backoff`，
/// 因为探测失败时要把它翻倍，而翻倍发生在离开 `Open` 之后。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourcePhase {
    Closed,
    Open { until: Instant },
    HalfOpen,
}

/// 一个源在一次分片池里的累计统计。`summary` 模块只读这个结构，不碰 URL 的展示。
#[derive(Debug, Clone)]
pub struct SourceStat {
    pub url: String,
    pub ewma_bps: f64,
    pub pieces: u64,
    pub bytes: u64,
}

#[derive(Debug)]
struct SourceState {
    url: String,
    ewma_bps: f64,
    fail_streak: u32,
    used: u64,
    bytes: u64,
    phase: SourcePhase,
    /// 当前这一轮熔断使用的冷却时长；Closed 时等于基础冷却。
    backoff: Duration,
    /// 当前选源令牌。每次放行 HalfOpen 探测时递增；旧请求携带旧 epoch 返回时，
    /// `record_*` 必须整个忽略，不能让它冒充探测结果。
    epoch: u64,
    /// HalfOpen 的探测是否已经被某个 worker 领走。
    ///
    /// 状态本身已经在互斥锁里；这个原子标志是第二道闸：
    /// 即便将来把锁拆细，也不会因为并发 `pick_excluding` 把同一个源的探测重复放行。
    probe_in_flight: AtomicBool,
}

/// HalfOpen 探测权的 RAII 守卫。
///
/// 成功路径调用 [`settle`](Self::settle) 表示结果已经处理；其余路径（包括
/// `RangeUnsupported` 早退、任务 abort、panic）在 `Drop` 时释放探测权。
/// `epoch` 防止旧守卫清掉后续新探测的权。
#[derive(Debug)]
pub struct ProbeGuard {
    pool: Weak<SourcePool>,
    idx: usize,
    epoch: u64,
    settled: bool,
}

impl ProbeGuard {
    /// 结果已由 `record_success` / `record_failure` 处理，Drop 不再释放。
    pub fn settle(mut self) {
        self.settled = true;
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Some(pool) = self.pool.upgrade() {
            pool.release_probe(self.idx, self.epoch);
        }
    }
}

#[derive(Debug)]
pub struct SourcePool {
    sources: Mutex<Vec<SourceState>>,
    /// 轮转游标：所有源吞吐全等时用它把分配摊开。
    ///
    /// 没有它 `pick()` 会恒返回 0 —— 所有源起点都是 `INITIAL_BPS`、比较又是严格 `>`，
    /// 谁都不超过下标 0，多源就等价单源（2026-10-28 修的就是这个）。
    cursor: AtomicUsize,
    /// 连续失败达到这个次数进入 `Open`（0 按 1 处理）。
    probe_threshold: u32,
    /// 首次熔断的冷却时长；探测失败按 2 倍退避，封顶 `MAX_COOLDOWN`。
    base_cooldown: Duration,
}

impl SourcePool {
    pub fn new(mirrors: &[String]) -> Self {
        Self::with_config(
            mirrors,
            DEFAULT_PROBE_THRESHOLD,
            Duration::from_secs(DEFAULT_COOLDOWN_SECS),
        )
    }

    /// 带熔断参数的构造：阈值沿用 `fail_streak`，冷却按指数退避。
    pub fn with_config(mirrors: &[String], probe_threshold: u32, base_cooldown: Duration) -> Self {
        // 0 次失败就熔断没有意义，也会让 `fail_streak >= threshold` 永远成立；
        // 统一夹到 1，让「第一次失败即熔断」成为显式选择而不是意外。
        let probe_threshold = probe_threshold.max(1);
        let base_cooldown = base_cooldown.min(MAX_COOLDOWN);
        let list = mirrors
            .iter()
            .map(|u| SourceState {
                url: u.clone(),
                ewma_bps: INITIAL_BPS,
                fail_streak: 0,
                used: 0,
                bytes: 0,
                phase: SourcePhase::Closed,
                backoff: base_cooldown,
                epoch: 0,
                probe_in_flight: AtomicBool::new(false),
            })
            .collect();
        Self {
            sources: Mutex::new(list),
            cursor: AtomicUsize::new(0),
            probe_threshold,
            base_cooldown,
        }
    }

    fn lock_sources(&self) -> std::sync::MutexGuard<'_, Vec<SourceState>> {
        match self.sources.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    pub fn len(&self) -> usize {
        self.sources.lock().map(|s| s.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前吞吐估计最高的源下标与 epoch；**全等时按轮转依次返回**。
    ///
    /// 空池返回 `(0, 0)`（历史下标契约，调用方靠 `url_of` 报"源不存在"）。
    pub fn pick(&self) -> (usize, u64) {
        self.pick_excluding(&[]).unwrap_or((0, 0))
    }

    /// 在**未被排除**的源里选：同一套规则（游标轮转 + 全扫描取最大）。
    ///
    /// 扫描从游标位置开始、扫完一整圈，取遇到的第一个最大值：
    /// - 某个源严格最大 ⇒ 无论从哪开始都会在那一圈被选中（全扫描保证）
    /// - 剩下的全部相等 ⇒ 谁都不严格大于起点，返回起点（未被排除的那个）⇒ 天然轮流
    /// - 全部被排除 / 空池 ⇒ `None`
    ///
    /// 熔断只影响「能不能被选」：`Open` 不参与；`HalfOpen` 到期后优先放行
    /// **一个**探测（原子标志保证并发下也只放一个）。全部 `Closed` 时，
    /// 下面的扫描与改动前逐字一致。
    pub fn pick_excluding(&self, skip: &[usize]) -> Option<(usize, u64)> {
        self.pick_excluding_at(skip, Instant::now())
    }

    /// `pick_excluding` 的可注入时钟版本。
    ///
    /// 单测用显式 `now` 推进冷却，避免 sleep 把状态机测试变成慢测试。
    fn pick_excluding_at(&self, skip: &[usize], now: Instant) -> Option<(usize, u64)> {
        let mut g = self.lock_sources();
        let n = g.len();
        if n == 0 {
            return None;
        }

        // 冷却到期：Open -> HalfOpen。对所有源都做（即使本次被 skip）——
        // 状态推进只依赖时间，不依赖「这次有没有被选中」。
        for s in g.iter_mut() {
            if let SourcePhase::Open { until } = s.phase
                && now >= until
            {
                s.phase = SourcePhase::HalfOpen;
                s.probe_in_flight.store(false, Ordering::Release);
                eprintln!("[*] 源 {}: Open -> HalfOpen（冷却结束）", s.url);
            }
        }

        // 每次 pick 只推进一格游标：没有探测时，这条路径必须与改动前完全同序。
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % n;

        // HalfOpen 的探测优先。为什么不让它按 EWMA 排队：坏源被降权后
        // 永远比健康源慢，按吞吐排序就永远轮不到它，等于「从不恢复」。
        // `compare_exchange(false -> true)` 是并发闸门：同一个源最多放一个探测。
        for k in 0..n {
            let i = (start + k) % n;
            if skip.contains(&i) || g[i].phase != SourcePhase::HalfOpen {
                continue;
            }
            if g[i]
                .probe_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                g[i].epoch = g[i].epoch.wrapping_add(1);
                let epoch = g[i].epoch;
                eprintln!("[*] 源 {}: HalfOpen 放行探测（epoch {epoch}）", g[i].url);
                return Some((i, epoch));
            }
        }

        // 没有待探测的源：沿用原来的扫描规则，只把非 Closed 排除。
        // 必须扫完一整圈，**不能"找到更大的就 break"** —— 提前退会破坏轮转。
        let mut best: Option<usize> = None;
        for k in 0..n {
            let i = (start + k) % n;
            if skip.contains(&i) || g[i].phase != SourcePhase::Closed {
                continue;
            }
            match best {
                None => best = Some(i),
                Some(b) if g[i].ewma_bps > g[b].ewma_bps => best = Some(i),
                _ => {}
            }
        }
        best.map(|i| (i, g[i].epoch))
    }

    /// 为一次选源创建 RAII 探测权守卫。
    ///
    /// 对普通 Closed 选源也安全：Drop 时只有 `phase == HalfOpen` 且 epoch 与
    /// `probe_in_flight` 对得上，才会释放。真正的探测权由 `pick_excluding` 领取。
    pub fn probe_guard(self: &Arc<Self>, idx: usize, epoch: u64) -> ProbeGuard {
        ProbeGuard {
            pool: Arc::downgrade(self),
            idx,
            epoch,
            settled: false,
        }
    }

    /// Drop 路径：只释放当前 epoch 的 HalfOpen 探测权。
    fn release_probe(&self, idx: usize, epoch: u64) {
        let mut g = self.lock_sources();
        let Some(s) = g.get_mut(idx) else {
            return;
        };
        if s.phase == SourcePhase::HalfOpen
            && s.epoch == epoch
            && s.probe_in_flight.load(Ordering::Acquire)
        {
            s.probe_in_flight.store(false, Ordering::Release);
            eprintln!(
                "[*] 源 {}: HalfOpen 探测未结算，释放探测权（epoch {epoch}）",
                s.url
            );
        }
    }

    pub fn url_of(&self, idx: usize) -> Option<String> {
        let g = self.sources.lock().ok()?;
        g.get(idx).map(|s| s.url.clone())
    }

    /// 记录一次成功：更新该源的 ewma 吞吐；若这是 HalfOpen 的探测，回到 Closed。
    ///
    /// `epoch` 不匹配表示结果来自探测放行前的旧请求，必须整个忽略。
    pub fn record_success(&self, idx: usize, epoch: u64, bytes: u64, secs: f64) {
        let mut g = self.lock_sources();
        if let Some(s) = g.get_mut(idx) {
            if s.epoch != epoch {
                return;
            }
            s.used += 1;
            s.bytes = s.bytes.saturating_add(bytes);
            s.fail_streak = 0;
            if secs > 0.0 {
                let sample = bytes as f64 / secs;
                s.ewma_bps = if s.ewma_bps <= 0.0 {
                    sample
                } else {
                    ALPHA * sample + (1.0 - ALPHA) * s.ewma_bps
                };
                if s.ewma_bps < MIN_BPS {
                    s.ewma_bps = MIN_BPS;
                }
            }
            // 只有「探测在飞」的 HalfOpen 成功才算真正恢复。
            // Open 状态下迟到的成功不能关闸：它可能是开闸前就发出的请求，
            // 不能拿它抵消刚刚达成的「连续失败」结论。
            if s.phase == SourcePhase::HalfOpen && s.probe_in_flight.load(Ordering::Acquire) {
                s.phase = SourcePhase::Closed;
                s.backoff = self.base_cooldown;
                s.probe_in_flight.store(false, Ordering::Release);
                eprintln!("[*] 源 {}: HalfOpen -> Closed（探测成功）", s.url);
            }
        }
    }

    /// 记录一次失败：降权；连续失败到阈值进 `Open`；探测失败则退避翻倍。
    ///
    /// `epoch` 不匹配表示结果来自探测放行前的旧请求，必须整个忽略。
    pub fn record_failure(&self, idx: usize, epoch: u64) {
        self.record_failure_at(idx, epoch, Instant::now())
    }

    /// `record_failure` 的可注入时钟版本（单测用）。
    fn record_failure_at(&self, idx: usize, epoch: u64, now: Instant) {
        let mut g = self.lock_sources();
        let Some(s) = g.get_mut(idx) else {
            return;
        };
        if s.epoch != epoch {
            return;
        }
        s.fail_streak += 1;
        s.ewma_bps = (s.ewma_bps * FAIL_PENALTY).max(MIN_BPS);

        match s.phase {
            SourcePhase::Closed => {
                if s.fail_streak >= self.probe_threshold {
                    s.backoff = self.base_cooldown;
                    s.phase = SourcePhase::Open {
                        until: now + s.backoff,
                    };
                    s.probe_in_flight.store(false, Ordering::Release);
                    eprintln!(
                        "[*] 源 {}: Closed -> Open（连续失败 {} 次，冷却 {:.1}s）",
                        s.url,
                        s.fail_streak,
                        s.backoff.as_secs_f64()
                    );
                }
            }
            SourcePhase::HalfOpen if s.probe_in_flight.load(Ordering::Acquire) => {
                // 探测失败：退避翻倍（2s -> 4s -> 8s ...），封顶 60s。
                let next = s.backoff.saturating_mul(2).min(MAX_COOLDOWN);
                s.backoff = next;
                s.phase = SourcePhase::Open { until: now + next };
                s.probe_in_flight.store(false, Ordering::Release);
                eprintln!(
                    "[*] 源 {}: HalfOpen -> Open（探测失败，冷却 {:.1}s）",
                    s.url,
                    s.backoff.as_secs_f64()
                );
            }
            // 不是探测的迟到失败（或源已经在 Open）：不改状态机，
            // 避免把已经排定的探测时间打乱。EWMA 降权仍然生效。
            SourcePhase::HalfOpen | SourcePhase::Open { .. } => {}
        }
    }

    /// 给运行摘要用的快照：成功片数、累计字节与 ewma。
    #[cfg(test)]
    pub(crate) fn fail_streak_for_test(&self, idx: usize) -> u32 {
        self.sources
            .lock()
            .ok()
            .and_then(|g| g.get(idx).map(|s| s.fail_streak))
            .unwrap_or(0)
    }

    pub fn stats(&self) -> Vec<SourceStat> {
        let g = self.lock_sources();
        g.iter()
            .map(|s| SourceStat {
                url: s.url.clone(),
                ewma_bps: s.ewma_bps,
                pieces: s.used,
                bytes: s.bytes,
            })
            .collect()
    }

    /// 调试用：当前的源与吞吐估计
    pub fn snapshot(&self) -> Vec<(String, f64, u64)> {
        let g = self.lock_sources();
        g.iter()
            .map(|s| (s.url.clone(), s.ewma_bps / 1048576.0, s.used))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn pool() -> SourcePool {
        SourcePool::new(&[
            "https://a.example/f".to_string(),
            "https://b.example/f".to_string(),
        ])
    }

    /// 只测 EWMA 的池：把熔断阈值调高，避免失败降权用例被状态机提前摘源。
    fn pool_ewma_only() -> SourcePool {
        SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            100,
            Duration::from_secs(2),
        )
    }

    fn pool3() -> SourcePool {
        SourcePool::new(&[
            "https://a.example/f".to_string(),
            "https://b.example/f".to_string(),
            "https://c.example/f".to_string(),
        ])
    }

    fn phase(p: &SourcePool, idx: usize) -> SourcePhase {
        let g = match p.sources.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g[idx].phase
    }

    fn backoff(p: &SourcePool, idx: usize) -> Duration {
        let g = match p.sources.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g[idx].backoff
    }

    fn probe_in_flight(p: &SourcePool, idx: usize) -> bool {
        let g = match p.sources.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g[idx].probe_in_flight.load(Ordering::Acquire)
    }

    #[test]
    fn initial_pick_is_first() {
        let p = pool();
        assert_eq!(p.len(), 2);
        assert_eq!(p.pick().0, 0);
    }

    #[test]
    fn faster_source_gets_picked() {
        let p = pool();
        // b 报 100 MB/s，a 报 1 MB/s
        p.record_success(1, 0, 100 * 1048576, 1.0);
        p.record_success(0, 0, 1048576, 1.0);
        // 反复采样，让 ewma 收敛
        for _ in 0..5 {
            p.record_success(1, 0, 100 * 1048576, 1.0);
            p.record_success(0, 0, 1048576, 1.0);
        }
        assert_eq!(p.pick().0, 1, "应该挑更快的 b");
    }

    #[test]
    fn failure_penalizes() {
        let p = pool_ewma_only();
        p.record_success(0, 0, 50 * 1048576, 1.0);
        for _ in 0..3 {
            p.record_failure(0, 0);
        }
        // a 被压下去后，b（初始值）应该胜出
        assert_eq!(p.pick().0, 1);
    }

    #[test]
    fn penalty_has_floor() {
        let p = pool_ewma_only();
        for _ in 0..50 {
            p.record_failure(0, 0);
        }
        let snap = p.snapshot();
        assert!(snap[0].1 > 0.0, "吞吐下限不该归零");
    }

    #[test]
    fn success_restores() {
        let p = pool_ewma_only();
        for _ in 0..5 {
            p.record_failure(0, 0);
        }
        let low = p.snapshot()[0].1;
        for _ in 0..5 {
            p.record_success(0, 0, 100 * 1048576, 1.0);
        }
        let high = p.snapshot()[0].1;
        assert!(high > low, "成功后应恢复: {low} -> {high}");
    }

    #[test]
    fn stats_track_success_pieces_and_bytes() {
        let p = pool();
        p.record_success(0, 0, 100, 1.0);
        p.record_success(0, 0, 50, 1.0);
        let stats = p.stats();
        assert_eq!(stats[0].pieces, 2);
        assert_eq!(stats[0].bytes, 150);
        assert!(stats[0].ewma_bps > 0.0);
        // 失败只影响调度权重，不该冒充成功片
        p.record_failure(0, 0);
        assert_eq!(p.stats()[0].pieces, 2);
    }

    #[test]
    fn empty_pool_is_safe() {
        let p = SourcePool::new(&[]);
        assert!(p.is_empty());
        assert_eq!(p.pick().0, 0);
        assert!(p.url_of(0).is_none());
    }

    #[test]
    fn pick_rotates_when_all_equal() {
        let p = pool3();
        // 全等时必须依次 0→1→2 循环。**断言完整序列**：只断言"落在 0..3 内"恒真，等于没测
        let got: Vec<usize> = (0..6).map(|_| p.pick().0).collect();
        assert_eq!(got, vec![0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn pick_prefers_higher_ewma() {
        let p = pool();
        // 把 b 抬成唯一最大（100 MB/s 采样 5 次 ⇒ ~35 MB/s，其余仍是 8 MB/s）
        for _ in 0..5 {
            p.record_success(1, 0, 100 * 1048576, 1.0);
        }
        // 严格最大时，无论游标停在哪、连续调多少次都该选中它
        for _ in 0..5 {
            assert_eq!(p.pick().0, 1, "唯一最大源应被稳定选中，与游标位置无关");
        }
    }

    #[test]
    fn pick_handles_empty_pool() {
        let p = SourcePool::new(&[]);
        assert_eq!(p.pick().0, 0, "空池应返回 0 而不是 panic");
        assert_eq!(p.pick().0, 0, "第二次同样安全");
        // pick() 现在委托给它，空池的 None 分支也要真跑到
        assert_eq!(p.pick_excluding(&[]), None, "空池没有可选源，应返回 None");
    }

    #[test]
    fn pick_excluding_skips_listed() {
        let p = pool3();
        // 3 源全等、排除 0：结果只能在 {1,2}，且两个都得用上（否则等于换个恒真断言）
        let got: Vec<usize> = (0..6).map(|_| p.pick_excluding(&[0]).unwrap().0).collect();
        assert!(!got.contains(&0), "被排除的 0 不该被选中: {got:?}");
        assert!(got.iter().all(|i| i == &1 || i == &2), "越界: {got:?}");
        assert!(
            got.contains(&1) && got.contains(&2),
            "两个可用源都该轮到: {got:?}"
        );
    }

    #[test]
    fn pick_excluding_returns_none_when_all_skipped() {
        let p = pool3();
        assert_eq!(p.pick_excluding(&[0, 1, 2]), None, "全部排除时无源可选");
    }

    #[test]
    fn pick_excluding_still_prefers_max() {
        let p = pool3();
        // 把 c（下标 2）抬成唯一最大，再排除 a（下标 0）
        for _ in 0..5 {
            p.record_success(2, 0, 100 * 1048576, 1.0);
        }
        for _ in 0..5 {
            assert_eq!(
                p.pick_excluding(&[0]),
                Some((2, 0)),
                "唯一最大源即便被跳过列表绕开也要选它"
            );
        }
    }

    /// ① 连续失败达到阈值进入 Open；未到阈值保持 Closed。
    #[test]
    fn breaker_opens_after_consecutive_failures() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            3,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        p.record_failure_at(0, 0, t0);
        assert_eq!(phase(&p, 0), SourcePhase::Closed, "未到阈值不能熔断");
        p.record_failure_at(0, 0, t0);
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(2)
            },
            "第 3 次连续失败应进入 Open，冷却 2s"
        );
    }

    /// ② 冷却到期进入 HalfOpen，并且同一个源只放行一个探测。
    #[test]
    fn cooldown_expires_into_half_open_and_only_one_probe() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);

        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(1)),
            None,
            "冷却中不该放行"
        );
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(2)
            }
        );
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
            Some((0, 1)),
            "到期后放行一个探测"
        );
        assert_eq!(phase(&p, 0), SourcePhase::HalfOpen);
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
            None,
            "探测在飞时不能再放"
        );
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(30)),
            None,
            "探测在飞再久也不能重复放行"
        );
    }

    /// ③ 探测成功回到 Closed，并清零 fail_streak / 退避。
    #[test]
    fn probe_success_closes_breaker_and_resets() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let (idx, probe_epoch) = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        assert_eq!(idx, 0);
        assert_eq!(probe_epoch, 1);

        p.record_success(idx, probe_epoch, 100 * 1048576, 1.0);
        assert_eq!(phase(&p, 0), SourcePhase::Closed);
        {
            let g = match p.sources.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            assert_eq!(g[0].fail_streak, 0, "成功后失败计数必须清零");
            assert_eq!(
                g[0].backoff,
                Duration::from_secs(2),
                "成功后退避应回到基础值"
            );
        }
        // 恢复后可以持续被选中（不再是一次性的探测）
        for _ in 0..3 {
            assert_eq!(
                p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
                Some((0, probe_epoch))
            );
        }
    }

    /// ④ 探测失败回 Open，退避翻倍（2s -> 4s -> 8s）。
    #[test]
    fn probe_failure_reopens_with_doubled_backoff() {
        let base = Duration::from_secs(2);
        let p = SourcePool::with_config(&["https://a.example/f".to_string()], 1, base);
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let (idx, probe_epoch) = p
            .pick_excluding_at(&[], t0 + base)
            .expect("到期后应放行探测");
        assert_eq!((idx, probe_epoch), (0, 1));

        p.record_failure_at(idx, probe_epoch, t0 + base);
        assert_eq!(backoff(&p, 0), Duration::from_secs(4), "失败后应翻倍");
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + base + Duration::from_secs(4)
            }
        );
        assert_eq!(
            p.pick_excluding_at(&[], t0 + base + Duration::from_secs(3)),
            None,
            "翻倍后 4s 内不放行"
        );
        assert_eq!(
            p.pick_excluding_at(&[], t0 + base + Duration::from_secs(4)),
            Some((0, 2))
        );

        p.record_failure_at(0, 2, t0 + base + Duration::from_secs(4));
        assert_eq!(backoff(&p, 0), Duration::from_secs(8), "第二次失败再翻倍");
    }

    /// 退避封顶 60s。
    #[test]
    fn cooldown_backoff_is_capped_at_60s() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(60),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(p.pick_excluding_at(&[], t1), Some((0, 1)));
        p.record_failure_at(0, 1, t1);
        assert_eq!(backoff(&p, 0), Duration::from_secs(60), "翻倍后应封顶 60s");
    }

    /// Open 的源在冷却期内不会被选中；健康源照常轮转。
    #[test]
    fn open_source_is_not_picked_before_cooldown() {
        let p = SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        for _ in 0..6 {
            assert_eq!(
                p.pick_excluding_at(&[], t0 + Duration::from_secs(1)),
                Some((1, 0)),
                "Open 的 a 不该被选中"
            );
        }
    }

    /// 到期探测优先于健康源：否则 EWMA 永远选健康源，坏源永远不会恢复。
    #[test]
    fn half_open_probe_is_preferred_over_healthy_sources() {
        let p = SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
            Some((0, 1)),
            "到期后应优先探测坏源"
        );
        for _ in 0..4 {
            assert_eq!(
                p.pick_excluding_at(&[], t0 + Duration::from_secs(3)),
                Some((1, 0)),
                "探测在飞时其余请求走健康源"
            );
        }
    }

    /// 并发 pick 下，同一个 HalfOpen 源只能放行一个探测。
    #[test]
    fn only_one_probe_is_released_under_concurrent_picks() {
        let p = Arc::new(SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let at = t0 + Duration::from_secs(2);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || p.pick_excluding_at(&[], at))
            })
            .collect();
        let got: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            got.iter()
                .filter(|x| x.is_some_and(|(idx, _)| idx == 0))
                .count(),
            1,
            "探测只能放行一次: {got:?}"
        );
        assert_eq!(
            got.iter()
                .filter(|x| x.is_some_and(|(idx, _)| idx == 1))
                .count(),
            7,
            "其余请求应走健康源: {got:?}"
        );
    }

    /// 探测放行前发出的旧成功不能把 HalfOpen 提前关回 Closed。
    #[test]
    fn stale_epoch_success_is_ignored() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let (idx, probe_epoch) = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        let ewma_before = p.snapshot()[0].1;

        // epoch 0 属于熔断前/放行探测前的旧请求，必须整个忽略。
        p.record_success(idx, 0, 100 * 1048576, 1.0);

        assert_eq!(phase(&p, idx), SourcePhase::HalfOpen, "旧成功不能提前关闭");
        assert!(probe_in_flight(&p, idx), "旧成功不能释放探测权");
        assert_eq!(p.stats()[idx].pieces, 0, "旧成功不能计入成功片");
        assert_eq!(p.snapshot()[idx].1, ewma_before, "旧成功不能改 EWMA");
        assert_eq!(p.fail_streak_for_test(idx), 1, "旧成功不能改失败计数");

        // 真探测失败仍按 epoch=probe_epoch 生效，证明探测权没有被旧成功污染。
        p.record_failure_at(idx, probe_epoch, t0 + Duration::from_secs(3));
        assert_eq!(backoff(&p, idx), Duration::from_secs(4));
    }

    /// 探测放行前发出的旧失败不能把真实探测误判为失败。
    #[test]
    fn stale_epoch_failure_is_ignored() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let (idx, probe_epoch) = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");

        // epoch 0 的迟到失败不能推进状态机，也不能消耗探测权。
        p.record_failure_at(idx, 0, t0 + Duration::from_secs(3));

        assert_eq!(phase(&p, idx), SourcePhase::HalfOpen, "旧失败不能重开熔断");
        assert!(probe_in_flight(&p, idx), "旧失败不能释放探测权");
        assert_eq!(
            backoff(&p, idx),
            Duration::from_secs(2),
            "旧失败不能翻倍退避"
        );
        assert_eq!(p.fail_streak_for_test(idx), 1, "旧失败不能增加失败计数");

        p.record_failure_at(idx, probe_epoch, t0 + Duration::from_secs(3));
        assert_eq!(
            phase(&p, idx),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(7)
            },
            "真探测失败才进入下一次 Open"
        );
        assert_eq!(backoff(&p, idx), Duration::from_secs(4));
    }

    /// 拿到守卫后直接 Drop（模拟早退 / abort）会释放 HalfOpen 探测权。
    #[test]
    fn probe_guard_drop_releases_probe() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, t0);
        let (idx, epoch) = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        assert!(probe_in_flight(&p, idx));

        let guard = p.probe_guard(idx, epoch);
        drop(guard);

        assert!(
            !probe_in_flight(&p, idx),
            "Drop 未 settle 的守卫应释放探测权"
        );
        let (idx2, epoch2) = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(3))
            .expect("释放后下一次 pick 应重新放行探测");
        assert_eq!(idx2, idx);
        assert!(
            epoch2 > epoch,
            "新探测必须拿到更新的 epoch: {epoch} -> {epoch2}"
        );
    }

    /// ⑤ 全健康时选源顺序与改动前逐字一致（显式 now 不应改变任何结果）。
    #[test]
    fn healthy_pick_order_is_unchanged() {
        let p = pool3();
        let now = Instant::now();
        let got: Vec<usize> = (0..6)
            .map(|_| p.pick_excluding_at(&[], now).unwrap().0)
            .collect();
        assert_eq!(
            got,
            vec![0, 1, 2, 0, 1, 2],
            "全健康时选源顺序必须与改动前一致"
        );

        let p2 = pool3();
        let via_now: Vec<usize> = (0..6).map(|_| p2.pick().0).collect();
        assert_eq!(via_now, got, "真实时钟与显式 now 在全 Closed 时不应有差异");
    }
}
