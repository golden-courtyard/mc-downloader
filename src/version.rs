use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
pub struct VersionJson {
    pub id: String,
    pub downloads: Downloads,
    #[serde(default)]
    pub libraries: Vec<Library>,
    #[serde(rename = "assetIndex")]
    pub asset_index: Option<AssetIndex>,
}

#[derive(Debug, Deserialize)]
pub struct Downloads {
    pub client: Artifact,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Artifact {
    pub url: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    /// 可选的标签化哈希对象；未知算法标签会被 serde 拒绝。
    #[serde(default)]
    pub hashes: Option<Hashes>,
    /// 捕获剩余字段，仅用于拒绝 `sha512` 这类未认识算法标签。
    #[serde(default, flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl Artifact {
    pub fn expected_hashes(&self) -> Result<Hashes> {
        reject_unknown_hash_labels(self.extra.keys().map(String::as_str))?;
        Hashes::from_sources(
            self.sha1.clone(),
            self.sha256.clone(),
            self.size,
            self.hashes.as_ref(),
        )
    }
}

#[derive(Debug, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub downloads: Option<LibDownloads>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
pub struct LibDownloads {
    #[serde(default)]
    pub artifact: Option<Artifact>,
    #[serde(default)]
    pub classifiers: Option<HashMap<String, Artifact>>,
}

#[derive(Debug, Deserialize)]
pub struct Rule {
    pub action: String,
    #[serde(default)]
    pub os: Option<OsRule>,
}

#[derive(Debug, Deserialize)]
pub struct OsRule {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AssetIndex {
    pub url: String,
    pub id: String,
    /// 资源索引 JSON 的 SHA1（`version.json` 的 `assetIndex.sha1`）。
    #[serde(default)]
    pub sha1: Option<String>,
    /// 资源索引 JSON 的 SHA256；上游通常不给，但镜像/自有层可以补。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 资源索引 JSON 的字节数（`version.json` 的 `assetIndex.size`）。
    #[serde(default)]
    pub size: Option<u64>,
    /// 可选的标签化哈希对象；未知算法标签会被 serde 拒绝。
    #[serde(default)]
    pub hashes: Option<Hashes>,
    /// 捕获剩余字段，仅用于拒绝 `sha512` 这类未认识算法标签。
    #[serde(default, flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl AssetIndex {
    pub fn expected_hashes(&self) -> Result<Hashes> {
        reject_unknown_hash_labels(self.extra.keys().map(String::as_str))?;
        Hashes::from_sources(
            self.sha1.clone(),
            self.sha256.clone(),
            self.size,
            self.hashes.as_ref(),
        )
    }
}

#[derive(Debug, Deserialize)]
struct AssetIndexJson {
    objects: HashMap<String, AssetObj>,
}

#[derive(Debug, Deserialize)]
struct AssetObj {
    hash: String,
    #[serde(default)]
    size: Option<u64>,
}

/// 已知的哈希算法标签。
///
/// 只接受规范里的 `sha1` / `sha256`（连字符写法仅作为人读输入别名）。
/// **不认识的标签必须报错**：静默忽略会制造“以为验过、实际没验”的假象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    Sha1,
    Sha256,
}

impl HashAlgorithm {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn digest_hex(self, bytes: &[u8]) -> String {
        match self {
            Self::Sha1 => hex::encode(Sha1::digest(bytes)),
            Self::Sha256 => hex::encode(Sha256::digest(bytes)),
        }
    }
}

impl FromStr for HashAlgorithm {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sha1" | "sha-1" => Ok(Self::Sha1),
            "sha256" | "sha-256" => Ok(Self::Sha256),
            other => Err(format!(
                "未知哈希算法标签 `{other}`（只支持 sha1 / sha256）"
            )),
        }
    }
}

/// 一个对象声明的完整性约束。
///
/// 三个字段都是可选的：**声明哪个就验哪个，两个摘要都给就两个都验**。
/// 这个结构是描述符、`Job` 与 CLI 的统一入口，比较逻辑只写在这里。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hashes {
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
}

impl Hashes {
    pub fn new(sha1: Option<String>, sha256: Option<String>, size: Option<u64>) -> Self {
        Self {
            sha1: normalize_digest(sha1),
            sha256: normalize_digest(sha256),
            size,
        }
    }

