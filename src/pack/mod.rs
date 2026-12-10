//! 整合包安装流水线。
//!
//! ```text
//! 归档 ──parse──▶ PackSpec ──▶ 原版 ──▶ 加载器 ──▶ 文件 ──▶ 覆盖层
//!      (可插拔)   (中间表示)                              (不变)
//! ```
//!
//! 两处接缝：**解析层**（换格式）与**加载器层**（换加载器）。
//! 其余三段对所有格式都一样，不要为了复用去改它们。

pub mod curseforge;
pub mod loader;
pub mod mrpack;
pub mod spec;

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::download::DownloadOpts;
use crate::version::{Job, SizeHint};
use spec::PackSpec;

/// 单个 zip 条目解压后的默认上限：2 GiB。
pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 一次整合包解压累计的默认上限：8 GiB。
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// 默认压缩比上限：1000:1（`解压后大小 / 压缩后大小`）。
pub const DEFAULT_MAX_COMPRESSION_RATIO: u64 = 1000;

/// 解压整合包时的三道 zip 炸弹闸门。
///
/// 这是**全局安装策略**而不是下载参数：`main` 在启动时把 CLI 值写入一次，
/// `pack::install` 用它覆盖单条目、累计总量与压缩比；测试则直接把小上限传进
/// `extract_overrides_with_limits`，不依赖全局状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipLimits {
    /// 单个条目解压后的最大字节数。
    pub max_entry_bytes: u64,
    /// 本次解压所有条目累计的最大字节数。
    pub max_total_bytes: u64,
    /// 最大压缩比（解压后 / 压缩后）；1000 表示 1000:1。
    pub max_compression_ratio: u64,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_compression_ratio: DEFAULT_MAX_COMPRESSION_RATIO,
        }
    }
}

static ZIP_LIMITS: OnceLock<ZipLimits> = OnceLock::new();

/// 写入本进程的整合包解压上限。`main` 只调用一次。
///
/// 用 `OnceLock` 而不是可变的全局变量：避免两个线程在解压途中看到一半新、一半旧的额度。
pub fn set_zip_limits(limits: ZipLimits) -> Result<()> {
    ZIP_LIMITS
        .set(limits)
        .map_err(|_| anyhow::anyhow!("zip 解压上限已配置过，不能重复设置"))
}

fn configured_zip_limits() -> ZipLimits {
    ZIP_LIMITS.get().copied().unwrap_or_default()
}

pub async fn install(
    pack: &Path,
    root: &Path,
    opts: &DownloadOpts,
    src: &crate::settings::Sources,
) -> Result<()> {
    install_with_limits(pack, root, opts, src, configured_zip_limits()).await
}

