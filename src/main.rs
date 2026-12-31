// qp —— qing-proxy 命令行入口
// 子命令：serve / tray / start / stop / restart / status / refresh / config
// 兼容 true-access 原生启动器参数：qp --port 17890 --cache <path> [--bind <ip>|--no-bind]
mod config;
mod control;
mod dns;
mod logger;
mod net;
mod proxy;
mod tray;

use config::Config;
use net::{detect_direct_bind_address, is_ipv4};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

const HELP: &str = "\
qp - qing-proxy 本地真实 IP 解析代理（true-access 兼容）

用法:
  qp                          无参数：按配置以托盘模式启动（Windows 通知区域 / macOS 菜单栏）
  qp serve [选项]             前台无托盘运行（供 true-access / 原生启动器调用）
  qp tray [选项]              以系统托盘/菜单栏模式运行（macOS 仅菜单栏，不显示 Dock 图标）
  qp start [--tray] [选项]    后台启动（默认 serve；--tray 则托盘模式），等待健康检查通过
  qp stop                     停止运行中的代理（POST /__shutdown）
  qp restart [--tray] [选项]  重启代理
  qp status                   检查运行状态（运行中退出码 0，未运行退出码 1）
  qp refresh [域名...]        刷新指定域名（省略则刷新全部缓存域名）的 DoH 解析
  qp config [show|path]       查看配置及有效路径
  qp config set key=value...  修改配置并持久化（port/direct_exit/bind/cache_path/log_dir/log_retain_days/tray）
  qp --help | --version       帮助 / 版本

选项:
  --port, -p <端口>           监听端口（默认 17890，仅监听 127.0.0.1）
  --cache, -c <文件>          DNS 缓存 JSON 路径（默认 ~/.true-access/dns_cache.json）
  --bind <IPv4>               指定本机直连出口 IP（绑定源地址）
  --no-bind                   不绑定源地址（directExit=false）
  --config <文件>             配置文件路径（默认平台配置目录/qing-proxy/config.toml 或 QP_CONFIG）
  --log-dir <目录>            日志目录（日志按天滚动，默认保留 3 天）
  --tray / --no-tray          强制启用/禁用托盘模式

控制接口（仅 127.0.0.1，与 true-access helper 一致）:
  GET  /__health    POST /__refresh    POST /__shutdown
  GET/POST /__config  { directExit: bool, bindIp: \"\" | \"IPv4\" }
";

#[derive(Default, Debug)]
struct CliOpts {
    port: Option<String>,
    cache: Option<String>,
    bind: Option<String>,
    no_bind: bool,
    tray: Option<bool>,
    config: Option<String>,
    log_dir: Option<String>,
}

struct Parsed {
    command: String,
    opts: CliOpts,
    rest: Vec<String>,
}

struct Effective {
    port: u16,
    cache_path: PathBuf,
    log_dir: PathBuf,
    log_retain_days: u32,
    direct_exit: bool,
    bind_address: String,
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    match args.get(*i + 1) {
        Some(v) => {
            *i += 2;
            Ok(v.clone())
        }
        None => Err(format!("{} 缺少参数", flag)),
    }
}

fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut opts = CliOpts::default();
    let mut command: Option<String> = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--help" | "-h" => {
                command = Some("help".to_string());
                i += 1;
            }
            "--version" | "-V" => {
                command = Some("version".to_string());
                i += 1;
            }
            "--port" | "-p" => opts.port = Some(next_arg(args, &mut i, a)?),
            "--cache" | "-c" => opts.cache = Some(next_arg(args, &mut i, a)?),
            "--bind" => opts.bind = Some(next_arg(args, &mut i, a)?),
            "--no-bind" => {
                opts.no_bind = true;
                i += 1;
            }
            "--tray" => {
                opts.tray = Some(true);
                i += 1;
            }
            "--no-tray" => {
                opts.tray = Some(false);
                i += 1;
            }
            "--config" => opts.config = Some(next_arg(args, &mut i, a)?),
            "--log-dir" => opts.log_dir = Some(next_arg(args, &mut i, a)?),
            _ if a.starts_with('-') && a.len() > 1 => {
                return Err(format!("未知参数: {}\n使用 qp --help 查看用法", a));
            }
            _ => {
                if command.is_none() {
                    match a {
                        "serve" | "run" | "start" | "stop" | "restart" | "status" | "refresh"
                        | "config" | "tray" => {
                            command = Some(a.to_string());
                            i += 1;
                        }
                        other => {
                            return Err(format!("未知命令: {}\n使用 qp --help 查看用法", other));
                        }
                    }
                } else {
                    rest.push(a.to_string());
                    i += 1;
                }
            }
        }
    }
    let command = match command {
        Some(c) => c,
        None => {
            let has_serve_opt = opts.port.is_some()
                || opts.cache.is_some()
                || opts.bind.is_some()
                || opts.no_bind
                || opts.log_dir.is_some();
            if opts.tray == Some(true) {
                "tray".to_string()
            } else if has_serve_opt {
                "serve".to_string()
            } else {
                "default".to_string()
            }
        }
    };
    let command = if command == "run" { "serve".to_string() } else { command };
    Ok(Parsed {
        command,
        opts,
        rest,
    })
}

