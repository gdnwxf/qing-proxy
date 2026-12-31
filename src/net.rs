// 地址工具 + 本机直连出口 IP 自动识别（与 true-access helper 行为一致）
use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn is_ipv4(value: &str) -> bool {
    let parts: Vec<&str> = value.trim().split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u32>().map(|n| n <= 255).unwrap_or(false)
        })
}

pub fn normalize_host(host: &str) -> String {
    host.trim().to_lowercase().trim_end_matches('.').to_string()
}

/// 解析 host[:port]；支持 [IPv6]:port，未带端口时使用 default_port；default_port 为 None 时必须有端口
pub fn parse_host_port(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let text = authority.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u32>().ok()?
        } else if after.is_empty() {
            default_port? as u32
        } else {
            return None;
        };
        if host.is_empty() || port == 0 || port > 65535 {
            return None;
        }
        return Some((host.to_string(), port as u16));
    }
    let colons = text.matches(':').count();
    if colons == 1 {
        let (host, p) = text.split_once(':')?;
        let port = p.parse::<u32>().ok()?;
        if host.is_empty() || port == 0 || port > 65535 {
            return None;
        }
        return Some((host.to_string(), port as u16));
    }
    if colons > 1 {
        return None;
    }
    let port = default_port?;
    Some((text.to_string(), port))
}

fn is_virtual_iface(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower == "lo" || (lower.starts_with("lo") && lower[2..].bytes().all(|b| b.is_ascii_digit())) {
        return true;
    }
    const KEYWORDS: &[&str] = &[
        "mihomo",
        "tun",
        "clash",
        "meta",
        "anyconnect",
        "cisco",
        "vpn",
        "wintun",
        "loopback",
        "vmware",
        "hyper-v",
        "vethernet",
        "vmnet",
        "docker",
        "br-",
        "veth",
        "bridge",
        "tailscale",
        "utun",
        "wg",
        "tap",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}

fn is_usable_ipv4(ip: &Ipv4Addr) -> bool {
    let s = ip.to_string();
    !(s.starts_with("169.254.") || s.starts_with("198.18.") || s.starts_with("198.19.") || s.starts_with("127."))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn ipv4_from_interface(iface: &str) -> String {
    let ifaces = match if_addrs::get_if_addrs() {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    for item in ifaces {
        if item.name == iface {
            if let if_addrs::IfAddr::V4(v4) = item.addr {
                if is_usable_ipv4(&v4.ip) {
                    return v4.ip.to_string();
                }
            }
        }
    }
    String::new()
}

/// 运行探测命令并读取 stdout；超时则杀掉进程返回 None
fn run_detect_command(programs: &[&str], args: &[&str], timeout: Duration) -> Option<String> {
    for program in programs {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => continue,
        };
        let started = Instant::now();
        let exited = loop {
            match child.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => break false,
            }
        };
        if !exited {
            continue;
        }
        let mut stdout = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            use std::io::Read;
            let _ = pipe.read_to_string(&mut stdout);
        }
        if !stdout.is_empty() {
            return Some(stdout);
        }
    }
    None
}

