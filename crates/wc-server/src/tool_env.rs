//! 服务端 `ToolEnv` 实现：把内置安全测试工具接到 SQLite / 证据库 / 授权范围。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::exploration::{
    FindingLinkInput, build_exploration, clip, link_finding, record_fact_with_links,
    unknown_asset_ids,
};
use crate::state::AppState;

use wc_core::settings;
use wc_store::{
    VerificationActor,
    FindingVerificationPatch, NewAsset, NewAssetFact, NewBoardFinding, NewEvidence,
    NewFindingVerification, NewTrafficRecord,
};

/// 资产值是否落在当前授权范围内（host / 通配域名 / IPv4 CIDR）；范围为空表示不限制。
fn asset_value_in_scope(scope: &wc_tools::TargetScope, kind: &str, value: &str) -> bool {
    // 掩码/网段资产（ip 类型 CIDR）：与目标范围求交集（范围含网段内任一地址即视为范围内）。
    if kind == "ip"
        && value.contains('/')
        && let Some((base, prefix)) = wc_core::net::parse_cidr(value)
    {
        return scope.allows_network(u32::from(base), wc_core::net::mask_for(prefix));
    }
    let host = match kind {
        "endpoint" => value
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(value)
            .split('/')
            .next()
            .unwrap_or(value),
        "service" => value
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
            .map(|(host, _)| host)
            .unwrap_or(value),
        _ => value,
    };
    let host = host.split(':').next().unwrap_or(host);
    scope.allows_host(host)
}

fn osint_value(settings: &HashMap<String, Value>, key: &str) -> String {
    let sources = settings
        .get("tools.osint_sources")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .or_else(|| {
            wc_core::settings::default_value("tools.osint_sources")
                .and_then(|value| serde_json::from_str::<Value>(value.as_str().unwrap_or("")).ok())
        });
    sources
        .as_ref()
        .and_then(|value| value.get(key).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| {
            if key == "dns_resolver" {
                "1.1.1.1:53".to_string()
            } else {
                String::new()
            }
        })
}

pub struct ServerToolEnv {
    state: Arc<AppState>,
    session_id: String,
    settings: HashMap<String, Value>,
    /// 当前会话生效的范围快照；`scope_add` 成功后同步刷新，保证同一运行内网络工具与 Gate 口径一致。
    scope_text: Arc<std::sync::Mutex<String>>,
    /// 与 Gate 共享的可变目标范围句柄（`scope_add` 写这里，Gate 立即放行新目标）。
    scope_handle: wc_tools::SharedTargetScope,
    rate_limiter: Arc<wc_tools::RateLimiter>,
}

impl ServerToolEnv {
    pub fn new(
        state: Arc<AppState>,
        session_id: String,
        settings: HashMap<String, Value>,
        target_scope_text: String,
        scope_handle: wc_tools::SharedTargetScope,
        rate_limiter: Arc<wc_tools::RateLimiter>,
    ) -> Self {
        Self {
            state,
            session_id,
            settings,
            scope_text: Arc::new(std::sync::Mutex::new(target_scope_text)),
            scope_handle,
            rate_limiter,
        }
    }

    fn current_scope_text(&self) -> String {
        self.scope_text.lock().unwrap().clone()
    }

