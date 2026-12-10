use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;

use super::url::{RealUrl, resolve_real_url};
use super::{
    API_BASE, BATCH_SIZE, BATCH_SLEEP_MS, CfRef, CfResolved, ENV_KEY, HASH_SHA1, RetryAction,
};

/// 从环境变量取 key。**缺失或空串都必须硬报错** —— 空串拿去调 API 只会得到莫名的 403。
pub fn api_key_from_env() -> Result<String> {
    match std::env::var(ENV_KEY) {
        Ok(k) if !k.trim().is_empty() => Ok(k.trim().to_string()),
        _ => bail!(
            "错误：CurseForge 整合包需要 {ENV_KEY} 环境变量\n\
             \n\
             申请（免费，几分钟）：\n\
             \x20 1. 登录 https://console.curseforge.com/ （没有账号先注册）\n\
             \x20 2. 创建 API Key，用途填「个人使用 / 下载整合包」\n\
             \x20 3. 复制以 $2a$10$ 开头的字符串\n\
             \n\
             设置：\n\
             \x20 Windows:     setx {ENV_KEY} \"<key>\"     然后重开终端\n\
             \x20 Linux/macOS: export {ENV_KEY}='<key>'\n\
             \n\
             验证（返回 200 就是成功；403 说明 key 无效）：\n\
             \x20 curl -s -o /dev/null -w \"%{{http_code}}\\n\" \\\n\
             \x20   -H \"x-api-key: ${{{ENV_KEY}}}\" \\\n\
             \x20   https://api.curseforge.com/v1/mods/1066065\n\
             \n\
             不配 key 也能用：Modrinth 整合包（.mrpack）不需要 key"
        ),
    }
}

/// 依据 §六.25「失败重试一次，还失败就换思路」：**只有 429 与 5xx 值得重试**。
/// 403 是 key 无效，重试一万次也一样；4xx 其它同理。
pub fn retry_decision(status: u16) -> RetryAction {
    match status {
        429 => RetryAction::Retry,
        500..=599 => RetryAction::Retry,
        _ => RetryAction::GiveUp,
    }
}

/// 429 的退避毫秒数：有 `Retry-After` 就用它，但夹在 [200, 10_000] 之间，
/// 避免服务端给一个荒唐值把命令卡死。
pub fn backoff_ms(retry_after_secs: Option<u64>) -> u64 {
    match retry_after_secs {
        Some(s) => (s * 1000).clamp(200, 10_000),
        None => 2_000,
    }
}

// ── 网络层 ──────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ModsResp {
    data: Vec<CfMod>,
}

#[derive(Debug, Deserialize)]
struct CfMod {
    id: u32,
    name: String,
    slug: String,
    /// `false` ⇒ 作者禁分发；`null`（字段缺失）⇒ **未知**，仍去问 file 接口
    #[serde(default, rename = "allowModDistribution")]
    allow_mod_distribution: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct FileResp {
    data: CfFile,
}

#[derive(Debug, Deserialize)]
struct CfFile {
    #[serde(rename = "fileName")]
    file_name: String,
    #[serde(default, rename = "downloadUrl")]
    download_url: Option<String>,
    #[serde(default, rename = "fileLength")]
    file_length: Option<u64>,
    /// CurseForge 的文件状态：1=Approved, 2=ApprovedWithRestrictions,
    /// 3=Rejected, 4=Processing, 5=ChangesRequired, 6=Deleted, 7=Archived
    /// 缺省为 None（老响应可能没有这个字段）
    #[serde(default, rename = "fileStatus")]
    file_status: Option<u32>,
    #[serde(default)]
    hashes: Vec<CfHash>,
}

#[derive(Debug, Deserialize)]
struct CfHash {
    algo: u32,
    value: String,
}

impl CfFile {
    fn sha1(&self) -> Option<String> {
        self.hashes
            .iter()
            .find(|h| h.algo == HASH_SHA1)
            .map(|h| h.value.clone())
    }
}

/// 一次 API 调用的结果
enum ApiOutcome {
    Ok(serde_json::Value),
    /// 404：**不是错误**（mod/文件被作者删了），对该条进人工清单
    NotFound,
}

fn api_error(what: &str, status: u16, body: &str) -> anyhow::Error {
    let hint = if status == 403 {
        " —— key 无效或无权限，检查 CURSEFORGE_API_KEY"
    } else {
        ""
    };
    let snippet: String = body.chars().take(200).collect();
    anyhow::anyhow!("CurseForge {what} 返回 {status}{hint}；响应片段: {snippet}")
}

/// 发一次请求；429/5xx **重试一次**，其余直接报错（§六.25）。
async fn call(
    client: &reqwest::Client,
    what: &str,
    url: &str,
    key: &str,
    body: Option<&serde_json::Value>,
) -> Result<ApiOutcome> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let mut req = client.get(url);
        if let Some(b) = body {
            req = client.post(url).json(b);
        }
        let resp = req
            .header("x-api-key", key)
            .header("accept", "application/json")
            .send()
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                // 连接错/超时：重试一次，再失败就报
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(BATCH_SLEEP_MS)).await;
                    continue;
                }
                return Err(anyhow::Error::new(e)
                    .context(format!("CurseForge {what} 网络失败（已重试 1 次）: {url}")));
            }
        };

        let status = resp.status();
        if status.is_success() {
            let v: serde_json::Value = resp
                .json()
                .await
                .with_context(|| format!("CurseForge {what} 返回的不是合法 JSON"))?;
            return Ok(ApiOutcome::Ok(v));
        }
        if status.as_u16() == 404 {
            return Ok(ApiOutcome::NotFound);
        }

        let code = status.as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let text = resp.text().await.unwrap_or_default();

        if retry_decision(code) == RetryAction::Retry && attempt < 2 {
            let ms = backoff_ms(retry_after);
            eprintln!("[!] CurseForge {what} 返回 {code}，{ms}ms 后重试一次");
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            continue;
        }
        return Err(api_error(what, code, &text));
    }
}

