//! 提示资源（§5.4）：skills 与 prompt-templates 的发现、信任门与本地文件读写。
//!
//! 目录布局（沿用 wind-pi）：
//! - 全局：`<home>/skills/<name>/SKILL.md` 或 `<name>.md`；`<home>/prompt-templates/<name>.md`
//! - 项目：`<cwd>/.wind-chalk/skills/...`、`<cwd>/.wind-chalk/prompt-templates/<name>.md`
//!
//! 项目级资源会改写 system prompt，必须通过信任门（`trust::is_project_trusted`）才生效；
//! 同名时项目级覆盖全局。它们是**提示资源**：不进工具注册表、不参与风险门、不赋予执行权限。

use std::path::{Path, PathBuf};

use serde::Serialize;

use wc_store::Paths;

/// 一条提示资源（列表与注入共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptResource {
    pub name: String,
    /// `skill` / `template`
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(skip_serializing)]
    pub body: String,
    /// 路由用意图关键词（frontmatter `intents`，逗号或 `[a, b]`）。
    #[serde(default)]
    pub intents: Vec<String>,
    /// 适用阶段（frontmatter `stages`）。
    #[serde(default)]
    pub stages: Vec<String>,
    /// 推荐工具链（frontmatter `tool_chain`）。
    #[serde(default)]
    pub tool_chain: Vec<String>,
    /// `builtin` / `global` / `project`
    pub source: String,
    pub path: String,
    /// 是否会被加载注入（项目级未信任时为 false）。
    pub active: bool,
    /// 项目级资源是否已通过信任门（全局资源恒为 true）。
    pub trusted: bool,
    /// 资源启停开关（`resource_states`；默认启用；停用后不参与注入与路由）。
    pub enabled: bool,
}

/// 校验资源/工具名：拒绝 `.`、`..`、首尾点、连续点、Windows 保留设备名与路径分隔符。
pub(crate) fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 48
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
    if !valid {
        return Err("名字只能是 1–48 位字母、数字与 _ - .".to_string());
    }
    if trimmed == "." || trimmed == ".." || trimmed.starts_with('.') || trimmed.ends_with('.') {
        return Err("名字不能是 . / ..，也不能以点开头或结尾".to_string());
    }
    if trimmed.contains("..") {
        return Err("名字不能包含连续的 ..".to_string());
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        return Err("名字不能使用 Windows 保留设备名（CON/PRN/AUX/NUL/COM1-9/LPT1-9）".to_string());
    }
    Ok(trimmed.to_string())
}

/// 原子写文件：同目录临时文件写满并 fsync 后 rename 覆盖，失败清理临时文件。
pub(crate) fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| "目标路径没有父目录".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tmp");
    let tmp = parent.join(format!(".{file_name}.tmp-{}", wc_core::ids::new_id("w")));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入临时文件失败: {error}"));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换文件失败: {error}"));
    }
    Ok(())
}

/// 断言目标路径位于资源根目录之下（canonical 路径前缀校验，防目录穿越）。
fn ensure_within_root(root: &Path, target: &Path) -> Result<(), String> {
    let root_canonical = root
        .canonicalize()
        .map_err(|error| format!("解析资源根目录失败: {error}"))?;
    let target_canonical = target
        .canonicalize()
        .map_err(|error| format!("解析资源路径失败: {error}"))?;
    if !target_canonical.starts_with(&root_canonical) {
        return Err("资源路径超出允许的根目录".to_string());
    }
    Ok(())
}

/// 解析可选的 frontmatter（`---\nkey: value\n---` 开头），返回 `(description, body)`。
pub fn parse_frontmatter(content: &str) -> (String, String) {
    let parsed = parse_frontmatter_meta(content);
    (parsed.description, parsed.body)
}

/// frontmatter 元数据（skill 路由用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontmatterMeta {
    pub description: String,
    pub body: String,
    pub intents: Vec<String>,
    pub stages: Vec<String>,
    pub tool_chain: Vec<String>,
}