async fn install_with_limits(
    pack: &Path,
    root: &Path,
    opts: &DownloadOpts,
    src: &crate::settings::Sources,
    limits: ZipLimits,
) -> Result<()> {
    println!("[*] 读取 {}", pack.display());

    let file = File::open(pack).with_context(|| format!("打不开整合包: {}", pack.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("不是有效的 zip")?;

    // ① 解析（按**内容**分流：Modrinth 直接给成品 spec；CurseForge 只给本地解析结果，
    //    取直链要发网络请求，留给 async 的这一层做）
    let spec = match parse(&mut zip)? {
        Parsed::Ready(spec) => spec,
        Parsed::CurseForge(m) => {
            return install_curseforge(m, &mut zip, root, opts, src, limits).await;
        }
    };

    // ② 支持性检查必须在**任何下载之前** —— 否则下完几个 GB 才说「不支持」
    spec.loader.check_supported()?;
    print_summary(&spec);

    // ②b zip 炸弹预检也必须在**任何下载之前**。预检只读头与路径、不写盘；
    //     任一匹配条目超限就拒绝整包，避免先下几个 GB 才在解压时失败。
    let plan = preflight_overrides(&mut zip, &spec.override_prefixes, limits)?;

    // ③ 原版
    crate::vanilla::install(&spec.mc, root, opts, src).await?;

    // ④ 加载器
    let inst_id = loader::install(&spec.loader, &spec.mc, root, opts, src).await?;
    let inst = root.join("versions").join(&inst_id);
    tokio::fs::create_dir_all(&inst).await?;

    // ⑤ 文件（按 path 落到实例目录，即版本隔离布局）
    let jobs: Vec<Job> = spec
        .files
        .iter()
        .map(|e| Job {
            url: e.url.clone(),
            path: e.path.clone(),
            sha1: e.sha1.clone(),
            sha256: None,
            size: SizeHint::from_exact(e.size),
            mirrors: Vec::new(),
        })
        .collect();
    crate::download::run(&jobs, &inst, &crate::download::batch_opts(opts)).await?;

    // ⑥ 覆盖层：解压可能很重，扔到 blocking 线程池，别占着 async worker。
    //    预检计划在这里复用；写入时还会按实际读出的字节再累计一次。
    let inst_for_extract = inst.clone();
    let (copied, skipped_during_extract) = tokio::task::spawn_blocking(move || {
        extract_overrides_with_plan(&mut zip, &inst_for_extract, &plan, limits)
    })
    .await
    .context("覆盖层解压任务失败")??;
    println!("[+] overrides: {copied} 个文件");
    if skipped_during_extract > 0 {
        println!(
            "[!] overrides: 跳过 {skipped_during_extract} 个路径不安全的条目（包里可能塞了 `..` / 绝对路径）"
        );
    }

    println!("[+] 完成 -> {}", inst.display());
    println!("[i] 把启动器的游戏目录指向 {} 即可。", root.display());
    Ok(())
}

/// 解析结果：Modrinth 能一路走到成品 `PackSpec`；CurseForge 只能到"清单 + id"，
/// 直链要问 API（网络 ≠ 这一层的职责）。
#[derive(Debug)]
enum Parsed {
    Ready(PackSpec),
    CurseForge(curseforge::CfManifest),
}

/// 按**内容**判定格式，不靠扩展名（`.mrpack` 本质就是 zip，改个名也一样）。
fn parse(zip: &mut zip::ZipArchive<File>) -> Result<Parsed> {
    if mrpack::detect(zip) {
        return Ok(Parsed::Ready(mrpack::parse_zip(zip)?));
    }
    if zip.by_name(curseforge::CF_MANIFEST).is_ok() {
        return Ok(Parsed::CurseForge(curseforge::parse_manifest(zip)?));
    }
    // 都没有：把**实际**根目录列出来，别让用户对着"认不出"猜
    //
    // zip 9 起 `file_names()` / `name()` 都返回 `Result`（非 UTF-8 名字不再被静默 lossy 掉），
    // 所以这里逐个取、取不到就跳过 —— 列表只用于报错文案，不必因一个坏名字整包失败。
    let mut tops: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index(i) else { continue };
        let Ok(name) = entry.name() else { continue };
        let top = name.split('/').next().unwrap_or("");
        if !top.is_empty() {
            tops.push(top.to_string());
        }
    }
    tops.sort();
    tops.dedup();
    bail!(
        "认不出整合包格式：根目录既没有 {} 也没有 {}；实际有: {:?}",
        mrpack::INDEX_NAME,
        curseforge::CF_MANIFEST,
        tops
    )
}

/// CurseForge 分支：**只做 mods + overrides + manual.txt**。
///
/// 为什么不像 Modrinth 那样装原版与加载器：
/// - §14.7 明确把 Forge/NeoForge 安装排除在本 feature 之外；
/// - 而且 manifest 的 `minecraft.version` **不可信**（实测 `IWS` 那个包写的是 `"26.3"`），
///   真拿它去 `vanilla::install` 会失败。⇒ 宁可不装，打印出来让用户自己装。
async fn install_curseforge(
    m: curseforge::CfManifest,
    zip: &mut zip::ZipArchive<File>,
    root: &Path,
    opts: &DownloadOpts,
    // CurseForge 包不装原版/加载器（§14.7），所以这里只为签名一致而收
    _src: &crate::settings::Sources,
    limits: ZipLimits,
) -> Result<()> {
    println!("[*] 格式  : CurseForge（manifest.json）");
    println!("[*] 包名  : {}", m.name);
    if crate::curseforge::looks_like_mc_version(&m.mc) {
        println!("[*] MC    : {}", m.mc);
    } else {
        println!(
            "[*] MC    : {}  (manifest 里写的是这个，不像 MC 版本号，可能不可靠)",
            m.mc
        );
    }
    println!(
        "[*] 加载器: {} —— 需自行安装（本次不装，见 DESIGN §14.7）",
        m.loader_label
    );
    println!("[*] 文件  : {} 个", m.refs.len());

    // 覆盖层预检同样放在任何网络请求之前：恶意包不必等 API 往返才被拒。
    let prefixes = vec!["overrides/".to_string()];
    let plan = preflight_overrides(zip, &prefixes, limits)?;

    // key 检查必须**在任何网络请求之前**
    let key = curseforge::api_key_from_env()?;
    let client = crate::download::client(opts)?;
    let mut cache = std::collections::HashMap::new();
    let resolved = curseforge::resolve_all(&client, &key, &m.refs, &mut cache).await?;

    let (entries, manual) = curseforge::split(resolved);
    println!(
        "[*] 可自动: {} 个；需手动: {} 个",
        entries.len(),
        manual.len()
    );
    if let Some(p) = curseforge::write_manual(root, &manual)? {
        println!("[!] 手动下载清单 -> {}", p.display());
    }
    if entries.is_empty() {
        println!("[i] 没有可自动下载的文件，先按 manual.txt 手动补齐");
        return Ok(());
    }

    let jobs: Vec<Job> = entries
        .iter()
        .map(|e| Job {
            url: e.url.clone(),
            path: e.path.clone(),
            sha1: e.sha1.clone(),
            sha256: None,
            size: SizeHint::from_exact(e.size),
            mirrors: Vec::new(),
        })
        .collect();
    // ★ 完全复用现有下载器，不新写任何下载逻辑
    crate::download::run(&jobs, root, &crate::download::batch_opts(opts)).await?;

    // 覆盖层：CF 的 `overrides` 值实测都是 "overrides"
    let (copied, skipped) = extract_overrides_with_plan(zip, root, &plan, limits)?;
    println!("[+] overrides: {copied} 个文件");
    if skipped > 0 {
        // 跳过而不是整包失败：一个坏条目不该毁掉整次安装；但必须让人看见
        println!(
            "[!] overrides: 跳过 {skipped} 个路径不安全的条目（可能有人在包里塞了 `..` 或绝对路径）"
        );
    }
    println!("[+] 完成 -> {}", root.join("mods").display());
    Ok(())
}

fn print_summary(s: &PackSpec) {
    println!("[*] 包名  : {}", s.name);
    println!("[*] MC    : {}", s.mc);
    println!("[*] 加载器: {}", s.loader.label());
    println!("[*] 文件  : {} 个", s.files.len());
    if s.skipped_unsupported > 0 {
        println!(
            "[*] 跳过 client=unsupported 的 {} 个",
            s.skipped_unsupported
        );
    }
}

/// 解压预检计划中的一项。
///
/// 计划只存**索引与已验证的相对路径**，不持有 zip 条目借用；这样就能在下载前
/// 完成一次全量预检，下载后再按同一计划流式解压。
#[derive(Debug)]
struct PlannedOverride {
    index: usize,
    name: String,
    rel_path: PathBuf,
    declared_size: u64,
    compressed_size: u64,
}

#[derive(Debug, Default)]
struct OverridePlan {
    entries: Vec<PlannedOverride>,
    skipped: usize,
}

/// 在写任何文件之前扫描全部匹配 override 的条目。
///
/// 顺序固定为：**先路径安全，再单条目大小，再累计总量，再压缩比**。
/// 路径不安全的条目沿用现有行为：跳过并计数，不阻断合法条目；但大小类超限
/// 一律返回错误，调用方不会进入解压阶段。
fn preflight_overrides(
    zip: &mut zip::ZipArchive<File>,
    prefixes: &[String],
    limits: ZipLimits,
) -> Result<OverridePlan> {
    let mut plan = OverridePlan::default();
    let mut total_declared = 0u128;

    for i in 0..zip.len() {
        let entry = zip.by_index(i)?;
        // zip 9 起 `name()` 返回 `Result`：名字取不出来就没法校验落点 ⇒ 与 `..` 同样跳过。
        let Ok(name_cow) = entry.name() else {
            eprintln!("[!] 跳过名字不是合法 UTF-8 的 zip 条目（第 {i} 个）");
            plan.skipped += 1;
            continue;
        };
        let name = name_cow.to_string();
        if name.ends_with('/') {
            continue;
        }
        let Some(rel) = prefixes.iter().find_map(|p| name.strip_prefix(p.as_str())) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }

        // 路径第一：与现有 `check_rel` 检查及顺序保持一致。
        let rel_path = match crate::pathsafe::check_rel(rel) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[!] 跳过可疑 override 条目 {name:?}: {e:#}");
                plan.skipped += 1;
                continue;
            }
        };

        let declared_size = entry.size();
        let compressed_size = entry.compressed_size();

        if declared_size > limits.max_entry_bytes {
            return Err(zip_bomb(
                &name,
                declared_size,
                format!("超过单条目上限 {} 字节", limits.max_entry_bytes),
            ));
        }

        let next_total = total_declared
            .checked_add(u128::from(declared_size))
            .ok_or_else(|| {
                zip_bomb(
                    &name,
                    declared_size,
                    format!("累计声明解压超过总上限 {} 字节", limits.max_total_bytes),
                )
            })?;
        if next_total > u128::from(limits.max_total_bytes) {
            return Err(zip_bomb(
                &name,
                declared_size,
                format!(
                    "累计声明解压 {next_total} 字节，超过总上限 {} 字节",
                    limits.max_total_bytes
                ),
            ));
        }

        if ratio_exceeds(
            u128::from(declared_size),
            u128::from(compressed_size),
            limits.max_compression_ratio,
        ) {
            return Err(zip_bomb(
                &name,
                declared_size,
                format!(
                    "压缩比约 {}:1，超过上限 {}:1",
                    ratio_text(u128::from(declared_size), u128::from(compressed_size)),
                    limits.max_compression_ratio
                ),
            ));
        }

        total_declared = next_total;
        plan.entries.push(PlannedOverride {
            index: i,
            name,
            rel_path,
            declared_size,
            compressed_size,
        });
    }

    Ok(plan)
}

