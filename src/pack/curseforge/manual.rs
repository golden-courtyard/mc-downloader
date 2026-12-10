use anyhow::{Context, Result};
use std::path::Path;

use crate::pack::spec::PackEntry;

use super::{CfResolved, MODS_DIR};

/// 极简 URL 编码（只用于搜索词：空格 → `+`，其余非 unreserved 字符转 %XX）
fn urlencode(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(b as char)
            }
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// 禁分发条目的人工下载页
pub fn page_url(slug: &str, file_id: u32) -> String {
    format!("https://www.curseforge.com/minecraft/mc-mods/{slug}/files/{file_id}")
}

/// 分拣：可下载的变成 [`PackEntry`]（路径 `mods/<fileName>`），其余进人工清单。
///
/// `fileName` 来自 CurseForge 的 API 响应（别人写的元数据），不是可信输入：
/// 含分隔符或 `..` 的，**降级进人工清单**而不是整包失败 —— 一个坏条目不该毁掉整次安装，
/// 但也不能让它落盘（`pathsafe` 再兜一层）。
pub fn split(resolved: Vec<CfResolved>) -> (Vec<PackEntry>, Vec<CfResolved>) {
    let mut entries = Vec::new();
    let mut manual = Vec::new();
    for r in resolved {
        match r.url.clone() {
            Some(url) => {
                let Ok(name) = crate::pathsafe::check_name(&r.file_name) else {
                    eprintln!(
                        "[!] CurseForge 返回的文件名不安全，已放进人工清单: {:?} (project {})",
                        r.file_name, r.project_id
                    );
                    manual.push(r);
                    continue;
                };
                entries.push(PackEntry {
                    path: format!("{MODS_DIR}/{name}"),
                    url,
                    sha1: r.sha1.clone(),
                    size: r.size,
                })
            }
            None => manual.push(r),
        }
    }
    (entries, manual)
}

/// 把禁分发清单写到 `<dir>/manual.txt`；返回文件路径。清单为空时不写文件（返回 None）。
pub fn write_manual(dir: &Path, items: &[CfResolved]) -> Result<Option<std::path::PathBuf>> {
    if items.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("建目录失败: {}", dir.display()))?;
    let mut s = String::new();
    s.push_str(&format!(
        "以下 {} 个 mod 的作者禁止第三方分发，需手动下载：\n",
        items.len()
    ));
    for (i, m) in items.iter().enumerate() {
        let why = m.manual_reason.as_deref().unwrap_or("无法获取直链");
        s.push_str(&format!(
            "  {}. {}\n     CurseForge: {}   [{}]\n     可试 Modrinth: https://modrinth.com/mods?q={}\n",
            i + 1,
            m.name,
            page_url(&m.slug, m.file_id),
            why,
            urlencode(&m.name)
        ));
    }
    s.push_str("\n放到位后重跑本命令即可（已下载的会跳过）。\n");
    s.push_str("（若某文件本属资源包/光影，请自行移到 resourcepacks/ 或 shaderpacks/。）\n");
    s.push_str(
        "⚠️ Modrinth 上未必有同一个 mod；同名也可能是不同项目 —— 请核对作者与 MC 版本再下载。\n",
    );

    let path = dir.join("manual.txt");
    std::fs::write(&path, s).with_context(|| format!("写 {} 失败", path.display()))?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(url: Option<&str>, name: &str, file: &str) -> CfResolved {
        CfResolved {
            name: name.into(),
            slug: "some-mod".into(),
            file_name: file.into(),
            url: url.map(Into::into),
            sha1: Some("abc".into()),
            size: Some(7),
            project_id: 1,
            file_id: 22,
            manual_reason: url.is_none().then(|| "作者禁止第三方分发".to_string()),
        }
    }

    #[test]
    fn split_puts_mods_under_mods_dir() {
        let (entries, manual) = split(vec![
            resolved(Some("https://cdn/x.jar"), "X", "x.jar"),
            resolved(None, "Playmate", "p.jar"),
        ]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "mods/x.jar");
        assert_eq!(entries[0].url, "https://cdn/x.jar");
        assert_eq!(entries[0].sha1.as_deref(), Some("abc"));
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0].name, "Playmate");
    }

    #[test]
    fn page_url_shape() {
        assert_eq!(
            page_url("playmate", 6752633),
            "https://www.curseforge.com/minecraft/mc-mods/playmate/files/6752633"
        );
    }

    #[test]
    fn manual_txt_is_actionable() {
        let dir = std::env::temp_dir().join(format!("mcd-cf-manual-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let items = vec![
            resolved(None, "Playmate", ""),
            CfResolved {
                name: "Gone Mod".into(),
                slug: "gone".into(),
                file_name: String::new(),
                url: None,
                sha1: None,
                size: None,
                project_id: 9,
                file_id: 99,
                manual_reason: Some("API 查不到该文件（可能已被作者删除）".into()),
            },
        ];
        let p = write_manual(&dir, &items)
            .unwrap()
            .expect("非空清单应写文件");
        let text = std::fs::read_to_string(&p).unwrap();

        // 头部条数 + 1 基编号 + 可点的页面链接 + 各自的原因 + 重跑提示
        assert!(text.contains("以下 2 个 mod"), "{text}");
        assert!(text.contains("1. Playmate"), "{text}");
        assert!(text.contains("2. Gone Mod"), "{text}");
        assert!(text.contains("files/22"), "第一条要带页面链接: {text}");
        assert!(text.contains("files/99"), "{text}");
        assert!(text.contains("作者禁止第三方分发"), "{text}");
        assert!(text.contains("API 查不到"), "两种原因要能区分: {text}");
        assert!(text.contains("重跑本命令"), "{text}");
        // 资源包/光影的错放提示（因为 CF manifest 无类别信息）
        assert!(text.contains("resourcepacks"), "{text}");

        // 空清单：不产文件
        assert!(write_manual(&dir, &[]).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
