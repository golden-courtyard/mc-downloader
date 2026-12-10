//! `verify` 子命令：在**没有可调用 AV 引擎**的机器上，做三项确定性复核。
//!
//! 检查边界：
//! 1. MotW（Windows `Zone.Identifier` 备用数据流）：是否 present，以及 `HostUrl=`。
//! 2. SHA1 / SHA256：总是计算，调用方给了期望值就逐项比对。
//! 3. 文件名风险：双扩展名、Windows 设备保留名、控制字符、尾点 / 尾空格。
//!
//! **这不是杀毒，也不是“安全”结论。** 本机 `Get-MpComputerStatus` 显示 Defender 关闭且签名
//! 为空，第三方 AV 也未安装；把不可用的 AV 做成硬依赖只会让检查静默失效。因此这里不调用
//! PowerShell、杀软、网络或任何外部程序，只读文件本身与 NTFS 备用数据流，结果是可复现的。
//!
//! 与 [`crate::pathsafe`] 的差异：
//! - `pathsafe::check_name` 是**落盘前**的拒绝策略，且 Windows 专属规则包在 `cfg!(windows)` 里；
//!   `verify` 是**落盘后**的报告策略，在 Linux 上也报告 Windows 相关风险，便于检查准备带到
//!   Windows 的文件名。
//! - `pathsafe` 不检查双扩展名；这里补上，并只把“末扩展名属于可执行 / 可运行类型”的情况
//!   算风险，避免把 `archive.tar.gz` 这类正常名字误报成双扩展名。
//! - `verify` 只看最终文件名，不检查绝对路径、`..`、目录穿越与 NTFS 冒号；这些是写入路径的
//!   安全问题，不是已存在文件的命名风险。
//!
//! 退出码固定为：`0` 全部通过；`1` 发现问题；`2` 用法或 IO 错误。

use serde::Serialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// 命令行传入的 verify 参数。哈希期望值对本次传入的**每一个**路径生效。
#[derive(Debug)]
pub struct VerifyArgs {
    pub paths: Vec<PathBuf>,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub json: bool,
}

/// `--json` 的顶层结构。`ok` 只覆盖哈希与文件名风险，不覆盖“文件安全”这种无法由本命令
/// 得出的结论；MotW 未 present 也不单独算失败，它是来源信息而非恶意判定。
#[derive(Debug, Serialize)]
pub struct VerificationReport {
    pub files: Vec<FileReport>,
    pub notice: &'static str,
}

#[derive(Debug, Serialize)]
pub struct FileReport {
    pub path: String,
    pub motw: MotwReport,
    pub hash: HashReport,
    pub name_risks: Vec<NameRisk>,
    pub ok: bool,
}

#[derive(Debug, Serialize)]
pub struct MotwReport {
    /// `present` / `not_present` / `read_error`。
    pub status: &'static str,
    /// 该扩展名是否属于 MotW 会标记的可执行 / 可运行类型。
    pub applicable: bool,
    /// Windows 才支持 ADS；非 Windows 为 false，`status` 仍是 not_present。
    pub supported: bool,
    pub present: bool,
    pub host_url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HashReport {
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub expected_sha1: Option<String>,
    pub expected_sha256: Option<String>,
    pub sha1_match: Option<bool>,
    pub sha256_match: Option<bool>,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct NameRisk {
    pub kind: &'static str,
    pub detail: String,
}

const NOTICE: &str = "ok 只表示哈希比对通过且未发现文件名风险；MotW 仅是来源标记。本命令不调用杀毒引擎，不构成安全结论。";

const RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// 执行 verify，打印结果，并返回约定退出码。调用方只负责把返回值交给进程退出。
pub fn run(args: &VerifyArgs) -> i32 {
    let expected_sha1 = match normalize_expected("--sha1", args.sha1.as_deref(), 40) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("verify: {e}");
            return 2;
        }
    };
    let expected_sha256 = match normalize_expected("--sha256", args.sha256.as_deref(), 64) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("verify: {e}");
            return 2;
        }
    };

    let report = evaluate(&args.paths, &expected_sha1, &expected_sha256);
    let code = exit_code(&report);

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("verify: JSON 序列化失败: {e}");
                return 2;
            }
        }
    } else {
        print_human(&report);
    }
    code
}

fn normalize_expected(flag: &str, raw: Option<&str>, len: usize) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = raw.trim();
    if value.len() != len || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{flag} 必须是 {len} 位十六进制，实际是 `{raw}`"));
    }
    Ok(Some(value.to_ascii_lowercase()))
}

