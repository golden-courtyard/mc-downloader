//! 把 Minecraft 相关文件放到正确位置（下载源由用户在 `[source]` 配置）。
//!
//! 拆成 lib + bin 两个 target：`main.rs` 只做 CLI 解析与分派，
//! 逻辑全部住在这里，**为的是可测**——bin crate 的模块无法写集成测试。

/// 子命令编排层（`fetch` / `run` / `pack` / `vanilla` / `probe`）。
///
/// 这里给进程内前端复用与 CLI 相同的编排逻辑。**稳定性：编排层的 API
/// 随 CLI 演进，不承诺跨大版本稳定**；需要长期稳定接口的前端应锁定
/// `mc-downloader` 的具体版本，或继续使用 CLI 的进程边界。
pub mod commands;

pub mod config;
pub mod download;
pub mod fabric;
pub mod forge;
pub mod httpname;
pub mod manifest;
pub mod motw;
pub mod neoforge;
pub mod pack;
pub use pack::curseforge;
pub mod pathsafe;
pub mod piece;
pub mod progress;
pub mod scheduler;
pub mod settings;
pub mod source;
pub mod summary;
pub mod url_list;
pub mod vanilla;
pub mod verify;
pub mod version;
