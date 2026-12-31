// 本地真实 IP 解析代理：HTTP 转发 / HTTPS CONNECT 隧道 / WebSocket 升级 + true-access 兼容控制接口
use crate::dns::DnsCache;
use crate::logger::{info, warn};
use crate::net::{detect_direct_bind_address, is_ipv4, parse_host_port};
use serde_json::{json, Value};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};
use url::Url;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_CONTROL_BODY: usize = 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 8000;

pub enum Command {
    Suspend(oneshot::Sender<Result<(), String>>),
    Resume(oneshot::Sender<Result<(), String>>),
    Shutdown,
}

pub struct Shared {
    pub bind_address: RwLock<String>,
    pub direct_exit: AtomicBool,
    pub suspended: AtomicBool,
    pub cache_path: String,
    pub cache: Arc<DnsCache>,
    pub ctrl_tx: mpsc::UnboundedSender<Command>,
    pub log_dir: PathBuf,
    pub config_path: PathBuf,
}

pub struct ProxyOptions {
    pub port: u16,
    pub cache_path: PathBuf,
    pub bind_address: String,
    pub direct_exit: bool,
    pub connect_timeout_ms: Option<u64>,
    pub log_dir: PathBuf,
    pub config_path: PathBuf,
}

pub struct ProxyHandle {
    pub port: u16,
    pub shared: Arc<Shared>,
    pub ctrl_tx: mpsc::UnboundedSender<Command>,
    pub task: Option<tokio::task::JoinHandle<()>>,
}

impl ProxyHandle {
    pub async fn set_suspended(&self, suspended: bool) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        let cmd = if suspended {
            Command::Suspend(tx)
        } else {
            Command::Resume(tx)
        };
        self.ctrl_tx
            .send(cmd)
            .map_err(|_| "代理主循环已退出".to_string())?;
        rx.await.map_err(|_| "代理主循环已退出".to_string())?
    }

    pub fn shutdown(&self) {
        let _ = self.ctrl_tx.send(Command::Shutdown);
    }
}

enum AcceptEvent {
    Accepted(std::io::Result<(TcpStream, std::net::SocketAddr)>),
    Command(Option<Command>),
}

pub async fn spawn_proxy(opts: ProxyOptions) -> Result<ProxyHandle, String> {
    let cache = Arc::new(DnsCache::new(&opts.cache_path)?);
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, opts.port))
        .await
        .map_err(|e| format!("监听 127.0.0.1:{} 失败: {}", opts.port, e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取监听地址失败: {}", e))?
        .port();
    let connect_timeout =
        Duration::from_millis(opts.connect_timeout_ms.unwrap_or(DEFAULT_CONNECT_TIMEOUT_MS));
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        bind_address: RwLock::new(opts.bind_address.clone()),
        direct_exit: AtomicBool::new(opts.direct_exit),
        suspended: AtomicBool::new(false),
        cache_path: opts.cache_path.display().to_string(),
        cache: cache.clone(),
        ctrl_tx: ctrl_tx.clone(),
        log_dir: opts.log_dir.clone(),
        config_path: opts.config_path.clone(),
    });
    let shared_task = shared.clone();
    let task = tokio::spawn(async move {
        let mut listener_opt = Some(listener);
        loop {
            let event = match listener_opt.as_ref() {
                Some(l) => tokio::select! {
                    accepted = l.accept() => AcceptEvent::Accepted(accepted),
                    cmd = ctrl_rx.recv() => AcceptEvent::Command(cmd),
                },
                None => AcceptEvent::Command(ctrl_rx.recv().await),
            };
            match event {
                AcceptEvent::Accepted(Ok((stream, _peer))) => {
                    let sh = shared_task.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, sh, connect_timeout).await;
                    });
                }
                AcceptEvent::Accepted(Err(e)) => {
                    warn(format!("accept 失败: {}", e));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                AcceptEvent::Command(Some(Command::Suspend(reply))) => {
                    listener_opt = None;
                    shared_task.suspended.store(true, Ordering::SeqCst);
                    info("代理已挂起");
                    let _ = reply.send(Ok(()));
                }
                AcceptEvent::Command(Some(Command::Resume(reply))) => {
                    if listener_opt.is_some() {
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).await {
                        Ok(l) => {
                            listener_opt = Some(l);
                            shared_task.suspended.store(false, Ordering::SeqCst);
                            info("代理已恢复");
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            let msg = format!("恢复监听 127.0.0.1:{} 失败: {}", port, e);
                            warn(msg.clone());
                            let _ = reply.send(Err(msg));
                        }
                    }
                }
                AcceptEvent::Command(Some(Command::Shutdown)) | AcceptEvent::Command(None) => {
                    drop(listener_opt.take());
                    info("代理已停止");
                    break;
                }
            }
        }
    });
    Ok(ProxyHandle {
        port,
        shared,
        ctrl_tx,
        task: Some(task),
    })
}