    /// 从显式的“算法标签 -> 摘要”对构造。
    ///
    /// 这是未知算法标签的拒绝点：不认识的标签直接返回 Err，绝不落到忽略分支。
    pub fn from_tagged<I, K, V>(entries: I) -> Result<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut out = Self::default();
        for (label, value) in entries {
            let algorithm: HashAlgorithm = label.as_ref().parse().map_err(anyhow::Error::msg)?;
            let value = value.as_ref().trim().to_string();
            let slot = match algorithm {
                HashAlgorithm::Sha1 => &mut out.sha1,
                HashAlgorithm::Sha256 => &mut out.sha256,
            };
            if slot.is_some() {
                bail!("哈希算法标签 `{}` 重复", algorithm.label());
            }
            *slot = Some(value);
        }
        Ok(out)
    }

    /// 合并扁平字段（旧格式）和可选的 `hashes` 标签对象（新格式）。
    ///
    /// 两个来源都写同一算法时，值必须一致；不一致不能挑一个“赢”，否则
    /// 攻击者只要多塞一个字段就能让校验对象发生歧义。
    pub fn from_sources(
        sha1: Option<String>,
        sha256: Option<String>,
        size: Option<u64>,
        tagged: Option<&Self>,
    ) -> Result<Self> {
        let mut out = Self::new(sha1, sha256, size);
        if let Some(tagged) = tagged {
            merge_digest("sha1", &mut out.sha1, tagged.sha1.as_deref())?;
            merge_digest("sha256", &mut out.sha256, tagged.sha256.as_deref())?;
            merge_size(&mut out.size, tagged.size)?;
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.sha1.is_none() && self.sha256.is_none() && self.size.is_none()
    }

    pub fn has_digest(&self) -> bool {
        self.sha1.is_some() || self.sha256.is_some()
    }

    /// 对内存中的字节校验所有已声明约束。
    pub fn verify(&self, bytes: &[u8]) -> Result<()> {
        let actual_sha1 = self
            .sha1
            .as_ref()
            .map(|_| HashAlgorithm::Sha1.digest_hex(bytes));
        let actual_sha256 = self
            .sha256
            .as_ref()
            .map(|_| HashAlgorithm::Sha256.digest_hex(bytes));
        self.verify_digests(
            bytes.len() as u64,
            actual_sha1.as_deref(),
            actual_sha256.as_deref(),
        )
    }

    /// 对流式读盘得到的字节校验所有已声明约束。
    ///
    /// 下载引擎负责写盘；这里只读回并校验，不参与调度或写路径。
    pub async fn verify_file(&self, path: &Path) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }

        let hashes = self.clone();
        let shown = path.to_path_buf();
        let (size, actual_sha1, actual_sha256) = tokio::task::spawn_blocking(
            move || -> Result<(u64, Option<String>, Option<String>)> {
                use std::io::Read;

                let mut file = std::fs::File::open(&shown)
                    .with_context(|| format!("打开待校验文件失败: {}", shown.display()))?;
                let mut sha1 = Sha1::new();
                let mut sha256 = Sha256::new();
                let mut size = 0u64;
                let mut buf = vec![0u8; 128 * 1024];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    size += n as u64;
                    sha1.update(&buf[..n]);
                    sha256.update(&buf[..n]);
                }

                let actual_sha1 = hashes.sha1.as_ref().map(|_| hex::encode(sha1.finalize()));
                let actual_sha256 = hashes
                    .sha256
                    .as_ref()
                    .map(|_| hex::encode(sha256.finalize()));
                Ok((size, actual_sha1, actual_sha256))
            },
        )
        .await
        .context("校验任务异常退出")??;

        self.verify_digests(size, actual_sha1.as_deref(), actual_sha256.as_deref())
    }

    fn verify_digests(
        &self,
        actual_size: u64,
        actual_sha1: Option<&str>,
        actual_sha256: Option<&str>,
    ) -> Result<()> {
        if let Some(expect) = self.size
            && actual_size != expect
        {
            bail!("大小不匹配: got {actual_size} expect {expect}");
        }
        if let Some(expect) = &self.sha1 {
            check_digest(HashAlgorithm::Sha1, expect, actual_sha1)?;
        }
        if let Some(expect) = &self.sha256 {
            check_digest(HashAlgorithm::Sha256, expect, actual_sha256)?;
        }
        Ok(())
    }
}

fn normalize_digest(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn merge_digest(field: &str, dst: &mut Option<String>, src: Option<&str>) -> Result<()> {
    let Some(src) = src.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    if let Some(existing) = dst {
        if !existing.eq_ignore_ascii_case(src) {
            bail!("{field} 在扁平字段与 hashes 中不一致");
        }
    } else {
        *dst = Some(src.to_string());
    }
    Ok(())
}

fn merge_size(dst: &mut Option<u64>, src: Option<u64>) -> Result<()> {
    if let Some(src) = src {
        if let Some(existing) = dst {
            if *existing != src {
                bail!("size 在扁平字段与 hashes 中不一致");
            }
        } else {
            *dst = Some(src);
        }
    }
    Ok(())
}

fn check_digest(algorithm: HashAlgorithm, expected: &str, actual: Option<&str>) -> Result<()> {
    let actual = actual.with_context(|| format!("{} 校验缺少实际摘要", algorithm.label()))?;
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        bail!(
            "{} 不匹配: got {} expect {}",
            algorithm.label(),
            actual,
            expected.trim()
        );
    }
    Ok(())
}

