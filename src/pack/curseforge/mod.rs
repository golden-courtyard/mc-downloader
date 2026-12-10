//! CurseForge 整合包支持（DESIGN §14）。
//!
//! 本模块只做三件事：**解析 manifest** / **调 API 换直链** / **分拣可分发与禁分发**。
//! 真正的下载完全交给 `version::Job` + `download::run`（§14.3），不在这里写任何下载逻辑。
//!
//! 与 Modrinth 的差别（决定了本模块的形状）：
//! - CF manifest 只有 `{projectID, fileID}`，**没有 path / 类别 / sha1** —— 那些都得问 API；
//! - 因此解析是纯本地的，**取直链是异步的** ⇒ 调用方（`pack::install`）必须分两段。
//!
//! 两条**不可信**的 manifest 字段（实测，见 §14）：
//! - `minecraft.version` 可能是整合包自己的版本号（`"26.3"`），用 [`looks_like_mc_version`] 判；
//! - `files[].required` 在三个真实包里全是 `true` ⇒ 照实记录，但**不做任何过滤**。

mod api;
mod manifest;
mod manual;
mod url;

pub use api::{api_key_from_env, backoff_ms, resolve_all, retry_decision};
pub use manifest::{loader_label, looks_like_mc_version, parse_manifest, parse_manifest_str};
pub use manual::{page_url, split, write_manual};
pub use url::{RealUrl, is_allowed_cdn_host, resolve_location, resolve_real_url};

/// CF 格式的标志文件
pub const CF_MANIFEST: &str = "manifest.json";
pub const API_BASE: &str = "https://api.curseforge.com";
/// 一次 `POST /v1/mods` 最多带多少个 id（§14.3）
pub const BATCH_SIZE: usize = 50;
/// 批间间隔：免费 key 有配额（§14.3）
pub const BATCH_SLEEP_MS: u64 = 400;
/// `FileHash.algo` 里 sha1 的编号
const HASH_SHA1: u32 = 1;
/// 环境变量名（唯一通道，§14.1）
pub const ENV_KEY: &str = "CURSEFORGE_API_KEY";
/// mod 落盘目录。CF manifest 不含类别信息 ⇒ 一律落这里（§14 的取舍）
pub const MODS_DIR: &str = "mods";

// ── 解析结果 ────────────────────────────────────────────────────────────────

/// manifest 里的一条引用（**只有 id，其它一律要问 API**）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfRef {
    pub project_id: u32,
    pub file_id: u32,
    /// 照实记录，**不用于过滤**（真实包里全是 true）
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfManifest {
    pub name: String,
    /// 原样保留，可能是整合包版本号而不是 MC 版本
    pub mc: String,
    /// 原样保留，形如 `forge-47.4.10` / `neoforge-21.1.251` / `fabric-0.20.0`
    pub loader_raw: String,
    /// 给人看的：`Forge 47.4.10` / `NeoForge 21.1.251` / `Fabric 0.20.0`；
    /// 未知前缀原样返回；manifest 没写 → `无`
    pub loader_label: String,
    pub refs: Vec<CfRef>,
}

/// API 解析后的一个文件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfResolved {
    pub name: String,
    pub slug: String,
    pub file_name: String,
    /// `None` ⇒ 拿不到直链（禁分发或查不到）
    pub url: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub project_id: u32,
    pub file_id: u32,
    /// 不可下载时的原因（写进 manual.txt）；可下载时为 `None`
    pub manual_reason: Option<String>,
}

impl CfResolved {
    pub fn is_distributable(&self) -> bool {
        self.url.is_some()
    }
}

/// 遇到这个 HTTP 状态码该怎么办（**纯函数，重试策略可单测**）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAction {
    /// 退避一次再试
    Retry,
    /// 重试无意义，直接报错
    GiveUp,
}