fn ratio_exceeds(uncompressed: u128, compressed: u128, max_ratio: u64) -> bool {
    uncompressed > 0
        && (compressed == 0 || uncompressed > compressed.saturating_mul(u128::from(max_ratio)))
}

fn ratio_text(uncompressed: u128, compressed: u128) -> String {
    if compressed == 0 {
        "无穷".to_string()
    } else {
        uncompressed.div_ceil(compressed).to_string()
    }
}

fn zip_bomb(name: &str, declared_size: u64, reason: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("疑似压缩炸弹：{name} 声明解压 {declared_size} 字节（{reason}）")
}

/// zip 9 在 Crc32Reader 内部会先发现“解压流超过声明大小”。这不是调用方逻辑错误，
/// 应当与自己的流式计数走同一套用户文案。只匹配这一条明确错误，避免把 CRC 等
/// 其他 InvalidData 误报成压缩炸弹。
fn declared_size_exceeded_by_zip(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::InvalidData
        && err
            .to_string()
            .contains("larger than its declared uncompressed size")
}

/// 按预检计划解压。这里不再从头判断上限，而是把**实际读到的字节**逐块累计；
/// 任一块跨过声明值、单条目上限、累计上限或压缩比上限，立即中止并删掉当前半成品。
fn extract_overrides_with_plan(
    zip: &mut zip::ZipArchive<File>,
    inst: &Path,
    plan: &OverridePlan,
    limits: ZipLimits,
) -> Result<(usize, usize)> {
    let mut copied = 0usize;
    let skipped = plan.skipped;
    let mut total_actual = 0u128;

    for item in &plan.entries {
        let mut entry = zip.by_index(item.index)?;

        // 路径检查在落盘之前；`under_root` 会再走一遍组件校验与符号链接检查。
        let dst = crate::pathsafe::under_root(inst, &item.rel_path)
            .with_context(|| format!("override 条目落点不安全: {:?}", item.name))?;
        if entry.size() != item.declared_size || entry.compressed_size() != item.compressed_size {
            bail!("整合包在预检后发生变化，拒绝解压：{:?}", item.name);
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("建目录失败: {}", parent.display()))?;
        }

        let file = File::create(&dst)
            .with_context(|| format!("创建 override 文件失败: {}", dst.display()))?;
        let mut writer = BufWriter::new(file);
        let result = copy_entry_limited(&mut entry, &mut writer, item, limits, &mut total_actual)
            .and_then(|()| {
                writer
                    .flush()
                    .with_context(|| format!("刷新 override 文件失败: {}", dst.display()))
            });
        // Windows 上文件句柄未关闭时 remove_file 会失败，先显式 drop。
        drop(writer);

        if let Err(err) = result {
            // 预检防声明型炸弹；这里防「头撒谎」型：已写出的半成品不能留在磁盘上。
            let _ = std::fs::remove_file(&dst);
            return Err(err).with_context(|| format!("解压 override 条目 {:?} 失败", item.name));
        }
        copied += 1;
    }

    Ok((copied, skipped))
}