/// 拒绝描述符里看起来像哈希算法、但本实现不认识的键。
///
/// `serde` 默认会忽略未知字段；如果那个字段叫 `sha512`，忽略就等于
/// “用户以为有更强哈希，实际只剩另一个哈希或完全没验”。这里只拦哈希
/// 形状的键，正常的版本元数据（releaseTime 等）不受影响。
pub fn reject_unknown_hash_labels<'a>(keys: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for key in keys {
        if looks_like_hash_label(key) && key.parse::<HashAlgorithm>().is_err() {
            bail!("未知哈希算法标签 `{key}`（只支持 sha1 / sha256）");
        }
    }
    Ok(())
}

fn looks_like_hash_label(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    if let Some(rest) = key.strip_prefix("sha") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '-' | '_'));
    }
    key.starts_with("blake") || key.starts_with("md4") || key.starts_with("md5") || key == "crc32"
}

#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    pub url: String,
    /// 相对 .minecraft 的路径
    pub path: String,
    #[serde(default)]
    pub sha1: Option<String>,
    /// 可选的 SHA256；与 `sha1` 并存，给了就验，两个都给就都验。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 文件大小。**三种真值等级，别当成一个数用** —— 见 [`SizeHint`]
    ///
    /// `Job` 的序列化入口不需要从下载清单反推大小，故默认 Unknown。
    #[serde(skip, default)]
    pub size: SizeHint,
    /// 额外镜像（同内容的其它 URL）；空表示只用 `url`
    #[serde(default)]
    pub mirrors: Vec<String>,
}

impl Job {
    pub fn expected_hashes(&self) -> Hashes {
        Hashes::new(self.sha1.clone(), self.sha256.clone(), self.size.exact())
    }
}

/// `Job.size` 的三种真值等级。
///
/// 审查（C1）指出的问题是：一个 `Option<u64>` 同时被当成三种东西用 ——
/// ① 决定"分片还是单流"（**提示**就够）；② 进度条的总长（估计）；
/// ③ `Content-Range` 的总长比对（**必须权威**，用来抓"远端对象中途被换掉"）。
///
/// 于是 `fetch -s 12M` 这种"用户随手填的提示"会走进第 ③ 种用法：每片总长比对必失败 ⇒
/// 重试换源 ⇒ 单源时立刻耗尽 ⇒ 报错变成"分片 0 无可用源"，指向网络，而根因在用户填的参数。
///
/// 分开表达后，**只有 manifest / API 给的 `Exact` 才参与比对**。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SizeHint {
    /// 来自 manifest / API：完整且权威
    Exact(u64),
    /// 用户给的提示（`--size`、脚本里的 `size`）：**只**用来决定分片还是单流
    Hint(u64),
    /// 未知（服务器没给 `Content-Length`，如 chunked）
    #[default]
    Unknown,
}

impl SizeHint {
    /// 字节数（提示也算），用于"分片还是单流"与进度总长。
    /// manifest / API 给的值 ⇒ Exact；没有 ⇒ Unknown。--size 之类**不该**走这里。
    pub fn from_exact(v: Option<u64>) -> Self {
        v.map_or(Self::Unknown, Self::Exact)
    }

    pub fn bytes(self) -> Option<u64> {
        match self {
            Self::Exact(n) | Self::Hint(n) => Some(n),
            Self::Unknown => None,
        }
    }

    /// 只有权威值才返回 —— 这是 `Content-Range` 校验的输入。
    pub fn exact(self) -> Option<u64> {
        match self {
            Self::Exact(n) => Some(n),
            _ => None,
        }
    }
}

/// 描述符下载的重试次数：即使调用方把 `retries` 配成 0，哈希不符也必须重下一次。
fn descriptor_attempts(retries: u32) -> u32 {
    retries.max(1).saturating_add(1)
}