/// 解析全部引用：批量拿 mod 元信息 → 逐条拿直链。
///
/// `cache` 是**单次运行内的内存缓存**（§14.5）：同一个 mod 可能出现在多个包里。
pub async fn resolve_all(
    client: &reqwest::Client,
    key: &str,
    refs: &[CfRef],
    cache: &mut HashMap<(u32, u32), CfResolved>,
) -> Result<Vec<CfResolved>> {
    // ① 批量取 mod 元信息（去重、每批 BATCH_SIZE 个）
    let mut ids: Vec<u32> = refs.iter().map(|r| r.project_id).collect();
    ids.sort_unstable();
    ids.dedup();

    let mut mods: HashMap<u32, CfMod> = HashMap::new();
    let batches: Vec<&[u32]> = ids.chunks(BATCH_SIZE).collect();
    for (i, batch) in batches.iter().enumerate() {
        let body = serde_json::json!({ "modIds": batch, "filterPcOnly": false });
        let what = format!("POST /v1/mods（批 {}/{}）", i + 1, batches.len());
        let url = format!("{API_BASE}/v1/mods");
        match call(client, &what, &url, key, Some(&body)).await? {
            ApiOutcome::Ok(v) => {
                let resp: ModsResp = serde_json::from_value(v)
                    .with_context(|| format!("{what} 的响应结构不认识"))?;
                for m in resp.data {
                    mods.insert(m.id, m);
                }
            }
            ApiOutcome::NotFound => bail!("{what} 返回 404 —— 不是预期的响应"),
        }
        // 批间限速（免费 key 有配额）
        if i + 1 < batches.len() {
            tokio::time::sleep(std::time::Duration::from_millis(BATCH_SLEEP_MS)).await;
        }
    }

    // ② 逐条拿文件信息
    //    `noredir` 只用于解 302（见 resolve_real_url 的注释），建一次复用
    let noredir = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("建 no-redirect 客户端失败")?;
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let k = (r.project_id, r.file_id);
        if let Some(hit) = cache.get(&k) {
            out.push(hit.clone());
            continue;
        }

        let meta = mods.get(&r.project_id);
        let name = meta
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("projectID {}", r.project_id));
        let slug = meta.map(|m| m.slug.clone()).unwrap_or_default();

        // 作者明确禁分发 ⇒ **不调 file 接口**（§14.4）
        if meta.and_then(|m| m.allow_mod_distribution) == Some(false) {
            let resolved = CfResolved {
                name,
                slug,
                file_name: String::new(),
                url: None,
                sha1: None,
                size: None,
                project_id: r.project_id,
                file_id: r.file_id,
                manual_reason: Some("作者禁止第三方分发".into()),
            };
            cache.insert(k, resolved.clone());
            out.push(resolved);
            continue;
        }

        let what = format!("GET /v1/mods/{}/files/{}", r.project_id, r.file_id);
        let url = format!("{API_BASE}/v1/mods/{}/files/{}", r.project_id, r.file_id);
        let resolved = match call(client, &what, &url, key, None).await? {
            ApiOutcome::NotFound => CfResolved {
                name,
                slug,
                file_name: String::new(),
                url: None,
                sha1: None,
                size: None,
                project_id: r.project_id,
                file_id: r.file_id,
                manual_reason: Some("API 查不到该文件（可能已被作者删除）".into()),
            },
            ApiOutcome::Ok(v) => {
                let f: FileResp = serde_json::from_value(v)
                    .with_context(|| format!("{what} 的响应结构不认识"))?;
                let f = f.data;
                let sha1 = f.sha1();
                let api_size = f.file_length;
                // 拿到 downloadUrl 后**先解 302**：edge 域对 Range 404，真文件在 302 目标上
                match f.download_url.clone() {
                    None => CfResolved {
                        name,
                        slug,
                        file_name: f.file_name.clone(),
                        url: None,
                        sha1,
                        size: api_size,
                        project_id: r.project_id,
                        file_id: r.file_id,
                        // ⚠️ downloadUrl 为空有**两种完全不同的原因**，混成一句会误导用户：
                        //   · fileStatus=4（Processing）：文件还在上传/审核，**等一下重跑就行**
                        //   · 禁分发：**永远下不了**，只能手动
                        // 实测 IWS 那个包里有 2 个 fileStatus=4 的，原来被报成"作者禁止分发"。
                        manual_reason: Some(match f.file_status {
                            Some(4) => "文件正在处理中（Processing）—— 稍后重跑即可".to_string(),
                            Some(2) => "作者限制分发（ApprovedWithRestrictions）".to_string(),
                            Some(3) => "文件被拒绝（Rejected）".to_string(),
                            Some(5) => "需要修改后才能发布（ChangesRequired）".to_string(),
                            Some(6) => "文件已被作者删除（Deleted）".to_string(),
                            Some(7) => "文件已归档（Archived）".to_string(),
                            Some(s) => format!("API 未给直链（fileStatus={s}）"),
                            None => "作者禁止第三方分发（API 未给直链）".to_string(),
                        }),
                    },
                    Some(raw) => match resolve_real_url(&noredir, &raw).await? {
                        RealUrl::Dead(why) => CfResolved {
                            name,
                            slug,
                            file_name: f.file_name.clone(),
                            url: None,
                            sha1,
                            size: api_size,
                            project_id: r.project_id,
                            file_id: r.file_id,
                            manual_reason: Some(why),
                        },
                        RealUrl::Ok { url, size } => CfResolved {
                            name,
                            slug,
                            file_name: f.file_name.clone(),
                            url: Some(url),
                            sha1,
                            // HEAD 给的 content-length 比 API 的 fileLength 更贴近实际
                            size: size.or(api_size),
                            project_id: r.project_id,
                            file_id: r.file_id,
                            manual_reason: None,
                        },
                    },
                }
            }
        };
        cache.insert(k, resolved.clone());
        out.push(resolved);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_only_for_429_and_5xx() {
        assert_eq!(retry_decision(429), RetryAction::Retry);
        assert_eq!(retry_decision(503), RetryAction::Retry);
        assert_eq!(retry_decision(500), RetryAction::Retry);
        assert_eq!(retry_decision(403), RetryAction::GiveUp);
        assert_eq!(retry_decision(404), RetryAction::GiveUp);
        assert_eq!(retry_decision(400), RetryAction::GiveUp);
        assert_eq!(retry_decision(200), RetryAction::GiveUp);
    }

    #[test]
    fn sha1_picked_by_algo_not_position() {
        // hashes 是数组，sha1 的 algo == 1；顺序不保证，必须按 algo 找
        let f: CfFile = serde_json::from_str(
            r#"{"fileName":"a.jar","downloadUrl":"https://cdn/a.jar",
                "fileLength":10,
                "hashes":[{"algo":2,"value":"md5xx"},{"algo":1,"value":"sha1xx"}]}"#,
        )
        .unwrap();
        assert_eq!(f.sha1().as_deref(), Some("sha1xx"));
        assert_eq!(f.file_length, Some(10));
    }

    #[test]
    fn sha1_absent_is_none_not_empty() {
        let f: CfFile =
            serde_json::from_str(r#"{"fileName":"a.jar","hashes":[{"algo":2,"value":"m"}]}"#)
                .unwrap();
        assert_eq!(f.sha1(), None);
        assert_eq!(f.download_url, None);
    }

    #[test]
    fn forbidden_error_hints_at_the_key() {
        let e = api_error("POST /v1/mods", 403, r#"{"error":"bad key"}"#).to_string();
        assert!(e.contains("403"), "{e}");
        assert!(e.contains("CURSEFORGE_API_KEY"), "403 必须指向 key: {e}");
        // 非 403 不该出现 key 提示，否则会把「服务端抖动」误导成「key 坏了」
        let e = api_error("POST /v1/mods", 503, "busy").to_string();
        assert!(!e.contains("CURSEFORGE_API_KEY"), "{e}");
    }

    #[test]
    fn backoff_is_clamped() {
        assert_eq!(backoff_ms(None), 2_000);
        assert_eq!(backoff_ms(Some(1)), 1_000);
        assert_eq!(backoff_ms(Some(0)), 200); // 下限，别退避成 0
        assert_eq!(backoff_ms(Some(999)), 10_000); // 上限，别被服务端卡死
    }
}
