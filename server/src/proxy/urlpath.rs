//! 路径解码 / 转义与回源 URL 拼接, 转义字符集与 Go `net/url` 一致 (上游与外层 CDN 看到的 URL 不变)

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::Url;

/// Go `encodePath`: 只保留 unreserved 与 `$&+,/:;=@`
const GO_PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b',')
    .remove(b'/')
    .remove(b':')
    .remove(b';')
    .remove(b'=')
    .remove(b'@');

/// Go `PathEscape` (单个路径段): 在 [`GO_PATH`] 基础上再转义 `/ ; ,`
const GO_SEGMENT: &AsciiSet = &GO_PATH.add(b'/').add(b';').add(b',');

/// 请求路径解码 (对应 Go `r.URL.Path`), `+` 不当空格
pub fn decode_path(raw: &str) -> String {
    percent_decode_str(raw).decode_utf8_lossy().into_owned()
}

fn escape_path(path: &str) -> String {
    utf8_percent_encode(path, GO_PATH).to_string()
}

fn escape_segment(seg: &str) -> String {
    utf8_percent_encode(seg, GO_SEGMENT).to_string()
}

/// 回源 URL: `base` 的路径去尾 `/` 后接 `target_path`, 整体按 Go 规则转义; `raw_query` 非空时替换 base 的 query
pub fn build_target_url(
    base: &str,
    target_path: &str,
    raw_query: &str,
) -> Result<Url, url::ParseError> {
    let Ok(mut url) = Url::parse(base) else {
        let mut s = format!("{base}{target_path}");
        if !raw_query.is_empty() {
            s.push('?');
            s.push_str(raw_query);
        }
        return Url::parse(&s);
    };
    let base_path = decode_path(url.path());
    let full = format!("{}{target_path}", base_path.trim_end_matches('/'));
    url.set_path(&escape_path(&full));
    if !raw_query.is_empty() {
        url.set_query(Some(raw_query));
    }
    Ok(url)
}

/// 302 目标: `base` 原样拼接逐段转义后的子路径与原 query
///
/// Go 版这里先对已解码的路径再做一次 `QueryUnescape`, 会把文件名里的 `+` 变成空格; Rust 版不再二次解码。
pub fn build_redirect_url(base: &str, target_path: &str, raw_query: &str) -> String {
    let encoded: Vec<String> = target_path.split('/').map(escape_segment).collect();
    let mut s = format!("{base}{}", encoded.join("/"));
    if !raw_query.is_empty() {
        s.push('?');
        s.push_str(raw_query);
    }
    s
}

/// 扩展名规则用的扩展名: 整个路径最后一个 `.` 之后 (小写), 与 Go 版口径一致
pub fn extension(path: &str) -> String {
    match path.rfind('.') {
        Some(i) if i > 0 && i < path.len() - 1 => path[i + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "avif"];

/// 按最后一段文件名的扩展名判断是否图片请求
pub fn is_image_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| IMAGE_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_url_matches_go_escaping() {
        let u = build_target_url(
            "https://f.b2.com/file/bucket/",
            "/a b/(1)!*'.jpg",
            "x=1&y=%20",
        )
        .unwrap();
        assert_eq!(
            u.as_str(),
            "https://f.b2.com/file/bucket/a%20b/%281%29%21%2A%27.jpg?x=1&y=%20"
        );
        let u = build_target_url("https://x.com", "/a+b,c;d=e@f:g$h&i?.png", "").unwrap();
        assert_eq!(u.as_str(), "https://x.com/a+b,c;d=e@f:g$h&i%3F.png");
        let u = build_target_url("https://x.com/p%20q?keep=1", "/中.txt", "").unwrap();
        assert_eq!(u.as_str(), "https://x.com/p%20q/%E4%B8%AD.txt?keep=1");
    }

    #[test]
    fn redirect_url() {
        assert_eq!(
            build_redirect_url("https://cdn.com", "/a b/c+d;e.jpg", "v=1"),
            "https://cdn.com/a%20b/c+d%3Be.jpg?v=1"
        );
    }

    #[test]
    fn ext_and_image() {
        assert_eq!(extension("/a/b.JPG"), "jpg");
        assert_eq!(extension("/a/b."), "");
        assert_eq!(extension("/dir.v2/file"), "v2/file");
        assert!(is_image_path("/x/a.WebP"));
        assert!(!is_image_path("/x.png/a"));
    }
}
