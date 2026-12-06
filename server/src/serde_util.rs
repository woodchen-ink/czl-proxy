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