/// 下载一个**描述符**（版本 JSON / 资源索引），先按声明的哈希与大小校验，再交给调用方解析。
///
/// 顺序是硬要求：**校验在解析与展开之前**。若先 `serde_json::from_*` 再校验，一份被篡改但
/// 仍能解析的索引会先展开出一组资产，随后即使报错也已经晚了一步；更糟的是若调用方选择继续，
/// 就会静默少下一组文件。
async fn fetch_verified(
    client: &reqwest::Client,
    url: &str,
    hashes: &Hashes,
    label: &str,
    retries: u32,
) -> Result<Vec<u8>> {
    if hashes.sha1.is_none() && hashes.sha256.is_none() {
        if hashes.size.is_some() {
            println!("[*] {label} 未提供 sha1/sha256（该来源未提供哈希），仅按大小校验");
        } else {
            println!("[*] {label} 未提供 sha1/sha256/size（该来源未提供哈希），跳过完整性校验");
        }
    }

    let attempts = descriptor_attempts(retries);
    let mut last_err = None;
    for attempt in 0..attempts {
        match fetch_and_check(client, url, hashes, label).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                if attempt + 1 < attempts {
                    eprintln!("[!] {label} 校验失败，重下（第 {} 次）: {e:#}", attempt + 1);
                }
                last_err = Some(e);
            }
        }
    }

    match last_err {
        Some(e) => {
            Err(e).with_context(|| format!("{label} 重试 {} 次后仍未通过校验", attempts - 1))
        }
        None => bail!("{label} 没有执行任何下载尝试"),
    }
}

async fn fetch_and_check(
    client: &reqwest::Client,
    url: &str,
    hashes: &Hashes,
    label: &str,
) -> Result<Vec<u8>> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let bytes = resp.bytes().await?;
    hashes
        .verify(&bytes)
        .with_context(|| format!("{label} 完整性校验失败"))?;
    Ok(bytes.to_vec())
}

/// 旧调用口的兼容包装：只给 SHA1 时行为与 #18 完全一致。
///
/// 不匹配会重下，始终不符则失败，绝不把未经校验的字节交给后续的库/资产展开。
pub async fn fetch(
    client: &reqwest::Client,
    url: &str,
    sha1: Option<&str>,
    retries: u32,
) -> Result<(VersionJson, String)> {
    let hashes = Hashes::new(sha1.map(str::to_owned), None, None);
    fetch_with_hashes(client, url, &hashes, retries).await
}

/// 返回解析结果 + 原始 JSON 文本（后者要原样落到 versions/<id>/<id>.json）。
///
/// 哈希在解析之前校验；`sha1` / `sha256` 声明哪个就验哪个，两个都给就两个都验。
pub async fn fetch_with_hashes(
    client: &reqwest::Client,
    url: &str,
    hashes: &Hashes,
    retries: u32,
) -> Result<(VersionJson, String)> {
    let bytes = fetch_verified(client, url, hashes, "版本 JSON", retries).await?;
    let text = String::from_utf8(bytes).context("版本 JSON 不是合法 UTF-8")?;
    let v: VersionJson = serde_json::from_str(&text).context("版本 JSON 解析失败")?;
    Ok((v, text))
}

/// 资源索引同样先校验后解析：返回成功意味着这份 `AssetIndexJson` 可以作为展开资产的依据。
async fn fetch_asset_index(
    client: &reqwest::Client,
    ai: &AssetIndex,
    retries: u32,
) -> Result<AssetIndexJson> {
    let hashes = ai.expected_hashes()?;
    let label = format!("资源索引 {}", ai.id);
    let bytes = fetch_verified(client, &ai.url, &hashes, &label, retries).await?;
    serde_json::from_slice(&bytes).with_context(|| format!("{label} 解析失败"))
}

/// 规则匹配：无 rules => 允许；有 rules => 最后一条匹配项的决定
fn allowed(rules: &[Rule]) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut ok = false;
    for r in rules {
        let matched = match &r.os {
            None => true,
            Some(os) => os.name.as_deref().map(|n| n == "windows").unwrap_or(true),
        };
        if matched {
            ok = r.action == "allow";
        }
    }
    ok
}