fn copy_entry_limited<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    item: &PlannedOverride,
    limits: ZipLimits,
    total_actual: &mut u128,
) -> Result<()> {
    let mut actual = 0u128;
    let mut buf = [0u8; 64 * 1024];

    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) if declared_size_exceeded_by_zip(&err) => {
                // zip 9 的 Crc32Reader 会先于调用方发现越界，并在返回字节前报错。
                // 它的英文错误不能漏给用户；统一改写成同一类“压缩炸弹”错误。
                return Err(zip_bomb(
                    &item.name,
                    item.declared_size,
                    format!("实际流超过声明值（{err}）"),
                ));
            }
            Err(err) => {
                return Err(err).with_context(|| format!("读取 zip 条目失败: {:?}", item.name));
            }
        };
        if n == 0 {
            break;
        }

        let next_actual = actual
            .checked_add(n as u128)
            .ok_or_else(|| zip_bomb(&item.name, item.declared_size, "实际解压字节数溢出"))?;

        if next_actual > u128::from(item.declared_size) {
            return Err(zip_bomb(
                &item.name,
                item.declared_size,
                format!("实际解压已到 {next_actual} 字节，超过声明值"),
            ));
        }
        if next_actual > u128::from(limits.max_entry_bytes) {
            return Err(zip_bomb(
                &item.name,
                item.declared_size,
                format!(
                    "实际解压 {next_actual} 字节，超过单条目上限 {} 字节",
                    limits.max_entry_bytes
                ),
            ));
        }

        let next_total = total_actual
            .checked_add(n as u128)
            .ok_or_else(|| zip_bomb(&item.name, item.declared_size, "累计解压字节数溢出"))?;
        if next_total > u128::from(limits.max_total_bytes) {
            return Err(zip_bomb(
                &item.name,
                item.declared_size,
                format!(
                    "累计实际解压 {next_total} 字节，超过总上限 {} 字节",
                    limits.max_total_bytes
                ),
            ));
        }

        if ratio_exceeds(
            next_actual,
            u128::from(item.compressed_size),
            limits.max_compression_ratio,
        ) {
            return Err(zip_bomb(
                &item.name,
                item.declared_size,
                format!(
                    "实际压缩比约 {}:1，超过上限 {}:1",
                    ratio_text(next_actual, u128::from(item.compressed_size)),
                    limits.max_compression_ratio
                ),
            ));
        }

        writer
            .write_all(&buf[..n])
            .with_context(|| format!("写 override 文件失败: {:?}", item.name))?;
        actual = next_actual;
        *total_actual = next_total;
    }

    Ok(())
}