fn evaluate(
    paths: &[PathBuf],
    expected_sha1: &Option<String>,
    expected_sha256: &Option<String>,
) -> VerificationReport {
    let files = paths
        .iter()
        .map(|path| {
            let motw = inspect_motw(path);
            let hash = inspect_hash(path, expected_sha1, expected_sha256);
            let name_risks = inspect_name(path);
            let ok = motw.error.is_none() && hash.ok && name_risks.is_empty();
            FileReport {
                path: path.to_string_lossy().into_owned(),
                motw,
                hash,
                name_risks,
                ok,
            }
        })
        .collect();
    VerificationReport {
        files,
        notice: NOTICE,
    }
}

fn exit_code(report: &VerificationReport) -> i32 {
    if report
        .files
        .iter()
        .any(|f| f.motw.error.is_some() || f.hash.error.is_some())
    {
        2
    } else if report.files.iter().any(|f| !f.ok) {
        1
    } else {
        0
    }
}

fn inspect_motw(path: &Path) -> MotwReport {
    let applicable = crate::motw::should_mark(path);
    let supported = cfg!(windows);
    if !supported {
        return MotwReport {
            status: "not_present",
            applicable,
            supported,
            present: false,
            host_url: None,
            error: None,
        };
    }

    match crate::motw::read_zone(path) {
        Ok(zone) => MotwReport {
            status: "present",
            applicable,
            supported,
            present: true,
            host_url: host_url_from_zone(&zone),
            error: None,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => MotwReport {
            status: "not_present",
            applicable,
            supported,
            present: false,
            host_url: None,
            error: None,
        },
        Err(e) => MotwReport {
            status: "read_error",
            applicable,
            supported,
            present: false,
            host_url: None,
            error: Some(e.to_string()),
        },
    }
}

fn host_url_from_zone(zone: &str) -> Option<String> {
    zone.lines().find_map(|line| {
        line.trim()
            .strip_prefix("HostUrl=")
            .map(|value| value.trim().to_string())
    })
}

fn inspect_hash(
    path: &Path,
    expected_sha1: &Option<String>,
    expected_sha256: &Option<String>,
) -> HashReport {
    match hash_file(path) {
        Ok((sha1, sha256)) => {
            let sha1_match = expected_sha1
                .as_ref()
                .map(|expected| expected.eq_ignore_ascii_case(&sha1));
            let sha256_match = expected_sha256
                .as_ref()
                .map(|expected| expected.eq_ignore_ascii_case(&sha256));
            HashReport {
                sha1: Some(sha1),
                sha256: Some(sha256),
                expected_sha1: expected_sha1.clone(),
                expected_sha256: expected_sha256.clone(),
                sha1_match,
                sha256_match,
                ok: sha1_match != Some(false) && sha256_match != Some(false),
                error: None,
            }
        }
        Err(e) => HashReport {
            sha1: None,
            sha256: None,
            expected_sha1: expected_sha1.clone(),
            expected_sha256: expected_sha256.clone(),
            sha1_match: None,
            sha256_match: None,
            ok: false,
            error: Some(format!("读取文件失败: {e}")),
        },
    }
}

fn hash_file(path: &Path) -> std::io::Result<(String, String)> {
    let mut file = File::open(path)?;
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha1.update(&buf[..n]);
        sha256.update(&buf[..n]);
    }
    Ok((hex::encode(sha1.finalize()), hex::encode(sha256.finalize())))
}

fn inspect_name(path: &Path) -> Vec<NameRisk> {
    let Some(os_name) = path.file_name() else {
        return vec![NameRisk {
            kind: "missing_file_name",
            detail: path.to_string_lossy().into_owned(),
        }];
    };
    let Some(name) = os_name.to_str() else {
        return vec![NameRisk {
            kind: "non_utf8_file_name",
            detail: path.to_string_lossy().into_owned(),
        }];
    };

    let mut risks = Vec::new();

    if has_dangerous_double_extension(name) {
        risks.push(NameRisk {
            kind: "double_extension",
            detail: format!("{name} 以可执行扩展名结尾，但前面还有一层扩展名"),
        });
    }

    let stem = name.split(".").next().unwrap_or(name).trim_end_matches(" ");
    if RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        risks.push(NameRisk {
            kind: "reserved_name",
            detail: format!("{name} 的开头是 Windows 设备保留名"),
        });
    }

    let controls: Vec<String> = name
        .chars()
        .filter(|ch| ch.is_control())
        .map(|ch| format!("U+{:04X}", ch as u32))
        .collect();
    if !controls.is_empty() {
        let mut detail = String::new();
        let _ = write!(detail, "文件名含控制字符: {}", controls.join(", "));
        risks.push(NameRisk {
            kind: "control_character",
            detail,
        });
    }

    if name.ends_with(".") || name.ends_with(" ") {
        risks.push(NameRisk {
            kind: "trailing_dot_or_space",
            detail: format!("{name} 以点或空格结尾"),
        });
    }

    risks
}

fn has_dangerous_double_extension(name: &str) -> bool {
    if !crate::motw::should_mark(Path::new(name)) {
        return false;
    }
    let Some(stem) = Path::new(name).file_stem() else {
        return false;
    };
    Path::new(stem).extension().is_some()
}