fn resolve_port(cfg: &Config, opts: &CliOpts) -> Result<u16, String> {
    let port = match &opts.port {
        Some(s) => s
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("端口无效: {}", s))?,
        None => cfg.port,
    };
    if port == 0 {
        return Err("端口无效: 0".to_string());
    }
    Ok(port)
}

fn resolve_effective(cfg: &Config, opts: &CliOpts) -> Result<Effective, String> {
    let port = resolve_port(cfg, opts)?;
    let cache_path = match &opts.cache {
        Some(c) if !c.trim().is_empty() => PathBuf::from(c.trim()),
        _ => cfg.cache_path_effective(),
    };
    let log_dir = match &opts.log_dir {
        Some(d) if !d.trim().is_empty() => PathBuf::from(d.trim()),
        _ => cfg.log_dir_effective(),
    };
    let retain = cfg.log_retain_days.max(1);
    let (direct_exit, explicit_bind) = if opts.no_bind {
        (false, String::new())
    } else {
        match &opts.bind {
            Some(b) => {
                let b = b.trim().to_string();
                if !b.is_empty() && !is_ipv4(&b) {
                    return Err(format!("--bind 必须是 IPv4 地址: {}", b));
                }
                if b.is_empty() {
                    (cfg.direct_exit, cfg.bind.trim().to_string())
                } else {
                    (true, b)
                }
            }
            None => (cfg.direct_exit, cfg.bind.trim().to_string()),
        }
    };
    if !explicit_bind.is_empty() && !is_ipv4(&explicit_bind) {
        return Err(format!("配置 bind 必须是 IPv4 地址: {}", explicit_bind));
    }
    let bind_address = if !direct_exit {
        String::new()
    } else if !explicit_bind.is_empty() {
        explicit_bind
    } else {
        detect_direct_bind_address()
    };
    Ok(Effective {
        port,
        cache_path,
        log_dir,
        log_retain_days: retain,
        direct_exit,
        bind_address,
    })
}

pub async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn display_bind(health: &Value) -> String {
    let bind = health
        .get("bindAddress")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if bind.is_empty() {
        "off".to_string()
    } else {
        bind.to_string()
    }
}

fn build_proxy_options(eff: &Effective, config_path: &Path) -> proxy::ProxyOptions {
    proxy::ProxyOptions {
        port: eff.port,
        cache_path: eff.cache_path.clone(),
        bind_address: eff.bind_address.clone(),
        direct_exit: eff.direct_exit,
        connect_timeout_ms: None,
        log_dir: eff.log_dir.clone(),
        config_path: config_path.to_path_buf(),
    }
}

fn cmd_serve(opts: &CliOpts, config_path: &Path) -> Result<i32, String> {
    let cfg = Config::load(config_path)?;
    let eff = resolve_effective(&cfg, opts)?;
    logger::init(&eff.log_dir, eff.log_retain_days);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    let result = rt.block_on(async {
        let mut handle = match proxy::spawn_proxy(build_proxy_options(&eff, config_path)).await {
            Ok(h) => h,
            Err(e) => {
                logger::error(format!("启动失败: {}", e));
                return Err(e);
            }
        };
        logger::info(format!(
            "qp serve 已启动: http://127.0.0.1:{} directBind={} cache={}",
            handle.port,
            if eff.bind_address.is_empty() {
                "off"
            } else {
                eff.bind_address.as_str()
            },
            eff.cache_path.display()
        ));
        logger::info(format!(
            "健康检查: http://127.0.0.1:{}/__health",
            handle.port
        ));
        let tx = handle.ctrl_tx.clone();
        let mut task = match handle.task.take() {
            Some(t) => t,
            None => return Ok(()),
        };
        tokio::select! {
            _ = &mut task => {}
            _ = wait_for_signal() => {
                let _ = tx.send(proxy::Command::Shutdown);
                let _ = task.await;
            }
        }
        Ok::<(), String>(())
    });
    match result {
        Ok(()) => Ok(0),
        Err(e) => {
            eprintln!("qp: {}", e);
            Ok(1)
        }
    }
}

