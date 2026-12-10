use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use sha1::{Digest, Sha1};
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

use crate::progress::Progress;
use crate::version::Job;

use super::split::one_split;
use super::{
    DownloadOpts, SPLIT_THRESHOLD, StallGuard, backoff_delay, backoff_seed, client, human_rate,
    part_path, reject_unrequested_encoding, sha1_file,
};

pub async fn run(jobs: &[Job], root: &Path, opts: &DownloadOpts) -> Result<()> {
    let _summary_timer = crate::summary::TransferTimer::start();
    let client = client(opts)?;

    let total_bytes: u64 = jobs.iter().filter_map(|j| j.size.bytes()).sum();
    let pg = match opts.max_speed {
        Some(rate) => {
            println!("[*] 限速: {}/s", human_rate(rate));
            Progress::with_limit(total_bytes, rate)
        }
        None => Progress::new(total_bytes),
    };
    let reporter = pg.spawn_reporter();

    let total = jobs.len();
    let stream = stream::iter(jobs.iter().cloned().map(|job| {
        let client = client.clone();
        let root = root.to_path_buf();
        let pg = pg.clone();
        let opts = opts.clone();
        async move {
            // 路径非法是**确定性**失败：重试三次只会把 1+2+4 秒白等一遍，还会把
            // 「拒绝整条任务」做成「先拒三次再拒」。所以在进重试环之前先判一次。
            crate::pathsafe::under_root(&root, Path::new(&job.path))
                .with_context(|| format!("目标路径不安全，拒绝落盘: {}（不重试）", job.path))?;
            one_with_retry(&client, &job, &root, &opts, &pg).await
        }
    }))
    .buffer_unordered(opts.concurrency.max(1));

    futures::pin_mut!(stream);

    let mut done = 0usize;
    let mut cached = 0usize;

    let mut failed: Vec<String> = Vec::new();
    while let Some(r) = stream.next().await {
        match r {
            Ok((path, was_cached)) => {
                done += 1;
                if was_cached {
                    cached += 1;
                } else {
                    println!("  [{done}/{total}] {path}");
                }
            }
            Err(e) if opts.continue_on_error => {
                // 记下来继续；最后统一报，不在这里打印（并发下会串行刷屏）
                failed.push(format!("{e:#}"));
            }
            Err(e) => {
                // 早退也要停掉进度线程：否则它在同一屏上打「完成」，紧跟着的
                // 「下载中断」就自相矛盾（实测：http_semantics 的 lying-large 用例
                // 会打印 `[ 10.0 MB / 10.0 MB ] 完成` 然后报超时中断）。
                reporter.abort();
                return Err(e).with_context(|| "下载中断");
            }
        }
    }

    reporter.abort();

    println!(
        "[*] 新下载 {} 个，已存在 {} 个",
        done.saturating_sub(cached),
        cached
    );

    // continue_on_error 下：失败项攒到这里统一报。
    // **仍然返回 Err** —— 退出码非 0，脚本能感知；但其余文件都已下完。
    if !failed.is_empty() {
        bail!(
            "{} 个文件失败（其余 {} 个已完成）：\n  {}",
            failed.len(),
            done,
            failed.join("\n  ")
        );
    }
    Ok(())
}

/// 带重试：失败后指数退避（1s, 2s, 4s…）
async fn one_with_retry(
    client: &reqwest::Client,
    job: &Job,
    root: &Path,
    opts: &DownloadOpts,
    pg: &Arc<Progress>,
) -> Result<(String, bool)> {
    let mut attempt = 0u32;
    loop {
        match one(client, job, root, opts, pg).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if attempt >= opts.retries {
                    return Err(e.context(format!("{} 重试 {} 次仍失败", job.path, opts.retries)));
                }
                tokio::time::sleep(backoff_delay(attempt, backoff_seed(0))).await;
                crate::summary::record_retry();
                attempt += 1;
            }
        }
    }
}

