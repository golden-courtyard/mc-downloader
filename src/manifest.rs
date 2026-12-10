use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::HashMap;

use crate::version::{Hashes, reject_unknown_hash_labels};

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub versions: Vec<Ver>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Ver {
    pub id: String,
    pub url: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// `version_manifest.json` 给的版本 JSON SHA1。
    ///
    /// `#[serde(default)]` 是向后兼容的硬要求：旧清单/第三方面板镜像可能没有这一项，
    /// 缺失时必须照旧可用，不能因为"没哈希"就拒绝整个版本。
    #[serde(default)]
    pub sha1: Option<String>,
    /// 可选的版本 JSON SHA256；不是 Mojang 当前字段，供自有镜像层补齐。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 可选的标签化哈希对象；未知算法标签会被 serde 拒绝。
    #[serde(default)]
    pub hashes: Option<Hashes>,
    /// 捕获剩余字段，仅用于拒绝 `sha512` 这类未认识算法标签。
    #[serde(default, flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl Ver {
    pub fn expected_hashes(&self) -> Result<Hashes> {
        reject_unknown_hash_labels(self.extra.keys().map(String::as_str))?;
        Hashes::from_sources(
            self.sha1.clone(),
            self.sha256.clone(),
            None,
            self.hashes.as_ref(),
        )
    }
}

/// `url` 是用户配的版本清单地址（`[source].metadata`）。**没有默认值**（issue #15）。
pub async fn fetch(client: &reqwest::Client, url: &str) -> Result<Manifest> {
    Ok(client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

pub fn find<'a>(m: &'a Manifest, id: &str) -> Result<&'a Ver> {
    if let Some(v) = m.versions.iter().find(|v| v.id == id) {
        return Ok(v);
    }
    let hint: Vec<&str> = m
        .versions
        .iter()
        .filter(|v| v.kind == "release")
        .take(8)
        .map(|v| v.id.as_str())
        .collect();
    bail!("找不到版本 {}。最近的正式版: {}", id, hint.join(", "))
}

#[cfg(test)]
mod tests {
    use super::Manifest;

    #[test]
    fn version_sha1_is_preserved_when_present() {
        let m: Manifest = serde_json::from_str(
            r#"{"versions":[{"id":"1.20.1","url":"https://example.invalid/1.20.1.json","type":"release","sha1":"0123456789abcdef0123456789abcdef01234567"}]}"#,
        )
        .expect("解析 manifest");

        assert_eq!(
            m.versions[0].sha1.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    /// 旧清单没有 `sha1` 时必须照旧解析成功：缺哈希是"少一层保证"，不是"版本不可用"。
    #[test]
    fn missing_version_sha1_stays_backward_compatible() {
        let m: Manifest = serde_json::from_str(
            r#"{"versions":[{"id":"1.20.1","url":"https://example.invalid/1.20.1.json","type":"release"}]}"#,
        )
        .expect("缺 sha1 的 manifest 仍应解析");

        assert!(m.versions[0].sha1.is_none());
        assert_eq!(m.versions[0].id, "1.20.1");
    }
    #[test]
    fn version_sha256_is_preserved() {
        let m: Manifest = serde_json::from_str(
            r#"{"versions":[{"id":"1.20.1","url":"https://example.invalid/1.20.1.json","type":"release","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
        )
        .expect("解析带 sha256 的 manifest");
        let hashes = m.versions[0].expected_hashes().expect("合并哈希");
        assert_eq!(
            hashes.sha256.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn unknown_flat_hash_algorithm_is_rejected_when_used() {
        let m: Manifest = serde_json::from_str(
            r#"{"versions":[{"id":"1.20.1","url":"https://example.invalid/1.20.1.json","type":"release","sha512":"abcd"}]}"#,
        )
        .expect("未知字段先捕获，使用时拒绝");
        let err = m.versions[0].expected_hashes().unwrap_err().to_string();
        assert!(err.contains("未知哈希算法标签"), "{err}");
    }
}