fn cmd_tray(opts: &CliOpts, config_path: &Path) -> Result<i32, String> {
    let cfg = Config::load(config_path)?;
    let eff = resolve_effective(&cfg, opts)?;
    logger::init(&eff.log_dir, eff.log_retain_days);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    let mut handle = rt
        .block_on(proxy::spawn_proxy(build_proxy_options(&eff, config_path)))
        .map_err(|e| {
            logger::error(format!("启动失败: {}", e));
            e
        })?;
    logger::info(format!(
        "qp tray 已启动: http://127.0.0.1:{} directBind={}",
        handle.port,
        if eff.bind_address.is_empty() {
            "off"
        } else {
            eff.bind_address.as_str()
        }
    ));
    if let Some(task) = handle.task.take() {
        rt.spawn(async move {
            let _ = task.await;
            std::process::exit(0);
        });
    }
    let rt_handle = rt.handle().clone();
    tray::run(handle, rt_handle);
}

fn cmd_start(opts: &CliOpts, config_path: &Path, tray_mode: bool) -> Result<i32, String> {
    let cfg = Config::load(config_path)?;
    let eff = resolve_effective(&cfg, opts)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    rt.block_on(async {
        if let Some(health) = control::health(eff.port, 1200).await {
            println!(
                "qp 已在运行: http://127.0.0.1:{} (bind={})",
                eff.port,
                display_bind(&health)
            );
            return Ok(0);
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {}", e))?;
        let mut cmd = ProcessCommand::new(&exe);
        cmd.arg(if tray_mode { "tray" } else { "serve" });
        cmd.arg("--config").arg(config_path);
        if let Some(p) = &opts.port {
            cmd.arg("--port").arg(p);
        }
        if let Some(c) = &opts.cache {
            if !c.trim().is_empty() {
                cmd.arg("--cache").arg(c);
            }
        }
        if opts.no_bind {
            cmd.arg("--no-bind");
        } else if let Some(b) = &opts.bind {
            if !b.trim().is_empty() {
                cmd.arg("--bind").arg(b);
            }
        }
        if let Some(d) = &opts.log_dir {
            if !d.trim().is_empty() {
                cmd.arg("--log-dir").arg(d);
            }
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x00000008 | 0x00000200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动后台进程失败: {}", e))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(health) = control::health(eff.port, 500).await {
                println!(
                    "qp 已启动: http://127.0.0.1:{} (bind={}, 日志目录={})",
                    eff.port,
                    display_bind(&health),
                    eff.log_dir.display()
                );
                return Ok(0);
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "qp 启动失败，后台进程已退出（{}）；日志目录: {}",
                    status,
                    eff.log_dir.display()
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "qp 启动超时，未在 127.0.0.1:{} 响应；日志目录: {}",
                    eff.port,
                    eff.log_dir.display()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

fn cmd_stop(port: u16) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    rt.block_on(async {
        match control::post_json(port, "/__shutdown", None, 1500).await {
            Ok((200, _)) => {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    if control::health(port, 300).await.is_none() {
                        println!("qp 已停止: 127.0.0.1:{}", port);
                        return Ok(0);
                    }
                    if Instant::now() >= deadline {
                        return Err(format!("qp 停止超时: 127.0.0.1:{} 仍在运行", port));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            Ok((status, value)) => Err(format!("停止失败: HTTP {} {}", status, value)),
            Err(_) => {
                println!("qp 未运行: 127.0.0.1:{}", port);
                Ok(0)
            }
        }
    })
}

fn cmd_status(port: u16) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    rt.block_on(async {
        match control::health(port, 1500).await {
            Some(health) => {
                let bind = health
                    .get("bindAddress")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let direct = health
                    .get("directExit")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let cache_path = health
                    .get("cachePath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let hosts = health.get("hosts").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("运行中: http://127.0.0.1:{}", port);
                println!(
                    "直连出口: {} (directExit={})",
                    if bind.is_empty() { "off" } else { bind },
                    direct
                );
                println!("缓存: {} ({} 个域名)", cache_path, hosts);
                Ok(0)
            }
            None => {
                println!("qp 未运行: 127.0.0.1:{} 无响应", port);
                Ok(1)
            }
        }
    })
}

fn cmd_refresh(port: u16, hosts: Vec<String>) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {}", e))?;
    rt.block_on(async {
        let body = json!({ "hosts": hosts });
        match control::post_json(port, "/__refresh", Some(body), 120_000).await {
            Ok((200, value)) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                let total = value.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
                let resolved = value.get("resolved").and_then(|v| v.as_u64()).unwrap_or(0);
                let failed = value
                    .get("failed")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                println!(
                    "刷新完成: {}/{} 成功，失败={}",
                    resolved,
                    total,
                    failed.len()
                );
                for item in failed {
                    println!(
                        "  失败: {} ({})",
                        item.get("host").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("error").and_then(|v| v.as_str()).unwrap_or("")
                    );
                }
                Ok(0)
            }
            Ok((status, value)) => Err(format!("刷新失败: HTTP {} {}", status, value)),
            Err(e) => Err(format!("{}（qp 未运行？）", e)),
        }
    })
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn cmd_config(path: &Path, rest: &[String]) -> Result<i32, String> {
    if rest.is_empty() || rest[0] == "show" {
        let cfg = Config::load(path)?;
        println!("# 配置文件: {}", path.display());
        println!(
            "{}",
            toml::to_string_pretty(&cfg).map_err(|e| format!("序列化配置失败: {}", e))?
        );
        println!("# 有效缓存路径: {}", cfg.cache_path_effective().display());
        println!("# 有效日志目录: {}", cfg.log_dir_effective().display());
        return Ok(0);
    }
    if rest[0] == "path" {
        println!("{}", path.display());
        return Ok(0);
    }
    if rest[0] != "set" {
        return Err("用法: qp config [show|path|set key=value ...]".to_string());
    }
    let mut cfg = Config::load(path)?;
    let runtime_port = cfg.port;
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut idx = 1;
    while idx < rest.len() {
        let token = &rest[idx];
        if let Some((k, v)) = token.split_once('=') {
            pairs.push((k.trim().to_string(), v.trim().to_string()));
            idx += 1;
        } else {
            let v = rest
                .get(idx + 1)
                .ok_or_else(|| format!("配置项缺少值: {}", token))?;
            pairs.push((token.trim().to_string(), v.trim().to_string()));
            idx += 2;
        }
    }
    if pairs.is_empty() {
        return Err("qp config set 需要至少一个 key=value".to_string());
    }
    let mut apply_runtime = false;
    let mut port_changed = false;
    let mut cache_changed = false;
    for (key, value) in pairs {
        match key.as_str() {
            "port" => {
                let p: u16 = value
                    .parse()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| format!("port 无效: {}", value))?;
                if cfg.port != p {
                    cfg.port = p;
                    port_changed = true;
                }
            }
            "direct_exit" => {
                cfg.direct_exit = parse_bool(&value)
                    .ok_or_else(|| format!("direct_exit 必须为 true/false: {}", value))?;
                apply_runtime = true;
            }
            "bind" => {
                if !value.is_empty() && !is_ipv4(&value) {
                    return Err(format!("bind 必须是 IPv4 地址: {}", value));
                }
                cfg.bind = value;
                apply_runtime = true;
            }
            "cache_path" => {
                cfg.cache_path = value;
                cache_changed = true;
            }
            "log_dir" => {
                cfg.log_dir = value;
            }
            "log_retain_days" => {
                cfg.log_retain_days = value
                    .parse()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("log_retain_days 必须为正整数: {}", value))?;
            }
            "tray" => {
                cfg.tray = parse_bool(&value)
                    .ok_or_else(|| format!("tray 必须为 true/false: {}", value))?;
            }
            other => {
                return Err(format!(
                    "未知配置项: {}（支持 port/direct_exit/bind/cache_path/log_dir/log_retain_days/tray）",
                    other
                ));
            }
        }
    }
    cfg.save(path)?;
    println!("配置已保存: {}", path.display());
    if apply_runtime && !port_changed {
        let body = json!({"directExit": cfg.direct_exit, "bindIp": cfg.bind});
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("创建运行时失败: {}", e))?;
        let applied = rt.block_on(async {
            control::post_json(runtime_port, "/__config", Some(body), 9000).await
        });
        match applied {
            Ok((200, value)) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                println!(
                    "已应用到运行中的代理: directExit={} bindAddress={}",
                    value
                        .get("directExit")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    value
                        .get("bindAddress")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                );
            }
            Ok((status, value)) => println!("未应用到运行中的代理: HTTP {} {}", status, value),
            Err(_) => println!("未检测到运行中的代理，新配置将在下次启动生效"),
        }
    }
    if port_changed {
        println!("提示: 端口已修改，需 qp restart 生效");
    }
    if cache_changed {
        println!("提示: cache_path 已修改，需 qp restart 生效");
    }
    Ok(0)
}

fn run_cli(args: &[String]) -> Result<i32, String> {
    let parsed = parse_args(args)?;
    let config_path = Config::default_path(parsed.opts.config.as_deref());
    match parsed.command.as_str() {
        "help" => {
            println!("{}", HELP);
            Ok(0)
        }
        "version" => {
            println!("qp {} (qing-proxy)", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "serve" => cmd_serve(&parsed.opts, &config_path),
        "tray" => cmd_tray(&parsed.opts, &config_path),
        "start" => cmd_start(&parsed.opts, &config_path, parsed.opts.tray == Some(true)),
        "stop" => {
            let cfg = Config::load(&config_path)?;
            let port = resolve_port(&cfg, &parsed.opts)?;
            cmd_stop(port)
        }
        "restart" => {
            let cfg = Config::load(&config_path)?;
            let port = resolve_port(&cfg, &parsed.opts)?;
            let code = cmd_stop(port)?;
            if code != 0 {
                return Ok(code);
            }
            cmd_start(&parsed.opts, &config_path, parsed.opts.tray == Some(true))
        }
        "status" => {
            let cfg = Config::load(&config_path)?;
            let port = resolve_port(&cfg, &parsed.opts)?;
            cmd_status(port)
        }
        "refresh" => {
            let cfg = Config::load(&config_path)?;
            let port = resolve_port(&cfg, &parsed.opts)?;
            cmd_refresh(port, parsed.rest)
        }
        "config" => cmd_config(&config_path, &parsed.rest),
        "default" => {
            let cfg = Config::load(&config_path)?;
            let tray = parsed.opts.tray.unwrap_or(cfg.tray);
            if tray {
                cmd_tray(&parsed.opts, &config_path)
            } else {
                cmd_serve(&parsed.opts, &config_path)
            }
        }
        other => Err(format!("未知命令: {}", other)),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run_cli(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("qp: {}", message);
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(items: &[&str]) -> Parsed {
        parse_args(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn default_and_compat_flags() {
        assert_eq!(parse(&[]).command, "default");
        let p = parse(&["--port", "17900", "--cache", "c.json", "--bind", "192.0.2.10"]);
        assert_eq!(p.command, "serve");
        assert_eq!(p.opts.port.as_deref(), Some("17900"));
        assert_eq!(p.opts.cache.as_deref(), Some("c.json"));
        assert_eq!(p.opts.bind.as_deref(), Some("192.0.2.10"));
        let p = parse(&["serve", "--no-bind"]);
        assert_eq!(p.command, "serve");
        assert!(p.opts.no_bind);
        let p = parse(&["start", "--tray"]);
        assert_eq!(p.command, "start");
        assert_eq!(p.opts.tray, Some(true));
        let p = parse(&["refresh", "a.com", "b.com"]);
        assert_eq!(p.command, "refresh");
        assert_eq!(p.rest, vec!["a.com", "b.com"]);
    }

    #[test]
    fn unknown_command_or_flag_rejected() {
        assert!(parse_args(&["nope".to_string()]).is_err());
        assert!(parse_args(&["--wat".to_string()]).is_err());
    }

    #[test]
    fn effective_bind_resolution() {
        let mut cfg = Config::default();
        cfg.bind = "192.0.2.10".to_string();
        let opts = CliOpts::default();
        let eff = resolve_effective(&cfg, &opts).unwrap();
        assert!(eff.direct_exit);
        assert_eq!(eff.bind_address, "192.0.2.10");
        let mut opts = CliOpts::default();
        opts.no_bind = true;
        let eff = resolve_effective(&cfg, &opts).unwrap();
        assert!(!eff.direct_exit);
        assert_eq!(eff.bind_address, "");
        let opts = CliOpts { bind: Some("999.1.1.1".into()), ..Default::default() };
        assert!(resolve_effective(&cfg, &opts).is_err());
    }
}
