use anyhow::{Context, Result};
use serde::Deserialize;
use std::io::Read;

use super::{CF_MANIFEST, CfManifest, CfRef};

// ── serde 侧（只在模块内部用）──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct RawManifest {
    minecraft: RawMc,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Debug, Deserialize)]
struct RawMc {
    version: String,
    #[serde(default, rename = "modLoaders")]
    mod_loaders: Vec<RawLoader>,
}

#[derive(Debug, Deserialize)]
struct RawLoader {
    id: String,
    #[serde(default)]
    primary: bool,
}

#[derive(Debug, Deserialize)]
struct RawFile {
    #[serde(rename = "projectID")]
    project_id: u32,
    #[serde(rename = "fileID")]
    file_id: u32,
    #[serde(default)]
    required: bool,
}

// ── 纯函数（全部可单测，不碰网络/磁盘）─────────────────────────────────────

/// 这个字符串像不像 MC 版本号：形如 `x.y` 或 `x.y.z` 的**纯数字**。
///
/// ⚠️ **这个判据只能挡"明显不是版本号"的**（如 `"26.3 Fabric-v2"` 带空格/字母），
/// 挡不住"包版本号误填进 version 字段"（如 `"26.3"` 形状合法但可能未发布）。
/// 这是放宽 26.x 之后的真实取舍 —— 用户看到警告时应当知道它只是"**形状可疑**"，
/// 不是"版本不对"。
///
/// *为什么放宽*：MC 已改用年份编号。实测本机
/// `versions/26.1.2/26.1.2.json` → `type=release`、`releaseTime=2026-04-09`，
/// 官方 manifest 的 `latest.release` 就是 `"26.1.2"`。
/// 旧判据要求 `1.` 开头，会把**当前正式版**标成可疑 —— 那是错的。
pub fn looks_like_mc_version(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() {
        return false;
    }
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// `forge-47.4.10` → `Forge 47.4.10`；`neoforge-` 必须**先于** `forge-` 匹配。
/// 不认识的 id **原样返回**（别 bail —— 新加载器出现时不该让整个包装不了）。
pub fn loader_label(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return "无".to_string();
    }
    for (prefix, name) in [
        ("neoforge-", "NeoForge "),
        ("forge-", "Forge "),
        ("fabric-", "Fabric "),
    ] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return format!("{name}{rest}");
        }
    }
    raw.to_string()
}

/// 从 manifest 文本解析（**纯函数**，便于用字符串做单测）。
pub fn parse_manifest_str(text: &str) -> Result<CfManifest> {
    let raw: RawManifest =
        serde_json::from_str(text).with_context(|| format!("{CF_MANIFEST} 不是合法 JSON"))?;

    // primary 优先；没有 primary 就用第一个（真实包都有 primary，但别假设）
    let loader_raw = raw
        .minecraft
        .mod_loaders
        .iter()
        .find(|l| l.primary)
        .or_else(|| raw.minecraft.mod_loaders.first())
        .map(|l| l.id.clone())
        .unwrap_or_default(); // 空 ⇒ loader_label 会映射成「无」

    // 空 files 不报错：那是"这个包没有要下的 mod"，不是解析失败
    // （主理人 2026-10-22 裁决：refs 空即可，交给上层打印"可自动 0 个"）

    let refs = raw
        .files
        .into_iter()
        .map(|f| CfRef {
            project_id: f.project_id,
            file_id: f.file_id,
            required: f.required,
        })
        .collect();

    let label = loader_label(&loader_raw);
    Ok(CfManifest {
        name: raw.name.unwrap_or_else(|| "(未命名)".to_string()),
        mc: raw.minecraft.version,
        loader_raw,
        loader_label: label,
        refs,
    })
}

