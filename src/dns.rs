// DoH 真实 IP 解析 + 磁盘缓存（JSON 格式与 true-access helper 一致）
use crate::logger::{info, warn};
use crate::net::{is_ipv4, normalize_host};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex};

const DOH_URL: &str = "https://1.1.1.1/dns-query";
const DOH_TIMEOUT_MS: u64 = 8000;

pub struct RefreshFailure {
    pub host: String,
    pub error: String,
}

pub struct RefreshResult {
    pub total: usize,
    pub resolved: usize,
    pub failed: Vec<RefreshFailure>,
    pub wrote: bool,
    pub path: String,
}

pub struct DnsCache {
    path: PathBuf,
    cache: Mutex<HashMap<String, Vec<String>>>,
    pending: AsyncMutex<HashMap<String, watch::Receiver<Option<Vec<String>>>>>,
    client: reqwest::Client,
}

pub fn parse_doh_answer(payload: &Value) -> Vec<String> {
    if let Some(status) = payload.get("Status") {
        let ok = status.as_i64() == Some(0) || status.as_u64() == Some(0);
        if !ok {
            return Vec::new();
        }
    }
    let mut ips = Vec::new();
    if let Some(answers) = payload.get("Answer").and_then(|v| v.as_array()) {
        for answer in answers {
            if answer.get("type").and_then(|v| v.as_i64()) != Some(1) {
                continue;
            }
            if let Some(data) = answer.get("data").and_then(|v| v.as_str()) {
                let ip = data.trim();
                if is_ipv4(ip) && !ips.iter().any(|x| x == ip) {
                    ips.push(ip.to_string());
                }
            }
        }
    }
    ips
}

fn sanitize_cache(raw: &Value) -> HashMap<String, Vec<String>> {
    let mut cache = HashMap::new();
    if let Some(obj) = raw.as_object() {
        for (key, value) in obj {
            let host = normalize_host(key);
            if host.is_empty() {
                continue;
            }
            let mut ips = Vec::new();
            if let Some(list) = value.as_array() {
                for item in list {
                    if let Some(ip) = item.as_str() {
                        let ip = ip.trim();
                        if is_ipv4(ip) && !ips.iter().any(|x| x == ip) {
                            ips.push(ip.to_string());
                        }
                    }
                }
            }
            if !ips.is_empty() {
                cache.insert(host, ips);
            }
        }
    }
    cache
}

async fn query_doh_with(client: &reqwest::Client, host: &str) -> Result<Vec<String>, String> {
    let res = client
        .get(DOH_URL)
        .query(&[("name", host), ("type", "A")])
        .header("accept", "application/dns-json")
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "DoH 超时".to_string()
            } else {
                format!("DoH 请求失败: {}", e)
            }
        })?;
    let status = res.status();
    if status.as_u16() != 200 {
        return Err(format!("DoH HTTP {}", status.as_u16()));
    }
    let payload: Value = res
        .json()
        .await
        .map_err(|e| format!("DoH 响应解析失败: {}", e))?;
    let ips = parse_doh_answer(&payload);
    if ips.is_empty() {
        Err("DoH 未返回 A 记录".to_string())
    } else {
        Ok(ips)
    }
}

