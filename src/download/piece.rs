use anyhow::{Context, Result, bail};
use futures::StreamExt;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

use crate::scheduler::PieceJob;
use crate::source::SourceFailure;

use super::{
    PieceCtx, RangeUnsupported, SourcesExhausted, StallGuard, reject_unrequested_encoding,
};

/// 一片已经通过长度与 Range 校验的响应体。
///
/// 下载和落盘拆开，是为了让写端按 `start` 排队；这个结构只在内存里存在，
/// 不改变 `.part.state` 的任何判据。
pub(super) struct FetchedPiece {
    pub bytes: Vec<u8>,
}

/// 读流过程中的 EWMA 采样间隔：达到任一条件就提交一次局部增量。
///
/// 256 KiB 让大块传输不必等到 100 ms；100 ms 让慢源（每块远小于 256 KiB）
/// 也能在整片完成前暴露真实速率。两者都只是上限，不会为每个 chunk 加锁。
const PROGRESS_SAMPLE_BYTES: u64 = 256 * 1024;
const PROGRESS_SAMPLE_SECS: f64 = 0.1;

/// 把一片写到 `.part` 的指定偏移。
///
/// Windows 没有 `pwrite`，所以每次独立打开句柄再 seek+write。这个函数只负责
/// 一次完整写；排序与队列由调用方控制。
pub(super) async fn write_piece_at(path: &Path, offset: u64, bytes: Vec<u8>) -> Result<()> {
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).open(&p)?;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(&bytes)?;
        Ok(())
    })
    .await?
}

/// 从 416 响应的 `Content-Range: bytes */N` 里取**远端当前长度**（RFC 9110 §14.4）。
///
/// 只认 `*` 形式：`bytes 0-99/1000` 那种是正常 206 的写法，不该出现在 416 里；
/// 真出现了也说明服务器不规范，按"没给"处理（`None`），不要瞎猜。
fn unsatisfied_total(h: &str) -> Option<u64> {
    let (unit, rest) = h.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.split_once('/')?;
    if range.trim() != "*" {
        return None;
    }
    total.trim().parse::<u64>().ok()
}
/// 开区间 `[start, end_excl)` → Range / `Content-Range` 用的闭区间 `(start, end_incl)`。
///
/// **算一次、用两次**：请求头与 `Content-Range` 校验共用这一个换算。
/// 若两处各写一次 `end - 1`，任一侧单独改动都会让**所有**分片被判"区间不符"，
/// 而纯字符串单测发现不了 —— 这是唯一能锁住它的写法。
fn byte_range(start: u64, end_excl: u64) -> (u64, u64) {
    (start, end_excl - 1)
}

/// 校验 `Content-Range` 覆盖的区间与请求的分片一致。
///
/// 为什么需要：只校验 `206` + 长度**抓不到"起点错"**——服务器回了 206、
/// 长度也对，但区间起点不是请求的位置（CDN 缓存错位 / 多源镜像配错 / 代理改写），
/// 数据就会被写到错误偏移上：不报错、文件大小正确、只有 sha1 错，极难查。
///
/// `end_incl` 是**闭区间**终点；调用方传 `pj.end - 1`（`PieceJob.end` 是开区间）。
fn check_content_range(
    header: &str,
    start: u64,
    end_incl: u64,
    expect_total: Option<u64>,
) -> anyhow::Result<()> {
    let raw = header.trim();
    // 单位大小写不敏感（ABNF 字面量如此，`BYTES` 也合法）。
    // `bytes=100-199/1000` 没有空白 ⇒ unit 变成整串 ⇒ 不等于 bytes ⇒ 照样报错。
    let (unit, after_unit) = raw
        .split_once(|c: char| c.is_ascii_whitespace())
        .unwrap_or((raw, ""));
    if !unit.eq_ignore_ascii_case("bytes") {
        bail!("Content-Range 缺少 bytes 单位: {raw}");
    }
    let rest = after_unit.trim_start();
    let (range, total) = rest
        .split_once('/')
        .with_context(|| format!("Content-Range 缺少 `/总长`: {raw}"))?;
    let (s_str, e_str) = range
        .split_once('-')
        .with_context(|| format!("Content-Range 区间缺少 `-`: {raw}"))?;
    let got_start: u64 = s_str
        .trim()
        .parse()
        .with_context(|| format!("Content-Range 起点解析失败: {raw}"))?;
    let got_end: u64 = e_str
        .trim()
        .parse()
        .with_context(|| format!("Content-Range 终点解析失败: {raw}"))?;
    // 总长：格式总是校验；**给了 `expect_total` 才比对**。
    // 之前这里只校验格式（理由是"拿不到权威 file_size、也不该为它改签名"）——
    // 现在调用方（`one_split`）手里真有权威 `size`，所以把比对补上：
    // 远端对象在下载过程中被换掉时，`total` 会变，这一条能直接报「大小变了」，
    // 而不是等到最后全文件 SHA1 失败时让用户去猜"是我算错了还是源站换了文件"。
    let total_raw = total.trim();
    let parsed_total = if total_raw == "*" {
        None // `*` 未知 ⇒ 跳过比对
    } else {
        Some(
            total_raw
                .parse::<u64>()
                .with_context(|| format!("Content-Range 总长解析失败: {raw}"))?,
        )
    };

    if got_start != start || got_end != end_incl {
        bail!(
            "Content-Range 与请求的分片不符: 服务器回 {got_start}-{got_end}，\
             请求 {start}-{end_incl}，原始 header: {raw}"
        );
    }
    if let (Some(got), Some(expect)) = (parsed_total, expect_total)
        && got != expect
    {
        bail!("远端文件大小变了: Content-Range 总长 {got}，期望 {expect}（原始 header: {raw}）");
    }
    Ok(())
}