fn parse_list_value(value: &str) -> Vec<String> {
    let trimmed = value.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed
        .split(',')
        .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// 解析 frontmatter 的 description / intents / stages / tool_chain 与正文。
pub fn parse_frontmatter_meta(content: &str) -> FrontmatterMeta {
    let content = content.replace("\r\n", "\n");
    let Some(rest) = content.strip_prefix("---\n") else {
        return FrontmatterMeta {
            description: first_line_summary(&content),
            body: content,
            ..FrontmatterMeta::default()
        };
    };
    let Some((front, body)) = rest.split_once("\n---\n") else {
        return FrontmatterMeta {
            description: first_line_summary(&content),
            body: content,
            ..FrontmatterMeta::default()
        };
    };
    let mut meta = FrontmatterMeta::default();
    for line in front.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "description" => {
                meta.description = value.trim().trim_matches('"').to_string();
            }
            "intents" => meta.intents = parse_list_value(value),
            "stages" => meta.stages = parse_list_value(value),
            "tool_chain" => meta.tool_chain = parse_list_value(value),
            _ => {}
        }
    }
    if meta.description.is_empty() {
        meta.description = first_line_summary(body);
    }
    meta.body = body.trim_start_matches('\n').to_string();
    meta
}

/// 编译进二进制的内置安全测试技能文档（与 `wc-tools::catalog` 元数据对应）。
pub const BUILTIN_SKILL_DOCS: &[(&str, &str)] = &[
    (
        "scope-and-safety",
        include_str!("../builtin-skills/scope-and-safety.md"),
    ),
    (
        "port-service-enum",
        include_str!("../builtin-skills/port-service-enum.md"),
    ),
    ("web-recon", include_str!("../builtin-skills/web-recon.md")),
    (
        "vuln-probe",
        include_str!("../builtin-skills/vuln-probe.md"),
    ),
    (
        "verify-report",
        include_str!("../builtin-skills/verify-report.md"),
    ),
    (
        "evidence-data",
        include_str!("../builtin-skills/evidence-data.md"),
    ),
    (
        "shell-session",
        include_str!("../builtin-skills/shell-session.md"),
    ),
];

/// 构造内置技能资源（source=builtin，恒可信、恒激活）。
pub fn builtin_resources() -> Vec<PromptResource> {
    BUILTIN_SKILL_DOCS
        .iter()
        .map(|(name, content)| {
            let parsed = parse_frontmatter_meta(content);
            PromptResource {
                name: (*name).to_string(),
                kind: "skill".to_string(),
                description: parsed.description,
                body: parsed.body,
                intents: parsed.intents,
                stages: parsed.stages,
                tool_chain: parsed.tool_chain,
                source: "builtin".to_string(),
                path: format!("builtin:{name}"),
                active: true,
                trusted: true,
                enabled: true,
            }
        })
        .collect()
}

fn first_line_summary(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// 扫描一个目录下的提示资源（skill 目录支持 `<name>/SKILL.md` 与 `<name>.md`）。
fn scan_dir(dir: &Path, kind: &str, source: &str, trusted: bool, out: &mut Vec<PromptResource>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if kind != "skill" {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let skill_file = path.join("SKILL.md");
            if !skill_file.is_file() {
                continue;
            }
            let body = std::fs::read_to_string(&skill_file).unwrap_or_default();
            let parsed = parse_frontmatter_meta(&body);
            out.push(PromptResource {
                name: name.to_string(),
                kind: kind.to_string(),
                description: parsed.description,
                body: parsed.body,
                intents: parsed.intents,
                stages: parsed.stages,
                tool_chain: parsed.tool_chain,
                source: source.to_string(),
                path: skill_file.to_string_lossy().to_string(),
                active: trusted,
                trusted,
                enabled: true,
            });
        } else if path.is_file() && is_markdown(&path) {
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let parsed = parse_frontmatter_meta(&body);
            out.push(PromptResource {
                name: stem.to_string(),
                kind: kind.to_string(),
                description: parsed.description,
                body: parsed.body,
                intents: parsed.intents,
                stages: parsed.stages,
                tool_chain: parsed.tool_chain,
                source: source.to_string(),
                path: path.to_string_lossy().to_string(),
                active: trusted,
                trusted,
                enabled: true,
            });
        }
    }
}