#[cfg(test)]
fn extract_overrides(
    zip: &mut zip::ZipArchive<File>,
    prefixes: &[String],
    inst: &Path,
) -> Result<(usize, usize)> {
    extract_overrides_with_limits(zip, prefixes, inst, ZipLimits::default())
}

#[cfg(test)]
fn extract_overrides_with_limits(
    zip: &mut zip::ZipArchive<File>,
    prefixes: &[String],
    inst: &Path,
    limits: ZipLimits,
) -> Result<(usize, usize)> {
    let plan = preflight_overrides(zip, prefixes, limits)?;
    extract_overrides_with_plan(zip, inst, &plan, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 造一个内存 zip 落盘，返回路径
    fn make_zip(tag: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("mcd-pack-test-{tag}-{}.zip", std::process::id()));
        let f = File::create(&p).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let opt: zip::write::SimpleFileOptions = Default::default();
        for (name, body) in entries {
            w.start_file(*name, opt).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        p
    }

    /// 用 deflate 明确压缩，确保压缩比测试不依赖 `SimpleFileOptions` 的默认值。
    fn make_deflated_zip(tag: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("mcd-pack-test-{tag}-{}.zip", std::process::id()));
        let f = File::create(&p).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in entries {
            w.start_file(*name, opt).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        p
    }

    /// 仅一个 stored 条目，便于测试里只改“声明大小”而不改动真实数据。
    fn make_stored_zip(tag: &str, name: &str, body: &[u8]) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("mcd-pack-test-{tag}-{}.zip", std::process::id()));
        let f = File::create(&p).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        w.start_file(name, opt).unwrap();
        w.write_all(body).unwrap();
        w.finish().unwrap();
        p
    }

    fn temp_instance(tag: &str) -> std::path::PathBuf {
        let inst = std::env::temp_dir().join(format!("mcd-inst-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&inst);
        std::fs::create_dir_all(&inst).unwrap();
        inst
    }

    /// 只改 ZIP 的本地头与中央目录里的“解压后大小”，真实数据仍保持原样。
    /// 这样能模拟“头撒谎、实际流更大”，而不需要在测试里真的写 GiB 级数据。
    fn rewrite_declared_size(path: &std::path::Path, declared: u32) {
        let mut bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        bytes[22..26].copy_from_slice(&declared.to_le_bytes());
        let central = bytes
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header");
        bytes[central + 24..central + 28].copy_from_slice(&declared.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn detects_modrinth() {
        let p = make_zip(
            "mr",
            &[(
                mrpack::INDEX_NAME,
                r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
            )],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        assert!(mrpack::detect(&mut z));
        let Parsed::Ready(spec) = parse(&mut z).unwrap() else {
            panic!("Modrinth 归档应走 Ready 分支");
        };
        assert_eq!(spec.mc, "1.21.1");
        let _ = std::fs::remove_file(&p);
    }

    /// 行为已变：CF 从"暂不支持"变成"走 CurseForge 分支"（DESIGN §14）。
    /// 这条测试**替换**原来的 `curseforge_gets_explicit_message`，不是简单删掉。
    #[test]
    fn curseforge_goes_to_its_own_branch() {
        let p = make_zip(
            "cf",
            &[(
                curseforge::CF_MANIFEST,
                r#"{"minecraft":{"version":"1.20.1","modLoaders":[{"id":"forge-47.4.10","primary":true}]},
                    "files":[{"projectID":1066065,"fileID":6752633,"required":true}]}"#,
            )],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let Parsed::CurseForge(m) = parse(&mut z).unwrap() else {
            panic!("CF 归档应走 CurseForge 分支");
        };
        assert_eq!(m.mc, "1.20.1");
        assert_eq!(m.loader_raw, "forge-47.4.10");
        assert_eq!(m.refs.len(), 1);
        assert_eq!(m.refs[0].project_id, 1066065);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn unknown_archive_is_rejected() {
        let p = make_zip("unk", &[("readme.txt", "hello")]);
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let e = parse(&mut z).unwrap_err().to_string();
        assert!(e.contains("认不出"), "{e}");
        // 报错必须把**实际**根目录列出来，否则用户只能猜
        assert!(e.contains("readme.txt"), "应列出实际内容: {e}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn overrides_are_flattened_into_instance_dir() {
        let p = make_zip(
            "ov",
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/config/a.toml", "x=1"),
                ("client-overrides/options.txt", "fov:90"),
                ("mods/not-an-override.jar", "ignored"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let Parsed::Ready(spec) = parse(&mut z).unwrap() else {
            panic!("Modrinth 归档应走 Ready 分支");
        };

        let inst = std::env::temp_dir().join(format!("mcd-inst-{}", std::process::id()));
        std::fs::create_dir_all(&inst).unwrap();
        let (n, skipped) = extract_overrides(&mut z, &spec.override_prefixes, &inst).unwrap();

        assert_eq!(n, 2);
        assert_eq!(skipped, 0, "合法条目不该被跳过");
        assert_eq!(
            std::fs::read_to_string(inst.join("config").join("a.toml")).unwrap(),
            "x=1"
        );
        assert_eq!(
            std::fs::read_to_string(inst.join("options.txt")).unwrap(),
            "fov:90"
        );
        assert!(!inst.join("mods").exists(), "非覆盖层的条目不该被解出来");

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(inst.join("options.txt"));
        let _ = std::fs::remove_file(inst.join("config").join("a.toml"));
        let _ = std::fs::remove_dir(inst.join("config"));
        let _ = std::fs::remove_dir(&inst);
    }

    /// 恶意 zip：条目名带 `..` 时**跳过并计数**，既不能写到实例目录之外，也不能整包失败。
    #[test]
    fn hostile_override_entry_is_skipped_and_counted() {
        let tag = format!("ov-evil-{}", std::process::id());
        let p = make_zip(
            &tag,
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/../../escaped.txt", "pwned"),
                ("overrides/config/ok.toml", "x=1"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();

        let inst = std::env::temp_dir().join(format!("mcd-inst-evil-{}", std::process::id()));
        std::fs::create_dir_all(&inst).unwrap();
        let (copied, skipped) =
            extract_overrides(&mut z, &["overrides/".to_string()], &inst).unwrap();

        assert_eq!(copied, 1, "合法条目照常落盘");
        assert_eq!(skipped, 1, "穿越条目必须被跳过并计数");
        let escaped = inst.parent().unwrap().join("escaped.txt");
        assert!(
            !escaped.exists(),
            "不许写到实例目录之外: {}",
            escaped.display()
        );
        assert!(inst.join("config").join("ok.toml").exists());

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(inst.join("config").join("ok.toml"));
        let _ = std::fs::remove_dir(inst.join("config"));
        let _ = std::fs::remove_dir(&inst);
    }

    /// zip 条目的另两种越界形态：剥掉前缀后是**绝对路径**（`overrides//abs`）与**带盘符**（`C:/x`）。
    ///
    /// 红队 2026-11-22 指出：此前只有 `overrides/../../escaped.txt` 一条单测，这两种没有任何覆盖。
    #[test]
    fn hostile_override_absolute_and_drive_are_skipped() {
        let tag = format!("ov-abs-{}", std::process::id());
        let p = make_zip(
            &tag,
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides//abs.txt", "pwned"),
                ("overrides/C:/drive.txt", "pwned"),
                ("overrides/ok/keep.toml", "x=1"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();

        let inst = std::env::temp_dir().join(format!("mcd-inst-abs-{}", std::process::id()));
        std::fs::create_dir_all(&inst).unwrap();
        let (copied, skipped) =
            extract_overrides(&mut z, &["overrides/".to_string()], &inst).unwrap();

        assert_eq!(copied, 1, "只有 ok/keep.toml 该落盘");
        assert_eq!(skipped, 2, "绝对路径与盘符两条都要跳过并计数");
        assert!(inst.join("ok").join("keep.toml").exists());
        // 剥掉前缀后剩 `/abs.txt`：既不能落到盘根，也不能落到实例目录里叫 `abs.txt`
        assert!(!inst.join("abs.txt").exists(), "绝对路径条目不许落盘");

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(inst.join("ok").join("keep.toml"));
        let _ = std::fs::remove_dir(inst.join("ok"));
        let _ = std::fs::remove_dir(&inst);
    }

    #[test]
    fn single_entry_over_limit_is_rejected() {
        let p = make_zip(
            "zipcap-entry",
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/big.bin", "0123456789"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let inst = temp_instance("zipcap-entry");
        let limits = ZipLimits {
            max_entry_bytes: 9,
            max_total_bytes: 1000,
            max_compression_ratio: 1000,
        };

        let err = extract_overrides_with_limits(&mut z, &["overrides/".to_string()], &inst, limits)
            .expect_err("单条目超限必须拒绝整包");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("疑似压缩炸弹：overrides/big.bin 声明解压 10 字节"),
            "报错要点名条目与声明大小: {msg}"
        );
        assert!(!inst.join("big.bin").exists(), "预检失败时不许写任何条目");

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&inst);
    }

    #[test]
    fn total_declared_size_over_limit_is_rejected() {
        let p = make_zip(
            "zipcap-total",
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/a.bin", "123456"),
                ("overrides/b.bin", "abcdef"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let inst = temp_instance("zipcap-total");
        let limits = ZipLimits {
            max_entry_bytes: 10,
            max_total_bytes: 10,
            max_compression_ratio: 1000,
        };

        let err = extract_overrides_with_limits(&mut z, &["overrides/".to_string()], &inst, limits)
            .expect_err("累计超限必须拒绝整包");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("疑似压缩炸弹：overrides/b.bin 声明解压 6 字节"),
            "报错要点名触发累计上限的条目: {msg}"
        );
        assert!(msg.contains("累计声明解压 12 字节"), "{msg}");
        assert!(!inst.join("a.bin").exists(), "预检失败时不许先写前面的条目");
        assert!(!inst.join("b.bin").exists());

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&inst);
    }

    #[test]
    fn compression_ratio_over_limit_is_rejected() {
        let body = "A".repeat(4096);
        let p = make_deflated_zip(
            "zipcap-ratio",
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/bomb.bin", body.as_str()),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let inst = temp_instance("zipcap-ratio");
        let limits = ZipLimits {
            max_entry_bytes: 10_000,
            max_total_bytes: 10_000,
            max_compression_ratio: 2,
        };

        let err = extract_overrides_with_limits(&mut z, &["overrides/".to_string()], &inst, limits)
            .expect_err("压缩比超限必须拒绝整包");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("疑似压缩炸弹：overrides/bomb.bin 声明解压 4096 字节"),
            "{msg}"
        );
        assert!(msg.contains("压缩比约"), "报错要说明压缩比: {msg}");
        assert!(!inst.join("bomb.bin").exists());

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&inst);
    }

    #[test]
    fn normal_small_pack_is_not_affected_by_default_limits() {
        let p = make_zip(
            "zipcap-normal",
            &[
                (
                    mrpack::INDEX_NAME,
                    r#"{"dependencies":{"minecraft":"1.21.1"}}"#,
                ),
                ("overrides/config/ok.toml", "x=1"),
            ],
        );
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let inst = temp_instance("zipcap-normal");

        let (copied, skipped) = extract_overrides_with_limits(
            &mut z,
            &["overrides/".to_string()],
            &inst,
            ZipLimits::default(),
        )
        .expect("正常小包不该被上限误杀");
        assert_eq!((copied, skipped), (1, 0));
        assert_eq!(
            std::fs::read_to_string(inst.join("config").join("ok.toml")).unwrap(),
            "x=1"
        );

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&inst);
    }

    /// 不经过 zip crate 的 Crc32Reader，直接验证我方 64 KiB 循环计数：
    /// 即使底层 `Read` 不替我们判声明大小，读到第 6 个字节也必须中止。
    #[test]
    fn stream_counter_rejects_actual_bytes_beyond_declared() {
        let item = PlannedOverride {
            index: 0,
            name: "overrides/lying.bin".to_string(),
            rel_path: PathBuf::from("lying.bin"),
            declared_size: 5,
            compressed_size: 10,
        };
        let mut reader = std::io::Cursor::new(b"0123456789");
        let mut writer = Vec::new();
        let mut total_actual = 0u128;
        let limits = ZipLimits {
            max_entry_bytes: 100,
            max_total_bytes: 100,
            max_compression_ratio: 1000,
        };

        let err = copy_entry_limited(&mut reader, &mut writer, &item, limits, &mut total_actual)
            .expect_err("实际字节超过声明值必须中止");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("疑似压缩炸弹：overrides/lying.bin 声明解压 5 字节"),
            "{msg}"
        );
        assert!(msg.contains("实际解压已到 10 字节"), "{msg}");
        assert!(writer.is_empty(), "越界块必须在写盘前拒绝");
        assert_eq!(total_actual, 0);
    }

    /// 头里写 70000、实际流 100000：预检看不出问题，必须在写盘途中截停，
    /// 并且把已经写出的半成品删掉，不能留下一个看似完整的 truncated 文件。
    #[test]
    fn actual_stream_beyond_declared_size_is_aborted_and_partial_file_removed() {
        let body = vec![b'x'; 100_000];
        let p = make_stored_zip("zipcap-lie", "overrides/lying.bin", &body);
        rewrite_declared_size(&p, 70_000);
        let mut z = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let inst = temp_instance("zipcap-lie");
        let limits = ZipLimits {
            max_entry_bytes: 200_000,
            max_total_bytes: 200_000,
            max_compression_ratio: 1000,
        };

        let err = extract_overrides_with_limits(&mut z, &["overrides/".to_string()], &inst, limits)
            .expect_err("实际流超过声明大小时必须中止");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("疑似压缩炸弹：overrides/lying.bin 声明解压 70000 字节"),
            "{msg}"
        );
        assert!(msg.contains("实际流超过声明值"), "{msg}");
        assert!(!inst.join("lying.bin").exists(), "半成品必须删除");

        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&inst);
    }
}