impl DnsCache {
    pub fn new(path: &Path) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(DOH_TIMEOUT_MS))
            .build()
            .map_err(|e| format!("创建 DNS 客户端失败: {}", e))?;
        let cache = match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(raw) => sanitize_cache(&raw),
                Err(_) => HashMap::new(),
            },
            Err(_) => HashMap::new(),
        };
        Ok(Self {
            path: path.to_path_buf(),
            cache: Mutex::new(cache),
            pending: AsyncMutex::new(HashMap::new()),
            client,
        })
    }

    pub fn hosts_count(&self) -> usize {
        self.cache.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn get_cache(&self) -> HashMap<String, Vec<String>> {
        self.cache.lock().map(|m| m.clone()).unwrap_or_default()
    }

    fn cached_ips(&self, host: &str) -> Vec<String> {
        self.cache
            .lock()
            .ok()
            .and_then(|m| m.get(host).cloned())
            .unwrap_or_default()
    }

    fn store(&self, host: &str, ips: &[String]) {
        if let Ok(mut map) = self.cache.lock() {
            map.insert(host.to_string(), ips.to_vec());
        }
        self.write_to_disk();
    }

    pub fn write_to_disk(&self) -> bool {
        let snapshot = self.get_cache();
        let text = match serde_json::to_string_pretty(&snapshot) {
            Ok(t) => t + "\n",
            Err(e) => {
                warn(format!("序列化 DNS 缓存失败: {}", e));
                return false;
            }
        };
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = self.path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
            fs::write(&tmp, text.as_bytes())?;
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        match result {
            Ok(()) => true,
            Err(e) => {
                warn(format!("写入 DNS 缓存失败: {}", e));
                false
            }
        }
    }

    async fn system_lookup(&self, host: &str) -> Vec<String> {
        match tokio::net::lookup_host((host, 0)).await {
            Ok(addrs) => {
                let mut ips = Vec::new();
                for addr in addrs {
                    if let std::net::IpAddr::V4(v4) = addr.ip() {
                        let text = v4.to_string();
                        if text.starts_with("198.18.") || text.starts_with("198.19.") {
                            continue;
                        }
                        if !ips.contains(&text) {
                            ips.push(text);
                        }
                    }
                }
                ips
            }
            Err(_) => Vec::new(),
        }
    }

    /// 按需解析：缓存命中直接返回；缺失时 DoH 解析，失败回退系统解析，同域名并发请求合并
    pub async fn resolve_host(&self, host: &str) -> Vec<String> {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return Vec::new();
        }
        if is_ipv4(&normalized) {
            return vec![normalized];
        }
        let cached = self.cached_ips(&normalized);
        if !cached.is_empty() {
            return cached;
        }

        let mut waiter: Option<watch::Receiver<Option<Vec<String>>>> = None;
        let mut sender: Option<watch::Sender<Option<Vec<String>>>> = None;
        {
            let mut pending = self.pending.lock().await;
            if let Some(rx) = pending.get(&normalized) {
                waiter = Some(rx.clone());
            } else {
                let (tx, rx) = watch::channel(None);
                pending.insert(normalized.clone(), rx);
                sender = Some(tx);
            }
        }
        if let Some(mut rx) = waiter {
            loop {
                if let Some(value) = rx.borrow().clone() {
                    return value;
                }
                if rx.changed().await.is_err() {
                    return Vec::new();
                }
            }
        }

        let tx = match sender {
            Some(tx) => tx,
            None => return self.cached_ips(&normalized),
        };
        let mut result: Vec<String> = Vec::new();
        match query_doh_with(&self.client, &normalized).await {
            Ok(ips) if !ips.is_empty() => {
                self.store(&normalized, &ips);
                info(format!(
                    "按需解析（缓存缺失）: {} -> {}",
                    normalized,
                    ips.join(",")
                ));
                result = ips;
            }
            _ => {
                let ips = self.system_lookup(&normalized).await;
                if !ips.is_empty() {
                    self.store(&normalized, &ips);
                    info(format!(
                        "按需解析（DoH 失败，回退系统解析）: {} -> {}",
                        normalized,
                        ips.join(",")
                    ));
                    result = ips;
                } else {
                    warn(format!("按需解析失败: {}", normalized));
                }
            }
        }
        tx.send_replace(Some(result.clone()));
        self.pending.lock().await.remove(&normalized);
        result
    }

    /// 批量刷新指定域名（DoH），忽略重复/空/纯 IPv4，保留失败旧缓存
    pub async fn refresh_hosts(&self, hosts: Vec<String>, concurrency: usize) -> RefreshResult {
        let mut list = Vec::new();
        let mut seen = HashSet::new();
        for host in hosts {
            let normalized = normalize_host(&host);
            if normalized.is_empty() || is_ipv4(&normalized) || !seen.insert(normalized.clone()) {
                continue;
            }
            list.push(normalized);
        }
        let concurrency = concurrency.clamp(1, 6);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let mut set = tokio::task::JoinSet::new();
        for host in list.iter().cloned() {
            let sem = semaphore.clone();
            let client = self.client.clone();
            set.spawn(async move {
                let _permit = sem.acquire().await;
                let result = query_doh_with(&client, &host).await;
                (host, result)
            });
        }
        let mut failures = Vec::new();
        let mut resolved: Vec<(String, Vec<String>)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((host, Ok(ips))) if !ips.is_empty() => resolved.push((host, ips)),
                Ok((host, Ok(_))) => failures.push(RefreshFailure {
                    host,
                    error: "未返回 A 记录".to_string(),
                }),
                Ok((host, Err(e))) => failures.push(RefreshFailure { host, error: e }),
                Err(e) => failures.push(RefreshFailure {
                    host: String::new(),
                    error: e.to_string(),
                }),
            }
        }
        if let Ok(mut map) = self.cache.lock() {
            for (host, ips) in resolved {
                map.insert(host, ips);
            }
        }
        let wrote = self.write_to_disk();
        let total = list.len();
        let resolved_count = total.saturating_sub(failures.len());
        RefreshResult {
            total,
            resolved: resolved_count,
            failed: failures,
            wrote,
            path: self.path.display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_doh_answers() {
        let payload = json!({
            "Status": 0,
            "Answer": [
                {"type": 5, "data": "alias.example.com."},
                {"type": 1, "data": "203.0.113.10"},
                {"type": 1, "data": "203.0.113.10"},
                {"type": 1, "data": "203.0.113.11"}
            ]
        });
        assert_eq!(parse_doh_answer(&payload), vec!["203.0.113.10", "203.0.113.11"]);
        assert!(parse_doh_answer(&json!({"Status": 3, "Answer": [{"type":1,"data":"203.0.113.10"}]})).is_empty());
    }

    #[test]
    fn sanitize_and_normalize_cache() {
        let raw = json!({
            "Example.COM.": ["203.0.113.10", "bad", "203.0.113.10"],
            "empty": [],
            "a.test": "not-array"
        });
        let cache = sanitize_cache(&raw);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("example.com").unwrap(), &vec!["203.0.113.10".to_string()]);
    }
}