/// 单文件入口：大于 8 MB 且有 size 才分片，否则单连接流式。
async fn one(
    client: &reqwest::Client,
    job: &Job,
    root: &Path,
    opts: &DownloadOpts,
    pg: &Arc<Progress>,
) -> Result<(String, bool)> {
    // 落点必须过 `pathsafe`：`job.path` 可能来自 URL 末段、整合包清单或 CurseForge 的
    // `file_name` —— 全是不可信输入，而 `PathBuf::join` 遇到绝对路径会**整体替换**，
    // 光看"像不像相对路径"挡不住。
    let dst = crate::pathsafe::under_root(root, Path::new(&job.path))
        .with_context(|| format!("目标路径不安全，拒绝落盘: {}", job.path))?;

    // `--require-sha1`：没有校验和就不下（默认关 —— 大部分 fetch 场景本来就没有 sha1）
    if opts.require_sha1 && job.sha1.is_none() {
        anyhow::bail!(
            "--require-sha1：{} 没有校验和，按你的要求拒绝下载\n\
             \x20 去掉 --require-sha1 即可继续（但那意味着完整性没有保证）",
            job.path
        );
    }

    // 已存在且 sha1 匹配 => 跳过（断点续传）
    if dst.exists() {
        match &job.sha1 {
            Some(expect) => {
                if sha1_file(&dst).await? == *expect {
                    return Ok((job.path.clone(), true));
                }
            }
            None => return Ok((job.path.clone(), true)),
        }
    }

    if let Some(parent) = dst.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    if let Some(size) = job.size.bytes()
        && size >= SPLIT_THRESHOLD
    {
        one_split(client, job, &dst, size, job.size.exact(), opts, pg).await?;
    } else {
        one_stream(client, job, &dst, pg, opts.timeout_secs).await?;
    }
    // 收尾：给可执行文件打 MotW（浏览器会给，我们自己写字节就得自己补）
    crate::motw::mark_if_enabled(&dst, &job.url, opts.motw);
    Ok((job.path.clone(), false))
}

/// 单连接流式下载（小文件／服务器不支持 Range 时用）
pub(super) async fn one_stream(
    client: &reqwest::Client,
    job: &Job,
    dst: &Path,
    pg: &Arc<Progress>,
    stall_secs: u64,
) -> Result<()> {
    let result = one_stream_inner(client, job, dst, pg, stall_secs).await;
    if result.is_err() {
        crate::summary::record_source_failure(&job.url);
    }
    result
}

async fn one_stream_inner(
    client: &reqwest::Client,
    job: &Job,
    dst: &Path,
    pg: &Arc<Progress>,
    stall_secs: u64,
) -> Result<()> {
    let started = std::time::Instant::now();
    let mut transferred = 0u64;
    let resp = client.get(&job.url).send().await?.error_for_status()?;
    reject_unrequested_encoding(&resp)?;

    let tmp = part_path(dst);
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .with_context(|| format!("创建临时文件失败: {}", tmp.display()))?;

    let mut hasher = Sha1::new();
    let mut stall = StallGuard::new(stall_secs);
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("读取响应流失败: {}", job.url))?;
        stall.note(chunk.len() as u64)?;
        transferred = transferred.saturating_add(chunk.len() as u64);
        hasher.update(&chunk);
        // 限速点：**真实下载的字节**才扣令牌（续传补记进度不走这里）
        pg.add_throttled(chunk.len() as u64).await;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);

    if let Some(expect) = &job.sha1 {
        let got = hex::encode(hasher.finalize());
        if got != *expect {
            let _ = tokio::fs::remove_file(&tmp).await;
            anyhow::bail!("sha1 不匹配 {}: got {} expect {}", job.path, got, expect);
        }
    }

    tokio::fs::rename(&tmp, dst)
        .await
        .with_context(|| format!("落盘失败: {}", dst.display()))?;
    crate::summary::record_stream_success(&job.url, transferred, started.elapsed().as_secs_f64());
    Ok(())
}