fn print_human(report: &VerificationReport) {
    for file in &report.files {
        let label = if file.ok {
            "[通过]"
        } else if file.motw.error.is_some() || file.hash.error.is_some() {
            "[错误]"
        } else {
            "[发现问题]"
        };
        println!("{label} {}", file.path);

        if !file.motw.supported {
            println!("  MotW: not present（当前平台没有 Windows ADS）");
        } else if let Some(error) = &file.motw.error {
            println!("  MotW: 读取失败: {error}");
        } else if file.motw.present {
            match &file.motw.host_url {
                Some(url) => println!("  MotW: present；HostUrl={url}"),
                None => println!("  MotW: present；未找到 HostUrl"),
            }
        } else {
            println!("  MotW: not present");
        }

        match (&file.hash.sha1, &file.hash.sha256) {
            (Some(sha1), Some(sha256)) => {
                println!("  SHA1:   {sha1}");
                println!("  SHA256: {sha256}");
            }
            _ => {
                if let Some(error) = &file.hash.error {
                    println!("  哈希: 无法计算: {error}");
                }
            }
        }
        print_match(
            "SHA1",
            file.hash.sha1_match.as_ref(),
            &file.hash.expected_sha1,
        );
        print_match(
            "SHA256",
            file.hash.sha256_match.as_ref(),
            &file.hash.expected_sha256,
        );

        if file.name_risks.is_empty() {
            println!("  文件名风险: 未发现");
        } else {
            for risk in &file.name_risks {
                println!("  文件名风险: {} - {}", risk.kind, risk.detail);
            }
        }
        println!("  结果: {}", if file.ok { "通过" } else { "未通过" });
    }

    let failed = report.files.iter().filter(|f| !f.ok).count();
    println!(
        "总结: {} 个文件，{} 个通过，{} 个未通过",
        report.files.len(),
        report.files.len() - failed,
        failed
    );
    println!("{}", report.notice);
}

fn print_match(label: &str, matched: Option<&bool>, expected: &Option<String>) {
    match (matched, expected) {
        (Some(true), Some(expected)) => println!("  {label} 比对: 匹配（期望 {expected}）"),
        (Some(false), Some(expected)) => println!("  {label} 比对: 不匹配（期望 {expected}）"),
        _ => println!("  {label} 比对: 未提供期望值（仅计算）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("mcd-verify-test-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("创建测试临时目录");
            Self(dir)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).expect("写测试文件");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn motw_absent_reports_not_present() {
        let dir = TempDir::new();
        let path = dir.file("plain.bin", b"no zone stream");
        let motw = inspect_motw(&path);
        assert!(!motw.present);
        assert_eq!(motw.status, "not_present");
        assert!(motw.error.is_none());
    }

    #[test]
    fn hash_mismatch_is_failure_and_exit_code_one() {
        let dir = TempDir::new();
        let path = dir.file("payload.bin", b"hello verify");
        let expected_sha1 = Some("00".repeat(20));
        let expected_sha256 = None;
        let report = evaluate(&[path], &expected_sha1, &expected_sha256);
        assert_eq!(report.files[0].hash.sha1_match, Some(false));
        assert!(!report.files[0].ok);
        assert_eq!(exit_code(&report), 1);
    }

    #[test]
    fn double_extension_and_reserved_name_are_reported() {
        let double = inspect_name(Path::new("a.jpg.exe"));
        assert!(
            double.iter().any(|risk| risk.kind == "double_extension"),
            "{double:?}"
        );

        let reserved = inspect_name(Path::new("CON.txt"));
        assert!(
            reserved.iter().any(|risk| risk.kind == "reserved_name"),
            "{reserved:?}"
        );
    }

    #[test]
    fn json_has_the_stable_per_file_fields() {
        let dir = TempDir::new();
        let path = dir.file("plain.bin", b"json");
        let report = evaluate(&[path], &None, &None);
        let value = serde_json::to_value(&report).expect("verify 报告应能序列化");
        let file = &value["files"][0];
        for field in ["path", "motw", "hash", "name_risks", "ok"] {
            assert!(file.get(field).is_some(), "缺字段 {field}: {file}");
        }
        assert_eq!(file["motw"]["status"].as_str(), Some("not_present"));
        assert!(file["hash"]["sha1"].is_string());
        assert!(file["hash"]["sha256"].is_string());
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex::encode(Sha256::new().finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut abc = Sha256::new();
        abc.update(b"a");
        abc.update(b"bc");
        assert_eq!(
            hex::encode(abc.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn host_url_is_parsed_from_zone_text() {
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.test/a.exe\r\n";
        assert_eq!(
            host_url_from_zone(zone).as_deref(),
            Some("https://example.test/a.exe")
        );
    }
}