/// 自动识别本机直连出口 IP（优先物理默认路由，排除 Mihomo/TUN/Clash/VPN 等虚拟网卡）
pub fn detect_direct_bind_address() -> String {
    if let Ok(value) = std::env::var("TRUE_ACCESS_BIND") {
        if is_ipv4(&value) {
            return value.trim().to_string();
        }
    }
    if std::env::var("TRUE_ACCESS_NO_BIND").map(|v| v == "1").unwrap_or(false) {
        return String::new();
    }
    #[cfg(windows)]
    {
        let script = [
            "$r = Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue",
            "| Where-Object { $_.InterfaceAlias -notmatch 'Mihomo|TUN|Clash|Meta|AnyConnect|Cisco|VPN|Wintun|Loopback|VMware|Hyper-V|vEthernet' }",
            "| Sort-Object { [int]$_.RouteMetric + [int]$_.InterfaceMetric } | Select-Object -First 1;",
            "if ($r) { Get-NetIPAddress -InterfaceIndex $r.ifIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue",
            "| Where-Object { $_.IPAddress -notmatch '^(169\\.254\\.|198\\.18\\.|127\\.)' } | Select-Object -First 1 -ExpandProperty IPAddress }",
        ]
        .join(" ");
        if let Some(stdout) = run_detect_command(
            &["powershell.exe", "powershell"],
            &["-NoProfile", "-NonInteractive", "-Command", &script],
            Duration::from_secs(5),
        ) {
            let value = stdout
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .last()
                .unwrap_or("");
            if is_ipv4(value) {
                return value.to_string();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(stdout) = run_detect_command(
            &["route", "/sbin/route", "/usr/sbin/route"],
            &["-n", "get", "default"],
            Duration::from_secs(3),
        ) {
            if let Some(name) = stdout.lines().find_map(|l| {
                l.trim()
                    .strip_prefix("interface:")
                    .map(|v| v.trim().to_string())
            }) {
                if !is_virtual_iface(&name) {
                    let ip = ipv4_from_interface(&name);
                    if is_ipv4(&ip) {
                        return ip;
                    }
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(stdout) = run_detect_command(
            &["ip", "/sbin/ip", "/usr/sbin/ip", "/bin/ip"],
            &["-4", "route", "show", "default"],
            Duration::from_secs(3),
        ) {
            for line in stdout.lines() {
                let tokens: Vec<&str> = line.split_whitespace().collect();
                let dev = tokens
                    .windows(2)
                    .find(|w| w[0] == "dev")
                    .map(|w| w[1])
                    .unwrap_or("");
                if dev.is_empty() || is_virtual_iface(dev) {
                    continue;
                }
                if let Some(src) = tokens
                    .windows(2)
                    .find(|w| w[0] == "src")
                    .map(|w| w[1])
                {
                    if is_ipv4(src) {
                        return src.to_string();
                    }
                }
                let ip = ipv4_from_interface(dev);
                if is_ipv4(&ip) {
                    return ip;
                }
            }
        }
    }
    // 兜底：遍历系统网卡，优先常见以太网/Wi-Fi 命名
    let ifaces = match if_addrs::get_if_addrs() {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let preferred_names = [
        "en", "eth", "em", "eno", "enp", "ens", "wl", "wlan", "wwan", "ethernet", "wi-fi", "wlan",
        "以太网", "无线",
    ];
    let mut preferred = Vec::new();
    let mut fallback = Vec::new();
    for item in ifaces {
        if is_virtual_iface(&item.name) {
            continue;
        }
        let ip = match item.addr {
            if_addrs::IfAddr::V4(v4) => v4.ip,
            _ => continue,
        };
        if !is_usable_ipv4(&ip) {
            continue;
        }
        let lower = item.name.to_lowercase();
        let ip_text = ip.to_string();
        if preferred_names.iter().any(|p| lower.starts_with(p) || lower.contains(p)) {
            preferred.push(ip_text);
        } else {
            fallback.push(ip_text);
        }
    }
    preferred
        .first()
        .or_else(|| fallback.first())
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_checks() {
        assert!(is_ipv4("192.168.1.10"));
        assert!(!is_ipv4("192.168.1"));
        assert!(!is_ipv4("256.1.1.1"));
        assert!(!is_ipv4("abc"));
    }

    #[test]
    fn host_port_parsing() {
        assert_eq!(parse_host_port("example.com:8443", None), Some(("example.com".into(), 8443)));
        assert_eq!(parse_host_port("example.com", Some(80)), Some(("example.com".into(), 80)));
        assert_eq!(parse_host_port("[::1]:443", None), Some(("::1".into(), 443)));
        assert_eq!(parse_host_port("::1", Some(80)), None);
        assert_eq!(parse_host_port("example.com:0", None), None);
    }
}
