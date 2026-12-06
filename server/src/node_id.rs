//! 节点身份
//!
//! node_id 是所有统计表主键的一部分, 漂移会在 D1 里产生无法合并的僵尸节点,
//! 所以目标是取得一个**此后不再变**的 ID。解析顺序 (先命中先用):
//! 1. `NODE_ID` 环境变量
//! 2. `data/node_id` 文件 (上次解析结果; 换 IP 也沿用, 换 IP 不等于换节点)
//! 3. ip.czl.net 查出口 IP 归属, 生成 `<国家码>-<IP>` 并写回文件固化 (仅接了 D1 时)
//! 4. 主机名 (容器重建会变, 绝不固化)
//! 5. `default`

use serde::Deserialize;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

pub const NODE_ID_FILE: &str = "data/node_id";
const LOOKUP_URL: &str = "https://ip.czl.net/api/query";
/// 这一步阻塞启动, 不能久等
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LEN: usize = 64;

/// 解析节点 ID; `d1_enabled` 为假时 (单机部署) 不为此发启动期网络请求
pub async fn resolve(d1_enabled: bool) -> String {
    let id = resolve_with(Path::new(NODE_ID_FILE), d1_enabled).await;
    info!(node_id = %id, "当前节点 ID");
    id
}

async fn resolve_with(file: &Path, d1_enabled: bool) -> String {
    if let Some(v) = std::env::var("NODE_ID").ok().and_then(|v| sanitize(&v)) {
        return v;
    }
    if let Some(v) = read_persisted(file) {
        info!(file = %file.display(), "沿用已固化的节点 ID");
        return v;
    }
    if d1_enabled && let Some(v) = lookup_by_egress_ip().await {
        persist(file, &v);
        return v;
    }
    if let Some(v) = hostname().and_then(|h| sanitize(&h)) {
        warn!(hostname = %v, "未能解析稳定节点 ID, 暂用主机名 (不固化), 建议显式配置 NODE_ID");
        return v;
    }
    "default".to_owned()
}

fn hostname() -> Option<String> {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
}

/// ip.czl.net 的响应只取需要的字段, 服务端新增字段不影响解析
#[derive(Deserialize)]
struct EgressResponse {
    code: i64,
    #[serde(default)]
    data: EgressData,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct EgressData {
    ip: String,
    country_code: String,
}

async fn lookup_by_egress_ip() -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(LOOKUP_TIMEOUT)
        .build()
        .ok()?;
    let resp = match client.get(LOOKUP_URL).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "查询出口 IP 失败");
            return None;
        }
    };
    if !resp.status().is_success() {
        warn!(status = %resp.status(), "查询出口 IP 返回非 200");
        return None;
    }
    match resp.json::<EgressResponse>().await {
        Ok(r) => id_from_egress(&r),
        Err(e) => {
            warn!(error = %e, "解析出口 IP 响应失败");
            None
        }
    }
}

/// 该服务以业务 code 判定成败; 国家码缺失时退化为 `node-<IP>`
fn id_from_egress(r: &EgressResponse) -> Option<String> {
    if r.code != 200 || r.data.ip.is_empty() {
        warn!(code = r.code, "出口 IP 查询未返回有效结果");
        return None;
    }
    let prefix = sanitize(&r.data.country_code).unwrap_or_else(|| "node".to_owned());
    let id = sanitize(&format!("{prefix}-{}", r.data.ip))?;
    info!(node_id = %id, country = %r.data.country_code, "由出口 IP 归属解析出节点 ID");
    Some(id)
}

fn read_persisted(file: &Path) -> Option<String> {
    match std::fs::read_to_string(file) {
        Ok(s) => sanitize(&s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!(file = %file.display(), error = %e, "读取节点 ID 文件失败");
            None
        }
    }
}

/// 失败只记日志, 本次仍用内存中的 ID
fn persist(file: &Path, id: &str) {
    if let Some(dir) = file.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        warn!(error = %e, "创建节点 ID 目录失败");
        return;
    }
    match std::fs::write(file, id) {
        Ok(()) => info!(file = %file.display(), "已固化节点 ID"),
        Err(e) => warn!(error = %e, "固化节点 ID 失败"),
    }
}

/// 归一化为小写 `[a-z0-9.-]`: 点号保留 (IPv4 可读), `-` `_` `:` 转连字符, 其余丢弃,
/// 收敛连续与首尾连字符, 最长 64
pub(crate) fn sanitize(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    for c in raw.trim().chars().flat_map(char::to_lowercase) {
        let mapped = match c {
            'a'..='z' | '0'..='9' | '.' => c,
            '-' | '_' | ':' => '-',
            _ => continue,
        };
        if mapped == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(mapped);
    }
    if out.len() > MAX_LEN {
        out.truncate(MAX_LEN); // 全是 ASCII, 按字节截断安全
    }
    let id = out.trim_matches('-');
    (!id.is_empty()).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_cases() {
        assert_eq!(
            sanitize("  DE-192.0.2.10\n").as_deref(),
            Some("de-192.0.2.10")
        );
        assert_eq!(sanitize("cn-2001:db8::1").as_deref(), Some("cn-2001-db8-1"));
        assert_eq!(sanitize("-_a b_-").as_deref(), Some("ab"));
        assert_eq!(sanitize("节点"), None);
        assert_eq!(sanitize("   "), None);
        let long = "a".repeat(100);
        assert_eq!(sanitize(&long).map(|s| s.len()), Some(64));
        let edge = format!("{}-b", "a".repeat(63));
        assert_eq!(sanitize(&edge).as_deref(), Some("a".repeat(63).as_str()));
    }

    #[test]
    fn persist_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data/node_id");
        persist(&file, "jp-1.2.3.4");
        assert_eq!(read_persisted(&file).as_deref(), Some("jp-1.2.3.4"));
        std::fs::write(&file, "jp-1.2.3.4\n").unwrap();
        assert_eq!(read_persisted(&file).as_deref(), Some("jp-1.2.3.4"));
        std::fs::write(&file, "!!!").unwrap();
        assert_eq!(read_persisted(&file), None);
    }

    #[test]
    fn egress_response_to_id() {
        let r: EgressResponse = serde_json::from_str(
            r#"{"code":200,"data":{"ip":"192.0.2.10","countryCode":"DE","extra":1}}"#,
        )
        .unwrap();
        assert_eq!(id_from_egress(&r).as_deref(), Some("de-192.0.2.10"));
        let r: EgressResponse =
            serde_json::from_str(r#"{"code":200,"data":{"ip":"192.0.2.10"}}"#).unwrap();
        assert_eq!(id_from_egress(&r).as_deref(), Some("node-192.0.2.10"));
        let r: EgressResponse = serde_json::from_str(r#"{"code":500}"#).unwrap();
        assert_eq!(id_from_egress(&r), None);
    }
}