struct RequestHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

enum Route {
    Control(String),
    Forward {
        host: String,
        port: u16,
        host_header: String,
        path: String,
        upgrade: bool,
    },
    BadRequest,
}

fn header_value<'a>(head: &'a RequestHead, name: &str) -> Option<&'a str> {
    head.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn is_upgrade(head: &RequestHead) -> bool {
    head.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("upgrade")
            || (k.eq_ignore_ascii_case("connection")
                && v.to_ascii_lowercase()
                    .split(',')
                    .any(|t| t.trim() == "upgrade"))
    })
}

fn parse_request_head(bytes: &[u8]) -> Result<RequestHead, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "请求头不是 UTF-8".to_string())?;
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or_else(|| "空请求".to_string())?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or_else(|| "缺少方法".to_string())?.to_string();
    let target = parts.next().ok_or_else(|| "缺少目标".to_string())?.to_string();
    parts.next().ok_or_else(|| "缺少版本".to_string())?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if k.is_empty() {
                continue;
            }
            headers.push((k.to_string(), v.trim().to_string()));
        }
    }
    Ok(RequestHead {
        method,
        target,
        headers,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn read_request_head(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<RequestHead, String> {
    let mut tmp = [0u8; 4096];
    let end = loop {
        if let Some(pos) = find_header_end(buf) {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("请求头过大".to_string());
        }
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("连接已关闭".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_bytes: Vec<u8> = buf.drain(..end).collect();
    parse_request_head(&head_bytes)
}

fn classify(head: &RequestHead) -> Route {
    let target = head.target.as_str();
    if target.starts_with("http://") {
        let url = match Url::parse(target) {
            Ok(u) => u,
            Err(_) => return Route::BadRequest,
        };
        if url.scheme() != "http" {
            return Route::BadRequest;
        }
        let host = match url.host_str() {
            Some(h) if !h.is_empty() => h.to_string(),
            _ => return Route::BadRequest,
        };
        let port = url.port().unwrap_or(80);
        let path = match url.query() {
            Some(q) => format!("{}?{}", url.path(), q),
            None => url.path().to_string(),
        };
        let pathname = url.path().to_string();
        if (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost"))
            && pathname.starts_with("/__")
        {
            return Route::Control(pathname);
        }
        let host_header = match url.port() {
            Some(p) if p != 80 => format!("{}:{}", host, p),
            _ => host.clone(),
        };
        return Route::Forward {
            host,
            port,
            host_header,
            path,
            upgrade: is_upgrade(head),
        };
    }
    if target.starts_with("https://") {
        return Route::BadRequest;
    }
    if target.starts_with('/') {
        let pathname = target.split('?').next().unwrap_or(target);
        if pathname.starts_with("/__") {
            return Route::Control(pathname.to_string());
        }
        let host_header_raw = header_value(head, "host").unwrap_or("").trim().to_string();
        let (host, port) = match parse_host_port(&host_header_raw, Some(80)) {
            Some(v) => v,
            None => return Route::BadRequest,
        };
        return Route::Forward {
            host,
            port,
            host_header: host_header_raw,
            path: target.to_string(),
            upgrade: is_upgrade(head),
        };
    }
    Route::BadRequest
}

fn current_bind(shared: &Shared) -> Option<Ipv4Addr> {
    let value = shared.bind_address.read().ok()?.trim().to_string();
    if value.is_empty() {
        return None;
    }
    value.parse::<Ipv4Addr>().ok()
}

async fn handle_connection(mut client: TcpStream, shared: Arc<Shared>, timeout: Duration) {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let head = match read_request_head(&mut client, &mut buf).await {
        Ok(h) => h,
        Err(_) => return,
    };
    if head.method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, head, buf, shared, timeout).await;
        return;
    }
    match classify(&head) {
        Route::Control(pathname) => {
            handle_control(client, head, buf, pathname, shared).await;
        }
        Route::Forward {
            host,
            port,
            host_header,
            path,
            upgrade,
        } => {
            handle_forward(
                client, head, buf, host, port, host_header, path, upgrade, shared, timeout,
            )
            .await;
        }
        Route::BadRequest => {
            respond_plain(&mut client, 400, "Bad Request", "Bad Request").await;
        }
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason);
    for (k, v) in extra_headers {
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str(&format!(
        "Content-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content_type,
        body.len()
    ));
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn respond_plain(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    write_response(
        stream,
        status,
        reason,
        "text/plain; charset=utf-8",
        &[],
        body.as_bytes(),
    )
    .await;
}

const CORS_HEADERS: &[(&str, &str)] = &[
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
    ("Access-Control-Allow-Headers", "Content-Type"),
];

fn content_length_of(head: &RequestHead) -> Result<usize, String> {
    let raw = header_value(head, "content-length").unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(0);
    }
    let len: usize = raw
        .parse()
        .map_err(|_| "Content-Length 无效".to_string())?;
    if len > MAX_CONTROL_BODY {
        return Err("请求体过大".to_string());
    }
    Ok(len)
}

async fn read_body(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
    content_length: usize,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::with_capacity(content_length.min(8192));
    let take = leftover.len().min(content_length);
    body.extend_from_slice(&leftover[..take]);
    leftover.drain(..take);
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let mut chunk = vec![0u8; remaining.min(8192)];
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(body)
}

async fn send_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    payload: &Value,
) {
    let body = payload.to_string();
    write_response(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        CORS_HEADERS,
        body.as_bytes(),
    )
    .await;
}

async fn handle_control(
    mut client: TcpStream,
    head: RequestHead,
    mut leftover: Vec<u8>,
    pathname: String,
    shared: Arc<Shared>,
) {
    let method = head.method.to_ascii_uppercase();
    if method == "OPTIONS" {
        write_response(
            &mut client,
            204,
            "No Content",
            "application/json; charset=utf-8",
            CORS_HEADERS,
            &[],
        )
        .await;
        return;
    }
    match pathname.as_str() {
        "/__health" => {
            let bind_address = shared
                .bind_address
                .read()
                .map(|v| v.clone())
                .unwrap_or_default();
            let direct_exit = shared.direct_exit.load(Ordering::SeqCst);
            let payload = json!({
                "ok": true,
                "name": "true-access",
                "implementation": "qing-proxy",
                "cachePath": shared.cache_path,
                "hosts": shared.cache.hosts_count(),
                "bindAddress": bind_address,
                "directExit": direct_exit,
                "runtime": format!("qing-proxy {} (rust)", env!("CARGO_PKG_VERSION")),
                "runtimePath": std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
            });
            send_json(&mut client, 200, "OK", &payload).await;
        }
        "/__config" => {
            if method == "GET" {
                let bind_address = shared
                    .bind_address
                    .read()
                    .map(|v| v.clone())
                    .unwrap_or_default();
                let direct_exit = shared.direct_exit.load(Ordering::SeqCst);
                let payload = json!({"ok": true, "directExit": direct_exit, "bindAddress": bind_address});
                send_json(&mut client, 200, "OK", &payload).await;
                return;
            }
            if method != "POST" {
                send_json(
                    &mut client,
                    405,
                    "Method Not Allowed",
                    &json!({"ok": false, "error": "请使用 POST"}),
                )
                .await;
                return;
            }
            let result: Result<(bool, String), String> = async {
                let len = content_length_of(&head)?;
                let body_bytes = read_body(&mut client, &mut leftover, len).await?;
                let text = String::from_utf8_lossy(&body_bytes).to_string();
                let body: Value = if text.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&text).map_err(|_| "请求体必须是 JSON".to_string())?
                };
                let want_direct = body.get("directExit").and_then(|v| v.as_bool()) != Some(false);
                let explicit = body
                    .get("bindIp")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if !explicit.is_empty() && !is_ipv4(&explicit) {
                    return Err("bindIp 必须是 IPv4 地址".to_string());
                }
                let bind = if !want_direct {
                    String::new()
                } else if !explicit.is_empty() {
                    explicit
                } else {
                    tokio::task::spawn_blocking(detect_direct_bind_address)
                        .await
                        .unwrap_or_default()
                };
                if let Ok(mut guard) = shared.bind_address.write() {
                    *guard = bind.clone();
                }
                shared.direct_exit.store(want_direct, Ordering::SeqCst);
                info(format!(
                    "出口配置更新: directExit={} bindAddress={}",
                    want_direct,
                    if bind.is_empty() { "off" } else { bind.as_str() }
                ));
                Ok((want_direct, bind))
            }
            .await;
            match result {
                Ok((direct_exit, bind_address)) => {
                    send_json(
                        &mut client,
                        200,
                        "OK",
                        &json!({"ok": true, "directExit": direct_exit, "bindAddress": bind_address}),
                    )
                    .await;
                }
                Err(error) => {
                    send_json(
                        &mut client,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": error}),
                    )
                    .await;
                }
            }
        }
        "/__shutdown" => {
            if method != "POST" {
                send_json(
                    &mut client,
                    405,
                    "Method Not Allowed",
                    &json!({"ok": false, "error": "请使用 POST"}),
                )
                .await;
                return;
            }
            send_json(
                &mut client,
                200,
                "OK",
                &json!({"ok": true, "stopping": true}),
            )
            .await;
            let _ = shared.ctrl_tx.send(Command::Shutdown);
        }
        "/__refresh" => {
            if method != "POST" {
                send_json(
                    &mut client,
                    405,
                    "Method Not Allowed",
                    &json!({"ok": false, "error": "请使用 POST"}),
                )
                .await;
                return;
            }
            let result: Result<Value, String> = async {
                let len = content_length_of(&head)?;
                let body_bytes = read_body(&mut client, &mut leftover, len).await?;
                let text = String::from_utf8_lossy(&body_bytes).to_string();
                let body: Value = if text.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&text)
                        .map_err(|_| "请求体必须是 JSON: {hosts:[...]}".to_string())?
                };
                let mut hosts: Vec<String> = body
                    .get("hosts")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                if hosts.is_empty() {
                    hosts = shared.cache.get_cache().keys().cloned().collect();
                }
                let refresh = shared.cache.refresh_hosts(hosts, 4).await;
                let failed_text = refresh
                    .failed
                    .iter()
                    .map(|f| format!("{}({})", f.host, f.error))
                    .collect::<Vec<_>>()
                    .join(", ");
                info(format!(
                    "刷新 DNS: {}/{} 失败={}{}{}",
                    refresh.resolved,
                    refresh.total,
                    refresh.failed.len(),
                    if refresh.wrote { "" } else { " 写缓存失败" },
                    if failed_text.is_empty() {
                        String::new()
                    } else {
                        format!(" 失败域名={}", failed_text)
                    }
                ));
                let failed_json: Vec<Value> = refresh
                    .failed
                    .iter()
                    .map(|f| json!({"host": f.host, "error": f.error}))
                    .collect();
                Ok(json!({
                    "ok": true,
                    "total": refresh.total,
                    "resolved": refresh.resolved,
                    "failed": failed_json,
                    "path": refresh.path,
                }))
            }
            .await;
            match result {
                Ok(payload) => send_json(&mut client, 200, "OK", &payload).await,
                Err(error) => {
                    send_json(
                        &mut client,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": error}),
                    )
                    .await;
                }
            }
        }
        _ => {
            send_json(
                &mut client,
                404,
                "Not Found",
                &json!({"ok": false, "error": "未知控制接口"}),
            )
            .await;
        }
    }
}

