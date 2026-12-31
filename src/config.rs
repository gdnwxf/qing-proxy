// qing-proxy 配置：TOML 文件 + 平台默认路径 + 有效路径解析
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "qing-proxy";
pub const DEFAULT_PORT: u16 = 17890;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 本地代理监听端口（仅监听 127.0.0.1）
    pub port: u16,
    /// 是否绑定本机物理网卡 IPv4 直连出口
    pub direct_exit: bool,
    /// 指定直连出口 IPv4；为空时自动识别物理网卡
    pub bind: String,
    /// DNS 缓存文件路径；为空时使用 ~/.true-access/dns_cache.json（兼容 true-access）
    pub cache_path: String,
    /// 日志目录；为空时使用平台本地数据目录下 qing-proxy/logs
    pub log_dir: String,
    /// 按天滚动日志保留天数（默认 3）
    pub log_retain_days: u32,
    /// 无参数启动 `qp` 时是否以托盘模式运行
    pub tray: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            direct_exit: true,
            bind: String::new(),
            cache_path: String::new(),
            log_dir: String::new(),
            log_retain_days: 3,
            tray: true,
        }
    }
}

impl Config {
    /// 配置文件路径优先级：--config > QP_CONFIG > 平台配置目录/qing-proxy/config.toml
    pub fn default_path(explicit: Option<&str>) -> PathBuf {
        if let Some(p) = explicit {
            if !p.trim().is_empty() {
                return PathBuf::from(p.trim());
            }
        }
        if let Ok(p) = std::env::var("QP_CONFIG") {
            if !p.trim().is_empty() {
                return PathBuf::from(p.trim());
            }
        }
        let base = dirs::config_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join(APP_NAME).join("config.toml")
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(path)
            .map_err(|e| format!("读取配置失败 {}: {}", path.display(), e))?;
        if text.trim().is_empty() {
            return Ok(Config::default());
        }
        toml::from_str(&text).map_err(|e| format!("解析配置失败 {}: {}", path.display(), e))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("创建配置目录失败 {}: {}", parent.display(), e))?;
            }
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| format!("序列化配置失败: {}", e))?;
        fs::write(path, text).map_err(|e| format!("写入配置失败 {}: {}", path.display(), e))
    }

    /// 有效 DNS 缓存路径：未配置时默认 ~/.true-access/dns_cache.json，与 true-access 共用
    pub fn cache_path_effective(&self) -> PathBuf {
        let custom = self.cache_path.trim();
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".true-access")
            .join("dns_cache.json")
    }

    /// 有效日志目录：未配置时使用平台本地数据目录/qing-proxy/logs
    pub fn log_dir_effective(&self) -> PathBuf {
        let custom = self.log_dir.trim();
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
        let base = dirs::data_local_dir()
            .or_else(dirs::data_dir)
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join(APP_NAME).join("logs")
    }
}