/// 选一个能用于 `If-Range` 的**强**验证器。
///
/// RFC 9110 §13.1.5：`If-Range` 只接受强验证器；弱 ETag（`W/"…"`）不行。
/// 优先级：强 ETag > `Last-Modified` > 都没有（不发这个头）。
fn strong_validator(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    if let Some(e) = etag {
        let e = e.trim();
        if !e.is_empty() && !e.starts_with("W/") && !e.starts_with("w/") {
            return Some(e.to_string());
        }
    }
    last_modified
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) async fn fetch_piece(
    pj: &PieceJob,
    ctx: &PieceCtx<'_>,
    tried: &mut Vec<usize>,
) -> Result<FetchedPiece> {
    let client = ctx.client;
    let expect_total = ctx.expect_total;
    let stall_secs = ctx.stall_secs;
    let pg = ctx.pg;
    let pool = ctx.pool;
    // 每次尝试都现选源：`tried` 为空时等价于 `pick()`（轮转 + 择优）。
    // 这样前几片记录的 ewma 才能影响后几片的选择 —— 建 job 时选死就学不到东西。
    // 只抛标记类型、不在这儿加 context：外层重试循环会补上「分片 N 无可用源」，
    // 两处都加会让错误链里出现两次「分片 N」。
    let source_pick = pool
        .pick_excluding(tried)
        .ok_or_else(|| anyhow::Error::new(SourcesExhausted))?;
    let idx = source_pick.idx();
    let epoch = source_pick.epoch();
    // 探测权从拿到选源结果起就交给 RAII：RangeUnsupported 早退、任务 abort 或
    // panic 都不会把 HalfOpen 的 `probe_in_flight` 永久留在 true。
    let probe_guard = pool.probe_guard(idx, epoch);
    // 尝试**之前**就记下：失败也必须算"这个源试过了"，否则会原地重试到耗尽
    tried.push(idx);
    let url = pool
        .url_of(idx)
        .ok_or_else(|| anyhow::anyhow!("源 {idx} 不存在"))?;
    let t0 = std::time::Instant::now();

    // 请求与校验共用同一个开→闭换算，避免两处各自 `pj.end - 1` 而漂移
    let (req_start, req_end_incl) = byte_range(pj.start, pj.end);

    let mut req = client.get(&url).header(
        reqwest::header::RANGE,
        format!("bytes={req_start}-{req_end_incl}"),
    );
    // `--if-range`：只对**同一个源**发条件（见 `PieceCtx::validators` 的注释）
    if let Some(v) = &ctx.validators {
        let cached = v.lock().await.get(&idx).cloned();
        if let Some(validator) = cached {
            req = req.header(reqwest::header::IF_RANGE, validator);
        }
    }
    // 连接失败 / 超时也必须落到 record_failure：`?` 直接抛出去的 reqwest 错误
    // 之前只进了 summary，SourcePool 看不到 —— 端口关掉的坏源会永远停在 Closed。
    let resp = req
        .send()
        .await
        .inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Transport))?;

    // #10 第 2 项：未经请求的压缩 ⇒ 拒绝（否则写出内容错误的文件，而没 sha1 时没人能发现）
    reject_unrequested_encoding(&resp)
        .inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Protocol))?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        let status = resp.status();
        if status == reqwest::StatusCode::OK {
            // 200 = 服务器把整份发过来了。**这不是错误，是可降级**：`one_split` 抓到
            // 这个标记就退回 `one_stream`（200 的 body 本来就是整份）。
            // 刻意**不** record_failure：源没问题，只是不支持分片。
            return Err(anyhow::Error::new(RangeUnsupported { url }));
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            // 416 = "这个区间我给不出来"，**恰恰说明它支持 Range**。
            // 常见成因是远端对象变小/被换掉了（我们的 `size` 比它大），
            // 所以别报成"不支持 Range"——那句话会把排查引到完全相反的方向。
            //
            // 而且 416 的 `Content-Range` 往往带 `bytes */N`（RFC 9110 §14.4）——
            // N 就是**远端当前长度**。把它写进错误里，用户不用再自己去 HEAD 一次。
            pool.record_failure(idx, epoch, SourceFailure::Protocol);
            let actual = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(unsatisfied_total);
            let tail = match actual {
                Some(n) => format!("远端当前 {n} 字节"),
                None => "服务器没在 Content-Range 里给当前长度".to_string(),
            };
            let expect = match expect_total {
                Some(e) => format!("，我们按 {e} 字节在切"),
                None => String::new(),
            };
            anyhow::bail!(
                "服务器回 416（区间不可满足）：{tail}{expect}；\
                 本次请求 bytes={req_start}-{req_end_incl}（远端可能变小或被替换）: {url}"
            );
        }
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            // 412 = "你带的前置条件不成立"。
            //
            // 注意分寸（RFC 9110 §13.1.5）：`If-Range` 的验证器不匹配时，服务器**应当**回 200（整份），
            // 那条路经我们已经当降级处理了。412 是**防御性**分支：有些服务器/代理把验证器当硬前置条件。
            // 不管哪种，含义都是"远端对象变了"—— 别报成"不支持 Range"。
            // 开着 `--if-range` 时才会走到这；没开就是源自己发的怪状态码。
            pool.record_failure(idx, epoch, SourceFailure::Protocol);
            anyhow::bail!(
                "服务器回 412（前置条件不满足）：远端文件在下载期间被替换 —— \
                 我们发的验证器已过期。\n\
                 \x20 去掉 --if-range 重下一遍，或删掉 .part 重来：{url}\
                 （本次请求 bytes={req_start}-{req_end_incl}）"
            );
        }
        pool.record_failure(idx, epoch, SourceFailure::Transport);
        anyhow::bail!("服务器不支持 Range（HTTP {status}），无法分片: {url}");
    }

    // 206 + 长度对上还不够：区间起点错时长度照样对，数据会被写到错误偏移。
    //
    // 下面三条失败出口都先 `record_failure` 再响亮报错，与上面"不支持 Range"那条一致。
    // 现在重试会换源（`tried` 累积已试过的下标），所以 record_* 记的是**实际用到的 idx**。
    // 注意 `pick()` 只在建 job 时调一次，故"本轮降权影响后续 job"仍不成立 ——
    // 那是惰性派发的事，不是这里的。
    let cr = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .ok_or_else(|| anyhow::anyhow!("服务器未返回 Content-Range（206 必须带它）: {url}"))
        .inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Protocol))?
        .to_str()
        .with_context(|| format!("Content-Range 不是合法 ASCII: {url}"))
        .inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Protocol))?;
    if let Err(e) = check_content_range(cr, req_start, req_end_incl, expect_total) {
        pool.record_failure(idx, epoch, SourceFailure::Protocol);
        return Err(e)
            .with_context(|| format!("分片 {} 的 Content-Range 校验失败: {url}", pj.piece_idx));
    }

    // 206 已通过校验：把**本源的**强验证器记下来，供后续分片发 `If-Range`。
    // 只在 `--if-range` 时做（`validators` 为 None 就一次都不加锁）。
    if let Some(v) = &ctx.validators {
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|h| h.to_str().ok());
        let last_modified = resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|h| h.to_str().ok());
        if let Some(validator) = strong_validator(etag, last_modified) {
            // 首片赢：同一个源的验证器不该在下载中途被后到的响应改掉
            v.lock().await.entry(idx).or_insert(validator);
        }
    }

    let expect = (pj.end - pj.start) as usize;
    let mut buf = Vec::with_capacity(expect);
    let mut stall = StallGuard::new(stall_secs);
    let mut stream = resp.bytes_stream();
    // #19 主修复：不能等整片完成才汇报。按 256 KiB / 100 ms 把局部字节增量
    // 交给 SourcePool 更新 EWMA；锁只在 flush 时拿一次，读循环本身仍是纯本地累加。
    let mut progress_bytes = 0u64;
    let mut progress_started = Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Transport))?;
        stall
            .note(chunk.len() as u64)
            .inspect_err(|_| pool.record_failure(idx, epoch, SourceFailure::Transport))?;
        // 限速点：分片 worker 也过同一个令牌桶 ⇒ 总带宽是全局上限，不是每连接各一份
        pg.add_throttled(chunk.len() as u64).await;
        buf.extend_from_slice(&chunk);
        progress_bytes += chunk.len() as u64;
        let elapsed = progress_started.elapsed().as_secs_f64();
        if progress_bytes >= PROGRESS_SAMPLE_BYTES || elapsed >= PROGRESS_SAMPLE_SECS {
            pool.record_progress(idx, epoch, progress_bytes, elapsed);
            progress_bytes = 0;
            progress_started = Instant::now();
        }
    }
    if progress_bytes > 0 {
        pool.record_progress(
            idx,
            epoch,
            progress_bytes,
            progress_started.elapsed().as_secs_f64(),
        );
    }
    if buf.len() != expect {
        pool.record_failure(idx, epoch, SourceFailure::Protocol);
        anyhow::bail!(
            "分片 {} 长度不符: {} != {}",
            pj.piece_idx,
            buf.len(),
            expect
        );
    }

    pool.record_success(idx, epoch, expect as u64, t0.elapsed().as_secs_f64());
    probe_guard.settle();
    Ok(FetchedPiece { bytes: buf })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Progress;
    use crate::source::SourcePool;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// `If-Range` 只接受**强**验证器（RFC 9110 §13.1.5）：弱 ETag 不行，得退 `Last-Modified`。
    #[test]
    fn strong_validator_prefers_strong_etag_then_last_modified() {
        assert_eq!(
            strong_validator(Some("\"abc123\""), None).as_deref(),
            Some("\"abc123\"")
        );
        // 弱 ETag 不能用于 If-Range ⇒ 退 Last-Modified
        assert_eq!(
            strong_validator(Some("W/\"weak\""), Some("Wed, 21 Oct 2026 07:28:00 GMT")).as_deref(),
            Some("Wed, 21 Oct 2026 07:28:00 GMT")
        );
        // 只有弱 ETag、没有 Last-Modified ⇒ 宁可不发这个头
        assert_eq!(strong_validator(Some("W/\"weak\""), None), None);
        assert_eq!(strong_validator(None, None), None);
        // 空白 ETag 当成没有
        assert_eq!(
            strong_validator(Some("   "), Some("x")).as_deref(),
            Some("x")
        );
    }

    /// 416 的 `Content-Range: bytes */N` —— 只认 `*` 形式，其它一律当"没给"。
    #[test]
    fn unsatisfied_total_only_accepts_the_star_form() {
        assert_eq!(unsatisfied_total("bytes */1000"), Some(1000));
        assert_eq!(
            unsatisfied_total("  BYTES */0 "),
            Some(0),
            "大小写与空白都不敏感"
        );
        // 正常 206 的写法不该出现在 416 里；真出现也不该被当成"当前长度"
        assert_eq!(unsatisfied_total("bytes 0-99/1000"), None);
        // 不规范的输入：宁可当没给，也不要瞎猜
        assert_eq!(unsatisfied_total("bytes */"), None);
        assert_eq!(unsatisfied_total("bytes */abc"), None);
        assert_eq!(unsatisfied_total("items */5"), None);
        assert_eq!(unsatisfied_total(""), None);
    }
    #[test]
    fn byte_range_converts_exclusive_end_to_inclusive() {
        assert_eq!(byte_range(100, 200), (100, 199));
        assert_eq!(byte_range(0, 1), (0, 0));
    }

    #[test]
    fn content_range_accepts_matching_range() {
        assert!(check_content_range("bytes 100-199/1000", 100, 199, None).is_ok());
    }

    #[test]
    fn content_range_rejects_wrong_start() {
        let e = check_content_range("bytes 100-199/1000", 101, 199, None).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("100-199"), "错误里要有服务器回的区间: {msg}");
        assert!(msg.contains("101-199"), "错误里要有请求的区间: {msg}");
    }

    #[test]
    fn content_range_rejects_wrong_end() {
        let e = check_content_range("bytes 100-199/1000", 100, 198, None).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("100-199"), "错误里要有服务器回的区间: {msg}");
        assert!(msg.contains("100-198"), "错误里要有请求的区间: {msg}");
    }

    #[test]
    fn content_range_accepts_unknown_total() {
        assert!(check_content_range("bytes 100-199/*", 100, 199, None).is_ok());
        // 即便调用方知道权威总长，`*` 也跳过比对：服务器说"我不知道"，不是矛盾
        assert!(check_content_range("bytes 100-199/*", 100, 199, Some(1000)).is_ok());
    }

    #[test]
    fn content_range_rejects_bad_total() {
        assert!(check_content_range("bytes 100-199/abc", 100, 199, None).is_err());
        assert!(check_content_range("bytes 100-199/", 100, 199, None).is_err());
    }

    #[test]
    fn content_range_accepts_uppercase_unit() {
        // ABNF 字面量大小写不敏感，`BYTES` / `Bytes` 都是合法格式
        assert!(check_content_range("BYTES 100-199/1000", 100, 199, None).is_ok());
        assert!(check_content_range("Bytes 100-199/*", 100, 199, None).is_ok());
    }

    #[test]
    fn content_range_rejects_equals_separator() {
        // `bytes=` 不是合法格式（RFC 7233 是 `bytes <s>-<e>/<total>`）
        assert!(check_content_range("bytes=100-199/1000", 100, 199, None).is_err());
    }

    #[test]
    fn content_range_rejects_garbage_without_panic() {
        assert!(check_content_range("garbage", 0, 0, None).is_err());
    }

    #[test]
    fn content_range_checks_total_against_expected_size() {
        // 与调用方给的权威 size 一致 ⇒ 通过
        assert!(check_content_range("bytes 100-199/1000", 100, 199, Some(1000)).is_ok());
        // 不一致 ⇒ 精确报「大小变了」，而不是等到全文件 sha1 失败时让人猜是谁的错
        let e = check_content_range("bytes 100-199/1001", 100, 199, Some(1000)).unwrap_err();
        let msg = format!("{e:#}");
        assert!(
            msg.contains("远端文件大小变了"),
            "要能看出是源站换了文件: {msg}"
        );
        assert!(
            msg.contains("1001") && msg.contains("1000"),
            "服务器总长与期望总长都要出现在错误里: {msg}"
        );
        // 区间已经错了时优先报区间（更具体），不要被总长那条抢先
        let e = check_content_range("bytes 100-199/1001", 101, 199, Some(1000)).unwrap_err();
        assert!(format!("{e:#}").contains("与请求的分片不符"));
    }

    /// HTTP 层回归：响应声明 32 字节，只发 16 字节就断开。
    ///
    /// 这里直接走 `fetch_piece`，不靠完整 `run` 的最终 SHA1 兜底；断言
    /// `fail_streak == 1`，防止读流错误和长度检查各记一次，导致一次坏响应
    /// 把一个源算成两次连续失败。
    #[tokio::test]
    async fn truncated_http_body_records_one_source_failure() {
        let (url, server) = truncated_origin();
        let pool = Arc::new(SourcePool::with_config(&[url], 100, Duration::from_secs(2)));
        let client = reqwest::Client::new();
        let pg = Progress::new(32);
        let pj = PieceJob {
            file_idx: 0,
            piece_idx: 0,
            start: 0,
            end: 32,
        };
        let mut tried = Vec::new();
        let ctx = PieceCtx {
            client: &client,
            expect_total: Some(32),
            pg: &pg,
            pool: &pool,
            stall_secs: 30,
            validators: None,
        };

        let result = fetch_piece(&pj, &ctx, &mut tried).await;
        let Err(err) = result else {
            panic!("截断的 206 响应不能被当成完整分片");
        };
        server.join().expect("fake origin 线程异常");

        assert_eq!(tried, vec![0], "一次 fetch 只应命中原源一次");
        assert_eq!(
            pool.fail_streak_for_test(0),
            1,
            "读流中断/长度不符只能记一次失败，实际错误: {err:#}"
        );
        assert_eq!(pool.stats()[0].pieces, 0, "失败响应不能计入成功片");
    }

    /// 仿 `tests/http_semantics.rs` 的 fakeorigin：只接一条连接，声明 32 字节，
    /// 发 16 字节后关闭。被测试函数只请求一个分片，因此无需解析 Range。
    fn truncated_origin() -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定 fake origin 失败");
        let addr = listener.local_addr().expect("读取 fake origin 地址失败");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("fake origin accept 失败");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("设置 fake origin 读超时失败");
            let mut req = [0u8; 4096];
            let _ = stream.read(&mut req).expect("读取 Range 请求失败");
            let response = concat!(
                "HTTP/1.1 206 Partial Content\r\n",
                "Content-Range: bytes 0-31/32\r\n",
                "Content-Length: 32\r\n",
                "Connection: close\r\n\r\n",
            );
            stream.write_all(response.as_bytes()).expect("写响应头失败");
            stream.write_all(&[0x5au8; 16]).expect("写截断响应体失败");
        });
        (format!("http://{addr}/piece.bin"), handle)
    }
}
