//! 回源: 构造上游请求头、同源重试、多源按序回落
//!
//! 超时: 建连 10s, 等响应头 30s, 响应体流式透传不限时 (Go 版整体 60s 会截断大文件下载)。

use super::headers::copy_filtered;
use super::probe::BROWSER_UA;
use super::urlpath::{build_target_url, is_image_path};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use std::net::IpAddr;
use std::time::Duration;
use tracing::{debug, warn};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RETRIES: usize = 2;
const RETRY_DELAYS: [Duration; MAX_RETRIES] =
    [Duration::from_millis(100), Duration::from_millis(200)];
const DEFAULT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
const CF_IMAGE_FORMAT: HeaderName = HeaderName::from_static("cf-image-format");
const X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");
const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("no upstream target configured")]
    NoTarget,
    #[error("bad upstream url {0}: {1}")]
    Url(String, url::ParseError),
    #[error("upstream request: {0}")]
    Request(#[from] reqwest::Error),
    #[error("upstream response header timeout")]
    Timeout,
    #[error("upstream status {0}")]
    Status(u16),
    #[error("all {count} upstreams failed, last error: {last}")]
    AllFailed {
        count: usize,
        last: Box<UpstreamError>,
    },
}

/// 回源共用的 HTTP 客户端 (连接池复用, 不读系统代理环境变量)
pub fn build_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(500)
        .tcp_keepalive(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(10))
        .no_proxy()
        .build()
}

/// 一次代理请求的不变部分
pub struct Forward<'a> {
    pub method: Method,
    pub headers: &'a HeaderMap,
    /// 完整请求路径 (判断图片用)
    pub request_path: &'a str,
    pub target_path: &'a str,
    pub raw_query: &'a str,
    pub client_ip: IpAddr,
}

pub struct Outcome {
    pub response: reqwest::Response,
    /// 是否实际换过源
    pub failed_over: bool,
}

/// 状态码触发同源重试: 只收连接 / 超时类, 不含 500 (上游已处理过请求)
fn retriable_status(s: StatusCode) -> bool {
    matches!(s.as_u16(), 408 | 429 | 502 | 503 | 504)
}

/// 状态码触发换源: 在重试集合上加 404 (遗留文件可能只在备源) 与 500
fn failover_status(s: StatusCode) -> bool {
    matches!(s.as_u16(), 404 | 408 | 429 | 500 | 502 | 503 | 504)
}

/// 请求是否带体 (Content-Length > 0 或分块)
pub fn has_body(headers: &HeaderMap) -> bool {
    headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some_and(|n| n > 0)
}

