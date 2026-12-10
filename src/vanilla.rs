use crate::download::DownloadOpts;
use anyhow::Result;
use std::path::Path;

/// 下载原版：版本 JSON + client jar + libraries（含 native）+ assets
pub async fn install(
    mc: &str,
    root: &Path,
    opts: &DownloadOpts,
    src: &crate::settings::Sources,
) -> Result<()> {
    let client = crate::download::client(opts)?;

    let mf = crate::manifest::fetch(&client, &src.metadata).await?;
    let ver = crate::manifest::find(&mf, mc)?;
    println!("[*] {}  ({})", ver.id, ver.kind);

    // 先按 version_manifest.json 声明的哈希校验版本 JSON，再去解析并展开库/资产。
    // 哈希缺失时 fetch 会明确打印"该来源未提供哈希"，然后照旧继续（向后兼容）。
    let hashes = ver.expected_hashes()?;
    let (vj, raw) =
        crate::version::fetch_with_hashes(&client, &ver.url, &hashes, opts.retries).await?;

    // 版本 JSON 必须先落盘：PCL / 官方启动器都靠它识别版本。
    // 走到这里 raw 已经通过上游哈希校验（若有），不会把坏字节写到版本目录。
    let vdir = root.join("versions").join(&vj.id);
    tokio::fs::create_dir_all(&vdir).await?;
    tokio::fs::write(vdir.join(format!("{}.json", vj.id)), raw.as_bytes()).await?;
    println!("[+] 版本 JSON -> versions/{0}/{0}.json", vj.id);

    // collect 内部会先下载并校验 assetIndex，再展开资产列表（见 version.rs 的顺序约束）。
    let jobs = crate::version::collect(&client, &vj, &src.assets, opts.retries).await?;
    println!("[*] 待下载: {} 个文件", jobs.len());

    crate::download::run(&jobs, root, &crate::download::batch_opts(opts)).await?;
    // 下载引擎仍按幂等 SHA1 路径工作；带 SHA256 的 Job 在成品落地后补一次统一校验。
    crate::version::verify_jobs(&jobs, root).await
}
