//! 缓存键: 默认只按 URL; 路径开 `CFImageOpt` 时图片按"标准化格式 + 浏览器"分桶, 命中失败按格式回退
//!
//! 取值与 Go 版逐字一致, 否则重启后从 `index.bin` 恢复的条目对不上新请求。

use crate::proxy::urlpath::is_image_path;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// 请求的原始 path + query (Go `r.URL.String()`)
    pub url: String,
    pub accept: String,
    pub user_agent: String,
}

impl CacheKey {
    pub fn url_only(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            accept: String::new(),
            user_agent: String::new(),
        }
    }

    /// `path` 是已解码路径 (判断图片用), `url` 是原始 path + query
    pub fn generate(url: &str, path: &str, accept: &str, ua: &str, cf_image_opt: bool) -> Self {
        if cf_image_opt && is_image_path(path) {
            return Self {
                url: url.to_owned(),
                accept: image_format(accept).to_owned(),
                user_agent: browser(ua).to_owned(),
            };
        }
        Self::url_only(url)
    }

    pub fn with_accept(&self, accept: &str) -> Self {
        Self {
            accept: accept.to_owned(),
            ..self.clone()
        }
    }
}

/// Accept → 标准化的图片格式
pub fn image_format(accept: &str) -> &'static str {
    if accept.is_empty() {
        return "image/jpeg";
    }
    let a = accept.to_ascii_lowercase();
    if a.contains("image/avif") {
        "image/avif"
    } else if a.contains("image/webp") {
        "image/webp"
    } else if a.contains("image/jpeg") || a.contains("image/jpg") {
        "image/jpeg"
    } else if a.contains("image/png") {
        "image/png"
    } else if a.contains("image/gif") {
        "image/gif"
    } else if a.contains("image/*") {
        "image/auto"
    } else {
        "image/jpeg"
    }
}

/// User-Agent → 浏览器大类
pub fn browser(ua: &str) -> &'static str {
    if ua.is_empty() {
        return "default";
    }
    let u = ua.to_ascii_lowercase();
    let has = |s: &str| u.contains(s);
    if has("chrome") && !has("edge") {
        "chrome"
    } else if has("firefox") {
        "firefox"
    } else if has("safari") && !has("chrome") {
        "safari"
    } else if has("edge") {
        "edge"
    } else if has("bot") || has("crawler") {
        "bot"
    } else {
        "other"
    }
}

/// 精确格式未命中时依次尝试的格式
pub fn fallback_order(requested: &str) -> &'static [&'static str] {
    match requested {
        "image/avif" => &["image/webp", "image/jpeg", "image/png"],
        "image/webp" => &["image/jpeg", "image/png", "image/avif"],
        "image/jpeg" => &["image/webp", "image/png", "image/avif"],
        "image/png" => &["image/webp", "image/jpeg", "image/avif"],
        "image/auto" => &["image/webp", "image/avif", "image/jpeg", "image/png"],
        _ => &["image/jpeg", "image/webp", "image/png"],
    }
}

/// 回退命中的内容能否给请求方用: `image/auto` 全收, 否则实际类型 (缺失时看分桶格式) 是现代格式即可
pub fn format_compatible(requested: &str, cached_format: &str, content_type: &str) -> bool {
    const MODERN: &[&str] = &["image/webp", "image/avif", "image/jpeg", "image/png"];
    if requested == "image/auto" {
        return true;
    }
    let t = if content_type.is_empty() {
        cached_format.to_owned()
    } else {
        content_type.to_ascii_lowercase()
    };
    MODERN.contains(&t.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        let k = CacheKey::generate(
            "/p/a.jpg?x=1",
            "/p/a.jpg",
            "image/webp,*/*",
            "Mozilla Chrome/120",
            true,
        );
        assert_eq!(
            (k.accept.as_str(), k.user_agent.as_str()),
            ("image/webp", "chrome")
        );
        assert_eq!(
            CacheKey::generate("/p/a.jpg", "/p/a.jpg", "image/webp", "x", false),
            CacheKey::url_only("/p/a.jpg")
        );
        assert_eq!(
            CacheKey::generate("/p/a.txt", "/p/a.txt", "", "", true),
            CacheKey::url_only("/p/a.txt")
        );
        assert_eq!(browser("Mozilla Edge Chrome"), "edge");
        assert_eq!(browser("Safari"), "safari");
        assert_eq!(image_format("text/html"), "image/jpeg");
    }

    #[test]
    fn compat() {
        assert!(format_compatible("image/avif", "image/webp", "image/webp"));
        assert!(!format_compatible("image/avif", "image/webp", "text/html"));
        assert!(format_compatible("image/auto", "x", "text/html"));
    }
}