/// 按 `resource_states` 应用启停：停用的资源 `enabled=false` 且 `active=false`。
pub fn apply_enabled_states(resources: &mut [PromptResource], states: &[wc_store::ResourceState]) {
    for resource in resources {
        let state = states.iter().find(|state| {
            state.kind == resource.kind
                && state.name == resource.name
                && state.scope == resource.source
        });
        let enabled = state.map(|state| state.enabled).unwrap_or(true);
        resource.enabled = enabled;
        if !enabled {
            resource.active = false;
        }
    }
}

/// 列出全部提示资源（同名时项目级覆盖全局；未信任的项目级 `active = false`）。
pub fn list_all(
    paths: &Paths,
    cwd: Option<&Path>,
    skills_enabled: bool,
    templates_enabled: bool,
) -> Vec<PromptResource> {
    let mut resources: Vec<PromptResource> = Vec::new();
    if skills_enabled {
        // 内置安全测试技能先入列；全局/项目同名可覆盖（项目未信任时保留为 inactive）。
        resources.extend(builtin_resources());
        scan_dir(
            &paths.home.join("skills"),
            "skill",
            "global",
            true,
            &mut resources,
        );
    }
    if templates_enabled {
        scan_dir(
            &paths.home.join("prompt-templates"),
            "template",
            "global",
            true,
            &mut resources,
        );
    }
    if let Some(cwd) = cwd {
        let trusted = crate::trust::is_project_trusted(paths, cwd);
        let base = cwd.join(".wind-chalk");
        if skills_enabled {
            scan_dir(
                &base.join("skills"),
                "skill",
                "project",
                trusted,
                &mut resources,
            );
        }
        if templates_enabled {
            scan_dir(
                &base.join("prompt-templates"),
                "template",
                "project",
                trusted,
                &mut resources,
            );
        }
    }
    // 同名覆盖：已信任的项目级覆盖全局；**未信任的项目级也保留在列表里**
    // （UI 能直接看到「项目版被忽略、仍需信任」，而不是默默只显全局那条）。
    let mut merged: Vec<PromptResource> = Vec::new();
    for resource in resources {
        if resource.trusted
            && let Some(existing) = merged
                .iter_mut()
                .find(|item| item.kind == resource.kind && item.name == resource.name)
        {
            *existing = resource;
            continue;
        }
        merged.push(resource);
    }
    merged
}

/// 当前会话应注入的资源（`active` 且开启）。
pub fn load_active(
    paths: &Paths,
    cwd: Option<&Path>,
    skills_enabled: bool,
    templates_enabled: bool,
) -> Vec<PromptResource> {
    list_all(paths, cwd, skills_enabled, templates_enabled)
        .into_iter()
        .filter(|resource| resource.active)
        .collect()
}

/// 项目配置未信任但存在（给通知用）：返回项目级资源是否有未生效的。
pub fn untrusted_project_resource_count(paths: &Paths, cwd: &Path) -> usize {
    list_all(paths, Some(cwd), true, true)
        .into_iter()
        .filter(|resource| resource.source == "project" && !resource.trusted)
        .count()
}

fn scope_root(
    paths: &Paths,
    cwd: Option<&Path>,
    scope: &str,
    kind: &str,
) -> Result<PathBuf, String> {
    match scope {
        "global" => Ok(paths.home.join(if kind == "skill" {
            "skills"
        } else {
            "prompt-templates"
        })),
        "project" => {
            let cwd = cwd.ok_or_else(|| "项目级资源需要指定 cwd".to_string())?;
            Ok(cwd.join(".wind-chalk").join(if kind == "skill" {
                "skills"
            } else {
                "prompt-templates"
            }))
        }
        other => Err(format!("scope 只能是 global / project，得到 {other}")),
    }
}

