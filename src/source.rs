//! 多源分配（EPLB 思路的简化版）。
//!
//! 每个源维护一个 ewma 吞吐估计；分配时优先给吞吐最高的源。
//! 连续失败的源会被降权（吞吐按比例衰减），恢复后会自动回升。
//!
//! 在此之上加一层熔断状态机（Closed / Open / HalfOpen）：
//! 连续失败到阈值后短期摘除，冷却到期只放一个探测，探测成功才重新参与分配。
//! EWMA 仍然负责「健康源之间选谁」，状态机只负责「这个源现在能不能被选」。
//!
//! 2026-12-11（#19）：新增 `--source-share auto|off`。
//! - `auto`：按 EWMA 份额分配**在飞请求**，并在读流过程中按字节增量更新 EWMA；
//! - `off`：保留改动前的逐字行为（只按 EWMA 取最大、只在分片完成时采样）。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// ewma 平滑系数（越大越灵敏）
const ALPHA: f64 = 0.3;
/// 未测源的**探索先验**，不是已测量值。
///
/// `auto` 模式下每个源先各试一次；拿到第一个真实样本后，这个值会被样本**直接替换**，
/// 不参与 EWMA 混合。`off` 模式仍按旧行为把它当起点做混合，以保持逐字一致。
const INITIAL_BPS: f64 = 8.0 * 1024.0 * 1024.0;
/// 失败一次，吞吐估计乘这个系数
const FAIL_PENALTY: f64 = 0.5;
/// 吞吐下限，避免被压到 0 后永不复用
const MIN_BPS: f64 = 64.0 * 1024.0;
/// 进度采样的最小时长。低于它多半是「残块 + 微秒级间隔」产生的噪声，
/// 会把 EWMA 推到几百 MiB/s；这种样本直接丢弃，整片完成时还有 `record_success` 兜底。
const MIN_PROGRESS_SECS: f64 = 0.01;
/// 聚合采样窗口：同一源所有连接的字节先攒够这个墙钟窗口再算速率。
///
/// 单连接样本只能反映一条连接的速度；按窗口汇总后才等于「这个源总共跑多快」。
const AGG_WINDOW: Duration = Duration::from_millis(100);

/// 已尝试但还没拿到真实样本时的保守排序值（仅 `auto`）。
///
/// 用 `MIN_BPS` 而不是 `INITIAL_BPS`：让「试过但还没数据」的源排在已有实测样本的源后面。
/// 这正是 #19 根因里「没测过的源 = 8.0 分」的反面。
const UNMEASURED_BPS: f64 = MIN_BPS;

/// 连续失败多少次后熔断（默认值）。
///
/// **已实测（E10b，`docs/reports/quant-report-20261211-e10b-halfopen-multiwave.md`）**：
/// 多波次下阈值 1/2/3 无差别——一次杀源会让多条在飞连接在同一毫秒失败，三条阈值同时跨过。
/// 不要把「阈值 3 永远触发不了」当定理：单源并发在飞请求很多时，坏源可能在 EWMA 降到非最高前
/// 积累更多失败，阈值 3 也可能触发（E10 第一轮与 E10b 都有 `连续失败 3 次` 的原句）。
/// 防抖现阶段仍交给冷却与指数退避（2s -> 4s -> 8s ...）。
pub const DEFAULT_PROBE_THRESHOLD: u32 = 1;
/// 首次熔断的基础冷却时长（秒，默认值）。
///
/// **已实测（E10b）**：2s 在 6/6 轮恢复（1.7–5.0s，中位 2.6s），代价是每轮可能多放一次探测；
/// 5s 在 6 轮里 5 轮「一变即中」，但有一轮首探测落在停源期 → 退避到 10s、该源整段失联。
/// 差别在尾部：2s 的最坏结果是多一次探测，5s 的最坏结果是整段下载失去该源，故保留 2s。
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

/// 一次源失败的类别。
///
/// 只有传输层失败会累计熔断计数；响应格式/长度等协议错误说明源返回了
/// 不符合分片契约的内容，降 EWMA 即可，不能把整批分片都锁死。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFailure {
    Transport,
    Protocol,
}

/// 多源份额分配模式。
///
/// - `Auto`：默认；未测源先探索一次，之后按 EWMA 份额 + 在飞负载选源；
/// - `Off`：与 2026-12-11 之前逐字一致，用于对照和回退。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceShare {
    #[default]
    Auto,
    Off,
}

impl SourceShare {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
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
    /// 本轮是否已被尝试过（pick 到或收到任意 record）。
    ///
    /// `auto` 用它保证每个源先探索一次；试过之后不再享受初始先验。
    measured: bool,
    /// 是否已经有真实字节样本。
    ///
    /// 没有样本时 `auto` 用 `UNMEASURED_BPS` 排序，不让 `INITIAL_BPS` 冒充实测值。
    has_sample: bool,
    /// 当前在飞请求数：pick 时 +1，`SourcePick` Drop 时 -1。
    ///
    /// 与 HalfOpen 的 `probe_in_flight` 是两套计数，别混。
    inflight: usize,
    /// 聚合采样的窗口起点与窗口内字节数。
    ///
    /// `record_progress` 是按连接调用的；把同一源所有连接的增量先攒进这个窗口，
    /// 再除以窗口墙钟，得到的是**单源聚合吞吐**，而不是单连接速率。
    agg_window_start: Instant,
    agg_window_bytes: u64,
    /// 最近一次进度采样的时刻；`record_success` 用它判断本片是否已有聚合样本。
    last_progress: Option<Instant>,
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

/// 一次选源的 RAII 租约：`pick*` 返回时把该源 `inflight` +1，Drop 时 -1。
///
/// 与 [`ProbeGuard`] 分开：`inflight` 统计「这条请求在飞」，`probe_in_flight`
/// 统计「HalfOpen 探测权」。普通 Closed 选源没有探测权，两者生命周期不同。
#[derive(Debug)]
pub struct SourcePick {
    pool: Weak<SourcePool>,
    idx: usize,
    epoch: u64,
}

impl SourcePick {
    pub fn idx(&self) -> usize {
        self.idx
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    fn detached(idx: usize, epoch: u64) -> Self {
        Self {
            pool: Weak::new(),
            idx,
            epoch,
        }
    }
}

impl Drop for SourcePick {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.release_inflight(self.idx);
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
    /// 份额分配模式；`Off` 时选择路径与改动前逐字一致。
    share: SourceShare,
}

impl SourcePool {
    /// 默认构造：`auto` 份额分配。
    pub fn new(mirrors: &[String]) -> Self {
        Self::with_share(
            mirrors,
            DEFAULT_PROBE_THRESHOLD,
            Duration::from_secs(DEFAULT_COOLDOWN_SECS),
            SourceShare::Auto,
        )
    }

