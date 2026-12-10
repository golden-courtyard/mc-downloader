//! `fetch --sha256` 的端到端回归：第一次哈希不符必须真的重下一次，仍不符则失败。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("mcd-fetch-sha256-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("创建临时目录");
    p
}

/// 监听恰好两次 GET，返回固定 4 字节体。非阻塞轮询避免“只来一次”时 join 永远卡住。
fn start_server() -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定测试服务器");
    listener.set_nonblocking(true).expect("设置非阻塞");
    let addr = listener.local_addr().expect("读取地址");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);

    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while counter.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request);
                    let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4\r\nConnection: close\r\n\r\nGOOD";
                    stream.write_all(response).expect("写测试响应");
                    stream.flush().expect("flush 测试响应");
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    (format!("http://{addr}/blob.bin"), hits, handle)
}

fn run_fetch(dir: &Path, url: &str, sha256: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mc-downloader"))
        .args(["fetch", url, "--dir"])
        .arg(dir)
        .args(["--name", "blob.bin", "--size", "4", "--sha256", sha256])
        .output()
        .expect("运行 fetch")
}

#[test]
fn fetch_sha256_mismatch_redownloads_once_then_fails() {
    let dir = scratch("mismatch");
    let (url, hits, server) = start_server();
    let wrong = "00".repeat(32);

    let out = run_fetch(&dir, &url, &wrong);
    server.join().expect("等待测试服务器结束");
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(!out.status.success(), "SHA256 两次都不符时必须失败");
    assert!(
        stderr.contains("sha256 不匹配"),
        "错误必须点名 sha256，而不是静默通过: {stderr}"
    );
    assert!(
        stderr.contains("已重下一次仍不符"),
        "错误必须证明已经重下过一次: {stderr}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "SHA256 不符后必须再下载一次（正好两次 GET）"
    );
    assert!(
        !dir.join("blob.bin").exists(),
        "最终校验失败时不应把坏成品留在目录里"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