pub async fn collect(
    client: &reqwest::Client,
    v: &VersionJson,
    assets_base: &str,
    retries: u32,
) -> Result<Vec<Job>> {
    // 先解析客户端描述符的哈希声明；未知算法标签在这里就拒绝，不进入网络路径。
    let client_hashes = v.downloads.client.expected_hashes()?;

    // 关键顺序：资源索引先下载并校验，成功后才构造任何 Job。
    // 索引哈希不符时直接返回 Err —— 绝不使用一份未校验的索引去展开资产列表。
    let asset_index = match &v.asset_index {
        Some(ai) => Some((ai, fetch_asset_index(client, ai, retries).await?)),
        None => None,
    };

    let mut jobs = Vec::new();

    // ① 客户端 jar
    jobs.push(Job {
        url: v.downloads.client.url.clone(),
        path: format!("versions/{}/{}.jar", v.id, v.id),
        sha1: client_hashes.sha1,
        sha256: client_hashes.sha256,
        size: SizeHint::from_exact(client_hashes.size),
        mirrors: Vec::new(),
    });

    // ② 依赖库（按 rules 过滤非 Windows 项）
    for lib in &v.libraries {
        if !allowed(&lib.rules) {
            continue;
        }
        let Some(d) = &lib.downloads else { continue };

        // 主 jar
        if let Some(a) = &d.artifact
            && let Some(p) = a.path.clone()
        {
            let hashes = a.expected_hashes()?;
            jobs.push(Job {
                url: a.url.clone(),
                path: format!("libraries/{p}"),
                sha1: hashes.sha1,
                sha256: hashes.sha256,
                size: SizeHint::from_exact(hashes.size),
                mirrors: Vec::new(),
            });
        }

        // ⭐ native 库（Windows）：旧版本（1.7.x / 1.12.x）必需，缺了启动会报 lwjgl.dll
        if let Some(cls) = &d.classifiers {
            for key in [
                "natives-windows",
                "natives-windows-64",
                "natives-windows-arm64",
            ] {
                if let Some(nat) = cls.get(key)
                    && let Some(p) = nat.path.clone()
                {
                    let hashes = nat.expected_hashes()?;
                    jobs.push(Job {
                        url: nat.url.clone(),
                        path: format!("libraries/{p}"),
                        sha1: hashes.sha1,
                        sha256: hashes.sha256,
                        size: SizeHint::from_exact(hashes.size),
                        mirrors: Vec::new(),
                    });
                }
            }
        }
    }

    // ③ 资源索引 + 资源对象（索引已在函数入口校验通过）
    if let Some((ai, idx)) = asset_index {
        let hashes = ai.expected_hashes()?;
        jobs.push(Job {
            url: ai.url.clone(),
            path: format!("assets/indexes/{}.json", ai.id),
            sha1: hashes.sha1,
            sha256: hashes.sha256,
            size: SizeHint::from_exact(hashes.size),
            mirrors: Vec::new(),
        });

        for obj in idx.objects.values() {
            let h = &obj.hash;
            if h.len() < 2 {
                continue;
            }
            let (a, _) = h.split_at(2);
            jobs.push(Job {
                url: format!("{assets_base}/{a}/{h}"),
                path: format!("assets/objects/{a}/{h}"),
                sha1: Some(h.clone()),
                sha256: None,
                size: SizeHint::from_exact(obj.size),
                mirrors: Vec::new(),
            });
        }
    }

    Ok(jobs)
}