/// 从归档里读 manifest（薄封装，真正的解析在 [`parse_manifest_str`]）
pub fn parse_manifest(zip: &mut zip::ZipArchive<std::fs::File>) -> Result<CfManifest> {
    let mut text = String::new();
    zip.by_name(CF_MANIFEST)
        .with_context(|| format!("归档里没有 {CF_MANIFEST}"))?
        .read_to_string(&mut text)
        .with_context(|| format!("读 {CF_MANIFEST} 失败"))?;
    parse_manifest_str(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(mc: &str, loaders: &str, files: &str) -> String {
        format!(r#"{{"minecraft":{{"version":"{mc}","modLoaders":{loaders}}},"files":{files}}}"#)
    }

    #[test]
    fn real_shape_parses() {
        // 形状取自 challenge of death.zip（实测）
        let text = manifest(
            "1.20.1",
            r#"[{"id":"forge-47.4.10","primary":true}]"#,
            r#"[{"projectID":1066065,"fileID":6752633,"required":true,"isLocked":false},
                {"projectID":1,"fileID":2,"required":true}]"#,
        );
        let m = parse_manifest_str(&text).unwrap();
        assert_eq!(m.mc, "1.20.1");
        assert_eq!(m.loader_raw, "forge-47.4.10");
        assert_eq!(m.loader_label, "Forge 47.4.10");
        assert_eq!(m.name, "(未命名)");
        assert_eq!(m.refs.len(), 2);
        assert_eq!(
            m.refs[0],
            CfRef {
                project_id: 1066065,
                file_id: 6752633,
                required: true
            }
        );
    }

    #[test]
    fn primary_loader_wins() {
        let text = manifest(
            "1.21.1",
            r#"[{"id":"fabric-0.20.0"},{"id":"neoforge-21.1.251","primary":true}]"#,
            r#"[{"projectID":1,"fileID":2}]"#,
        );
        let m = parse_manifest_str(&text).unwrap();
        assert_eq!(m.loader_raw, "neoforge-21.1.251");
        assert_eq!(m.loader_label, "NeoForge 21.1.251");
    }

    #[test]
    fn loader_absent_is_not_a_panic() {
        let text = manifest("1.20.1", "[]", r#"[{"projectID":1,"fileID":2}]"#);
        let m = parse_manifest_str(&text).unwrap();
        assert_eq!(m.loader_raw, "", "manifest 没写就留空，别编一个占位串");
        assert_eq!(m.loader_label, "无");
    }

    /// 空 files **不是错误**（主理人裁决）：那是"这个包没有要下的 mod"
    #[test]
    fn empty_files_is_ok() {
        let text = manifest("1.20.1", "[]", "[]");
        let m = parse_manifest_str(&text).unwrap();
        assert!(m.refs.is_empty());
        assert_eq!(m.loader_label, "无");
    }

    #[test]
    fn loader_labels_are_normalized() {
        assert_eq!(loader_label("forge-47.4.10"), "Forge 47.4.10");
        assert_eq!(loader_label("neoforge-21.1.251"), "NeoForge 21.1.251");
        assert_eq!(loader_label("fabric-0.20.0"), "Fabric 0.20.0");
        assert_eq!(loader_label(""), "无");
        // 未知前缀：**原样返回**，别 bail（新加载器出现时不该整包装不了）
        assert_eq!(loader_label("custom-1.2.3"), "custom-1.2.3");
        // neoforge 不能被 forge 抢走（前缀顺序陷阱）
        assert!(loader_label("neoforge-1").starts_with("NeoForge"));
    }

    #[test]
    fn invalid_json_is_an_error() {
        assert!(parse_manifest_str("{not json").is_err());
    }

    /// 年份编号已是现实：26.1.2 是当前正式版（本机 versions/26.1.2 实测）
    #[test]
    fn year_based_versions_are_accepted() {
        assert!(looks_like_mc_version("26.1.2"));
        assert!(looks_like_mc_version("26.3"));
        assert!(looks_like_mc_version("1.20.1"));
        assert!(looks_like_mc_version("1.8.9"));
        assert!(looks_like_mc_version("1.21"));
        // 带空格/字母的仍挡住 —— 这是本判据**唯一**还能做的事
        assert!(!looks_like_mc_version("26.3 Fabric-v2"));
        assert!(!looks_like_mc_version("1.x"));
        assert!(!looks_like_mc_version("1"));
        assert!(!looks_like_mc_version("1.2.3.4"));
        assert!(!looks_like_mc_version(""));
        assert!(!looks_like_mc_version("  "));
    }

    /// 取舍必须写死在测试里：放宽之后，"包版本误填"这种再也测不出来
    #[test]
    fn pack_version_misplaced_is_no_longer_detectable() {
        // IWS 那个包写的是 "26.3"（可能是包版本号），但形状与合法 MC 版本无法区分
        assert!(looks_like_mc_version("26.3"));
    }
}
