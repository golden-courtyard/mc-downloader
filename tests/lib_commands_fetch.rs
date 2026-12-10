//! 从 lib 直接调用 `commands::fetch::run` 的集成回归。
//!
//! 这条测试不启动 `mc-downloader` 子进程：`FetchArgs` 与 `Ctx` 都从
//! `mc_downloader::commands` 构造，验证外部前端能复用同一份编排。假源只用标准库。

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mc_downloader::commands::Ctx;
use mc_downloader::commands::fetch::{self, FetchArgs};
use mc_downloader::download::DownloadOpts;
use mc_downloader::settings::SourceSettings;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mcd-lib-commands-{}-{tag}-{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建测试临时目录失败");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 只服务一个很小的 GET；`FetchArgs` 已给 size 和 name，因此不会先发 HEAD。
struct FakeOrigin {
    addr: SocketAddr,
    methods: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeOrigin {
    fn start(payload: Arc<Vec<u8>>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("绑定测试服务器失败");
        let addr = listener.local_addr().expect("读取测试服务器地址失败");
        listener
            .set_nonblocking(true)
            .expect("设置 accept 非阻塞失败");
        let methods = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_methods = methods.clone();
        let thread_stop = stop.clone();
        let accept = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(e) = serve(stream, &payload, &thread_methods) {
                            eprintln!("[lib-commands-fakeorigin] {e}");
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            methods,
            stop,
            accept: Some(accept),
        }
    }

    fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.addr.port())
    }

    fn methods(&self) -> Vec<String> {
        self.methods.lock().expect("请求记录锁中毒").clone()
    }
}

impl Drop for FakeOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn read_request_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 16 * 1024 || buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_length: usize,
    body: Option<&[u8]>,
) -> io::Result<()> {
    write!(stream, "HTTP/1.1 {status} {reason}\r\n")?;
    write!(stream, "Content-Length: {content_length}\r\n")?;
    write!(stream, "Connection: close\r\n\r\n")?;
    if let Some(body) = body {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn serve(mut stream: TcpStream, payload: &[u8], methods: &Mutex<Vec<String>>) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let head = read_request_head(&mut stream)?;
    let method = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default()
        .to_string();
    methods.lock().expect("请求记录锁中毒").push(method.clone());
    match method.as_str() {
        "GET" => write_response(&mut stream, 200, "OK", payload.len(), Some(payload)),
        "HEAD" => write_response(&mut stream, 200, "OK", payload.len(), None),
        _ => write_response(&mut stream, 405, "Method Not Allowed", 0, None),
    }
}

#[tokio::test]
async fn fetch_run_downloads_from_lib_without_subprocess() {
    let payload = Arc::new(b"lib-orchestration".to_vec());
    let server = FakeOrigin::start(payload.clone());
    let tmp = TempDir::new("fetch");
    let out_dir = tmp.path().join("downloads");
    fs::create_dir_all(&out_dir).expect("创建下载目录失败");

    let ctx = Ctx {
        opts: DownloadOpts {
            retries: 0,
            timeout_secs: 5,
            ..DownloadOpts::default()
        },
        net: "直连".to_string(),
        source: SourceSettings::default(),
        config_path: None,
    };
    let args = FetchArgs {
        url: server.url("small.bin"),
        sha1: None,
        sha256: None,
        dir: out_dir.clone(),
        size: Some(payload.len() as u64),
        name: Some("small.bin".to_string()),
        force: false,
        mirrors: Vec::new(),
        no_content_disposition: true,
    };

    fetch::run(args, &ctx)
        .await
        .expect("从 lib 调用 fetch 应成功");

    let got = fs::read(out_dir.join("small.bin")).expect("读取下载成品失败");
    assert_eq!(got, payload.as_slice(), "成品内容与假源不一致");
    let methods = server.methods();
    assert!(
        methods.iter().any(|m| m == "GET"),
        "size 与 name 都已知时仍应发起 GET，实际方法序列: {methods:?}"
    );
}