/// 下载完成后复核带 SHA256 的 Job。
///
/// 下载调度仍由 `download` 模块负责；这里只读回成品，并拒绝留下未通过的字节。
pub async fn verify_jobs(jobs: &[Job], root: &Path) -> Result<()> {
    for job in jobs.iter().filter(|job| job.sha256.is_some()) {
        let dst = crate::pathsafe::under_root(root, Path::new(&job.path))
            .with_context(|| format!("目标路径不安全，拒绝校验: {}", job.path))?;
        if let Err(err) = job.expected_hashes().verify_file(&dst).await {
            let _ = tokio::fs::remove_file(&dst).await;
            return Err(err).with_context(|| format!("{} 下载后完整性校验失败", job.path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod hash_tests {
    use super::{Artifact, AssetIndex, HashAlgorithm, Hashes, Job, SizeHint};

    fn good_hashes() -> Hashes {
        Hashes::new(
            Some(HashAlgorithm::Sha1.digest_hex(b"GOOD")),
            Some(HashAlgorithm::Sha256.digest_hex(b"GOOD")),
            Some(4),
        )
    }

    /// ① 两个摘要都给时，任意一个不符都必须失败；不能“SHA1 过了就放过 SHA256”。
    #[test]
    fn both_hashes_must_match() {
        assert!(good_hashes().verify(b"GOOD").is_ok());

        let mut bad_sha1 = good_hashes();
        bad_sha1.sha1 = Some("00".repeat(20));
        let err = bad_sha1.verify(b"GOOD").unwrap_err().to_string();
        assert!(err.contains("sha1 不匹配"), "{err}");

        let mut bad_sha256 = good_hashes();
        bad_sha256.sha256 = Some("00".repeat(32));
        let err = bad_sha256.verify(b"GOOD").unwrap_err().to_string();
        assert!(err.contains("sha256 不匹配"), "{err}");
    }

    /// ② 只给 SHA1 时维持 #18 的旧行为：只做 SHA1 比较。
    ///
    /// 用 FIPS 180-4 的 `abc` 测试向量，而不是拿实现自己算出来的值自证。
    #[test]
    fn only_sha1_keeps_legacy_behavior() {
        let h = Hashes::new(
            Some("a9993e364706816aba3e25717850c26c9cd0d89d".to_string()),
            None,
            None,
        );
        assert!(h.verify(b"abc").is_ok());
        assert!(h.verify(b"abd").is_err());
    }

    /// ③ 只给 SHA256 也能独立通过（FIPS 180-4 的 `abc` 测试向量）。
    #[test]
    fn only_sha256_is_supported() {
        let h = Hashes::new(
            None,
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string()),
            None,
        );
        assert!(h.verify(b"abc").is_ok());
        assert!(h.verify(b"abd").is_err());
    }

    /// ④ 未知算法标签必须拒绝，不能当作“不认识的字段就跳过”。
    #[test]
    fn unknown_algorithm_label_is_rejected() {
        let err = Hashes::from_tagged([("sha512", "abcd")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("未知哈希算法标签"), "{err}");

        let nested = serde_json::from_str::<Artifact>(
            r#"{"url":"https://example.invalid/a.jar","hashes":{"sha512":"abcd"}}"#,
        )
        .expect_err("标签化哈希对象里的 sha512 必须被 serde 拒绝");
        assert!(nested.to_string().contains("sha512"), "{nested}");

        let flat: Artifact =
            serde_json::from_str(r#"{"url":"https://example.invalid/a.jar","sha512":"abcd"}"#)
                .expect("未知扁平字段先被捕获");
        let err = flat.expected_hashes().unwrap_err().to_string();
        assert!(err.contains("未知哈希算法标签"), "{err}");
    }
    #[test]
    fn descriptors_and_job_preserve_sha256() {
        let digest = "aa".repeat(32);
        let artifact: Artifact = serde_json::from_value(serde_json::json!({
            "url": "https://example.invalid/a.jar",
            "sha256": digest,
        }))
        .expect("解析带 sha256 的 Artifact");
        assert_eq!(artifact.sha256.as_deref(), Some(digest.as_str()));

        let index: AssetIndex = serde_json::from_value(serde_json::json!({
            "id": "5",
            "url": "https://example.invalid/index.json",
            "sha256": digest,
        }))
        .expect("解析带 sha256 的 AssetIndex");
        assert_eq!(index.sha256.as_deref(), Some(digest.as_str()));

        let job = Job {
            url: "https://example.invalid/a.jar".to_string(),
            path: "a.jar".to_string(),
            sha1: None,
            sha256: Some(digest.clone()),
            size: SizeHint::Unknown,
            mirrors: Vec::new(),
        };
        assert_eq!(
            job.expected_hashes().sha256.as_deref(),
            Some(digest.as_str())
        );

        let parsed: Job = serde_json::from_value(serde_json::json!({
            "url": "https://example.invalid/a.jar",
            "path": "a.jar",
        }))
        .expect("Job 的 sha1/sha256 应可由 serde default 补齐");
        assert!(parsed.sha1.is_none());
        assert!(parsed.sha256.is_none());
        assert_eq!(parsed.size, SizeHint::Unknown);
    }
}

#[cfg(test)]
mod size_hint_tests {
    use super::SizeHint;

    #[test]
    fn bytes_accepts_hint_but_exact_does_not() {
        assert_eq!(SizeHint::Exact(7).bytes(), Some(7));
        assert_eq!(SizeHint::Hint(7).bytes(), Some(7));
        assert_eq!(SizeHint::Unknown.bytes(), None);
    }

    /// 这条是 C1 的核心：**只有** `Exact` 会进 `Content-Range` 比对。
    /// 若哪天有人把 `exact()` 改成"有字节就返回"，`--size` 填错就又会变成必然失败。
    #[test]
    fn exact_is_the_only_authoritative_variant() {
        assert_eq!(SizeHint::Exact(7).exact(), Some(7));
        assert_eq!(SizeHint::Hint(7).exact(), None);
        assert_eq!(SizeHint::Unknown.exact(), None);
    }

    #[test]
    fn from_exact_marks_manifest_values_authoritative() {
        assert_eq!(SizeHint::from_exact(Some(9)), SizeHint::Exact(9));
        assert_eq!(SizeHint::from_exact(None), SizeHint::Unknown);
    }
}

#[cfg(test)]
mod descriptor_hash_tests {
    use super::{
        AssetIndex, HashAlgorithm, Hashes, SizeHint, VersionJson, collect, fetch, fetch_with_hashes,
    };
    use sha1::{Digest, Sha1};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct MockServer {
        base: String,
        hits: Arc<AtomicUsize>,
    }

    /// 极小的 HTTP/1.1 假源：按顺序返回 `bodies`，每次连接一条响应。
    ///
    /// 只实现测试需要的 GET + `Connection: close`，不引入新的 dev-dependency。
    async fn mock_server(bodies: Vec<String>) -> MockServer {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("绑定 mock server");
        let addr = listener.local_addr().expect("读取 mock server 地址");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);

        tokio::spawn(async move {
            for body in bodies {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };

                // 读到请求头结束即可（GET 没有 body），避免服务端未读就先关闭触发 RST。
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }

                counter.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        MockServer {
            base: format!("http://{addr}"),
            hits,
        }
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("构造测试 HTTP client")
    }

    fn sha1_hex(text: &str) -> String {
        hex::encode(Sha1::digest(text.as_bytes()))
    }

    fn version_body(
        id: &str,
        client_url: &str,
        asset_index: Option<(&str, &str, Option<&str>, Option<u64>)>,
    ) -> String {
        let mut v = serde_json::json!({
            "id": id,
            "downloads": {"client": {"url": client_url}},
            "libraries": []
        });
        if let Some((idx_id, idx_url, sha1, size)) = asset_index {
            let mut ai = serde_json::json!({"id": idx_id, "url": idx_url});
            if let Some(s) = sha1 {
                ai["sha1"] = serde_json::json!(s);
            }
            if let Some(n) = size {
                ai["size"] = serde_json::json!(n);
            }
            v["assetIndex"] = ai;
        }
        serde_json::to_string(&v).expect("序列化测试 version JSON")
    }

    fn asset_index_body(hash: &str, size: u64) -> String {
        serde_json::json!({
            "objects": {
                "minecraft/sounds/test.ogg": {"hash": hash, "size": size}
            }
        })
        .to_string()
    }

    fn parsed_version(body: &str) -> VersionJson {
        serde_json::from_str(body).expect("解析测试 version JSON")
    }

    /// ① 版本 JSON 哈希不符：第一次必须被拒绝，重下后第二次成功。
    ///
    /// 第一次的 body 是**无效 JSON**：若实现先解析再校验，会在第一轮报解析错而不是
    /// sha1 错，也不会重下；本测试能直接抓住这个顺序错误。
    #[tokio::test]
    async fn version_json_hash_mismatch_redownloads_then_succeeds() {
        let good = version_body("1.20.1", "https://example.invalid/client.jar", None);
        let server = mock_server(vec!["this is not json".to_string(), good.clone()]).await;
        let url = format!("{}/version.json", server.base);

        let (v, raw) = fetch(&test_client(), &url, Some(&sha1_hex(&good)), 1)
            .await
            .expect("第二次下载应通过校验");

        assert_eq!(v.id, "1.20.1");
        assert_eq!(raw, good);
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    }

    /// SHA256-only 描述符也必须先验字节、再解析，并在首次不符时重下。
    #[tokio::test]
    async fn version_json_sha256_mismatch_redownloads_then_succeeds() {
        let good = version_body("1.20.1", "https://example.invalid/client.jar", None);
        let server = mock_server(vec!["not json yet".to_string(), good.clone()]).await;
        let url = format!("{}/version.json", server.base);
        let hashes = Hashes::new(
            None,
            Some(HashAlgorithm::Sha256.digest_hex(good.as_bytes())),
            None,
        );

        let (v, raw) = fetch_with_hashes(&test_client(), &url, &hashes, 0)
            .await
            .expect("SHA256 第二次匹配后应通过");
        assert_eq!(v.id, "1.20.1");
        assert_eq!(raw, good);
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    }
    /// ① 续：两次都不符 => 报错，且错误来自校验而不是 JSON 解析。
    #[tokio::test]
    async fn version_json_hash_mismatch_twice_fails() {
        let good = version_body("1.20.1", "https://example.invalid/client.jar", None);
        let server = mock_server(vec![
            "still not json".to_string(),
            "still not json".to_string(),
        ])
        .await;
        let url = format!("{}/version.json", server.base);

        let err = fetch(&test_client(), &url, Some(&sha1_hex(&good)), 1)
            .await
            .expect_err("两次都不符必须失败");
        let msg = format!("{err:#}");

        assert!(msg.contains("版本 JSON"), "错误应点名描述符: {msg}");
        assert!(msg.contains("sha1 不匹配"), "错误应说明校验而非解析: {msg}");
        assert!(msg.contains("重试 1 次"), "错误应说明重试已耗尽: {msg}");
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    }

    /// ② assetIndex 哈希不符：必须整体失败，不能拿着一份不可信的索引去展开资产。
    #[tokio::test]
    async fn asset_index_hash_mismatch_fails_before_expanding_assets() {
        let index_hash = "0123456789abcdef0123456789abcdef01234567";
        let bad_index = asset_index_body(index_hash, 1);
        let server = mock_server(vec![bad_index.clone(), bad_index]).await;

        let body = version_body(
            "1.20.1",
            "https://example.invalid/client.jar",
            Some((
                "5",
                &format!("{}/index.json", server.base),
                Some("ffffffffffffffffffffffffffffffffffffffff"),
                None,
            )),
        );
        let v = parsed_version(&body);

        let result = collect(&test_client(), &v, &format!("{}/assets", server.base), 1).await;

        let err = result.expect_err("索引哈希不符时 collect 必须失败");
        let msg = format!("{err:#}");
        assert!(msg.contains("资源索引 5"), "错误应点名资源索引: {msg}");
        assert!(msg.contains("sha1 不匹配"), "错误应是哈希校验失败: {msg}");
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            2,
            "哈希不符必须重下一次"
        );
    }

    /// ② 续：索引大小不符同样在展开前失败（`AssetIndex.size` 不是装饰字段）。
    #[tokio::test]
    async fn asset_index_size_mismatch_fails_before_expanding_assets() {
        let index_hash = "0123456789abcdef0123456789abcdef01234567";
        let index = asset_index_body(index_hash, 1);
        let server = mock_server(vec![index.clone(), index.clone()]).await;

        let body = version_body(
            "1.20.1",
            "https://example.invalid/client.jar",
            Some((
                "5",
                &format!("{}/index.json", server.base),
                Some(&sha1_hex(&index)),
                Some(index.len() as u64 + 1),
            )),
        );
        let v = parsed_version(&body);

        let err = collect(&test_client(), &v, &format!("{}/assets", server.base), 1)
            .await
            .expect_err("索引大小不符时 collect 必须失败");
        let msg = format!("{err:#}");

        assert!(msg.contains("大小不匹配"), "错误应说明大小不符: {msg}");
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    }

    /// ③ 字段缺失保持向后兼容：没有 sha1/size 就照旧下载并展开资产，不拒绝、也不空转重试。
    #[tokio::test]
    async fn missing_asset_index_hash_still_expands_assets() {
        let index_hash = "0123456789abcdef0123456789abcdef01234567";
        let index = asset_index_body(index_hash, 7);
        let server = mock_server(vec![index]).await;

        let body = version_body(
            "1.20.1",
            "https://example.invalid/client.jar",
            Some(("5", &format!("{}/index.json", server.base), None, None)),
        );
        let v = parsed_version(&body);

        let jobs = collect(&test_client(), &v, "https://example.invalid/assets", 1)
            .await
            .expect("缺哈希时必须照旧继续");

        // client jar + index + 一个 asset
        assert_eq!(jobs.len(), 3);
        let index_job = jobs
            .iter()
            .find(|j| j.path == "assets/indexes/5.json")
            .expect("应有索引下载任务");
        assert!(index_job.sha1.is_none());
        assert_eq!(index_job.size, SizeHint::Unknown);

        let asset_job = jobs
            .iter()
            .find(|j| j.path == format!("assets/objects/{}/{}", &index_hash[..2], index_hash))
            .expect("缺哈希也必须展开资产任务");
        assert_eq!(asset_job.sha1.as_deref(), Some(index_hash));
        assert_eq!(asset_job.size, SizeHint::Exact(7));
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "缺哈希时不应无谓重试"
        );
    }

    /// ③ 续：版本 JSON 缺 sha1 时同样一次成功，不因缺哈希而拒绝或重试。
    #[tokio::test]
    async fn missing_version_sha1_does_not_reject_or_retry() {
        let good = version_body("1.20.1", "https://example.invalid/client.jar", None);
        let server = mock_server(vec![good.clone(), good.clone()]).await;
        let url = format!("{}/version.json", server.base);

        let (v, raw) = fetch(&test_client(), &url, None, 1)
            .await
            .expect("缺 sha1 时必须照旧解析");

        assert_eq!(v.id, "1.20.1");
        assert_eq!(raw, good);
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "缺哈希时不应无谓重试"
        );
    }

    /// 两个字段都要从 `version.json` 原样保留，否则后续无从校验。
    #[test]
    fn asset_index_sha1_and_size_are_preserved() {
        let body = version_body(
            "1.20.1",
            "https://example.invalid/client.jar",
            Some((
                "5",
                "https://example.invalid/index.json",
                Some("0123456789abcdef0123456789abcdef01234567"),
                Some(1234),
            )),
        );
        let v = parsed_version(&body);
        let ai: AssetIndex = v.asset_index.expect("assetIndex 应存在");

        assert_eq!(
            ai.sha1.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(ai.size, Some(1234));
    }
}