    /// 带熔断参数的构造（默认 `auto`）。
    pub fn with_config(mirrors: &[String], probe_threshold: u32, base_cooldown: Duration) -> Self {
        Self::with_share(mirrors, probe_threshold, base_cooldown, SourceShare::Auto)
    }

    /// 完整构造：熔断参数 + 份额模式。
    pub fn with_share(
        mirrors: &[String],
        probe_threshold: u32,
        base_cooldown: Duration,
        share: SourceShare,
    ) -> Self {
        // 0 次失败就熔断没有意义，也会让 `fail_streak >= threshold` 永远成立；
        // 统一夹到 1，让「第一次失败即熔断」成为显式选择而不是意外。
        let probe_threshold = probe_threshold.max(1);
        let base_cooldown = base_cooldown.min(MAX_COOLDOWN);
        let list = mirrors
            .iter()
            .map(|u| SourceState {
                url: u.clone(),
                ewma_bps: INITIAL_BPS,
                measured: false,
                has_sample: false,
                inflight: 0,
                agg_window_start: Instant::now(),
                agg_window_bytes: 0,
                last_progress: None,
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
            share,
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

    /// 当前份额排序下选一个源；返回 RAII 租约（Drop 时释放 inflight）。
    ///
    /// 空池返回 detached `(0, 0)`（历史下标契约，调用方靠 `url_of` 报"源不存在"）。
    pub fn pick(self: &Arc<Self>) -> SourcePick {
        self.pick_excluding(&[])
            .unwrap_or_else(|| SourcePick::detached(0, 0))
    }

    /// 在**未被排除**的源里选。
    ///
    /// `auto`：先保证未测源各试一次，之后按 EWMA 份额与在飞负载选；
    /// `off`：与改动前逐字一致的「全扫描取最大 + 游标轮转」。
    ///
    /// 熔断只影响「能不能被选」：`Open` 不参与；`HalfOpen` 到期后优先放行
    /// **一个**探测。返回的 [`SourcePick`] 在 Drop 时把 inflight -1。
    pub fn pick_excluding(self: &Arc<Self>, skip: &[usize]) -> Option<SourcePick> {
        self.pick_excluding_at(skip, Instant::now())
    }

    /// `pick_excluding` 的可注入时钟版本。
    ///
    /// 单测用显式 `now` 推进冷却，避免 sleep 把状态机测试变成慢测试。
    fn pick_excluding_at(self: &Arc<Self>, skip: &[usize], now: Instant) -> Option<SourcePick> {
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
                // 探测也是一次真实尝试：记 measured 并占用一个 inflight 名额。
                g[i].measured = true;
                Self::begin_inflight(&mut g[i]);
                eprintln!("[*] 源 {}: HalfOpen 放行探测（epoch {epoch}）", g[i].url);
                return Some(SourcePick {
                    pool: Arc::downgrade(self),
                    idx: i,
                    epoch,
                });
            }
        }

        let chosen = match self.share {
            SourceShare::Off => Self::pick_closed_legacy(&g, start, skip),
            SourceShare::Auto => Self::pick_closed_shared(&g, start, skip),
        };
        // 正常路径一个都挑不到时，不能把「全都暂时熔断」直接升级成
        // 「没有可用源」：单源阈值 1 下一次失败就会让整个文件死掉。
        // 此时临时借出冷却最早结束的 Open 源；它仍是 Open，这次结果不会
        // 冒充 HalfOpen 探测，下一次 pick 仍会优先走正常恢复路径。
        let chosen = chosen.or_else(|| {
            let i = Self::pick_open_fallback(&g, skip)?;
            eprintln!("[!] 所有源都在熔断中，临时放行最早恢复的源（{}）", g[i].url);
            Some(i)
        });
        chosen.map(|i| {
            Self::begin_inflight(&mut g[i]);
            g[i].measured = true;
            SourcePick {
                pool: Arc::downgrade(self),
                idx: i,
                epoch: g[i].epoch,
            }
        })
    }

    /// 全池都在熔断时的兜底：从未被 `skip` 的 `Open` 源里取冷却最早结束者。
    ///
    /// 只借用一次，不迁移状态。这样它既不会永久绕过熔断，也不会让单源场景
    /// 因为一次失败而把剩余分片全部判成 `SourcesExhausted`。
    fn pick_open_fallback(g: &[SourceState], skip: &[usize]) -> Option<usize> {
        g.iter()
            .enumerate()
            .filter_map(|(i, s)| match s.phase {
                SourcePhase::Open { until } if !skip.contains(&i) => Some((i, until)),
                _ => None,
            })
            .min_by_key(|&(i, until)| (until, i))
            .map(|(i, _)| i)
    }

    /// 改动前的选源路径：扫完一整圈，取遇到的第一个严格最大值。
    fn pick_closed_legacy(g: &[SourceState], start: usize, skip: &[usize]) -> Option<usize> {
        let n = g.len();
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

    /// `auto` 的选源路径。
    ///
    /// 1. 还有未测源时只从它们里选（每个源在本轮至少被真实尝试一次）；
    /// 2. 否则按 `effective_bps`（无样本的已测源用 `UNMEASURED_BPS`）算目标份额；
    /// 3. 在硬上界 `ceil(2 × target)` 内选**目标缺口**（target - 在飞+1）最大者；
    /// 4. 并列时按游标扫描顺序取第一个，保证健康同速源仍轮转。
    fn pick_closed_shared(g: &[SourceState], start: usize, skip: &[usize]) -> Option<usize> {
        let n = g.len();
        let mut has_untested = false;
        for k in 0..n {
            let i = (start + k) % n;
            if !skip.contains(&i) && g[i].phase == SourcePhase::Closed && !g[i].measured {
                has_untested = true;
                break;
            }
        }

        let mut candidates = Vec::with_capacity(n);
        for k in 0..n {
            let i = (start + k) % n;
            if skip.contains(&i) || g[i].phase != SourcePhase::Closed {
                continue;
            }
            if has_untested && g[i].measured {
                continue;
            }
            candidates.push(i);
        }
        if candidates.is_empty() {
            return None;
        }

        let total_ewma: f64 = candidates.iter().map(|&i| Self::effective_bps(&g[i])).sum();
        let total_inflight: usize = candidates.iter().map(|&i| g[i].inflight).sum();
        let n_after = (total_inflight + 1) as f64;

        let mut best_any: Option<(usize, f64)> = None;
        let mut best_capped: Option<(usize, f64)> = None;
        for &i in &candidates {
            let share = Self::effective_bps(&g[i]) / total_ewma.max(f64::MIN_POSITIVE);
            let target = (share * n_after).max(f64::MIN_POSITIVE);
            let projected = (g[i].inflight + 1) as f64;
            let deficit = target - projected;
            let cap = (2.0 * target).ceil().max(1.0);

            if best_any.is_none_or(|(_, b)| deficit > b) {
                best_any = Some((i, deficit));
            }
            if projected <= cap && best_capped.is_none_or(|(_, b)| deficit > b) {
                best_capped = Some((i, deficit));
            }
        }

        // 理论上硬上界内总有位置；万一全被上界挡住，退回「负载最低」而不是让下载失败。
        let chosen = best_capped.or(best_any).map(|(i, _)| i);
        if std::env::var_os("MC_SOURCE_TRACE").is_some() {
            let mut detail = Vec::new();
            for &i in &candidates {
                let share = Self::effective_bps(&g[i]) / total_ewma.max(f64::MIN_POSITIVE);
                let target = (share * n_after).max(f64::MIN_POSITIVE);
                detail.push(format!(
                    "{i}:if={} cap={:.2}MiB tgt={target:.2} def={:.2}",
                    g[i].inflight,
                    Self::effective_bps(&g[i]) / 1048576.0,
                    target - (g[i].inflight + 1) as f64
                ));
            }
            eprintln!(
                "[trace] pick total_if={total_inflight} n_after={n_after:.0} [{}] -> {chosen:?}",
                detail.join(" | ")
            );
        }
        chosen
    }

    /// 进入一次在飞：从 0 开始时重置聚合窗口，避免把空闲时间算进首个样本。
    fn begin_inflight(s: &mut SourceState) {
        if s.inflight == 0 {
            s.agg_window_start = Instant::now();
            s.agg_window_bytes = 0;
            s.last_progress = None;
        }
        s.inflight += 1;
    }

    /// 排序用的有效吞吐：有真实样本才用 EWMA，否则用保守值。
    fn effective_bps(s: &SourceState) -> f64 {
        if s.has_sample {
            s.ewma_bps.max(MIN_BPS)
        } else {
            UNMEASURED_BPS
        }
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

    /// `SourcePick` Drop 路径：释放一个在飞名额。
    fn release_inflight(&self, idx: usize) {
        let mut g = self.lock_sources();
        if let Some(s) = g.get_mut(idx) {
            s.inflight = s.inflight.saturating_sub(1);
        }
    }

    pub fn url_of(&self, idx: usize) -> Option<String> {
        let g = self.sources.lock().ok()?;
        g.get(idx).map(|s| s.url.clone())
    }

    /// 记录一次成功：更新该源的 ewma 吞吐；若这是 HalfOpen 的探测，回到 Closed。
    /// 读流过程中的增量采样：只更新 EWMA，不动成功片数/字节统计。
    ///
    /// 这是 #19 的主修复：`record_success` 只在整片完成时调用，慢源可能 85s
    /// 一片都没完成却一直保持初始高分。按 256 KiB / 100 ms 提交一次局部增量，
    /// 让「慢」在片完成之前就能被看见。
    ///
    /// `epoch` 规则与 `record_success` 相同：旧请求的增量整条忽略。
    /// `off` 模式直接返回，保证选源行为与改动前逐字一致。
    pub fn record_progress(&self, idx: usize, epoch: u64, bytes_delta: u64, secs: f64) {
        if self.share == SourceShare::Off
            || bytes_delta == 0
            || !secs.is_finite()
            || secs < MIN_PROGRESS_SECS
        {
            return;
        }
        self.record_progress_at(idx, epoch, bytes_delta, Instant::now());
    }

    /// `record_progress` 的可注入时钟版本（单测用）。
    fn record_progress_at(&self, idx: usize, epoch: u64, bytes_delta: u64, now: Instant) {
        let mut g = self.lock_sources();
        let Some(s) = g.get_mut(idx) else {
            return;
        };
        if s.epoch != epoch {
            return;
        }
        s.measured = true;
        s.last_progress = Some(now);
        s.agg_window_bytes = s.agg_window_bytes.saturating_add(bytes_delta);
        let elapsed = now.saturating_duration_since(s.agg_window_start);
        if elapsed < AGG_WINDOW {
            return;
        }
        let sample = s.agg_window_bytes as f64 / elapsed.as_secs_f64();
        if !sample.is_finite() || sample <= 0.0 {
            return;
        }
        s.agg_window_bytes = 0;
        s.agg_window_start = now;
        if s.has_sample {
            s.ewma_bps = ALPHA * sample + (1.0 - ALPHA) * s.ewma_bps;
        } else {
            // 第一个真实样本直接替换探索先验，不把 INITIAL_BPS 混进来。
            s.ewma_bps = sample;
            s.has_sample = true;
        }
        if s.ewma_bps < MIN_BPS {
            s.ewma_bps = MIN_BPS;
        }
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
            s.measured = true;
            s.used += 1;
            s.bytes = s.bytes.saturating_add(bytes);
            s.fail_streak = 0;
            if secs > 0.0 {
                let sample = bytes as f64 / secs;
                if self.share == SourceShare::Off {
                    s.ewma_bps = if s.ewma_bps <= 0.0 {
                        sample
                    } else {
                        ALPHA * sample + (1.0 - ALPHA) * s.ewma_bps
                    };
                } else {
                    // 本片已经有聚合进度样本时，不再用「整片字节 / 整片墙钟」的
                    // 单连接样本二次污染它；小片/无进度样本仍由这里兜底。
                    let recent_progress = s
                        .last_progress
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
                    if !s.has_sample || !recent_progress {
                        if s.has_sample {
                            s.ewma_bps = ALPHA * sample + (1.0 - ALPHA) * s.ewma_bps;
                        } else {
                            s.ewma_bps = sample;
                            s.has_sample = true;
                        }
                    }
                }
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

    /// 记录一次失败：始终降权；只有 `Transport` 失败参与熔断。
    ///
    /// 协议错误（片长/Content-Range/响应编码不符）不是「源连不上」，只降 EWMA；
    /// 否则单源场景一次坏响应就会把唯一源关进 `Open`，后续分片被误报成无源可用。
    /// 连续 `Transport` 失败到阈值进 `Open`；探测失败则退避翻倍。
    ///
    /// `epoch` 不匹配表示结果来自探测放行前的旧请求，必须整个忽略。
    pub fn record_failure(&self, idx: usize, epoch: u64, kind: SourceFailure) {
        self.record_failure_at(idx, epoch, kind, Instant::now())
    }

    /// `record_failure` 的可注入时钟版本（单测用）。
    fn record_failure_at(&self, idx: usize, epoch: u64, kind: SourceFailure, now: Instant) {
        let mut g = self.lock_sources();
        let Some(s) = g.get_mut(idx) else {
            return;
        };
        if s.epoch != epoch {
            return;
        }
        s.measured = true;
        // `auto` 下「还没有任何真实样本」的源先把先验压到下限再惩罚；
        // 否则 8 MiB/s × 0.5 仍然会压过真实慢源。`off` 保留旧公式。
        s.ewma_bps = if self.share == SourceShare::Auto && !s.has_sample {
            MIN_BPS
        } else {
            (s.ewma_bps * FAIL_PENALTY).max(MIN_BPS)
        };

        // 协议错误只说明这次响应不能用，不能据此推断连接不可达。
        // 保留已有 fail_streak：下一条 Transport 失败仍应在此基础上累计。
        if kind == SourceFailure::Protocol {
            return;
        }
        s.fail_streak += 1;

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
                // `auto` 对外报告聚合容量（份额分配用的就是这个）；`off` 保持旧口径。
                ewma_bps: if self.share == SourceShare::Auto {
                    Self::effective_bps(s)
                } else {
                    s.ewma_bps
                },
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

    fn pool() -> Arc<SourcePool> {
        Arc::new(SourcePool::new(&[
            "https://a.example/f".to_string(),
            "https://b.example/f".to_string(),
        ]))
    }

    /// 旧行为池：`off` 模式 + 高熔断阈值，用于验证 EWMA/失败降权本身。
    fn pool_ewma_only() -> Arc<SourcePool> {
        Arc::new(SourcePool::with_share(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            100,
            Duration::from_secs(2),
            SourceShare::Off,
        ))
    }

    fn pool3() -> Arc<SourcePool> {
        Arc::new(SourcePool::new(&[
            "https://a.example/f".to_string(),
            "https://b.example/f".to_string(),
            "https://c.example/f".to_string(),
        ]))
    }

    fn pool3_off() -> Arc<SourcePool> {
        Arc::new(SourcePool::with_share(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
                "https://c.example/f".to_string(),
            ],
            DEFAULT_PROBE_THRESHOLD,
            Duration::from_secs(DEFAULT_COOLDOWN_SECS),
            SourceShare::Off,
        ))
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

    fn inflight(p: &SourcePool, idx: usize) -> usize {
        let g = match p.sources.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g[idx].inflight
    }

    fn effective(p: &SourcePool, idx: usize) -> f64 {
        let g = match p.sources.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        SourcePool::effective_bps(&g[idx])
    }

    #[test]
    fn initial_pick_is_first() {
        let p = pool();
        assert_eq!(p.len(), 2);
        assert_eq!(p.pick().idx(), 0);
    }

    #[test]
    fn faster_source_gets_picked() {
        let p = pool();
        // b 报 100 MB/s，a 报 1 MB/s；两边都有真实样本 ⇒ 按 EWMA 选 b
        p.record_success(1, 0, 100 * 1048576, 1.0);
        p.record_success(0, 0, 1048576, 1.0);
        for _ in 0..5 {
            p.record_success(1, 0, 100 * 1048576, 1.0);
            p.record_success(0, 0, 1048576, 1.0);
        }
        assert_eq!(p.pick().idx(), 1, "应该挑更快的 b");
    }

    #[test]
    fn failure_penalizes() {
        let p = pool_ewma_only();
        p.record_success(0, 0, 50 * 1048576, 1.0);
        for _ in 0..3 {
            p.record_failure(0, 0, SourceFailure::Transport);
        }
        // off 模式保留旧 EWMA 语义：a 被压下去后，b（初始 8 MiB/s）胜出
        assert_eq!(p.pick().idx(), 1);
    }

    #[test]
    fn penalty_has_floor() {
        let p = pool_ewma_only();
        for _ in 0..50 {
            p.record_failure(0, 0, SourceFailure::Transport);
        }
        let snap = p.snapshot();
        assert!(snap[0].1 > 0.0, "吞吐下限不该归零");
    }

    #[test]
    fn success_restores() {
        let p = pool_ewma_only();
        for _ in 0..5 {
            p.record_failure(0, 0, SourceFailure::Transport);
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
        p.record_failure(0, 0, SourceFailure::Transport);
        assert_eq!(p.stats()[0].pieces, 2);
    }

    #[test]
    fn empty_pool_is_safe() {
        let p = Arc::new(SourcePool::new(&[]));
        assert!(p.is_empty());
        assert_eq!(p.pick().idx(), 0);
        assert!(p.url_of(0).is_none());
    }

    #[test]
    fn pick_rotates_when_all_equal() {
        let p = pool3();
        // 全等时必须依次 0→1→2 循环。**断言完整序列**：只断言"落在 0..3 内"恒真，等于没测
        let got: Vec<usize> = (0..6).map(|_| p.pick().idx()).collect();
        assert_eq!(got, vec![0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn pick_prefers_higher_ewma() {
        let p = pool();
        // 两边都有样本；把 b 抬成唯一最大。
        p.record_success(0, 0, 1048576, 1.0);
        for _ in 0..5 {
            p.record_success(1, 0, 100 * 1048576, 1.0);
        }
        for _ in 0..5 {
            assert_eq!(p.pick().idx(), 1, "唯一最大源应被稳定选中，与游标位置无关");
        }
    }

    #[test]
    fn pick_handles_empty_pool() {
        let p = Arc::new(SourcePool::new(&[]));
        assert_eq!(p.pick().idx(), 0, "空池应返回 0 而不是 panic");
        assert_eq!(p.pick().idx(), 0, "第二次同样安全");
        // pick() 现在委托给它，空池的 None 分支也要真跑到
        assert!(
            p.pick_excluding(&[]).is_none(),
            "空池没有可选源，应返回 None"
        );
    }

    #[test]
    fn pick_excluding_skips_listed() {
        let p = pool3();
        // 3 源全等、排除 0：结果只能在 {1,2}，且两个都得用上（否则等于换个恒真断言）
        let got: Vec<usize> = (0..6)
            .map(|_| p.pick_excluding(&[0]).unwrap().idx())
            .collect();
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
        assert!(p.pick_excluding(&[0, 1, 2]).is_none(), "全部排除时无源可选");
    }

    #[test]
    fn pick_excluding_still_prefers_max() {
        let p = pool3_off();
        // 把 c（下标 2）抬成唯一最大，再排除 a（下标 0）
        for _ in 0..5 {
            p.record_success(2, 0, 100 * 1048576, 1.0);
        }
        for _ in 0..5 {
            let pick = p.pick_excluding(&[0]).expect("排除 a 后仍应有源");
            assert_eq!(pick.idx(), 2, "唯一最大源即便被跳过列表绕开也要选它");
        }
    }

    /// ① 未测源只获得一次探索机会；试过但没样本后不能长期压过已测快源。
    #[test]
    fn untested_source_does_not_keep_initial_advantage() {
        let p = pool();
        // a 已有真实样本 1 MiB/s；b 完全未测（旧代码里它凭 INITIAL_BPS=8 长期领先）。
        p.record_success(0, 0, 1048576, 1.0);

        let explore = p.pick_excluding(&[]).expect("应有源可选");
        assert_eq!(explore.idx(), 1, "未测源应先获得一次探索机会");
        drop(explore);

        // 已经试过一次，但一个字节样本都没有：有效值应回落到 UNMEASURED_BPS。
        assert_eq!(effective(&p, 1), UNMEASURED_BPS);
        let got: Vec<usize> = (0..6)
            .map(|_| p.pick_excluding(&[]).unwrap().idx())
            .collect();
        assert!(
            got.iter().all(|&i| i == 0),
            "未测源不能长期压过已测源: {got:?}"
        );
    }

    /// ② 只到达部分字节、整片还没完成时，EWMA 也必须更新。
    #[test]
    fn progressive_progress_updates_ewma_before_piece_completion() {
        let p = pool();
        let before = p.snapshot()[0].1;
        assert_eq!(before, 8.0, "初始值仍是探索先验");

        // 同一源窗口内累计 256 KiB / 100 ms = 2.5 MiB/s；第一个窗口直接替换先验。
        let t0 = Instant::now();
        p.record_progress_at(0, 0, 128 * 1024, t0);
        p.record_progress_at(0, 0, 128 * 1024, t0 + Duration::from_millis(100));
        let after = p.snapshot()[0].1;
        assert!((after - 2.5).abs() < 0.1, "首个聚合窗口应替换先验: {after}");
        assert_eq!(p.stats()[0].pieces, 0, "进度采样不能冒充完成片");
        assert_eq!(p.stats()[0].bytes, 0, "字节总量只由 record_success 结算");

        // 更慢的后续窗口应把 EWMA 往下拉。
        p.record_progress_at(0, 0, 16 * 1024, t0 + Duration::from_millis(200));
        let slower = p.snapshot()[0].1;
        assert!(slower < after, "慢样本应降低 EWMA: {after} -> {slower}");

        // 旧 epoch 的进度必须整条忽略。
        p.record_progress_at(0, 7, 16 * 1048576, t0 + Duration::from_millis(300));
        assert_eq!(p.snapshot()[0].1, slower, "旧 epoch 不能改 EWMA");
    }

    /// ③ 在飞数受 `ceil(2 × 目标份额)` 硬上界约束。
    #[test]
    fn inflight_is_capped_by_target_share() {
        let p = pool3();
        // 先把三个源都变成已测：3:1:1。
        p.record_success(0, 0, 3 * 1048576, 1.0);
        p.record_success(1, 0, 1048576, 1.0);
        p.record_success(2, 0, 1048576, 1.0);
        // 再把 c 压慢（20 个 100 ms 窗口，每窗 8 KiB ⇒ ~0.08 MiB/s）。
        let mut now = Instant::now();
        for _ in 0..20 {
            now += Duration::from_millis(100);
            p.record_progress_at(2, 0, 8 * 1024, now);
        }

        let mut held = Vec::new();
        let mut counts = [0usize; 3];
        for _ in 0..12 {
            let total_inflight: usize = (0..3).map(|i| inflight(&p, i)).sum();
            let total_ewma: f64 = (0..3).map(|i| effective(&p, i)).sum();
            let pick = p.pick_excluding(&[]).expect("应有源可选");
            let idx = pick.idx();
            let target = effective(&p, idx) / total_ewma * (total_inflight + 1) as f64;
            let cap = (2.0 * target).ceil().max(1.0);
            assert!(
                inflight(&p, idx) as f64 <= cap,
                "源 {idx} 在飞 {} 超过硬上界 {cap}: 目标 {target}",
                inflight(&p, idx)
            );
            counts[idx] += 1;
            held.push(pick);
        }
        assert_eq!(counts.iter().sum::<usize>(), 12);
        assert!(counts[2] <= 1, "慢源不该拿到超过硬上界的连接: {counts:?}");
        assert!(counts[0] >= 8, "快源应承担绝大多数在飞: {counts:?}");
    }

    #[test]
    fn inflight_is_released_when_pick_guard_drops() {
        let p = pool();
        let pick = p.pick_excluding(&[]).expect("应有源可选");
        let idx = pick.idx();
        assert_eq!(inflight(&p, idx), 1);
        drop(pick);
        assert_eq!(inflight(&p, idx), 0, "SourcePick Drop 必须释放在飞名额");
    }

    /// ④ `off` 模式的选源序列与改动前逐字一致。
    #[test]
    fn off_mode_pick_sequence_matches_pre_change() {
        let p = pool3_off();
        let got: Vec<usize> = (0..6).map(|_| p.pick().idx()).collect();
        assert_eq!(got, vec![0, 1, 2, 0, 1, 2], "全等轮转必须与改动前一致");

        // 唯一最大源在 off 模式下应被稳定选中，与游标位置无关。
        for _ in 0..5 {
            p.record_success(1, 0, 100 * 1048576, 1.0);
        }
        for _ in 0..5 {
            assert_eq!(p.pick().idx(), 1);
        }
        for _ in 0..3 {
            assert_eq!(p.pick_excluding(&[0]).unwrap().idx(), 1);
        }
    }

    /// ⑤ 全健康（同速且都已测）的多源仍按游标轮转，不退化成单源。
    #[test]
    fn healthy_multi_source_still_rotates() {
        let p = pool3();
        for i in 0..3 {
            p.record_success(i, 0, 1048576, 1.0);
        }
        let got: Vec<usize> = (0..6).map(|_| p.pick().idx()).collect();
        assert_eq!(got, vec![0, 1, 2, 0, 1, 2], "同速已测源应轮转: {got:?}");

        // 同时持有多条在飞时也要均衡（9 次 ⇒ 每源 3 条）。
        let p2 = pool3();
        for i in 0..3 {
            p2.record_success(i, 0, 1048576, 1.0);
        }
        let mut held = Vec::new();
        let mut counts = [0usize; 3];
        for _ in 0..9 {
            let pick = p2.pick_excluding(&[]).expect("应有源可选");
            counts[pick.idx()] += 1;
            held.push(pick);
        }
        assert_eq!(counts, [3, 3, 3], "同速源的并发展开也必须均衡: {counts:?}");
    }
    #[test]
    fn breaker_opens_after_consecutive_failures() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            3,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        assert_eq!(phase(&p, 0), SourcePhase::Closed, "未到阈值不能熔断");
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(2)
            },
            "第 3 次连续失败应进入 Open，冷却 2s"
        );
    }

    #[test]
    fn protocol_failure_penalizes_ewma_without_opening_breaker() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        let before = p.snapshot()[0].1;

        p.record_failure_at(0, 0, SourceFailure::Protocol, t0);

        assert_eq!(phase(&p, 0), SourcePhase::Closed, "协议错误不能触发熔断");
        assert_eq!(p.fail_streak_for_test(0), 0, "协议错误不能累计连续失败");
        assert!(p.snapshot()[0].1 < before, "协议错误仍应降低 EWMA");
        let pick = p
            .pick_excluding_at(&[], t0)
            .expect("源仍处于 Closed，应能继续服务其它分片");
        assert_eq!((pick.idx(), pick.epoch()), (0, 0));
    }

    #[test]
    fn transport_failure_opens_breaker_at_threshold() {
        let p = SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        );
        let t0 = Instant::now();

        p.record_failure_at(0, 0, SourceFailure::Transport, t0);

        assert_eq!(p.fail_streak_for_test(0), 1);
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(2)
            },
            "Transport 失败到阈值必须触发熔断"
        );
    }

    #[test]
    fn all_open_fallback_picks_earliest_recovery() {
        let p = Arc::new(SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
                "https://c.example/f".to_string(),
            ],
            1,
            Duration::from_secs(10),
        ));
        let t0 = Instant::now();
        // b 最早恢复，a 最晚；兜底不能按下标默认挑 0。
        p.record_failure_at(1, 0, SourceFailure::Transport, t0);
        p.record_failure_at(2, 0, SourceFailure::Transport, t0 + Duration::from_secs(1));
        p.record_failure_at(0, 0, SourceFailure::Transport, t0 + Duration::from_secs(2));

        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(3))
            .expect("全池 Open 时应临时放行最早恢复的源");
        assert_eq!((pick.idx(), pick.epoch()), (1, 0));
        assert_eq!(
            phase(&p, 1),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(10)
            },
            "兜底借用不能迁移 Open 状态"
        );
    }

