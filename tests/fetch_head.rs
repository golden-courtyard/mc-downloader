//! `fetch` 的 HEAD 探测回归锁（issue #21）。
//!
//! 给了 `--name` 但没有 `--size` 时，旧条件把整个 HEAD 段跳过，导致大小未知、
//! 静默退回单流，`--piece-conns` 看起来配了却完全没生效。
//!
//! 这里用真实二进制跑端到端：`commands::fetch` 住在 bin target，只有这样才能覆盖
//! `HEAD -> 大小提示 -> GET` 的编排。假源只用标准库，跨平台、无需 Python。

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
            "mcd-fetch-head-{}-{tag}-{stamp}",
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

/// 记录收到的请求方法；HEAD 是否真的先发出来由它判定。
struct FakeOrigin {
    addr: SocketAddr,
    methods: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeOrigin {
    fn start(payload: Arc<Vec<u8>>, head_status: u16) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("绑定 127.0.0.1:0 失败");
        let addr = listener.local_addr().expect("读取监听地址失败");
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
                        let payload = payload.clone();
                        let methods = thread_methods.clone();
                        thread::spawn(move || {
                            if let Err(e) = serve(stream, &payload, head_status, &methods) {
                                eprintln!("[fakeorigin] 连接处理失败: {e}");
                            }
                        });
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
        if let Some(h) = self.accept.take() {
            let _ = h.join();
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

fn requested_range(head: &str, total: usize) -> Option<(usize, usize)> {
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("range") {
            continue;
        }
        let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
        let start: usize = start.parse().ok()?;
        let end_excl = if end.is_empty() {
            total
        } else {
            (end.parse::<usize>().ok()? + 1).min(total)
        };
        return Some((start, end_excl));
    }
    None
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> io::Result<()> {
    write!(stream, "HTTP/1.1 {status} {reason}\r\n")?;
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    write!(stream, "Connection: close\r\n\r\n")?;
    if let Some(body) = body {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn serve(
    mut stream: TcpStream,
    payload: &[u8],
    head_status: u16,
    methods: &Mutex<Vec<String>>,
) -> io::Result<()> {
    // Windows 上 accept 出来的 socket 会继承监听端的非阻塞模式。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let head = read_request_head(&mut stream)?;
    let request_line = head.lines().next().unwrap_or_default();
    let method = request_line.split_whitespace().next().unwrap_or_default();
    methods
        .lock()
        .expect("请求记录锁中毒")
        .push(method.to_string());

    if method.eq_ignore_ascii_case("HEAD") {
        let headers = if head_status == 200 {
            vec![("Content-Length", payload.len().to_string())]
        } else {
            vec![("Content-Length", "0".to_string())]
        };
        let reason = if head_status == 200 {
            "OK"
        } else {
            "Method Not Allowed"
        };
        return write_response(&mut stream, head_status, reason, &headers, None);
    }

    if !method.eq_ignore_ascii_case("GET") {
        return write_response(
            &mut stream,
            405,
            "Method Not Allowed",
            &[("Content-Length", "0".to_string())],
            None,
        );
    }

    match requested_range(&head, payload.len()) {
        Some((start, end_excl)) => {
            let body = &payload[start..end_excl];
            let headers = vec![
                (
                    "Content-Range",
                    format!(
                        "bytes {start}-{}/{total}",
                        end_excl - 1,
                        total = payload.len()
                    ),
                ),
                ("Content-Length", body.len().to_string()),
            ];
            write_response(&mut stream, 206, "Partial Content", &headers, Some(body))
        }
        None => {
            let headers = vec![("Content-Length", payload.len().to_string())];
            write_response(&mut stream, 200, "OK", &headers, Some(payload))
        }
    }
}

fn fetch(server: &FakeOrigin, dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mc-downloader"))
        .args(["--retry", "0", "--timeout", "5", "fetch"])
        .arg(server.url("out.bin"))
        .arg("--dir")
        .arg(dir)
        .args(["--name", "out.bin", "--piece-conns", "4"])
        .output()
        .expect("启动 mc-downloader 失败")
}

fn describe(out: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// 判据 1：`--name` 已给、`--size` 未给时，仍必须先发 HEAD，并把长度带进下载任务。
#[test]
fn name_without_size_still_probes_head_and_uses_its_size() {
    let payload = Arc::new((0..4096).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let server = FakeOrigin::start(payload.clone(), 200);
    let tmp = TempDir::new("name-no-size");

    let out = fetch(&server, tmp.path());
    assert!(out.status.success(), "下载应成功:\n{}", describe(&out));
    assert_eq!(
        fs::read(tmp.path().join("out.bin")).expect("读取成品失败"),
        *payload,
        "成品内容不一致"
    );

    let methods = server.methods();
    assert_eq!(
        methods.first().map(String::as_str),
        Some("HEAD"),
        "给了 --name 但没有 --size 时仍必须先发 HEAD，实际请求序列: {methods:?}"
    );
    assert!(
        methods.iter().any(|m| m == "GET"),
        "HEAD 之后还应发出下载 GET，实际请求序列: {methods:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("大小 : 4096 bytes"),
        "HEAD 探到的长度没有进入任务大小提示:\n{}",
        describe(&out)
    );
}

/// 判据 2：HEAD 返回 405 时探测失败只降级，真实 GET 仍应把文件下完。
#[test]
fn head_405_falls_back_to_single_stream_without_failing_download() {
    let payload = Arc::new((0..32 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let server = FakeOrigin::start(payload.clone(), 405);
    let tmp = TempDir::new("head-405");

    let out = fetch(&server, tmp.path());
    assert!(
        out.status.success(),
        "HEAD 405 不应让下载失败:\n{}",
        describe(&out)
    );
    assert_eq!(
        fs::read(tmp.path().join("out.bin")).expect("读取成品失败"),
        *payload,
        "HEAD 405 后的单流 GET 内容不一致"
    );

    let methods = server.methods();
    assert_eq!(
        methods.first().map(String::as_str),
        Some("HEAD"),
        "必须实际尝试 HEAD，实际请求序列: {methods:?}"
    );
    assert!(
        methods.iter().any(|m| m == "GET"),
        "HEAD 失败后还应发出 GET，实际请求序列: {methods:?}"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("HEAD 返回 HTTP 405"),
        "stderr 应说明 HEAD 返回 405:\n{}",
        describe(&out)
    );
    assert!(
        stderr.contains("大小未知，单流"),
        "stderr 应明确说明大小未知会单流，不能静默:\n{}",
        describe(&out)
    );
}