    async fn scope_list(&self) -> Result<Value, String> {
        let entries: Vec<String> =
            serde_json::from_str(&self.current_scope_text()).unwrap_or_default();
        let mode = self
            .settings
            .get("tools.target_scope_mode")
            .and_then(Value::as_str)
            .unwrap_or("approval");
        let session_scope = self
            .state
            .store
            .get_session_target_scope(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "entries": entries,
            "mode": mode,
            "session_override": session_scope.is_some(),
        }))
    }

    async fn scope_add(&self, args: Value) -> Result<Value, String> {
        let entries: Vec<String> = args
            .get("entries")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut current: Vec<String> =
            serde_json::from_str(&self.current_scope_text()).unwrap_or_default();
        let mut added = Vec::new();
        for entry in entries {
            if !current.contains(&entry) {
                current.push(entry.clone());
                added.push(entry);
            }
        }
        let text = serde_json::to_string(&current).map_err(|error| error.to_string())?;
        self.state
            .store
            .set_session_target_scope(&self.session_id, Some(&text))
            .await
            .map_err(|error| error.to_string())?;
        if let Ok(mut guard) = self.state.gates.lock() {
            guard.remove(&self.session_id);
        }
        *self.scope_text.lock().unwrap() = text.clone();
        // 同步写入共享目标范围：同一运行内 Gate 与全部 ToolEnv 立即看到同一 scope。
        match wc_tools::TargetScope::parse_entries(&current) {
            Ok(scope) => {
                let mut guard = self
                    .scope_handle
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *guard = scope;
            }
            Err(error) => {
                tracing::warn!(%error, "scope_add 更新共享目标范围失败（Gate 保持原范围）");
            }
        }
        tracing::info!(
            session = %self.session_id,
            reason = %reason,
            added = ?added,
            "scope_add 扩大会话授权范围"
        );
        Ok(json!({"entries": current, "added": added, "reason": reason}))
    }

    async fn evidence_get(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 id".to_string())?;
        let row = self
            .state
            .store
            .get_evidence(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("证据不存在: {id}"))?;
        let path = crate::workspaces::evidence_physical_path(&row, &self.state.paths.data_dir);
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| format!("读取证据文件失败: {error}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let chars: Vec<char> = text.chars().collect();
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(chars.len() as u64) as usize;
        let default_limit = settings::int_or(
            self.settings.get("tools.evidence_max_chars"),
            "tools.evidence_max_chars",
        )
        .max(500) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(default_limit as u64)
            .min(200_000) as usize;
        let end = offset.saturating_add(limit).min(chars.len());
        let content: String = chars[offset..end].iter().collect();
        Ok(json!({
            "id": row.id,
            "kind": row.kind,
            "tool_call_id": row.tool_call_id,
            "bytes": row.bytes,
            "sha256": row.sha256,
            "created_at": row.created_at,
            "offset": offset,
            "total_chars": chars.len(),
            "truncated": end < chars.len(),
            "content": content,
        }))
    }

    async fn evidence_search(&self, args: Value) -> Result<Value, String> {
        let rows = self
            .state
            .store
            .evidence_for_session(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let q = args
            .get("q")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .min(100) as usize;
        let mut items = Vec::new();
        for row in rows {
            if !tool.is_empty() && row.tool_call_id.as_deref() != Some(tool) {
                continue;
            }
            if !q.is_empty()
                && !row.kind.to_ascii_lowercase().contains(&q)
                && !row.id.to_ascii_lowercase().contains(&q)
                && !row
                    .meta_json
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(&q)
            {
                continue;
            }
            items.push(json!({
                "id": row.id,
                "kind": row.kind,
                "tool_call_id": row.tool_call_id,
                "bytes": row.bytes,
                "sha256": row.sha256,
                "created_at": row.created_at,
            }));
            if items.len() >= limit {
                break;
            }
        }
        Ok(json!({"count": items.len(), "evidence": items}))
    }

    async fn asset_upsert(&self, args: Value) -> Result<Value, String> {
        let items = args
            .get("assets")
            .and_then(Value::as_array)
            .ok_or_else(|| "缺少 assets".to_string())?;
        let mut results = Vec::new();
        let mut errors = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let input = NewAsset {
                // 会话内登记的资产自动授权给本会话（组绑定仍决定其它会话可见性）。
                created_session_id: Some(self.session_id.clone()),
                kind: item
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                value: item
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                label: item
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                attributes_json: item
                    .get("attributes")
                    .map(|value| value.to_string())
                    .filter(|text| text != "null"),
                source_tool: item
                    .get("source_tool")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                evidence_id: item
                    .get("evidence_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            match self.state.store.upsert_asset(input).await {
                Ok(row) => {
                    if let Some(facts) = item.get("facts").and_then(Value::as_array) {
                        for fact in facts {
                            let fact_input = NewAssetFact {
                                session_id: self.session_id.clone(),
                                asset_id: row.id.clone(),
                                fact_type: fact
                                    .get("fact_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("note")
                                    .to_string(),
                                value: fact
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                evidence_id: fact
                                    .get("evidence_id")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                source_tool: item
                                    .get("source_tool")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            };
                            if let Err(error) = self.state.store.add_asset_fact(fact_input).await {
                                errors.push(json!({"index": index, "error": error.to_string()}));
                            }
                        }
                    }
                    let requested = item
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    let matched_cidr = row.kind == "ip"
                        && !requested.is_empty()
                        && row.value != requested.to_ascii_lowercase()
                        && wc_core::net::cidr_contains(&row.value, requested);
                    let mut result =
                        json!({"index": index, "id": row.id, "kind": row.kind, "value": row.value});
                    if matched_cidr {
                        result["requested_value"] = json!(requested);
                        result["matched_cidr"] = json!(true);
                        result["note"] = json!(
                            "目标 IP 已属于已有网段资产（掩码模式），已复用该资产，无需新增资产目标"
                        );
                    }
                    results.push(result);
                }
                Err(error) => errors.push(json!({"index": index, "error": error.to_string()})),
            }
        }
        Ok(json!({"results": results, "errors": errors}))
    }

    async fn asset_query(&self, args: Value) -> Result<Value, String> {
        let q = args.get("q").and_then(Value::as_str).unwrap_or("").trim();
        let mut kind = args.get("kind").and_then(Value::as_str).map(str::to_string);
        let mut needle = None;
        if let Some((prefix, value)) = q.split_once(':')
            && matches!(
                prefix,
                "domain" | "subdomain" | "ip" | "service" | "endpoint" | "app" | "type"
            )
        {
            if prefix == "type" {
                kind = Some(value.trim().to_string());
            } else {
                kind = Some(prefix.to_string());
                needle = Some(value.trim().to_ascii_lowercase());
            }
        } else if !q.is_empty() {
            needle = Some(q.to_ascii_lowercase());
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .min(200) as i64;
        let rows = self
            .state
            .store
            .list_session_assets(&self.session_id, kind.as_deref(), limit)
            .await
            .map_err(|error| error.to_string())?;
        let include_facts = args
            .get("include_facts")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut items = Vec::new();
        for row in rows {
            if let Some(needle) = &needle
                && !row.value.contains(needle)
                && !row.label.to_ascii_lowercase().contains(needle)
                && !(row.kind == "ip" && wc_core::net::ip_matches_query(&row.value, needle))
            {
                continue;
            }
            let mut item = json!({
                "id": row.id,
                "kind": row.kind,
                "value": row.value,
                "label": row.label,
                "attributes": row.attributes_json,
                "evidence_id": row.evidence_id,
                "first_seen_at": row.first_seen_at,
                "last_seen_at": row.last_seen_at,
            });
            if include_facts {
                let facts = self
                    .state
                    .store
                    .list_asset_facts(&row.id)
                    .await
                    .map_err(|error| error.to_string())?;
                item["facts"] = json!(facts);
            }
            items.push(item);
        }
        Ok(json!({"count": items.len(), "assets": items}))
    }

    /// 规划上下文：授权范围 + 资产（含事实）+ 未覆盖资产 + 既有发现 + 探索事实 + 子代理摘要 + 覆盖度。
    /// 资产按当前会话生效范围过滤：范围外资产不会交给 planner 锚定。
    async fn plan_context(&self) -> Result<Value, String> {
        let entries: Vec<String> =
            serde_json::from_str(&self.current_scope_text()).unwrap_or_default();
        let scope = wc_tools::TargetScope::parse_entries(&entries)
            .map_err(|error| format!("目标范围解析失败: {error}"))?;
        let scope_mode = self
            .settings
            .get("tools.target_scope_mode")
            .and_then(Value::as_str)
            .unwrap_or("approval")
            .to_string();
        let view = build_exploration(&self.state.store, &self.session_id).await?;
        let coverage_items: HashMap<String, Value> = view["coverage"]["assets"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let id = item["id"].as_str()?.to_string();
                        Some((id, item.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let assets = self
            .state
            .store
            .list_session_assets(&self.session_id, None, 500)
            .await
            .map_err(|error| error.to_string())?;
        let findings = self
            .state
            .store
            .list_board_findings(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let mut items = Vec::new();
        let mut uncovered = Vec::new();
        let mut covered_count = 0usize;
        for asset in &assets {
            if !scope.is_empty() && !asset_value_in_scope(&scope, &asset.kind, &asset.value) {
                continue;
            }
            let facts = self
                .state
                .store
                .list_asset_facts(&asset.id)
                .await
                .map_err(|error| error.to_string())?;
            let coverage_item = coverage_items.get(&asset.id);
            let covered = coverage_item
                .and_then(|item| item["covered"].as_bool())
                .unwrap_or(false);
            if covered {
                covered_count += 1;
            } else {
                uncovered.push(json!({"id": asset.id, "kind": asset.kind, "value": asset.value}));
            }
            items.push(json!({
                "id": asset.id,
                "kind": asset.kind,
                "value": asset.value,
                "label": asset.label,
                "facts": facts.iter().take(8).map(|fact| json!({
                    "fact_type": fact.fact_type,
                    "value": fact.value,
                })).collect::<Vec<_>>(),
                "tested_by": coverage_item
                    .map(|item| item["tested_by"].clone())
                    .unwrap_or_else(|| json!([])),
            }));
        }
        let total = items.len();
        let findings_json: Vec<Value> = findings
            .iter()
            .take(30)
            .map(|item| {
                json!({
                    "id": item.id,
                    "kind": item.kind,
                    "content": item.content.chars().take(300).collect::<String>(),
                })
            })
            .collect();
        let facts_json: Vec<Value> = view["facts"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .take(40)
                    .map(|fact| {
                        json!({
                            "id": fact["id"],
                            "node_key": fact["node_key"],
                            "kind": fact["kind"],
                            "fact_type": fact["fact_type"],
                            "content": clip(fact["content"].as_str().unwrap_or(""), 300),
                            "asset_ids": fact["asset_ids"],
                            "evidence_ids": fact["evidence_ids"],
                            "source": fact["source"],
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let subagents_json: Vec<Value> = view["subagents"]
            .as_array()
            .map(|items| items.iter().take(10).cloned().collect())
            .unwrap_or_default();
        Ok(json!({
            "scope_entries": entries,
            "scope_mode": scope_mode,
            "assets": items,
            "uncovered_assets": uncovered,
            "findings": findings_json,
            "facts": facts_json,
            "subagents": subagents_json,
            "coverage": {
                "assets_total": total,
                "covered": covered_count,
                "uncovered": uncovered.len(),
            },
        }))
    }

    /// 记录一条探索事实（`fact` 已确认 / `negative` 已否定），并写血缘边与资产锚点。
    async fn fact_record(&self, args: Value) -> Result<Value, String> {
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "缺少 content".to_string())?;
        if content.chars().count() > 4000 {
            return Err("content 过长（上限 4000 字符）".into());
        }
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("fact");
        if !matches!(kind, "fact" | "negative" | "finding") {
            return Err(format!(
                "kind 只能是 fact / negative / finding，收到: {kind}"
            ));
        }
        let fact_type = args
            .get("fact_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(match kind {
                "negative" => "negative",
                "finding" => "finding",
                _ => "result",
            });
        let node_key = args
            .get("node_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let asset_ids = Self::str_array(args.get("asset_ids"));
        let invalid = unknown_asset_ids(&self.state.store, &self.session_id, &asset_ids).await?;
        if !invalid.is_empty() {
            return Err(format!(
                "asset_ids 含不存在或不属于本会话的资产: {}",
                invalid.join(", ")
            ));
        }
        let evidence_ids: Vec<String> = Self::str_array(args.get("evidence_ids"))
            .into_iter()
            .take(50)
            .collect();
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("executor");
        let fact = record_fact_with_links(
            &self.state.store,
            crate::exploration::FactInput {
                session_id: &self.session_id,
                run_id: args.get("run_id").and_then(Value::as_str),
                node_key,
                kind,
                fact_type,
                content,
                asset_ids: &asset_ids,
                evidence_ids: &evidence_ids,
                source,
            },
        )
        .await?;
        Ok(json!({
            "id": fact.id,
            "kind": fact.kind,
            "fact_type": fact.fact_type,
            "node_key": fact.node_key,
            "asset_ids": fact.asset_ids,
            "evidence_ids": fact.evidence_ids,
        }))
    }

    /// 态势蒸馏：探索事实 + 发现 + 资产覆盖摘要 + 未覆盖资产 + 子代理摘要。
    async fn graph_overview(&self) -> Result<Value, String> {
        let view = build_exploration(&self.state.store, &self.session_id).await?;
        let facts = view["facts"].as_array().cloned().unwrap_or_default();
        let confirmed = facts.iter().filter(|fact| fact["kind"] == "fact").count();
        let negative = facts
            .iter()
            .filter(|fact| fact["kind"] == "negative")
            .count();
        let finding_facts = facts
            .iter()
            .filter(|fact| fact["kind"] == "finding")
            .count();
        let recent_facts: Vec<Value> = facts
            .iter()
            .take(20)
            .map(|fact| {
                json!({
                    "id": fact["id"],
                    "node_key": fact["node_key"],
                    "kind": fact["kind"],
                    "content": clip(fact["content"].as_str().unwrap_or(""), 240),
                    "asset_ids": fact["asset_ids"],
                    "evidence_ids": fact["evidence_ids"],
                })
            })
            .collect();
        let findings = view["findings"].as_array().cloned().unwrap_or_default();
        let recent_findings: Vec<Value> = findings
            .iter()
            .take(10)
            .map(|finding| {
                json!({
                    "id": finding["id"],
                    "kind": finding["kind"],
                    "content": clip(finding["content"].as_str().unwrap_or(""), 200),
                    "task_id": finding["task_id"],
                })
            })
            .collect();
        let assets = view["coverage"]["assets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let assets_summary: Vec<Value> = assets
            .iter()
            .take(40)
            .map(|asset| {
                json!({
                    "id": asset["id"],
                    "kind": asset["kind"],
                    "value": asset["value"],
                    "covered": asset["covered"],
                    "tested_by": asset["tested_by"],
                    "facts_count": asset["facts_count"],
                    "negative_count": asset["negative_count"],
                    "findings_count": asset["findings_count"],
                })
            })
            .collect();
        let uncovered = view["coverage"]["uncovered_assets"]
            .as_array()
            .map(|items| items.iter().take(20).cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let subagents = view["subagents"].as_array().cloned().unwrap_or_default();
        Ok(json!({
            "facts": {
                "total": facts.len(),
                "confirmed": confirmed,
                "negative": negative,
                "findings": finding_facts,
                "recent": recent_facts,
            },
            "findings": {
                "total": findings.len(),
                "recent": recent_findings,
            },
            "assets": assets_summary,
            "uncovered_assets": uncovered,
            "coverage": {
                "assets_total": view["coverage"]["assets_total"],
                "covered": view["coverage"]["covered"],
                "uncovered": view["coverage"]["uncovered"],
                "coverage_percent": view["coverage"]["coverage_percent"],
            },
            "subagents": subagents.iter().take(10).cloned().collect::<Vec<_>>(),
        }))
    }

    /// 节点 / 事实详情：节点定义与验收、相关事实、血缘边、资产锚点。
    async fn node_detail(&self, args: Value) -> Result<Value, String> {
        let node_key = args
            .get("node_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let fact_id = args
            .get("fact_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if node_key.is_none() && fact_id.is_none() {
            return Err("node_key 与 fact_id 至少提供一个".into());
        }
        let has_fact = fact_id.is_some();
        let view = build_exploration(&self.state.store, &self.session_id).await?;
        let facts = view["facts"].as_array().cloned().unwrap_or_default();
        let edges = view["edges"].as_array().cloned().unwrap_or_default();
        let anchors = view["anchors"].as_array().cloned().unwrap_or_default();
        let mut result = serde_json::Map::new();
        if let Some(fact_id) = fact_id {
            let fact = facts
                .iter()
                .find(|fact| fact["id"] == fact_id)
                .ok_or_else(|| format!("事实不存在: {fact_id}"))?;
            let related_edges: Vec<Value> = edges
                .iter()
                .filter(|edge| {
                    (edge["src_type"] == "fact" && edge["src_id"] == fact_id)
                        || (edge["dst_type"] == "fact" && edge["dst_id"] == fact_id)
                })
                .cloned()
                .collect();
            let related_anchors: Vec<Value> = anchors
                .iter()
                .filter(|anchor| anchor["node_type"] == "fact" && anchor["node_id"] == fact_id)
                .cloned()
                .collect();
            result.insert("fact".into(), fact.clone());
            result.insert("edges".into(), json!(related_edges));
            result.insert("anchors".into(), json!(related_anchors));
        }
        if let Some(node_key) = node_key {
            let plan = self
                .state
                .store
                .latest_plan_for_session(&self.session_id)
                .await
                .map_err(|error| error.to_string())?;
            let node = plan
                .as_ref()
                .and_then(|row| row.nodes.iter().find(|node| node.node_key == node_key))
                .map(|node| {
                    json!({
                        "node_key": node.node_key,
                        "title": node.title,
                        "status": node.status,
                        "attempts": node.attempts,
                        "depends_on": node.depends_on,
                        "tool_hint": node.tool_hint,
                        "intent_json": node.intent_json,
                        "asset_ids": node.asset_ids,
                    })
                });
            if node.is_none() && plan.is_none() && !has_fact {
                return Err("当前会话还没有计划".into());
            }
            let node_facts: Vec<Value> = facts
                .iter()
                .filter(|fact| fact["node_key"] == node_key)
                .cloned()
                .collect();
            let node_edges: Vec<Value> = edges
                .iter()
                .filter(|edge| {
                    (edge["src_type"] == "node" && edge["src_id"] == node_key)
                        || (edge["dst_type"] == "node" && edge["dst_id"] == node_key)
                })
                .cloned()
                .collect();
            let node_anchors: Vec<Value> = anchors
                .iter()
                .filter(|anchor| anchor["node_type"] == "node" && anchor["node_id"] == node_key)
                .cloned()
                .collect();
            result.insert("node_key".into(), json!(node_key));
            result.insert("node".into(), node.unwrap_or(Value::Null));
            result.insert("facts".into(), json!(node_facts));
            result.insert("edges".into(), json!(node_edges));
            result.insert("anchors".into(), json!(node_anchors));
        }
        Ok(Value::Object(result))
    }

    /// 未覆盖资产（没有任何锚点 / 事实 / 流量 / 证据）。
    async fn untested_assets(&self) -> Result<Value, String> {
        let view = build_exploration(&self.state.store, &self.session_id).await?;
        let uncovered = view["coverage"]["uncovered_assets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(json!({
            "count": uncovered.len(),
            "assets": uncovered,
            "coverage": view["coverage"]["coverage_percent"],
        }))
    }

    async fn task_overview(&self) -> Result<Value, String> {
        let tasks = self
            .state
            .store
            .list_board_tasks(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let findings = self
            .state
            .store
            .list_board_findings(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let assets = self
            .state
            .store
            .list_session_assets(&self.session_id, None, 500)
            .await
            .map_err(|error| error.to_string())?;
        let evidence = self
            .state
            .store
            .evidence_for_session(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let mut by_status: HashMap<String, usize> = HashMap::new();
        for task in &tasks {
            *by_status.entry(task.status.clone()).or_insert(0) += 1;
        }
        let mut by_kind: HashMap<String, usize> = HashMap::new();
        for asset in &assets {
            *by_kind.entry(asset.kind.clone()).or_insert(0) += 1;
        }
        let facts = self
            .state
            .store
            .list_exploration_facts(&self.session_id, 500)
            .await
            .map_err(|error| error.to_string())?;
        let confirmed = facts.iter().filter(|fact| fact.kind == "fact").count();
        let negative = facts.iter().filter(|fact| fact.kind == "negative").count();
        let finding_facts = facts.iter().filter(|fact| fact.kind == "finding").count();
        Ok(json!({
            "session_id": self.session_id,
            "tasks": {
                "total": tasks.len(),
                "by_status": by_status,
                "pending_or_active": tasks.iter().filter(|task| matches!(task.status.as_str(), "pending" | "dispatched" | "in_progress")).take(20).map(|task| json!({"id": task.id, "title": task.title, "status": task.status})).collect::<Vec<_>>(),
            },
            "findings": {
                "total": findings.len(),
                "recent": findings.iter().take(10).map(|item| json!({"id": item.id, "kind": item.kind, "content": item.content.chars().take(200).collect::<String>()})).collect::<Vec<_>>(),
            },
            "facts": {
                "total": facts.len(),
                "confirmed": confirmed,
                "negative": negative,
                "findings": finding_facts,
            },
            "assets": {"total": assets.len(), "by_kind": by_kind},
            "evidence_count": evidence.len(),
        }))
    }

    fn str_array(value: Option<&Value>) -> Vec<String> {
        value
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn finding_record(&self, args: Value) -> Result<Value, String> {
        let severity = args
            .get("severity")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(|text| format!("[{text}] "))
            .unwrap_or_default();
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 content".to_string())?;
        let asset_ids = Self::str_array(args.get("asset_ids"));
        let invalid = unknown_asset_ids(&self.state.store, &self.session_id, &asset_ids).await?;
        if !invalid.is_empty() {
            return Err(format!(
                "asset_ids 含不存在或不属于本会话的资产: {}",
                invalid.join(", ")
            ));
        }
        let finding = self
            .state
            .store
            .add_board_finding(NewBoardFinding {
                session_id: self.session_id.clone(),
                run_id: None,
                task_id: None,
                kind: Some(
                    args.get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("finding")
                        .to_string(),
                ),
                content: format!("{severity}{content}"),
                source: args
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .await
            .map_err(|error| error.to_string())?;
        let evidence_ids = self
            .validate_evidence_ids(&Self::str_array(args.get("evidence_ids")))
            .await?;
        let patch = FindingVerificationPatch {
            poe_level: args.get("poe").and_then(Value::as_str).map(str::to_string),
            evidence_ids: Some(evidence_ids.clone()),
            ..FindingVerificationPatch::default()
        };
        let review = self
            .state
            .store
            .update_finding_verification(&finding.id, VerificationActor::Model, patch)
            .await
            .map_err(|error| error.to_string())?;
        // 发现同步进入探索图：事实（kind=finding）+ 锚点 + 血缘（节点 --proves--> 发现）。
        let node_key = args
            .get("node_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let fact = link_finding(
            &self.state.store,
            FindingLinkInput {
                session_id: &self.session_id,
                finding_id: &finding.id,
                fact_type: "finding",
                content: &finding.content,
                node_key,
                asset_ids: &asset_ids,
                evidence_ids: &evidence_ids,
                source: "finding",
            },
        )
        .await?;
        // finding 创建后自动触发 approver 审核（后台执行，不阻塞工具返回）。
        {
            let state = self.state.clone();
            let finding_id = finding.id.clone();
            tokio::spawn(async move {
                crate::approver::auto_review_finding(state, finding_id).await;
            });
        }
        Ok(json!({
            "id": finding.id,
            "finding": finding,
            "review": review,
            "fact_id": fact.id,
            "asset_ids": asset_ids,
            "evidence_ids": evidence_ids,
        }))
    }

    /// 校验显式 evidence_ids：必须存在且属于当前会话树（根会话 + 全部后代子会话）。
    async fn validate_evidence_ids(&self, ids: &[String]) -> Result<Vec<String>, String> {
        let mut checked: Vec<String> = Vec::new();
        for id in ids {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            let exists = self
                .state
                .store
                .evidence_in_session_tree(&self.session_id, id)
                .await
                .map_err(|error| error.to_string())?;
            if !exists {
                return Err(format!(
                    "evidence_ids 含不存在或不属于本会话的证据: {id}（只能绑定本会话/子会话真实产出的证据）"
                ));
            }
            if !checked.iter().any(|item| item == id) {
                checked.push(id.to_string());
            }
        }
        Ok(checked)
    }

    /// finding 创建后的服务层钩子：关联证据（显式优先，缺省自动关联）+ 触发自动审核。
    async fn finding_created(&self, args: Value) -> Result<Value, String> {
        let finding_id = args
            .get("finding_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "缺少 finding_id".to_string())?
            .to_string();
        let finding = self
            .state
            .store
            .get_board_finding(&finding_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {finding_id}"))?;
        let mut evidence_ids = self
            .validate_evidence_ids(&Self::str_array(args.get("evidence_ids")))
            .await?;
        // 自动关联只取本 run 真实产出的证据（绝不再兜底抓会话最近 8 条无关证据）。
        if evidence_ids.is_empty()
            && let Some(run_id) = finding
                .run_id
                .as_deref()
                .or_else(|| args.get("run_id").and_then(Value::as_str))
        {
            evidence_ids = self
                .state
                .store
                .evidence_ids_for_run(run_id)
                .await
                .map_err(|error| error.to_string())?;
        }
        if !evidence_ids.is_empty() {
            self.state
                .store
                .update_finding_verification(
                    &finding.id,
                    VerificationActor::Model,
                    FindingVerificationPatch {
                        evidence_ids: Some(evidence_ids.clone()),
                        ..FindingVerificationPatch::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
        }
        let state = self.state.clone();
        let review_finding_id = finding.id.clone();
        tokio::spawn(async move {
            crate::approver::auto_review_finding(state, review_finding_id).await;
        });
        Ok(json!({
            "finding_id": finding.id,
            "evidence_ids": evidence_ids,
            "auto_review_scheduled": true,
        }))
    }

    async fn finding_update(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 id".to_string())?;
        let requested_status = args
            .get("verification_status")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(status) = requested_status.as_deref()
            && matches!(status, "verified" | "false_positive")
        {
            return Err(format!(
                "模型不能把 finding 标为 {status}：请绑定真实证据并等待自动审核或人工核验"
            ));
        }
        let evidence_ids = if args.get("evidence_ids").is_some() {
            Some(
                self.validate_evidence_ids(&Self::str_array(args.get("evidence_ids")))
                    .await?,
            )
        } else {
            None
        };
        let patch = FindingVerificationPatch {
            verification_status: requested_status,
            poe_level: args
                .get("poe_level")
                .and_then(Value::as_str)
                .map(str::to_string),
            verification_note: args
                .get("verification_note")
                .and_then(Value::as_str)
                .map(str::to_string),
            evidence_ids,
            ..FindingVerificationPatch::default()
        };
        let review = self
            .state
            .store
            .update_finding_verification(id, VerificationActor::Model, patch)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        Ok(json!({"review": review}))
    }

    async fn finding_bind_evidence(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 id".to_string())?;
        let additions = self
            .validate_evidence_ids(&Self::str_array(args.get("evidence_ids")))
            .await?;
        if additions.is_empty() {
            return Err("evidence_ids 不能为空".into());
        }
        let current = self
            .state
            .store
            .get_finding_review(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        let mut merged = current.evidence_ids;
        for item in additions {
            if !merged.contains(&item) {
                merged.push(item);
            }
        }
        let review = self
            .state
            .store
            .update_finding_verification(
                id,
                VerificationActor::Model,
                FindingVerificationPatch {
                    evidence_ids: Some(merged),
                    ..FindingVerificationPatch::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        Ok(json!({"review": review}))
    }

    async fn traffic_add(&self, args: Value) -> Result<Value, String> {
        let session_id = args
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or(&self.session_id)
            .to_string();
        let direction = args
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let endpoint = args
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let raw = args.get("raw").and_then(Value::as_str).unwrap_or("");
        let status_code = args
            .get("status_code")
            .and_then(Value::as_u64)
            .map(|v| v as i64);
        let evidence_dir = crate::workspaces::evidence_dir_for_session(
            &self.state.store,
            &session_id,
            &self.state.paths.evidence_dir,
        )
        .await;
        let evidence = self
            .state
            .store
            .write_evidence(
                &evidence_dir,
                NewEvidence {
                    session_id: session_id.clone(),
                    run_id: None,
                    tool_call_id: None,
                    kind: "traffic".into(),
                    node_key: None,
                    bytes: raw.as_bytes().to_vec(),
                    mime: Some("text/plain".into()),
                    meta_json: Some(
                        json!({"direction": direction, "endpoint": endpoint}).to_string(),
                    ),
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        let row = self
            .state
            .store
            .add_traffic_record(NewTrafficRecord {
                session_id,
                run_id: None,
                tool_call_id: None,
                direction,
                endpoint,
                status_code,
                evidence_id: evidence.id.clone(),
                meta_json: None,
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({"id": row.id, "evidence_id": evidence.id}))
    }

    async fn traffic_search(&self, args: Value) -> Result<Value, String> {
        let rows = self
            .state
            .store
            .list_traffic_records(&self.session_id, 1000)
            .await
            .map_err(|error| error.to_string())?;
        let q = args
            .get("q")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let direction = args.get("direction").and_then(Value::as_str).unwrap_or("");
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .min(100) as usize;
        let mut items = Vec::new();
        for row in rows {
            if !direction.is_empty() && row.direction != direction {
                continue;
            }
            if !q.is_empty() && !row.endpoint.to_ascii_lowercase().contains(&q) {
                continue;
            }
            items.push(json!({
                "id": row.id,
                "direction": row.direction,
                "endpoint": row.endpoint,
                "status_code": row.status_code,
                "evidence_id": row.evidence_id,
                "created_at": row.created_at,
            }));
            if items.len() >= limit {
                break;
            }
        }
        Ok(json!({"count": items.len(), "records": items}))
    }

    async fn traffic_get(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 id".to_string())?;
        let rows = self
            .state
            .store
            .list_traffic_records(&self.session_id, 1000)
            .await
            .map_err(|error| error.to_string())?;
        let matched = rows
            .iter()
            .find(|row| row.id == id || row.evidence_id == id)
            .ok_or_else(|| format!("流量记录不存在: {id}"))?;
        // 复用证据读取逻辑
        self.evidence_get(json!({
            "id": matched.evidence_id,
            "offset": args.get("offset"),
            "limit": args.get("limit"),
        }))
        .await
        .map(|mut value| {
            if let Some(obj) = value.as_object_mut() {
                obj.insert("traffic_id".into(), json!(matched.id));
                obj.insert("endpoint".into(), json!(matched.endpoint));
                obj.insert("direction".into(), json!(matched.direction));
            }
            value
        })
    }

    async fn coverage_report(&self) -> Result<Value, String> {
        let entries: Vec<String> =
            serde_json::from_str(&self.current_scope_text()).unwrap_or_default();
        let view = build_exploration(&self.state.store, &self.session_id).await?;
        let traffic = self
            .state
            .store
            .list_traffic_records(&self.session_id, 1000)
            .await
            .map_err(|error| error.to_string())?;
        let mut tested_endpoints: BTreeMap<String, usize> = BTreeMap::new();
        for row in &traffic {
            *tested_endpoints.entry(row.endpoint.clone()).or_insert(0) += 1;
        }
        let assets = view["coverage"]["assets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let covered: Vec<Value> = assets
            .iter()
            .filter(|item| item["covered"].as_bool().unwrap_or(false))
            .map(|item| {
                json!({
                    "id": item["id"],
                    "kind": item["kind"],
                    "value": item["value"],
                    "anchored": item["anchored"],
                    "tested_by": item["tested_by"],
                    "facts": item["facts_count"].as_u64().unwrap_or(0) > 0,
                    "facts_count": item["facts_count"],
                    "negative_count": item["negative_count"],
                    "findings_count": item["findings_count"],
                    "traffic": item["traffic"],
                    "evidence": item["evidence"],
                })
            })
            .collect();
        let uncovered: Vec<Value> = assets
            .iter()
            .filter(|item| !item["covered"].as_bool().unwrap_or(false))
            .map(|item| {
                json!({
                    "id": item["id"],
                    "kind": item["kind"],
                    "value": item["value"],
                    "facts": false,
                    "traffic": item["traffic"],
                })
            })
            .collect();
        let tested = covered.len();
        let total = assets.len();
        Ok(json!({
            "scope_entries": entries,
            "assets_total": total,
            "covered": tested,
            "uncovered": uncovered.len(),
            "coverage_percent": if total == 0 { 0.0 } else { (tested as f64 / total as f64) * 100.0 },
            "tested_endpoints": tested_endpoints,
            "covered_assets": covered,
            "uncovered_assets": uncovered,
        }))
    }

    async fn report_render(&self, args: Value) -> Result<Value, String> {
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("wind-chalk 安全测试报告");
        let filter_ids: BTreeSet<String> = Self::str_array(args.get("finding_ids"))
            .into_iter()
            .collect();
        let findings = self
            .state
            .store
            .list_board_findings(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let reviews = self
            .state
            .store
            .list_finding_reviews(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let assets = self
            .state
            .store
            .list_session_assets(&self.session_id, None, 200)
            .await
            .map_err(|error| error.to_string())?;
        let evidence = self
            .state
            .store
            .evidence_for_session(&self.session_id)
            .await
            .map_err(|error| error.to_string())?;
        let mut lines = vec![
            format!("# {title}"),
            String::new(),
            format!("- 会话：`{}`", self.session_id),
            format!("- 生成时间：{}", wc_core::clock::now_rfc3339()),
            format!(
                "- 资产：{} 条 / 证据：{} 条 / 发现：{} 条",
                assets.len(),
                evidence.len(),
                findings.len()
            ),
            String::new(),
            "## 发现与审核".to_string(),
            String::new(),
        ];
        for finding in &findings {
            if !filter_ids.is_empty() && !filter_ids.contains(&finding.id) {
                continue;
            }
            let review = reviews
                .iter()
                .find(|review| review.finding_id == finding.id);
            lines.push(format!("### {}（{}）", finding.id, finding.kind));
            lines.push(finding.content.clone());
            if let Some(review) = review {
                lines.push(format!(
                    "- 验证状态：{} / POE：{} / 证据：{}",
                    review.verification_status,
                    review.poe_level,
                    if review.evidence_ids.is_empty() {
                        "无".to_string()
                    } else {
                        review.evidence_ids.join(", ")
                    }
                ));
                if let Some(note) = &review.verification_note {
                    lines.push(format!("- 审核备注：{note}"));
                }
            }
            lines.push(String::new());
        }
        lines.push("## 资产清单".to_string());
        lines.push(String::new());
        for asset in &assets {
            lines.push(format!(
                "- `{}` {}（{}）",
                asset.kind, asset.value, asset.id
            ));
        }
        lines.push(String::new());
        lines.push("## 证据索引".to_string());
        lines.push(String::new());
        for item in evidence.iter().take(100) {
            lines.push(format!(
                "- `{}` {} ({} B) {}",
                item.id, item.kind, item.bytes, item.sha256
            ));
        }
        let markdown = lines.join("\n");
        let mut written_to = None;
        if let Some(out_path) = args.get("out_path").and_then(Value::as_str) {
            let workdir = args
                .get("workdir")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| self.state.paths.data_dir.clone());
            let relative = std::path::Path::new(out_path);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err("报告输出路径越界".into());
            }
            let target = workdir.join(relative);
            if let Some(parent) = target.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            tokio::fs::write(&target, &markdown)
                .await
                .map_err(|error| error.to_string())?;
            written_to = Some(target.to_string_lossy().to_string());
        }
        Ok(json!({"title": title, "written_to": written_to, "markdown": markdown}))
    }

    async fn retest_context(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("finding_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 finding_id".to_string())?;
        let finding = self
            .state
            .store
            .get_board_finding(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        let review = self
            .state
            .store
            .get_finding_review(id)
            .await
            .map_err(|error| error.to_string())?;
        let history = self
            .state
            .store
            .list_finding_verifications(id)
            .await
            .map_err(|error| error.to_string())?;
        let mut evidence_previews = Vec::new();
        if let Some(review) = &review {
            for evidence_id in &review.evidence_ids {
                if let Ok(value) = self
                    .evidence_get(json!({"id": evidence_id, "limit": 4000}))
                    .await
                {
                    evidence_previews.push(value);
                }
            }
        }
        Ok(json!({
            "finding": finding,
            "review": review,
            "history": history,
            "evidence_previews": evidence_previews,
        }))
    }

    async fn retest_result(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("finding_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 finding_id".to_string())?;
        let verdict = args
            .get("verdict")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 verdict".to_string())?;
        if !matches!(
            verdict,
            "still_vulnerable" | "fixed" | "not_reproduced" | "inconclusive"
        ) {
            return Err(format!(
                "verdict 非法: {verdict}（只能是 still_vulnerable / fixed / not_reproduced / inconclusive）"
            ));
        }
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let current = self
            .state
            .store
            .get_finding_review(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        let additions = self
            .validate_evidence_ids(&Self::str_array(args.get("evidence_ids")))
            .await?;
        for evidence_id in &additions {
            self.state
                .store
                .add_finding_evidence(id, evidence_id, "retest")
                .await
                .map_err(|error| error.to_string())?;
        }
        // 复测结论只影响「修复状态 fix_status」与复测记录，不篡改漏洞真实性核验状态。
        let fix_status = match verdict {
            "fixed" => "fixed",
            "still_vulnerable" => "open",
            "not_reproduced" => "not_applicable",
            _ => "unknown",
        };
        self.state
            .store
            .set_finding_fix_status(id, fix_status)
            .await
            .map_err(|error| error.to_string())?;
        let now = wc_core::clock::now_rfc3339();
        let note = format!("复测结论（{verdict} / fix_status={fix_status}）：{summary}");
        let review = self
            .state
            .store
            .update_finding_verification(
                id,
                VerificationActor::Model,
                FindingVerificationPatch {
                    verification_note: Some(note),
                    retest_count: Some(current.retest_count + 1),
                    last_retested_at: Some(now),
                    ..FindingVerificationPatch::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        let history = self
            .state
            .store
            .add_finding_verification(NewFindingVerification {
                finding_id: id.to_string(),
                action: "retest_result".into(),
                from_status: Some(current.verification_status.clone()),
                to_status: current.verification_status.clone(),
                poe_level: Some(review.poe_level.clone()),
                note: Some(summary),
                evidence_ids: review.evidence_ids.clone(),
                actor: Some("agent".into()),
                task_id: None,
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "review": review,
            "history": history,
            "fix_status": fix_status,
            "verdict": verdict,
        }))
    }
}

#[async_trait]
impl wc_tools::ToolEnv for ServerToolEnv {
    async fn invoke(&self, action: &str, args: Value) -> Result<Value, String> {
        match action {
            "scope_list" => self.scope_list().await,
            "scope_add" => self.scope_add(args).await,
            "evidence_get" => self.evidence_get(args).await,
            "evidence_search" => self.evidence_search(args).await,
            "asset_upsert" => self.asset_upsert(args).await,
            "asset_query" => self.asset_query(args).await,
            "plan_context" => self.plan_context().await,
            "task_overview" => self.task_overview().await,
            "fact_record" => self.fact_record(args).await,
            "graph_overview" => self.graph_overview().await,
            "node_detail" => self.node_detail(args).await,
            "untested_assets" => self.untested_assets().await,
            "finding_record" => self.finding_record(args).await,
            "finding_update" => self.finding_update(args).await,
            "finding_bind_evidence" => self.finding_bind_evidence(args).await,
            "finding_created" => self.finding_created(args).await,
            "finding_auto_review" => {
                let finding_id = args
                    .get("finding_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| "finding_auto_review 缺少 finding_id".to_string())?
                    .to_string();
                let state = self.state.clone();
                tokio::spawn(async move {
                    crate::approver::auto_review_finding(state, finding_id).await;
                });
                Ok(json!({"scheduled": true}))
            }
            "traffic_add" => self.traffic_add(args).await,
            "traffic_search" => self.traffic_search(args).await,
            "traffic_get" => self.traffic_get(args).await,
            "coverage_report" => self.coverage_report().await,
            "report_render" => self.report_render(args).await,
            "retest_context" => self.retest_context(args).await,
            "retest_result" => self.retest_result(args).await,
            "rate_acquire" => {
                let key = args
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.session_id);
                let per_minute = settings::int_or(
                    self.settings.get("tools.rate_limit_per_minute"),
                    "tools.rate_limit_per_minute",
                );
                let cancel = tokio_util::sync::CancellationToken::new();
                match self.rate_limiter.take(key, per_minute, &cancel).await {
                    true => Ok(json!({"allowed": true})),
                    false => Err("限速等待已中断".into()),
                }
            }
            other => Err(format!("未知工具环境动作: {other}")),
        }
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn target_scope_json(&self) -> Option<String> {
        Some(self.current_scope_text())
    }

    fn net_config(&self) -> wc_tools::NetConfig {
        wc_tools::NetConfig {
            timeout_seconds: settings::int_or(
                self.settings.get("tools.network_timeout_seconds"),
                "tools.network_timeout_seconds",
            )
            .max(1) as u64,
            max_response_bytes: settings::int_or(
                self.settings.get("tools.max_response_bytes"),
                "tools.max_response_bytes",
            )
            .max(1024) as usize,
            proxy: self
                .settings
                .get("tools.network_proxy")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_string),
            ct_template: osint_value(&self.settings, "ct"),
            rdap_template: osint_value(&self.settings, "rdap"),
            dns_resolver: osint_value(&self.settings, "dns_resolver"),
            insecure_tls: false,
        }
    }
}
