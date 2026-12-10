//! 多源分配（EPLB 思路的简化版）。
//!
//! 每个源维护一个 ewma 吞吐估计；分配时优先给吞吐最高的源。
//! 连续失败的源会被降权（吞吐按比例衰减），恢复后会自动回升。
//!
//! 在此之上加一层熔断状态机（Closed / Open / HalfOpen）：
//! 连续失败到阈值后短期摘除，冷却到期只放一个探测，探测成功才重新参与分配。
//! EWMA 仍然负责「健康源之间选谁」，状态机只负责「这个源现在能不能被选」。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
/// **默认 1 不是偷懒**：`record_failure` 会立刻把该源的 EWMA 乘 0.5，
/// 多源场景下坏源通常从下一次选源起就不再是最高吞吐 —— 阈值若取 3，
/// 它会在「连续失败」攒够之前就彻底轮不到，熔断器永远不触发。
/// 防抖交给冷却与指数退避（2s -> 4s -> 8s ...），而不是靠拉高阈值。
/// 并发很高、单源同时有多个在飞请求时，可用 `--source-probe-threshold <n>`
/// 把阈值调大。
pub const DEFAULT_PROBE_THRESHOLD: u32 = 1;
/// 首次熔断的基础冷却时长（秒，默认值）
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
    /// HalfOpen 的探测是否已经被某个 worker 领走。
    ///
    /// 状态本身已经在互斥锁里；这个原子标志是第二道闸：
    /// 即便将来把锁拆细，也不会因为并发 `pick_excluding` 把同一个源的探测重复放行。
    probe_in_flight: AtomicBool,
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

    /// 当前吞吐估计最高的源下标；**全等时按轮转依次返回**。
    ///
    /// 空池返回 0（历史契约，调用方靠 `url_of` 报"源不存在"）。
    pub fn pick(&self) -> usize {
        self.pick_excluding(&[]).unwrap_or(0)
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
    pub fn pick_excluding(&self, skip: &[usize]) -> Option<usize> {
        self.pick_excluding_at(skip, Instant::now())
    }

    /// `pick_excluding` 的可注入时钟版本。
    ///
    /// 单测用显式 `now` 推进冷却，避免 sleep 把状态机测试变成慢测试。
    fn pick_excluding_at(&self, skip: &[usize], now: Instant) -> Option<usize> {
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
                eprintln!("[*] 源 {}: HalfOpen 放行探测", g[i].url);
                return Some(i);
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
        best
    }

    pub fn url_of(&self, idx: usize) -> Option<String> {
        let g = self.sources.lock().ok()?;
        g.get(idx).map(|s| s.url.clone())
    }

    /// 记录一次成功：更新该源的 ewma 吞吐；若这是 HalfOpen 的探测，回到 Closed。
    pub fn record_success(&self, idx: usize, bytes: u64, secs: f64) {
        let mut g = self.lock_sources();
        if let Some(s) = g.get_mut(idx) {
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
    pub fn record_failure(&self, idx: usize) {
        self.record_failure_at(idx, Instant::now())
    }

    /// `record_failure` 的可注入时钟版本（单测用）。
    fn record_failure_at(&self, idx: usize, now: Instant) {
        let mut g = self.lock_sources();
        let Some(s) = g.get_mut(idx) else {
            return;
        };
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

    #[test]
    fn initial_pick_is_first() {
        let p = pool();
        assert_eq!(p.len(), 2);
        assert_eq!(p.pick(), 0);
    }

    #[test]
    fn faster_source_gets_picked() {
        let p = pool();
        // b 报 100 MB/s，a 报 1 MB/s
        p.record_success(1, 100 * 1048576, 1.0);
        p.record_success(0, 1048576, 1.0);
        // 反复采样，让 ewma 收敛
        for _ in 0..5 {
            p.record_success(1, 100 * 1048576, 1.0);
            p.record_success(0, 1048576, 1.0);
        }
        assert_eq!(p.pick(), 1, "应该挑更快的 b");
    }

    #[test]
    fn failure_penalizes() {
        let p = pool_ewma_only();
        p.record_success(0, 50 * 1048576, 1.0);
        for _ in 0..3 {
            p.record_failure(0);
        }
        // a 被压下去后，b（初始值）应该胜出
        assert_eq!(p.pick(), 1);
    }

    #[test]
    fn penalty_has_floor() {
        let p = pool_ewma_only();
        for _ in 0..50 {
            p.record_failure(0);
        }
        let snap = p.snapshot();
        assert!(snap[0].1 > 0.0, "吞吐下限不该归零");
    }

    #[test]
    fn success_restores() {
        let p = pool_ewma_only();
        for _ in 0..5 {
            p.record_failure(0);
        }
        let low = p.snapshot()[0].1;
        for _ in 0..5 {
            p.record_success(0, 100 * 1048576, 1.0);
        }
        let high = p.snapshot()[0].1;
        assert!(high > low, "成功后应恢复: {low} -> {high}");
    }

    #[test]
    fn stats_track_success_pieces_and_bytes() {
        let p = pool();
        p.record_success(0, 100, 1.0);
        p.record_success(0, 50, 1.0);
        let stats = p.stats();
        assert_eq!(stats[0].pieces, 2);
        assert_eq!(stats[0].bytes, 150);
        assert!(stats[0].ewma_bps > 0.0);
        // 失败只影响调度权重，不该冒充成功片
        p.record_failure(0);
        assert_eq!(p.stats()[0].pieces, 2);
    }

    #[test]
    fn empty_pool_is_safe() {
        let p = SourcePool::new(&[]);
        assert!(p.is_empty());
        assert_eq!(p.pick(), 0);
        assert!(p.url_of(0).is_none());
    }

    #[test]
    fn pick_rotates_when_all_equal() {
        let p = pool3();
        // 全等时必须依次 0→1→2 循环。**断言完整序列**：只断言"落在 0..3 内"恒真，等于没测
        let got: Vec<usize> = (0..6).map(|_| p.pick()).collect();
        assert_eq!(got, vec![0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn pick_prefers_higher_ewma() {
        let p = pool();
        // 把 b 抬成唯一最大（100 MB/s 采样 5 次 ⇒ ~35 MB/s，其余仍是 8 MB/s）
        for _ in 0..5 {
            p.record_success(1, 100 * 1048576, 1.0);
        }
        // 严格最大时，无论游标停在哪、连续调多少次都该选中它
        for _ in 0..5 {
            assert_eq!(p.pick(), 1, "唯一最大源应被稳定选中，与游标位置无关");
        }
    }

    #[test]
    fn pick_handles_empty_pool() {
        let p = SourcePool::new(&[]);
        assert_eq!(p.pick(), 0, "空池应返回 0 而不是 panic");
        assert_eq!(p.pick(), 0, "第二次同样安全");
        // pick() 现在委托给它，空池的 None 分支也要真跑到
        assert_eq!(p.pick_excluding(&[]), None, "空池没有可选源，应返回 None");
    }

    #[test]
    fn pick_excluding_skips_listed() {
        let p = pool3();
        // 3 源全等、排除 0：结果只能在 {1,2}，且两个都得用上（否则等于换个恒真断言）
        let got: Vec<usize> = (0..6).map(|_| p.pick_excluding(&[0]).unwrap()).collect();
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
            p.record_success(2, 100 * 1048576, 1.0);
        }
        for _ in 0..5 {
            assert_eq!(
                p.pick_excluding(&[0]),
                Some(2),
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
        p.record_failure_at(0, t0);
        p.record_failure_at(0, t0);
        assert_eq!(phase(&p, 0), SourcePhase::Closed, "未到阈值不能熔断");
        p.record_failure_at(0, t0);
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
        p.record_failure_at(0, t0);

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
            Some(0),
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
        p.record_failure_at(0, t0);
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
            Some(0)
        );

        p.record_success(0, 100 * 1048576, 1.0);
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
                Some(0)
            );
        }
    }

    /// ④ 探测失败回 Open，退避翻倍（2s -> 4s -> 8s）。
    #[test]
    fn probe_failure_reopens_with_doubled_backoff() {
        let base = Duration::from_secs(2);
        let p = SourcePool::with_config(&["https://a.example/f".to_string()], 1, base);
        let t0 = Instant::now();
        p.record_failure_at(0, t0);
        assert_eq!(p.pick_excluding_at(&[], t0 + base), Some(0));

        p.record_failure_at(0, t0 + base);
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
            Some(0)
        );

        p.record_failure_at(0, t0 + base + Duration::from_secs(4));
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
        p.record_failure_at(0, t0);
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(p.pick_excluding_at(&[], t1), Some(0));
        p.record_failure_at(0, t1);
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
        p.record_failure_at(0, t0);
        for _ in 0..6 {
            assert_eq!(
                p.pick_excluding_at(&[], t0 + Duration::from_secs(1)),
                Some(1),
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
        p.record_failure_at(0, t0);
        assert_eq!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2)),
            Some(0),
            "到期后应优先探测坏源"
        );
        for _ in 0..4 {
            assert_eq!(
                p.pick_excluding_at(&[], t0 + Duration::from_secs(3)),
                Some(1),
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
        p.record_failure_at(0, t0);
        let at = t0 + Duration::from_secs(2);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || p.pick_excluding_at(&[], at))
            })
            .collect();
        let got: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            got.iter().filter(|x| **x == Some(0)).count(),
            1,
            "探测只能放行一次: {got:?}"
        );
        assert_eq!(
            got.iter().filter(|x| **x == Some(1)).count(),
            7,
            "其余请求应走健康源: {got:?}"
        );
    }

    /// ⑤ 全健康时选源顺序与改动前逐字一致（显式 now 不应改变任何结果）。
    #[test]
    fn healthy_pick_order_is_unchanged() {
        let p = pool3();
        let now = Instant::now();
        let got: Vec<usize> = (0..6)
            .map(|_| p.pick_excluding_at(&[], now).unwrap())
            .collect();
        assert_eq!(
            got,
            vec![0, 1, 2, 0, 1, 2],
            "全健康时选源顺序必须与改动前一致"
        );

        let p2 = pool3();
        let via_now: Vec<usize> = (0..6).map(|_| p2.pick()).collect();
        assert_eq!(via_now, got, "真实时钟与显式 now 在全 Closed 时不应有差异");
    }
}
