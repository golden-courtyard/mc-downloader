use anyhow::Result;
use clap::{Parser, Subcommand};
use mc_downloader::commands::{self, Ctx};
use mc_downloader::download::{DEFAULT_WRITE_QUEUE, DownloadOpts, WriteOrder};
use mc_downloader::source::SourceShare;
use mc_downloader::{config, pack, progress, settings, summary};
use std::num::NonZeroUsize;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "mc-downloader",
    version,
    about = "把 Minecraft 相关文件放到正确位置（下载源由你在 [source] 配置）"
)]
struct Args {
    /// 代理地址，例如 http://127.0.0.1:7897
    ///
    /// 默认**直连**：Mojang CDN / Fabric meta / Modrinth CDN 在国内均直连可达。
    /// 只有直连拿不到（超时 / 000）时才加这个参数。
    #[arg(long, global = true)]
    proxy: Option<String>,

    /// 单个文件失败后的重试次数（指数退避 1s/2s/4s…）
    #[arg(long, global = true)]
    retry: Option<u32>,

    /// 同时下载的文件数（默认 16；别名 --jobs）
    #[arg(long, global = true, visible_alias = "jobs")]
    concurrency: Option<usize>,

    /// 单文件分片时的并发连接数（默认 4；别名 --conns）
    #[arg(long, global = true, visible_alias = "conns")]
    piece_conns: Option<usize>,

    /// 自适应连接数（AIMD：快则 +1，慢则减半；worker 上限为 2×piece-conns）
    #[arg(long, global = true)]
    adaptive: Option<bool>,

    /// 分片落盘顺序（默认自动：机械盘 sorted，SSD arrival）
    #[arg(long, global = true, value_enum, value_name = "ORDER")]
    write_order: Option<CliWriteOrder>,

    /// 按片序写的队列容量（默认 8）。队列满时下载 worker 等写盘，而不是继续堆积内存
    #[arg(long, global = true, value_name = "N")]
    write_queue: Option<NonZeroUsize>,

    /// 建连超时与单次读超时（秒，默认 30）。不是整请求总时限
    #[arg(long, global = true)]
    timeout: Option<u64>,

    /// 全局总带宽上限，如 `5M` / `500K`（1024 进制；纯数字 = 字节/秒）
    #[arg(long, global = true)]
    max_speed: Option<String>,

    /// 用户级配置文件路径（默认查平台配置目录；用 --print-config 看它读的是哪个）
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// 打印最终生效的配置（含每一项来自哪一层），然后退出
    #[arg(long, global = true)]
    print_config: bool,

    /// 不给可执行文件打 Mark-of-the-Web（默认会打，见 docs/user/usage.md）
    #[arg(long = "no-motw", global = true)]
    no_motw: bool,

    /// 进度改为向 stdout 逐行输出 JSON（v/task/done/total/speed/eta/state）
    ///
    /// 默认的人类可读进度行不变；开启后不再输出人类进度行。JSON 数值是原始字节，
    /// 不做 KB/MB 舍入。错误仍然走 stderr。
    #[arg(long, global = true)]
    json_progress: bool,

    /// 分片请求带 `If-Range`（默认关；只在同一个源内生效，见 #7 的讨论）
    #[arg(long = "if-range", global = true)]
    if_range: bool,

    /// 没有 SHA1 的文件直接拒绝下载（默认关）
    #[arg(long = "require-sha1", global = true)]
    require_sha1: bool,

    /// 源连续失败多少次后熔断（默认 1）
    ///
    /// 熔断后该源在冷却期内不参与分配；冷却到期只放一个探测，
    /// 探测成功才恢复。`--source-probe-threshold 1` 表示第一次失败就熔断。
    #[arg(long, global = true, value_name = "N")]
    source_probe_threshold: Option<u32>,

    /// 源首次熔断的基础冷却秒数（默认 2，指数退避封顶 60s）
    #[arg(long, global = true, value_name = "N")]
    source_cooldown_secs: Option<u64>,

    /// 多源份额分配（默认 auto）
    ///
    /// `off` = 与改动前逐字一致的旧选源，用于对照/回退。
    #[arg(long, global = true, value_enum, value_name = "MODE")]
    source_share: Option<CliSourceShare>,

