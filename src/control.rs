// CLI 访问本地代理控制接口（/__health、/__config、/__refresh、/__shutdown）
use serde_json::Value;
use std::time::Duration;

pub fn client(timeout_ms: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(timeout_ms))
        .build()
        .expect("创建 HTTP 客户端失败")
}

pub async fn get_json(port: u16, path: &str, timeout_ms: u64) -> Result<(u16, Value), String> {
    let url = format!("http://127.0.0.1:{}{}", port, path);
    let res = client(timeout_ms)
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("请求 {} 失败: {}", url, e))?;
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    Ok((status, value))
}

pub async fn post_json(
    port: u16,
    path: &str,
    body: Option<Value>,
    timeout_ms: u64,
) -> Result<(u16, Value), String> {
    let url = format!("http://127.0.0.1:{}{}", port, path);
    let mut req = client(timeout_ms).post(&url);
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body.to_string());
    }
    let res = req
        .send()
        .await
        .map_err(|e| format!("请求 {} 失败: {}", url, e))?;
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    Ok((status, value))
}

/// 健康检查：返回 Some(health json) 表示 qing-proxy 正在该端口运行
pub async fn health(port: u16, timeout_ms: u64) -> Option<Value> {
    match get_json(port, "/__health", timeout_ms).await {
        Ok((200, value)) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => Some(value),
        _ => None,
    }
}