impl Forward<'_> {
    fn build_headers(&self, url: &reqwest::Url) -> HeaderMap {
        let orig = self.headers;
        let mut h = copy_filtered(orig, true);
        h.remove(header::HOST);
        if !orig.contains_key(header::USER_AGENT) {
            h.insert(header::USER_AGENT, HeaderValue::from_static(BROWSER_UA));
        }
        let mut origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        if let Some(port) = url.port() {
            origin.push_str(&format!(":{port}"));
        }
        if let Ok(v) = HeaderValue::from_str(&origin) {
            h.insert(header::ORIGIN, v);
        }
        if let Ok(v) = HeaderValue::from_str(&format!("{origin}/")) {
            h.insert(header::REFERER, v);
        }
        if !orig.contains_key(header::ACCEPT) {
            h.insert(header::ACCEPT, HeaderValue::from_static(DEFAULT_ACCEPT));
        }
        if is_image_path(self.request_path) {
            let accept = orig
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if accept.contains("image/avif") {
                h.insert(header::ACCEPT, HeaderValue::from_static("image/avif"));
            } else if accept.contains("image/webp") {
                h.insert(header::ACCEPT, HeaderValue::from_static("image/webp"));
            }
            h.insert(CF_IMAGE_FORMAT, HeaderValue::from_static("auto"));
        }
        let ip = self.client_ip.to_string();
        let prior: Vec<&str> = orig
            .get_all(&X_FORWARDED_FOR)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let xff = if prior.is_empty() {
            ip.clone()
        } else {
            format!("{}, {ip}", prior.join(", "))
        };
        if let Ok(v) = HeaderValue::from_str(&ip) {
            h.insert(X_REAL_IP, v);
        }
        if let Ok(v) = HeaderValue::from_str(&xff) {
            h.insert(X_FORWARDED_FOR, v);
        }
        h
    }

    /// 对一个源发请求; 无请求体时对连接错误与 [`retriable_status`] 最多重试两次, 最后一次的响应原样返回
    async fn send_with_retry(
        &self,
        client: &reqwest::Client,
        base: &str,
        mut body: Option<reqwest::Body>,
    ) -> Result<reqwest::Response, UpstreamError> {
        let url = build_target_url(base, self.target_path, self.raw_query)
            .map_err(|e| UpstreamError::Url(base.to_owned(), e))?;
        let headers = self.build_headers(&url);
        // 请求体只能发一次, 带体请求不重试
        let attempts = if body.is_some() { 1 } else { MAX_RETRIES + 1 };
        let mut last_err = UpstreamError::Timeout;
        for attempt in 0..attempts {
            if attempt > 0 {
                tokio::time::sleep(RETRY_DELAYS[attempt - 1]).await;
                debug!(url = %url, attempt = attempt + 1, error = %last_err, "回源重试");
            }
            let mut req = client
                .request(self.method.clone(), url.clone())
                .headers(headers.clone());
            if let Some(b) = body.take() {
                req = req.body(b);
            }
            match tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, req.send()).await {
                Ok(Ok(resp)) if retriable_status(resp.status()) && attempt + 1 < attempts => {
                    last_err = UpstreamError::Status(resp.status().as_u16());
                    debug!(url = %url, status = resp.status().as_u16(), "上游返回可重试状态码");
                }
                Ok(Ok(resp)) => return Ok(resp),
                Ok(Err(e)) if e.is_builder() || e.is_redirect() => return Err(e.into()),
                Ok(Err(e)) => last_err = e.into(),
                Err(_) => last_err = UpstreamError::Timeout,
            }
        }
        Err(last_err)
    }

    /// 按序对 `targets` 回源: 幂等且无体的请求遇连接失败或 [`failover_status`] 换下一个源,
    /// 最后一个源的响应无论状态码都透传
    pub async fn execute(
        &self,
        client: &reqwest::Client,
        targets: &[String],
        body: Option<reqwest::Body>,
    ) -> Result<Outcome, UpstreamError> {
        let Some(first) = targets.first() else {
            return Err(UpstreamError::NoTarget);
        };
        let idempotent = matches!(self.method, Method::GET | Method::HEAD | Method::OPTIONS);
        if targets.len() == 1 || !idempotent || body.is_some() {
            let response = self.send_with_retry(client, first, body).await?;
            return Ok(Outcome {
                response,
                failed_over: false,
            });
        }
        let mut last_err = UpstreamError::NoTarget;
        for (i, target) in targets.iter().enumerate() {
            let is_last = i + 1 == targets.len();
            match self.send_with_retry(client, target, None).await {
                Ok(resp) if failover_status(resp.status()) && !is_last => {
                    warn!(
                        source = i + 1,
                        total = targets.len(),
                        target,
                        status = resp.status().as_u16(),
                        "回源失败, 换下一个源"
                    );
                    last_err = UpstreamError::Status(resp.status().as_u16());
                }
                Ok(response) => {
                    return Ok(Outcome {
                        response,
                        failed_over: i > 0,
                    });
                }
                Err(e) => {
                    warn!(source = i + 1, total = targets.len(), target, error = %e, "回源连接失败, 换下一个源");
                    last_err = e;
                }
            }
        }
        Err(UpstreamError::AllFailed {
            count: targets.len(),
            last: Box::new(last_err),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_headers() {
        let mut orig = HeaderMap::new();
        orig.insert(header::HOST, HeaderValue::from_static("node.example"));
        orig.insert(header::ACCEPT, HeaderValue::from_static("image/webp,*/*"));
        orig.insert("x-forwarded-for", HeaderValue::from_static("9.9.9.9"));
        orig.insert(header::CONNECTION, HeaderValue::from_static("close"));
        let f = Forward {
            method: Method::GET,
            headers: &orig,
            request_path: "/b2/a.png",
            target_path: "/a.png",
            raw_query: "",
            client_ip: "1.2.3.4".parse().unwrap(),
        };
        let url = reqwest::Url::parse("https://f.b2.com:8443/x/a.png").unwrap();
        let h = f.build_headers(&url);
        assert!(!h.contains_key(header::HOST));
        assert!(!h.contains_key(header::CONNECTION));
        assert_eq!(h[header::USER_AGENT], BROWSER_UA);
        assert_eq!(h[header::ORIGIN], "https://f.b2.com:8443");
        assert_eq!(h[header::REFERER], "https://f.b2.com:8443/");
        assert_eq!(h[header::ACCEPT], "image/webp");
        assert_eq!(h["cf-image-format"], "auto");
        assert_eq!(h["x-real-ip"], "1.2.3.4");
        assert_eq!(h["x-forwarded-for"], "9.9.9.9, 1.2.3.4");
        assert!(!h.contains_key(header::ACCEPT_ENCODING));
    }

    #[test]
    fn body_detection() {
        let mut h = HeaderMap::new();
        assert!(!has_body(&h));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        assert!(!has_body(&h));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("12"));
        assert!(has_body(&h));
    }
}
