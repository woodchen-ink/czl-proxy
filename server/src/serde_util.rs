//! serde 辅助: 按 Go `encoding/json` 的宽松语义读取

use serde::{Deserialize, Deserializer};

/// `null` 与缺失都取默认值 (配合 `#[serde(default)]`)
pub(crate) fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// D1 经 JSON 回来的整数: 数字 (含浮点写法) / 数字字符串 / `null` 都接受, 其余取 0
pub(crate) fn lenient_i64<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    use serde_json::Value;
    #[allow(clippy::cast_possible_truncation)]
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or_default(),
        Value::String(s) => s.trim().parse().unwrap_or_default(),
        _ => 0,
    })
}
