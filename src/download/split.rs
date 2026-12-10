use anyhow::{Context, Result};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::piece::{PieceState, PieceTable};
use crate::progress::Progress;
use crate::scheduler::{PieceJob, PieceScheduler};
use crate::source::SourcePool;
use crate::version::Job;

use super::piece::fetch_piece;
use super::transfer::one_stream;
use super::{
    DownloadOpts, PieceCtx, RangeUnsupported, SourcesExhausted, backoff_delay, backoff_seed,
    part_path, sha1_file,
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
    let pool = Arc::new(SourcePool::new(&mirrors));
    let mut summary_pool = crate::summary::watch_pool(pool.clone());
    if mirrors.len() > 1 {
        println!("[*] 多源: {} 个", mirrors.len());
    }

    let sched = Arc::new(PieceScheduler::new());
    // 只排未完成的片段：位图在这里第一次被真正读到
    let jobs: Vec<PieceJob> = table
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
        workers.push(tokio::spawn(async move {
            while let Some(pj) = s.next().await {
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
                loop {
                    let pctx = PieceCtx {
                        client: &c,
                        path: &t,
                        expect_total,
                        stall_secs,
                        pg: &pg,
                        pool: &pool,
                        validators: validators.as_ref(),
                    };
                    match fetch_piece(&pj, &pctx, &mut tried).await {
                        Ok(()) => {
                            tbl.lock().await.mark_done(pj.piece_idx);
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
                    return Err(e);
                }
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
                worker_err = Some(e);
                break;
            }
            Err(join_err) => {
                worker_err = Some(anyhow::anyhow!("分片 worker 异常退出: {join_err}"));
                break;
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
}
