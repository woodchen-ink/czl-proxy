//! 中控 REST 旧协议客户端 (Bearer API_TOKEN): 配置拉取 / 迁移推送 / 通用 SQL; 心跳上报见 `bulk.rs`

use super::columns::{ConfigMap, ConfigOther};
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 出错时日志里带的响应体上限
const ERROR_BODY_LIMIT: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum D1Error {
    #[error("send request: {0}")]
    Send(#[from] reqwest::Error),
    #[error("D1 API error (status {status}): {body}")]
    Status {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("decode response: {0}")]
    Decode(serde_json::Error),
}

/// 一条 SQL; worker 端 `prepare(sql).bind(...params)`
#[derive(Debug, Clone, Serialize)]
pub struct SqlStatement {
    pub sql: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<Value>,
}

impl SqlStatement {
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    pub fn with_params(sql: impl Into<String>, params: Vec<Value>) -> Self {
        Self {
            sql: sql.into(),
            params,
        }
    }
}

#[derive(Clone)]
pub struct D1Client {
    endpoint: String,
    token: String,
    http: reqwest::Client,
}

impl D1Client {
    pub fn new(endpoint: &str, token: &str) -> Result<Self, D1Error> {
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
        })
    }

    /// 发请求, 要求 200, 返回响应 JSON
    pub(super) async fn call<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Value, D1Error> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.endpoint))
            .bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if status != reqwest::StatusCode::OK {
            let mut body = String::from_utf8_lossy(&bytes).into_owned();
            if body.len() > ERROR_BODY_LIMIT {
                body.truncate(body.floor_char_boundary(ERROR_BODY_LIMIT));
            }
            return Err(D1Error::Status { status, body });
        }
        serde_json::from_slice(&bytes).map_err(D1Error::Decode)
    }

    /// 取响应里的某个字段并反序列化; 字段缺失或为 null 时取默认值
    pub(super) fn field<T: DeserializeOwned + Default>(
        mut v: Value,
        key: &str,
    ) -> Result<T, D1Error> {
        match v.get_mut(key).map(Value::take) {
            None | Some(Value::Null) => Ok(T::default()),
            Some(inner) => serde_json::from_value(inner).map_err(D1Error::Decode),
        }
    }

    pub async fn config_maps(&self) -> Result<Vec<ConfigMap>, D1Error> {
        let v = self.call::<()>(Method::GET, "/config-maps", None).await?;
        Self::field(v, "data")
    }

    pub async fn config_other(&self) -> Result<Vec<ConfigOther>, D1Error> {
        let v = self.call::<()>(Method::GET, "/config-other", None).await?;
        Self::field(v, "data")
    }

    pub async fn upsert_config_maps(&self, maps: &[ConfigMap]) -> Result<(), D1Error> {
        let body = serde_json::json!({ "maps": maps });
        self.call(Method::POST, "/config-maps", Some(&body)).await?;
        Ok(())
    }

    pub async fn upsert_config_other(&self, configs: &[ConfigOther]) -> Result<(), D1Error> {
        let body = serde_json::json!({ "configs": configs });
        self.call(Method::POST, "/config-other", Some(&body))
            .await?;
        Ok(())
    }

    /// 一批语句在 D1 里作为单个事务执行
    pub async fn execute_batch(&self, statements: &[SqlStatement]) -> Result<(), D1Error> {
        if statements.is_empty() {
            return Ok(());
        }
        let body = serde_json::json!({ "statements": statements });
        self.call(Method::POST, "/admin/sql/batch", Some(&body))
            .await?;
        Ok(())
    }

    /// 通用查询, 每行是字段名 → 值
    pub async fn query(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Vec<serde_json::Map<String, Value>>, D1Error> {
        let body = serde_json::json!({ "sql": sql, "params": params });
        let v = self
            .call(Method::POST, "/admin/sql/query", Some(&body))
            .await?;
        Self::field(v, "rows")
    }
}
