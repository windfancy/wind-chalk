//! 架构边界守卫（§3.2 依赖方向，M0 DoD）。
//!
//! 这些检查是对 `Cargo.toml` 与源码文本的静态断言：它们把「哪一层能知道哪一层」写成测试，
//! 让越界在 CI 失败而不是靠 review 记住。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn crate_dir(name: &str) -> PathBuf {
    repo_root().join("crates").join(name)
}

/// 解析某个 `Cargo.toml` 里的依赖名（只取 `[dependencies]` / `[dev-dependencies]` / `[workspace.dependencies]`）。
fn manifest_deps(manifest: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(manifest)
        .unwrap_or_else(|error| panic!("{}: {error}", manifest.display()));
    let mut deps = BTreeSet::new();
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            section = name.trim().to_string();
            continue;
        }
        let is_dep_section = matches!(
            section.as_str(),
            "dependencies" | "dev-dependencies" | "build-dependencies" | "workspace.dependencies"
        );
        if !is_dep_section || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, _)) = trimmed.split_once('=') {
            let name = key.trim().trim_matches('"');
            if !name.is_empty() && !name.contains(' ') {
                deps.insert(name.to_string());
            }
        }
    }
    deps
}

fn assert_no_deps(crate_name: &str, forbidden: &[&str]) {
    let manifest = crate_dir(crate_name).join("Cargo.toml");
    let deps = manifest_deps(&manifest);
    let violations: Vec<&str> = forbidden
        .iter()
        .copied()
        .filter(|name| deps.contains(*name))
        .collect();
    assert!(
        violations.is_empty(),
        "{crate_name} 不得依赖 {violations:?}（见 docs/development-plan.md §3.2 依赖方向）"
    );
}

