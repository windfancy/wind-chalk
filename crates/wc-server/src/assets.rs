//! 内嵌前端资源（M7）：`web/` 在编译期内嵌进二进制，单文件 release 不再依赖外部 web 目录。
//!
//! 查找顺序：磁盘上的 `--web-dir`（开发时改完刷新即生效）→ 内嵌资源（发布单文件用）。

use rust_embed::RustEmbed;

/// 编译期嵌入的 `web/` 目录。
#[derive(RustEmbed)]
#[folder = "../../web/"]
pub struct WebAssets;

/// 取一份内嵌资源：`(字节, mime)`。
pub fn get(relative: &str) -> Option<(Vec<u8>, String)> {
    let file = WebAssets::get(relative)?;
    let mime = mime_guess::from_path(relative)
        .first_or_octet_stream()
        .to_string();
    Some((file.data.into_owned(), mime))
}

/// 内嵌资源是否存在（`/` 会映射到 `index.html`）。
pub fn contains(uri_path: &str) -> bool {
    let relative = if uri_path == "/" || uri_path.is_empty() {
        "index.html"
    } else {
        uri_path.trim_start_matches('/')
    };
    WebAssets::get(relative).is_some()
}

/// 内嵌的文件名列表（诊断用）。
pub fn names() -> Vec<String> {
    WebAssets::iter().map(|name| name.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_assets_are_embedded_at_compile_time() {
        let names = names();
        assert!(names.iter().any(|name| name == "index.html"), "{names:?}");
        assert!(names.iter().any(|name| name == "js/main.js"), "{names:?}");
        assert!(names.iter().any(|name| name == "css/app.css"), "{names:?}");
        let (bytes, mime) = get("index.html").expect("index.html 必须内嵌");
        assert!(String::from_utf8_lossy(&bytes).contains("wind-chalk"));
        assert!(mime.contains("html"), "{mime}");
        assert!(contains("/"));
        assert!(!contains("/nope.js"));
    }
}