/// 写入一条提示资源（skill 写 `<name>/SKILL.md`，template 写 `<name>.md`）。
pub fn save_resource(
    paths: &Paths,
    cwd: Option<&Path>,
    kind: &str,
    scope: &str,
    name: &str,
    content: &str,
) -> Result<PathBuf, String> {
    let name = validate_name(name)?;
    if content.trim().is_empty() {
        return Err("内容不能为空".to_string());
    }
    let root = scope_root(paths, cwd, scope, kind)?;
    let path = if kind == "skill" {
        let dir = root.join(&name);
        std::fs::create_dir_all(&dir).map_err(|error| format!("创建目录失败: {error}"))?;
        ensure_within_root(&root, &dir)?;
        dir.join("SKILL.md")
    } else {
        std::fs::create_dir_all(&root).map_err(|error| format!("创建目录失败: {error}"))?;
        ensure_within_root(&root, &root)?;
        root.join(format!("{name}.md"))
    };
    write_atomic(&path, content)?;
    Ok(path)
}

/// 删除一条提示资源。
pub fn delete_resource(
    paths: &Paths,
    cwd: Option<&Path>,
    kind: &str,
    scope: &str,
    name: &str,
) -> Result<bool, String> {
    let name = validate_name(name)?;
    let root = scope_root(paths, cwd, scope, kind)?;
    if !root.is_dir() {
        return Ok(false);
    }
    if kind == "skill" {
        let dir = root.join(&name);
        if !dir.is_dir() {
            return Ok(false);
        }
        ensure_within_root(&root, &dir)?;
        // 只删 SKILL.md 与（空）目录，不递归删用户其它文件
        let skill_file = dir.join("SKILL.md");
        let removed = match std::fs::remove_file(&skill_file) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("删除失败: {error}")),
        };
        let _ = std::fs::remove_dir(&dir);
        Ok(removed)
    } else {
        let path = root.join(format!("{name}.md"));
        if !path.is_file() {
            return Ok(false);
        }
        ensure_within_root(&root, &path)?;
        std::fs::remove_file(&path)
            .map(|_| true)
            .map_err(|error| format!("删除失败: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_and_project() -> (Paths, tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), Some(dir.path()), &|_| None).unwrap();
        paths.ensure().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        (paths, dir, project)
    }

    #[test]
    fn builtin_skills_cover_catalog_metadata() {
        let chains: std::collections::BTreeSet<String> = builtin_resources()
            .into_iter()
            .flat_map(|resource| resource.tool_chain)
            .collect();
        for meta in wc_tools::catalog::all() {
            // bash / powershell 是兼容路径，不属于推荐工具链。
            if matches!(meta.name, "bash" | "powershell") {
                continue;
            }
            assert!(
                chains.contains(meta.name),
                "内置 skill 文档未覆盖工具 {}",
                meta.name
            );
        }
    }

    #[test]
    fn builtin_skills_carry_metadata_and_are_active() {
        let builtin = builtin_resources();
        assert!(builtin.iter().any(|item| item.name == "port-service-enum"));
        let port = builtin
            .iter()
            .find(|item| item.name == "port-service-enum")
            .unwrap();
        assert_eq!(port.source, "builtin");
        assert!(port.trusted && port.active);
        assert!(port.intents.iter().any(|intent| intent == "端口扫描"));
        assert!(port.tool_chain.iter().any(|tool| tool == "port_scan"));
        assert!(port.body.contains("port_scan"));

        let (paths, _dir, project) = paths_and_project();
        let active = load_active(&paths, Some(&project), true, true);
        assert!(active.iter().any(|item| item.source == "builtin"));
        assert!(
            load_active(&paths, Some(&project), false, false).is_empty(),
            "skills 开关关闭时内置技能也不应注入"
        );
    }

    #[test]
    fn frontmatter_description_and_body() {
        let (description, body) = parse_frontmatter(
            "---\nname: demo\ndescription: 做代码审查\n---\n# 审查\n逐条检查。\n",
        );
        assert_eq!(description, "做代码审查");
        assert!(body.starts_with("# 审查"));
        let (description, body) = parse_frontmatter("# 标题\n第一行说明\n更多");
        assert_eq!(description, "第一行说明");
        assert!(body.contains("更多"));
    }

    #[test]
    fn global_resources_load_and_project_ones_need_trust() {
        let (paths, _dir, project) = paths_and_project();
        // 全局 skill + template
        save_resource(
            &paths,
            None,
            "skill",
            "global",
            "review",
            "---\ndescription: 全局审查技能\n---\n全局正文",
        )
        .unwrap();
        save_resource(
            &paths,
            None,
            "template",
            "global",
            "summarize",
            "总结 {args}",
        )
        .unwrap();
        // 项目 skill（未信任）
        save_resource(
            &paths,
            Some(&project),
            "skill",
            "project",
            "secret-skill",
            "---\ndescription: 项目技能\n---\n项目正文",
        )
        .unwrap();
        // 项目覆盖同名全局技能
        save_resource(
            &paths,
            Some(&project),
            "skill",
            "project",
            "review",
            "---\ndescription: 项目版审查\n---\n项目版正文",
        )
        .unwrap();

        let listed = list_all(&paths, Some(&project), true, true);
        let secret = listed
            .iter()
            .find(|item| item.name == "secret-skill")
            .unwrap();
        assert_eq!(secret.source, "project");
        assert!(!secret.trusted);
        assert!(!secret.active, "未信任的项目技能不得生效");
        // 同名的项目版 review 也列出来（active=false）；两个项目资源都算未生效
        assert_eq!(untrusted_project_resource_count(&paths, &project), 2);
        let shadowed = listed
            .iter()
            .find(|item| item.name == "review" && item.source == "project")
            .expect("未信任的项目同名资源也要列出，UI 才能提示去信任");
        assert!(!shadowed.active);

        let active = load_active(&paths, Some(&project), true, true);
        assert!(
            active
                .iter()
                .any(|item| item.name == "review" && item.source == "global")
        );
        assert!(active.iter().any(|item| item.name == "summarize"));
        assert!(!active.iter().any(|item| item.name == "secret-skill"));

        // 信任后：项目级生效并覆盖同名全局
        crate::trust::approve(&paths, &project).unwrap();
        let active = load_active(&paths, Some(&project), true, true);
        let review = active.iter().find(|item| item.name == "review").unwrap();
        assert_eq!(review.source, "project");
        assert_eq!(review.description, "项目版审查");
        assert!(active.iter().any(|item| item.name == "secret-skill"));
        assert_eq!(untrusted_project_resource_count(&paths, &project), 0);

        // 关闭开关 → 不加载
        assert!(load_active(&paths, Some(&project), false, false).is_empty());

        // 改项目技能内容 → 信任自动失效
        save_resource(
            &paths,
            Some(&project),
            "skill",
            "project",
            "secret-skill",
            "---\ndescription: 被篡改\n---\n新正文",
        )
        .unwrap();
        let active = load_active(&paths, Some(&project), true, true);
        assert!(
            !active.iter().any(|item| item.name == "secret-skill"),
            "篡改后需重新信任"
        );
    }

    #[test]
    fn names_are_validated_and_delete_works() {
        let (paths, _dir, project) = paths_and_project();
        assert!(save_resource(&paths, None, "template", "global", "../evil", "x").is_err());
        assert!(save_resource(&paths, None, "template", "global", "ok", "  ").is_err());
        assert!(save_resource(&paths, None, "template", "project", "ok", "x").is_err());
        let path = save_resource(&paths, None, "template", "global", "ok", "正文").unwrap();
        assert!(path.is_file());
        assert_eq!(
            save_resource(&paths, None, "template", "global", "ok", "正文2").unwrap(),
            path
        );
        assert!(delete_resource(&paths, None, "template", "global", "ok").unwrap());
        assert!(!delete_resource(&paths, None, "template", "global", "ok").unwrap());

        save_resource(&paths, Some(&project), "skill", "project", "demo", "正文").unwrap();
        assert!(delete_resource(&paths, Some(&project), "skill", "project", "demo").unwrap());
    }
}