fn all_rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some("target") {
                continue;
            }
            files.extend(all_rust_files(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files
}

/// 生产代码（`#[cfg(test)]` 之前的部分）。
fn production_part(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

#[test]
fn wc_core_stays_infrastructure_free() {
    assert_no_deps(
        "wc-core",
        &[
            "tokio",
            "axum",
            "rusqlite",
            "reqwest",
            "wc-channel",
            "wc-store",
            "wc-llm",
            "wc-tools",
            "wc-agent",
            "wc-server",
        ],
    );
}

#[test]
fn wc_channel_does_not_know_about_managers_or_storage_or_http() {
    assert_no_deps(
        "wc-channel",
        &[
            "wc-store",
            "wc-agent",
            "wc-server",
            "wc-llm",
            "wc-tools",
            "axum",
            "rusqlite",
        ],
    );
}

#[test]
fn wc_llm_does_not_depend_on_store_or_server() {
    assert_no_deps("wc-llm", &["wc-store", "wc-server", "wc-agent"]);
}

#[test]
fn wc_tools_does_not_depend_on_agent_or_server() {
    assert_no_deps("wc-tools", &["wc-agent", "wc-server", "wc-store"]);
}

#[test]
fn wc_agent_does_not_depend_on_store_or_server() {
    assert_no_deps("wc-agent", &["wc-store", "wc-server"]);
}

#[test]
fn wc_store_does_not_depend_on_server_or_agent() {
    assert_no_deps("wc-store", &["wc-server", "wc-agent", "wc-llm", "wc-tools"]);
}

#[test]
fn channel_layer_flows_upward_only() {
    // wc-store 是 ChannelStore 的实现方 → 依赖 wc-channel；反向不允许（上面已断言）。
    let store_deps = manifest_deps(&crate_dir("wc-store").join("Cargo.toml"));
    assert!(
        store_deps.contains("wc-channel"),
        "wc-store 需要实现 ChannelStore"
    );
    let server_deps = manifest_deps(&crate_dir("wc-server").join("Cargo.toml"));
    for expected in ["wc-core", "wc-channel", "wc-store"] {
        assert!(
            server_deps.contains(expected),
            "wc-server 需要依赖 {expected}"
        );
    }
}

#[test]
fn no_tui_and_no_wasm_runtime_anywhere() {
    let banned = ["wasmtime", "wasmparser", "ratatui", "crossterm"];
    let mut offenders = Vec::new();

    let manifests = [
        repo_root().join("Cargo.toml"),
        crate_dir("wc-core").join("Cargo.toml"),
        crate_dir("wc-channel").join("Cargo.toml"),
        crate_dir("wc-store").join("Cargo.toml"),
        crate_dir("wc-llm").join("Cargo.toml"),
        crate_dir("wc-tools").join("Cargo.toml"),
        crate_dir("wc-agent").join("Cargo.toml"),
        crate_dir("wc-server").join("Cargo.toml"),
    ];
    for manifest in manifests {
        let deps = manifest_deps(&manifest);
        for name in banned {
            if deps.contains(name) {
                offenders.push(format!("{} -> {name}", manifest.display()));
            }
        }
    }

    for path in all_rust_files(&repo_root().join("crates"))
        .into_iter()
        .chain(all_rust_files(&repo_root().join("src")))
    {
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        let production = production_part(&source);
        for name in banned {
            if production.contains(name) {
                offenders.push(format!("{} 提到 {name}", path.display()));
            }
        }
    }

    assert!(offenders.is_empty(), "出现禁止的依赖/引用: {offenders:#?}");
}

#[test]
fn frontend_stays_zero_build() {
    let web = repo_root().join("web");
    assert!(web.join("index.html").is_file(), "缺少 web/index.html");
    assert!(
        !web.join("package.json").exists(),
        "web/ 不应出现 package.json"
    );
    assert!(
        !web.join("node_modules").exists(),
        "web/ 不应出现 node_modules"
    );
    assert!(!web.join("dist").exists(), "web/ 不应出现构建产物 dist/");

    let index = std::fs::read_to_string(web.join("index.html")).unwrap();
    for needle in [
        "onclick=", "onload=", "<style", "style=\"", "http://", "https://",
    ] {
        assert!(
            !index.contains(needle),
            "index.html 出现 {needle}（CSP 禁止内联脚本/样式，且不引 CDN）"
        );
    }
    assert!(
        index.contains("type=\"module\""),
        "入口必须是原生 ES module"
    );
}

#[test]
fn frontend_modules_use_explicit_relative_paths() {
    let js_dir = repo_root().join("web").join("js");
    let mut offenders = Vec::new();
    for path in walk(&js_dir) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("js") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        for line in source.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("import ") {
                let specifier = rest
                    .split_whitespace()
                    .find(|part| {
                        part.starts_with('"') || part.starts_with('\'') || part.starts_with('{')
                    })
                    .unwrap_or("");
                let _ = specifier;
                if let Some(start) = rest.find("from ") {
                    let target = rest[start + 5..]
                        .trim()
                        .trim_matches(|c| c == '"' || c == '\'' || c == ';');
                    if target.starts_with('.') && !target.ends_with(".js") {
                        offenders.push(format!(
                            "{}: import {} 缺少 .js 扩展名",
                            path.display(),
                            target
                        ));
                    }
                    if !target.starts_with('.') && !target.starts_with('/') {
                        offenders.push(format!("{}: 不允许 bare import {target}", path.display()));
                    }
                }
            }
        }
    }
    assert!(offenders.is_empty(), "前端模块约束被破坏: {offenders:#?}");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn frontend_never_injects_html_strings() {
    // 前端只用 createElement / textContent 建 DOM（dom.js 公共层）；禁止 HTML 字符串注入，
    // 既保证模型输出天然免疫 XSS，也避免 CSP 下被绕过。
    let js_dir = repo_root().join("web").join("js");
    let needles = [
        ".innerHTML",
        ".outerHTML",
        "insertAdjacentHTML(",
        "document.write(",
    ];
    let mut offenders = Vec::new();
    for path in walk(&js_dir) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("js") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        for needle in needles {
            if source.contains(needle) {
                offenders.push(format!("{}: {needle}", path.display()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "前端出现 HTML 字符串注入用法（请用 dom.js / textContent）: {offenders:#?}"
    );
}

#[test]
fn frontend_dom_layer_and_route_table_exist() {
    let js_dir = repo_root().join("web").join("js");
    assert!(
        js_dir.join("dom.js").is_file(),
        "缺少公共 DOM 层 web/js/dom.js"
    );
    assert!(
        js_dir.join("routes.js").is_file(),
        "缺少集中路由表 web/js/routes.js"
    );
}