    /// 单个 zip 条目解压后的上限（字节；默认 2 GiB = 2147483648）
    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        default_value_t = pack::DEFAULT_MAX_ENTRY_BYTES
    )]
    zip_max_entry_bytes: u64,

    /// 一次整合包解压的累计上限（字节；默认 8 GiB = 8589934592）
    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        default_value_t = pack::DEFAULT_MAX_TOTAL_BYTES
    )]
    zip_max_total_bytes: u64,

    /// 最大压缩比（解压后 / 压缩后，默认 1000:1）
    #[arg(
        long,
        global = true,
        value_name = "RATIO",
        default_value_t = pack::DEFAULT_MAX_COMPRESSION_RATIO
    )]
    zip_max_compression_ratio: u64,

    /// 子命令（`--print-config` 时可以不写）
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum CliWriteOrder {
    Sorted,
    Arrival,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum CliResume {
    Auto,
    Off,
}

impl From<CliResume> for commands::run::ResumeMode {
    fn from(value: CliResume) -> Self {
        match value {
            CliResume::Auto => Self::Auto,
            CliResume::Off => Self::Off,
        }
    }
}

impl From<CliWriteOrder> for WriteOrder {
    fn from(value: CliWriteOrder) -> Self {
        match value {
            CliWriteOrder::Sorted => Self::Sorted,
            CliWriteOrder::Arrival => Self::Arrival,
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum CliSourceShare {
    Auto,
    Off,
}

impl From<CliSourceShare> for SourceShare {
    fn from(value: CliSourceShare) -> Self {
        match value {
            CliSourceShare::Auto => Self::Auto,
            CliSourceShare::Off => Self::Off,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// 生成配置模板（建好平台配置目录，写入六个空的 [source] 键）
    ///
    /// 本工具不内置任何源，所以第一次用之前必须有一份配置。这条命令只做一件事：
    /// 把模板放到正确的位置，让"该改哪个文件"不再需要翻文档猜。
    Init {
        /// 写到指定目录（默认用平台配置目录）
        #[arg(long, short)]
        dir: Option<PathBuf>,
        /// 已存在也覆盖（会丢掉现有内容）
        #[arg(long)]
        force: bool,
    },
    /// 下载原版（client jar + libraries + assets）
    Vanilla {
        /// 版本 id，例如 1.20.1 / 26.3
        version: String,
        /// 目标 .minecraft 目录
        #[arg(short, long, default_value = ".")]
        dir: PathBuf,
    },
    /// 按下载脚本执行（脚本里可以有多个 [[task]]）
    Run {
        /// 脚本路径（TOML）
        script: PathBuf,
        /// 任务并行执行（默认串行）
        #[arg(long)]
        parallel: bool,
        /// 运行摘要写到指定路径（默认：脚本同目录的 `.mc-run-summary.json`）
        #[arg(long, value_name = "PATH", conflicts_with = "no_summary")]
        summary: Option<PathBuf>,
        /// 不写运行摘要
        #[arg(long = "no-summary")]
        no_summary: bool,
        /// 任务级续跑（默认 auto；off 时完全不读不写脚本旁的 .resume.json）
        #[arg(long, value_enum, default_value = "auto", value_name = "MODE")]
        resume: CliResume,
    },
    /// 下载单个 URL 到目录（分片 + 续传 + 重试 + 限速；长度未知时自动单流）
    ///
    /// 这是「下一个文件」的默认入口，比裸 curl 多做四件事：大文件自动分片并行、
    /// 断点续传、失败指数退避重试、可限速。服务器不给 Content-Length（如 chunked）时
    /// 不再报错，自动退化为单流下到 EOF（只是没法分片，会慢一些）。
    Fetch {
        /// 完整 URL
        url: String,
        /// 期望的 SHA-1（十六进制）；不符会重下一次，仍不符则失败
        #[arg(long, value_name = "HEX")]
        sha1: Option<String>,
        /// 期望的 SHA-256（十六进制）；与 --sha1 同时给出时两个都验
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// 目标目录
        #[arg(short, long, default_value = ".")]
        dir: PathBuf,
        /// 已知大小（可选）—— **只影响"分片还是单流"，不影响能否下载**
        ///
        /// 不给时会先发 HEAD 探测；**探测不到（如服务器用 `Transfer-Encoding: chunked`）就走单流**，
        /// 照常下到 EOF，只是没法分片（大文件会慢一些）。
        #[arg(short, long)]
        size: Option<u64>,
        /// 落地文件名（**默认从 URL 末段推导**，推不出时用 `out.bin`）
        ///
        /// 不给时取 URL 的最后一段（去掉 `?query` / `#fragment`、percent-decode）。
        /// 推不出（以 `/` 结尾、只有主机名）时才回落 `out.bin` 并提示。
        /// **别让默认值变成常量** —— 同目录连下多个文件时，`out.bin` 会互相覆盖。
        #[arg(short, long)]
        name: Option<String>,
        /// 目标已存在时覆盖
        ///
        /// **默认拒绝**：同名文件存在时直接报错退出，而不是覆盖或跳过。
        /// 跳过会让人以为"下好了"（sha1 为空时它就是这么判的），覆盖会丢上一个文件 ——
        /// 两种都不该是默认行为。
        #[arg(long)]
        force: bool,
        /// 额外镜像 URL（可重复，内容须与 url 相同）
        #[arg(long = "mirror")]
        mirrors: Vec<String>,
        /// 不读 Content-Disposition（默认会读：服务器给的文件名优先于 URL 末段）
        #[arg(long = "no-content-disposition")]
        no_content_disposition: bool,
    },
    /// 探测多个 URL 的真实下载速度（串行各测 N 秒），用来决定 mirrors 填哪个
    ///
    /// **为什么不并发测**：并发会互相抢带宽，测出来的排名是假的。
    /// 串行慢一点，但每个数都是真的。
    Probe {
        /// 要对比的 URL（至少两个才有意义）
        urls: Vec<String>,
        /// 每个 URL 测几秒
        #[arg(long, default_value = "5")]
        seconds: u64,
    },
    /// 安装整合包（.mrpack，或结构相同的 .zip）
    Pack {
        /// 整合包文件路径
        file: PathBuf,
        /// 目标 .minecraft 目录
        #[arg(short, long, default_value = ".")]
        dir: PathBuf,
    },
    /// 复核 MotW、SHA1/SHA256 与文件名风险（不调用杀软、不联网）
    ///
    /// 用法: mc-downloader verify <PATH>... [--sha1 <HEX>] [--sha256 <HEX>] [--json]
    ///
    /// `--sha1` / `--sha256` 的期望值对本次传入的每一个路径生效。
    /// MotW 只报告来源标记；本命令不调用 AV，`ok` 不构成安全结论。
    #[command(
        after_help = "退出码：\n  0  全部通过（哈希匹配且未发现文件名风险）\n  1  发现问题（哈希不符或文件名风险）\n  2  用法错误或 IO 错误"
    )]
    Verify {
        /// 要复核的文件（可多个）
        #[arg(required = true, num_args = 1.., value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// 期望的 SHA1（40 位十六进制；对所有 PATH 生效）
        #[arg(long, value_name = "HEX")]
        sha1: Option<String>,
        /// 期望的 SHA256（64 位十六进制；对所有 PATH 生效）
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// 输出稳定 JSON（每文件含 path / motw / hash / name_risks / ok）
        #[arg(long)]
        json: bool,
    },
}

/// 探测单个 URL：读 `secs` 秒，返回读到的字节数。
///

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args::parse();

    // verify 只读本地文件，不依赖网络与配置；在配置加载前分派，
    // 这样一份坏配置不会挡住完整性复核，也不会改变其它子命令的路径。
    match args.cmd.take() {
        Some(Cmd::Verify {
            paths,
            sha1,
            sha256,
            json,
        }) => {
            let verify_args = mc_downloader::verify::VerifyArgs {
                paths,
                sha1,
                sha256,
                json,
            };
            std::process::exit(mc_downloader::verify::run(&verify_args));
        }
        // 非 verify 子命令原样放回，后续配置加载与分派逻辑保持原行为。
        other => args.cmd = other,
    }

    // 只影响展示的进程级开关。放到配置加载前，所有会创建 Progress 的子命令
    // 都走同一个值；`--print-config` 不创建 reporter，因此不会产生额外输出。
    progress::set_json_progress(args.json_progress);

    // zip 炸弹闸门走 CLI：解压路径在库里的 blocking 代码中，启动时一次性设置，
    // 保证 `pack` 子命令与 `run` 脚本里的 pack 任务使用同一组额度。
    pack::set_zip_limits(pack::ZipLimits {
        max_entry_bytes: args.zip_max_entry_bytes,
        max_total_bytes: args.zip_max_total_bytes,
        max_compression_ratio: args.zip_max_compression_ratio,
    })?;

    // CLI 显式给 > 脚本（仅 run）> 用户配置 > 内置默认
    let dflt = DownloadOpts::default();

    // 用户级配置（持久默认值）。**不读 cwd**，搜索链见 `settings::locate`。
    let loaded = settings::load(args.config.as_deref())?;

    // 把 CLI 也表达成同一个 `Settings`，三层用同一套合并逻辑
    let cli_layer = settings::Settings {
        proxy: args.proxy.clone(),
        retries: args.retry,
        concurrency: args.concurrency,
        piece_conns: args.piece_conns,
        adaptive: args.adaptive,
        timeout_secs: args.timeout,
        max_speed: args.max_speed.clone(),
        motw: args.no_motw.then_some(false),
        // 命令行与脚本都不承载源：源属于"这台机器上有什么"（issue #15）
        source: settings::SourceSettings::default(),
    };
    let mut merged = settings::merge(&[("cli", &cli_layer), ("config", &loaded.settings)], &dflt);
    // `--if-range` 不进配置文件：它是"这次要不要冒险"的选择，不是机器默认值
    merged.opts.if_range = args.if_range;
    merged.opts.require_sha1 = args.require_sha1;
    // 源熔断参数只走命令行：它们是"这次下载的策略"，不是机器级默认值。
    let source_probe_threshold = args
        .source_probe_threshold
        .unwrap_or(dflt.source_probe_threshold);
    let source_cooldown_secs = args
        .source_cooldown_secs
        .unwrap_or(dflt.source_cooldown_secs);
    merged.opts.source_probe_threshold = source_probe_threshold;
    merged.opts.source_cooldown_secs = source_cooldown_secs;
    let source_share = args
        .source_share
        .map(SourceShare::from)
        .unwrap_or(dflt.source_share);
    merged.opts.source_share = source_share;
    merged.rows.push((
        "source_probe_threshold",
        source_probe_threshold.to_string(),
        if args.source_probe_threshold.is_some() {
            "cli"
        } else {
            "default"
        },
    ));
    merged.rows.push((
        "source_cooldown_secs",
        source_cooldown_secs.to_string(),
        if args.source_cooldown_secs.is_some() {
            "cli"
        } else {
            "default"
        },
    ));
    merged.rows.push((
        "source_share",
        source_share.as_str().to_string(),
        if args.source_share.is_some() {
            "cli"
        } else {
            "default"
        },
    ));
    // 写序也按本次目标盘决定，所以只做命令行覆盖；不写进用户级配置。
    merged.opts.write_order = args.write_order.map(Into::into).unwrap_or_default();
    merged.opts.write_queue = args
        .write_queue
        .map(NonZeroUsize::get)
        .unwrap_or(DEFAULT_WRITE_QUEUE);
    if args.print_config {
        let src = match &loaded.path {
            Some(p) => p.display().to_string(),
            None => "（没有配置文件，全走默认）".to_string(),
        };
        println!("[*] 配置文件: {src}");
        // 「默认放哪里」是用户最常问的一个问题，而"没有配置文件"时上面那句只说没读到、
        // 不说它在哪儿找过 —— 补一行查找路径（不保证存在，但用户就知道该往哪写）。
        for (i, p) in settings::search_paths().iter().enumerate() {
            let mark = if p.exists() { "存在" } else { "不存在" };
            println!("[*] 查找路径 {}: {}（{mark}）", i + 1, p.display());
        }
        println!("{:<14} {:<24} 来源", "键", "生效值");
        for (k, v, s) in &merged.rows {
            println!("{k:<14} {v:<24} {s}");
        }
        return Ok(());
    }

    // 限速：非法写法要在启动时立刻报错，不能静默当成"不限速"（两层都要查）
    for s in [
        args.max_speed.as_deref(),
        loaded.settings.max_speed.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        progress::parse_speed(s).ok_or_else(|| {
            anyhow::anyhow!(
                "--max-speed / 配置里的 max_speed 解析失败：`{s}`（例：5M / 500K / 1048576）"
            )
        })?;
    }
    let net = merged.opts.proxy.as_deref().unwrap_or("直连");
    // 给拆出去的子命令用：opts 是行为、net 是文案（同一个来源，分开存）
    let ctx = Ctx {
        opts: merged.opts.clone(),
        net: net.to_string(),
        source: loaded.settings.source.clone(),
        config_path: loaded.path.clone(),
    };

    let Some(cmd) = args.cmd else {
        anyhow::bail!(
            "需要子命令（vanilla / run / fetch / probe / pack）；`--help` 看用法，`--print-config` 看配置"
        );
    };
    match cmd {
        Cmd::Init { dir, force } => {
            let path = match dir {
                Some(d) => d.join("config.toml"),
                None => crate::settings::default_config_path().ok_or_else(|| {
                    anyhow::anyhow!(
                        "拿不到平台配置目录（APPDATA / XDG_CONFIG_HOME / HOME 都没设）。\n\
                         \x20 用 `--dir <目录>` 指定一个位置。"
                    )
                })?,
            };
            crate::settings::write_template(&path, force)?;
            println!("写好了：{}", path.display());
            println!();
            println!("下一步：");
            println!("  1) 填 [source] 的六个键 —— 每个键该指到哪一层见 docs/user/sources.md");
            println!("  2) mc-downloader --print-config        # 确认它读的是这个文件");
            println!("  3) mc-downloader vanilla 1.20.1 -d .minecraft");
            println!();
            println!("只想下单个文件？不用管这份配置：mc-downloader fetch <url> -d <dir>");
            return Ok(());
        }
        Cmd::Vanilla { version, dir } => {
            commands::vanilla::run(version, dir, &ctx).await?;
        }
        Cmd::Run {
            script,
            parallel,
            summary: summary_path,
            no_summary,
            resume,
        } => {
            let summary_cfg =
                summary::SummaryConfig::for_script(&script, summary_path.as_deref(), no_summary);
            let cfg = match config::Config::load(&script) {
                Ok(cfg) => cfg,
                Err(e) => {
                    let aliases = summary::SourceAliases::from_settings(&ctx.source);
                    if let Err(write_err) = summary::write_failure(&summary_cfg, &aliases, &e) {
                        eprintln!("[!] 运行摘要写入失败（不影响退出码）: {write_err}");
                    }
                    return Err(e);
                }
            };

            // 优先级：CLI 显式 > 脚本 > 用户配置 > 内置默认
            let script_layer = settings::Settings {
                proxy: cfg.proxy_filtered(),
                retries: cfg.network.retry,
                concurrency: cfg.download.concurrency,
                piece_conns: cfg.download.piece_conns,
                adaptive: cfg.download.adaptive,
                timeout_secs: cfg.network.timeout_secs,
                max_speed: cfg.download.max_speed.clone(),
                motw: None,
                source: settings::SourceSettings::default(),
            };
            let mut opts = settings::merge(
                &[
                    ("cli", &cli_layer),
                    ("script", &script_layer),
                    ("config", &loaded.settings),
                ],
                &dflt,
            )
            .opts;
            // 脚本不暴露这个开关：它是 main.rs 按任务类型决定的
            // （urls_file 批量任务在下面单点覆盖成 true）
            opts.continue_on_error = false;

            let total = cfg.tasks.len();
            println!("[*] 脚本: {} （{} 个任务）", script.display(), total);
            let resume = commands::run::ResumeMode::from(resume);
            let resume_path = (resume == commands::run::ResumeMode::Auto)
                .then(|| commands::run::resume_path_for_script(&script));
            commands::run::execute_with_options(
                &cfg.tasks,
                commands::run::RunOptions {
                    parallel,
                    continue_on_error: cfg.continue_on_error.unwrap_or(false),
                    opts: &opts,
                    src_cfg: &ctx.source,
                    cfg_path: ctx.config_path.as_deref(),
                    summary_cfg: &summary_cfg,
                    resume,
                    resume_path: resume_path.as_deref(),
                },
            )
            .await?;
        }
        Cmd::Fetch {
            url,
            sha1,
            sha256,
            dir,
            size,
            name,
            force,
            mirrors,
            no_content_disposition,
        } => {
            commands::fetch::run(
                commands::fetch::FetchArgs {
                    url,
                    sha1,
                    sha256,
                    dir,
                    size,
                    name,
                    force,
                    mirrors,
                    no_content_disposition,
                },
                &ctx,
            )
            .await?;
        }
        Cmd::Probe { urls, seconds } => {
            commands::probe::run(urls, seconds, &ctx).await?;
        }
        Cmd::Pack { file, dir } => {
            commands::pack::run(file, dir, &ctx).await?;
        }
        Cmd::Verify { .. } => {
            anyhow::bail!("内部错误：verify 未在配置加载前分派");
        }
    }
    Ok(())
}