    #[test]
    fn all_open_fallback_respects_skip() {
        let p = Arc::new(SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
                "https://c.example/f".to_string(),
            ],
            1,
            Duration::from_secs(10),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        p.record_failure_at(1, 0, SourceFailure::Transport, t0 + Duration::from_secs(1));
        p.record_failure_at(2, 0, SourceFailure::Transport, t0 + Duration::from_secs(2));

        let pick = p
            .pick_excluding_at(&[0], t0 + Duration::from_secs(3))
            .expect("最早源被 skip 后应放行次早源");
        assert_eq!(pick.idx(), 1, "兜底也必须尊重 skip");
        drop(pick);
        assert!(
            p.pick_excluding_at(&[0, 1, 2], t0 + Duration::from_secs(3))
                .is_none(),
            "所有 Open 源都被 skip 时不能绕过排除列表"
        );
    }

    /// ② 冷却到期进入 HalfOpen，并且同一个源只放行一个探测。
    #[test]
    fn cooldown_expires_into_half_open_and_only_one_probe() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);

        let fallback = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(1))
            .expect("全池熔断时应临时借出最早恢复的源");
        assert_eq!((fallback.idx(), fallback.epoch()), (0, 0));
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + Duration::from_secs(2)
            },
            "兜底借用不能提前迁移成 HalfOpen"
        );
        drop(fallback);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后放行一个探测");
        assert_eq!((pick.idx(), pick.epoch()), (0, 1));
        assert_eq!(phase(&p, 0), SourcePhase::HalfOpen);
        assert!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(2))
                .is_none(),
            "探测在飞时不能再放"
        );
        assert!(
            p.pick_excluding_at(&[], t0 + Duration::from_secs(30))
                .is_none(),
            "探测在飞再久也不能重复放行"
        );
    }
    /// ③ 探测成功回到 Closed，并清零 fail_streak / 退避。
    #[test]
    fn probe_success_closes_breaker_and_resets() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        let (idx, probe_epoch) = (pick.idx(), pick.epoch());
        drop(pick);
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
            let pick = p
                .pick_excluding_at(&[], t0 + Duration::from_secs(2))
                .expect("恢复后应可再次选中");
            assert_eq!((pick.idx(), pick.epoch()), (0, probe_epoch));
        }
    }

    /// ④ 探测失败回 Open，退避翻倍（2s -> 4s -> 8s）。
    #[test]
    fn probe_failure_reopens_with_doubled_backoff() {
        let base = Duration::from_secs(2);
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            base,
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + base)
            .expect("到期后应放行探测");
        let (idx, probe_epoch) = (pick.idx(), pick.epoch());
        assert_eq!((idx, probe_epoch), (0, 1));

        p.record_failure_at(idx, probe_epoch, SourceFailure::Transport, t0 + base);
        assert_eq!(backoff(&p, 0), Duration::from_secs(4), "失败后应翻倍");
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + base + Duration::from_secs(4)
            }
        );
        let fallback = p
            .pick_excluding_at(&[], t0 + base + Duration::from_secs(3))
            .expect("全池熔断时应临时借出最早恢复的源");
        assert_eq!((fallback.idx(), fallback.epoch()), (0, 1));
        assert_eq!(
            phase(&p, 0),
            SourcePhase::Open {
                until: t0 + base + Duration::from_secs(4)
            },
            "兜底借用不能把退避时间改回去"
        );
        drop(fallback);
        let pick = p
            .pick_excluding_at(&[], t0 + base + Duration::from_secs(4))
            .expect("4s 后应重新放行探测");
        assert_eq!((pick.idx(), pick.epoch()), (0, 2));

        p.record_failure_at(
            0,
            2,
            SourceFailure::Transport,
            t0 + base + Duration::from_secs(4),
        );
        assert_eq!(backoff(&p, 0), Duration::from_secs(8), "第二次失败再翻倍");
    }

    /// 退避封顶 60s。
    #[test]
    fn cooldown_backoff_is_capped_at_60s() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(60),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let t1 = t0 + Duration::from_secs(60);
        let pick = p.pick_excluding_at(&[], t1).expect("60s 到期应放行探测");
        assert_eq!((pick.idx(), pick.epoch()), (0, 1));
        p.record_failure_at(0, 1, SourceFailure::Transport, t1);
        assert_eq!(backoff(&p, 0), Duration::from_secs(60), "翻倍后应封顶 60s");
    }

    /// Open 的源在冷却期内不会被选中；健康源照常轮转。
    #[test]
    fn open_source_is_not_picked_before_cooldown() {
        let p = Arc::new(SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        for _ in 0..6 {
            let pick = p
                .pick_excluding_at(&[], t0 + Duration::from_secs(1))
                .expect("健康源 b 应可选");
            assert_eq!(pick.idx(), 1, "Open 的 a 不该被选中");
            assert_eq!(pick.epoch(), 0);
        }
    }

    /// 到期探测优先于健康源：否则 EWMA 永远选健康源，坏源永远不会恢复。
    #[test]
    fn half_open_probe_is_preferred_over_healthy_sources() {
        let p = Arc::new(SourcePool::with_config(
            &[
                "https://a.example/f".to_string(),
                "https://b.example/f".to_string(),
            ],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应优先探测坏源");
        assert_eq!((pick.idx(), pick.epoch()), (0, 1));
        for _ in 0..4 {
            let pick = p
                .pick_excluding_at(&[], t0 + Duration::from_secs(3))
                .expect("探测在飞时健康源应可选");
            assert_eq!(
                (pick.idx(), pick.epoch()),
                (1, 0),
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
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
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
                .filter(|x| x.as_ref().is_some_and(|p| p.idx() == 0))
                .count(),
            1,
            "探测只能放行一次: {got:?}"
        );
        assert_eq!(
            got.iter()
                .filter(|x| x.as_ref().is_some_and(|p| p.idx() == 1))
                .count(),
            7,
            "其余请求应走健康源: {got:?}"
        );
    }

    /// 探测放行前发出的旧成功不能把 HalfOpen 提前关回 Closed。
    #[test]
    fn stale_epoch_success_is_ignored() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        let (idx, probe_epoch) = (pick.idx(), pick.epoch());
        let ewma_before = p.snapshot()[0].1;

        // epoch 0 属于熔断前/放行探测前的旧请求，必须整个忽略。
        p.record_success(idx, 0, 100 * 1048576, 1.0);

        assert_eq!(phase(&p, idx), SourcePhase::HalfOpen, "旧成功不能提前关闭");
        assert!(probe_in_flight(&p, idx), "旧成功不能释放探测权");
        assert_eq!(p.stats()[idx].pieces, 0, "旧成功不能计入成功片");
        assert_eq!(p.snapshot()[idx].1, ewma_before, "旧成功不能改 EWMA");
        assert_eq!(p.fail_streak_for_test(idx), 1, "旧成功不能改失败计数");

        // 真探测失败仍按 epoch=probe_epoch 生效，证明探测权没有被旧成功污染。
        p.record_failure_at(
            idx,
            probe_epoch,
            SourceFailure::Transport,
            t0 + Duration::from_secs(3),
        );
        assert_eq!(backoff(&p, idx), Duration::from_secs(4));
    }

    /// 探测放行前发出的旧失败不能把真实探测误判为失败。
    #[test]
    fn stale_epoch_failure_is_ignored() {
        let p = Arc::new(SourcePool::with_config(
            &["https://a.example/f".to_string()],
            1,
            Duration::from_secs(2),
        ));
        let t0 = Instant::now();
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        let (idx, probe_epoch) = (pick.idx(), pick.epoch());

        // epoch 0 的迟到失败不能推进状态机，也不能消耗探测权。
        p.record_failure_at(
            idx,
            0,
            SourceFailure::Transport,
            t0 + Duration::from_secs(3),
        );

        assert_eq!(phase(&p, idx), SourcePhase::HalfOpen, "旧失败不能重开熔断");
        assert!(probe_in_flight(&p, idx), "旧失败不能释放探测权");
        assert_eq!(
            backoff(&p, idx),
            Duration::from_secs(2),
            "旧失败不能翻倍退避"
        );
        assert_eq!(p.fail_streak_for_test(idx), 1, "旧失败不能增加失败计数");

        p.record_failure_at(
            idx,
            probe_epoch,
            SourceFailure::Transport,
            t0 + Duration::from_secs(3),
        );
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
        p.record_failure_at(0, 0, SourceFailure::Transport, t0);
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(2))
            .expect("到期后应放行探测");
        let (idx, epoch) = (pick.idx(), pick.epoch());
        drop(pick);
        assert!(probe_in_flight(&p, idx));

        let guard = p.probe_guard(idx, epoch);
        drop(guard);

        assert!(
            !probe_in_flight(&p, idx),
            "Drop 未 settle 的守卫应释放探测权"
        );
        let pick = p
            .pick_excluding_at(&[], t0 + Duration::from_secs(3))
            .expect("释放后下一次 pick 应重新放行探测");
        assert_eq!(pick.idx(), idx);
        assert!(
            pick.epoch() > epoch,
            "新探测必须拿到更新的 epoch: {epoch} -> {}",
            pick.epoch()
        );
    }

    /// 全健康时选源顺序与改动前逐字一致（显式 now 不应改变任何结果）。
    #[test]
    fn healthy_pick_order_is_unchanged() {
        let p = pool3();
        let now = Instant::now();
        let got: Vec<usize> = (0..6)
            .map(|_| p.pick_excluding_at(&[], now).unwrap().idx())
            .collect();
        assert_eq!(
            got,
            vec![0, 1, 2, 0, 1, 2],
            "全健康时选源顺序必须与改动前一致"
        );

        let p2 = pool3();
        let via_now: Vec<usize> = (0..6).map(|_| p2.pick().idx()).collect();
        assert_eq!(via_now, got, "真实时钟与显式 now 在全 Closed 时不应有差异");
    }
}