async fn connect_ip(
    ip: Ipv4Addr,
    port: u16,
    timeout: Duration,
    bind: Option<Ipv4Addr>,
) -> std::io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    if let Some(local) = bind {
        socket.bind(SocketAddr::V4(SocketAddrV4::new(local, 0)))?;
    }
    match tokio::time::timeout(timeout, socket.connect(SocketAddrV4::new(ip, port).into())).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "连接超时",
        )),
    }
}

async fn connect_any(
    ips: &[String],
    port: u16,
    timeout: Duration,
    bind: Option<Ipv4Addr>,
) -> Result<TcpStream, String> {
    let mut last_error = "无可用 IPv4".to_string();
    for ip in ips {
        let v4: Ipv4Addr = match ip.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match connect_ip(v4, port, timeout, bind).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(last_error)
}

async fn handle_connect(
    mut client: TcpStream,
    head: RequestHead,
    leftover: Vec<u8>,
    shared: Arc<Shared>,
    timeout: Duration,
) {
    let (host, port) = match parse_host_port(&head.target, Some(443)) {
        Some(v) => v,
        None => {
            respond_plain(&mut client, 400, "Bad Request", "Bad Request").await;
            return;
        }
    };
    let ips = shared.cache.resolve_host(&host).await;
    if ips.is_empty() {
        warn(format!("CONNECT 失败: {}:{}", host, port));
        write_raw(
            &mut client,
            "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nDNS 解析或上游连接失败",
        )
        .await;
        return;
    }
    let bind = current_bind(&shared);
    let mut upstream = match connect_any(&ips, port, timeout, bind).await {
        Ok(s) => s,
        Err(_) => {
            warn(format!("CONNECT 失败: {}:{}", host, port));
            write_raw(
                &mut client,
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nDNS 解析或上游连接失败",
            )
            .await;
            return;
        }
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

async fn write_raw(stream: &mut TcpStream, text: &str) {
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_forward(
    mut client: TcpStream,
    head: RequestHead,
    leftover: Vec<u8>,
    host: String,
    port: u16,
    host_header: String,
    path: String,
    upgrade: bool,
    shared: Arc<Shared>,
    timeout: Duration,
) {
    let ips = shared.cache.resolve_host(&host).await;
    if ips.is_empty() {
        warn(format!("解析失败: {}", host));
        respond_plain(&mut client, 502, "Bad Gateway", "Bad Gateway: DNS 解析失败").await;
        return;
    }
    let bind = current_bind(&shared);
    let mut upstream = match connect_any(&ips, port, timeout, bind).await {
        Ok(s) => s,
        Err(e) => {
            respond_plain(
                &mut client,
                502,
                "Bad Gateway",
                &format!("Bad Gateway: {}", e),
            )
            .await;
            return;
        }
    };
    let mut out = String::new();
    out.push_str(&format!("{} {} HTTP/1.1\r\n", head.method, path));
    for (k, v) in &head.headers {
        let lk = k.to_ascii_lowercase();
        if lk == "proxy-connection" || lk == "host" || lk == "connection" {
            continue;
        }
        out.push_str(&format!("{}: {}\r\n", k, v));
    }
    let effective_host = if host_header.is_empty() {
        host.clone()
    } else {
        host_header
    };
    out.push_str(&format!("Host: {}\r\n", effective_host));
    if upgrade {
        let mut has_connection = false;
        for (k, v) in &head.headers {
            if k.eq_ignore_ascii_case("connection") {
                out.push_str(&format!("Connection: {}\r\n", v));
                has_connection = true;
            }
        }
        if !has_connection {
            out.push_str("Connection: Upgrade\r\n");
        }
    } else {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    if upstream.write_all(out.as_bytes()).await.is_err() {
        return;
    }
    if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
        return;
    }
    if upgrade {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return;
    }
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let c2u = std::pin::pin!(async {
        let _ = tokio::io::copy(&mut cr, &mut uw).await;
    });
    let u2c = std::pin::pin!(async {
        let _ = tokio::io::copy(&mut ur, &mut cw).await;
        let _ = cw.shutdown().await;
    });
    let mut c2u = c2u;
    let mut u2c = u2c;
    tokio::select! {
        _ = &mut u2c => {}
        _ = &mut c2u => {
            // 客户端发送完请求（可能半关闭），继续等待上游响应
            let _ = (&mut u2c).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_call(port: u16, method: &str, path: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            method,
            path,
            port,
            body.len(),
            body
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).to_string()
    }

    fn temp_opts(port: u16) -> ProxyOptions {
        let dir = std::env::temp_dir().join(format!(
            "qp-proxy-test-{}-{}",
            std::process::id(),
            port
        ));
        let _ = std::fs::create_dir_all(&dir);
        ProxyOptions {
            port,
            cache_path: dir.join("dns_cache.json"),
            bind_address: String::new(),
            direct_exit: false,
            connect_timeout_ms: Some(1000),
            log_dir: dir.join("logs"),
            config_path: dir.join("config.toml"),
        }
    }

    #[tokio::test]
    async fn control_endpoints_suspend_and_shutdown() {
        let opts = temp_opts(0);
        let dir = opts.cache_path.parent().unwrap().to_path_buf();
        let mut handle = spawn_proxy(opts).await.unwrap();
        let port = handle.port;

        let resp = http_call(port, "GET", "/__health", "").await;
        assert!(resp.contains("\"name\":\"true-access\""), "{}", resp);
        assert!(resp.contains("\"ok\":true"), "{}", resp);

        let resp = http_call(port, "POST", "/__config", "{\"directExit\":false}").await;
        assert!(resp.contains("200 OK"), "{}", resp);
        assert!(resp.contains("\"directExit\":false"), "{}", resp);
        assert!(resp.contains("\"bindAddress\":\"\""), "{}", resp);

        let resp = http_call(
            port,
            "POST",
            "/__config",
            "{\"directExit\":true,\"bindIp\":\"bad\"}",
        )
        .await;
        assert!(resp.contains("400 Bad Request"), "{}", resp);

        let resp = http_call(port, "GET", "/__unknown", "").await;
        assert!(resp.contains("404 Not Found"), "{}", resp);

        // 挂起后端口关闭，恢复后可重新连接
        handle.set_suspended(true).await.unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
        handle.set_suspended(false).await.unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());

        let resp = http_call(port, "POST", "/__shutdown", "").await;
        assert!(resp.contains("\"stopping\":true"), "{}", resp);
        let mut task = handle.task.take().unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
