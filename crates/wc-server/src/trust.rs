//! 项目目录信任门（§5.1，M4 建立、M6 接入加载器）。
//!
//! 信任记录在 `trust.json`（数组）：`{dir, sha256, approved_at}`。
//! `sha256` = 项目级可执行/可注入配置的内容摘要（`mcp.json` / `cli-tools.json` /
//! `custom-tools.json` / `skills/**` / `prompt-templates/**` / `scripts/**`），内容一改旧记录自动失效。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use wc_store::Paths;

/// 项目级可执行配置文件（未信任不加载）。
pub const PROJECT_CONFIG_FILES: [&str; 3] = ["mcp.json", "cli-tools.json", "custom-tools.json"];
/// 项目级提示资源与脚本目录（会改写 system prompt 或执行脚本，未信任不加载）。
pub const PROJECT_PROMPT_DIRS: [&str; 3] = ["skills", "prompt-templates", "scripts"];

/// 项目配置内容摘要（规范化目录下 `.wind-chalk/` 的配置与提示资源）。
pub fn project_config_digest(dir: &Path) -> String {
    let mut hasher = Sha256::new();
    let base = dir.join(".wind-chalk");
    for name in PROJECT_CONFIG_FILES {
        let path = base.join(name);
        hasher.update(name.as_bytes());
        if let Ok(bytes) = std::fs::read(&path) {
            hasher.update(&bytes);
        }
    }
    for sub in PROJECT_PROMPT_DIRS {
        let root = base.join(sub);
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        collect_files(&root, &root, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        hasher.update(sub.as_bytes());
        for (relative, path) in files {
            hasher.update(relative.as_bytes());
            if let Ok(bytes) = std::fs::read(&path) {
                hasher.update(&bytes);
            }
        }
    }
    hex::encode(hasher.finalize())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            let relative = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            out.push((relative, path));
        }
    }
}

/// 规范化目录（失败时退回原文）。
pub fn canonical_dir_text(dir: &str) -> String {
    std::fs::canonicalize(dir)
        .unwrap_or_else(|_| PathBuf::from(dir))
        .to_string_lossy()
        .to_string()
}

/// 读 `trust.json`（不存在或损坏返回空）。
pub fn read_trust(paths: &Paths) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(&paths.trust_file) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<Value>>(&text).unwrap_or_default()
}

/// 写 `trust.json`（0600）。
pub fn write_trust(paths: &Paths, records: &[Value]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(records).unwrap_or_else(|_| "[]".to_string());
    wc_store::secret::write_private(&paths.trust_file, text.as_bytes())
        .map_err(|error| error.to_string())
}

/// 某个目录是否已信任（目录命中且摘要与当前配置内容一致）。
pub fn is_project_trusted(paths: &Paths, dir: &Path) -> bool {
    let dir_text = canonical_dir_text(&dir.to_string_lossy());
    let digest = project_config_digest(Path::new(&dir_text));
    read_trust(paths).iter().any(|record| {
        record["dir"].as_str() == Some(dir_text.as_str())
            && record["sha256"].as_str() == Some(digest.as_str())
    })
}

/// 目录下是否存在项目级配置（mcp.json / cli-tools.json / skills / prompt-templates 任一）。
pub fn has_project_config(dir: &Path) -> bool {
    let base = dir.join(".wind-chalk");
    PROJECT_CONFIG_FILES
        .iter()
        .any(|name| base.join(name).is_file())
        || PROJECT_PROMPT_DIRS.iter().any(|sub| {
            let path = base.join(sub);
            std::fs::read_dir(&path)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false)
        })
}

/// 记录一条信任（覆盖同目录旧记录）；写盘失败返回 Err。
pub fn approve(paths: &Paths, dir: &Path) -> Result<Vec<Value>, String> {
    let dir_text = canonical_dir_text(&dir.to_string_lossy());
    let digest = project_config_digest(Path::new(&dir_text));
    let mut records = read_trust(paths);
    records.retain(|record| record["dir"] != json!(dir_text));
    records.push(json!({
        "dir": dir_text,
        "sha256": digest,
        "approved_at": wc_core::clock::now_rfc3339(),
    }));
    write_trust(paths, &records)?;
    Ok(records)
}

/// 撤销一条信任；写盘失败返回 Err。
pub fn revoke(paths: &Paths, dir: &Path) -> Result<Vec<Value>, String> {
    let dir_text = canonical_dir_text(&dir.to_string_lossy());
    let mut records = read_trust(paths);
    records.retain(|record| record["dir"] != json!(dir_text));
    write_trust(paths, &records)?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_changes_when_project_config_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".wind-chalk");
        std::fs::create_dir_all(&config).unwrap();
        let before = project_config_digest(dir.path());
        std::fs::write(config.join("mcp.json"), r#"{"servers":[]}"#).unwrap();
        let after = project_config_digest(dir.path());
        assert_ne!(before, after, "配置内容改动必须换摘要");
        assert_eq!(after.len(), 64);

        // skills 里的文件内容也进摘要
        let skills = config.join("skills").join("demo");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(skills.join("SKILL.md"), "v1").unwrap();
        let v1 = project_config_digest(dir.path());
        std::fs::write(skills.join("SKILL.md"), "v2").unwrap();
        let v2 = project_config_digest(dir.path());
        assert_ne!(v1, v2, "技能内容改动必须换摘要");
    }

    #[test]
    fn trust_round_trip_and_invalidation_on_content_change() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(home.path()), Some(home.path()), &|_| None).unwrap();
        paths.ensure().unwrap();
        let project = home.path().join("proj");
        std::fs::create_dir_all(project.join(".wind-chalk")).unwrap();
        std::fs::write(project.join(".wind-chalk").join("cli-tools.json"), "[]").unwrap();

        assert!(!is_project_trusted(&paths, &project), "初始未信任");
        assert!(has_project_config(&project));

        approve(&paths, &project).unwrap();
        assert!(is_project_trusted(&paths, &project), "信任后生效");

        // 改文件 → 旧信任失效
        std::fs::write(project.join(".wind-chalk").join("cli-tools.json"), "[1]").unwrap();
        assert!(
            !is_project_trusted(&paths, &project),
            "内容变了旧信任自动失效"
        );

        revoke(&paths, &project).unwrap();
        assert!(read_trust(&paths).is_empty());
    }
}
