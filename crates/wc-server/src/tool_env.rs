//! 服务端 `ToolEnv` 实现：把内置安全测试工具接到 SQLite / 证据库 / 授权范围。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::state::AppState;

use wc_core::settings;
use wc_store::{
    FindingVerificationPatch, NewAsset, NewAssetFact, NewBoardFinding, NewEvidence,
    NewFindingVerification, NewTrafficRecord,
};

/// 资产值是否落在当前授权范围内（host / 通配域名 / IPv4 CIDR）；范围为空表示不限制。
fn asset_value_in_scope(scope: &wc_tools::TargetScope, kind: &str, value: &str) -> bool {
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
    rate_limiter: Arc<wc_tools::RateLimiter>,
}

impl ServerToolEnv {
    pub fn new(
        state: Arc<AppState>,
        session_id: String,
        settings: HashMap<String, Value>,
        target_scope_text: String,
        rate_limiter: Arc<wc_tools::RateLimiter>,
    ) -> Self {
        Self {
            state,
            session_id,
            settings,
            scope_text: Arc::new(std::sync::Mutex::new(target_scope_text)),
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
        let mut current: Vec<String> = serde_json::from_str(&self.current_scope_text()).unwrap_or_default();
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
        let path = self.state.paths.evidence_dir.join(&row.sha256);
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
                session_id: self.session_id.clone(),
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
                label: item.get("label").and_then(Value::as_str).map(str::to_string),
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
                    results.push(json!({"index": index, "id": row.id, "kind": row.kind, "value": row.value}));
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
            .list_assets(&self.session_id, kind.as_deref(), limit)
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

    /// 规划上下文：授权范围 + 资产（含事实）+ 未覆盖资产 + 既有发现 + 覆盖度。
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
        let assets = self
            .state
            .store
            .list_assets(&self.session_id, None, 500)
            .await
            .map_err(|error| error.to_string())?;
        let traffic = self
            .state
            .store
            .list_traffic_records(&self.session_id, 1000)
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
            let has_traffic = traffic.iter().any(|row| {
                row.endpoint.contains(&asset.value) || asset.value.contains(row.endpoint.as_str())
            });
            let covered = !facts.is_empty() || has_traffic || asset.evidence_id.is_some();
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
        Ok(json!({
            "scope_entries": entries,
            "scope_mode": scope_mode,
            "assets": items,
            "uncovered_assets": uncovered,
            "findings": findings_json,
            "coverage": {
                "assets_total": total,
                "covered": covered_count,
                "uncovered": uncovered.len(),
            },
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
            .list_assets(&self.session_id, None, 500)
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
        Ok(json!({
            "session_id": self.session_id,
            "tasks": {
                "total": tasks.len(),
                "by_status": by_status,
                "pending_or_active": tasks.iter().filter(|task| matches!(task.status.as_str(), "pending" | "dispatched" | "in_progress" | "review")).take(20).map(|task| json!({"id": task.id, "title": task.title, "status": task.status})).collect::<Vec<_>>(),
            },
            "findings": {
                "total": findings.len(),
                "recent": findings.iter().take(10).map(|item| json!({"id": item.id, "kind": item.kind, "content": item.content.chars().take(200).collect::<String>()})).collect::<Vec<_>>(),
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
        let evidence_ids = Self::str_array(args.get("evidence_ids"));
        let patch = FindingVerificationPatch {
            poe_level: args
                .get("poe")
                .and_then(Value::as_str)
                .map(str::to_string),
            evidence_ids: (!evidence_ids.is_empty()).then_some(evidence_ids),
            ..FindingVerificationPatch::default()
        };
        let review = self
            .state
            .store
            .update_finding_verification(&finding.id, patch)
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({"id": finding.id, "finding": finding, "review": review}))
    }

    async fn finding_update(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 id".to_string())?;
        let evidence_ids = Self::str_array(args.get("evidence_ids"));
        let patch = FindingVerificationPatch {
            verification_status: args
                .get("verification_status")
                .and_then(Value::as_str)
                .map(str::to_string),
            poe_level: args
                .get("poe_level")
                .and_then(Value::as_str)
                .map(str::to_string),
            verification_note: args
                .get("verification_note")
                .and_then(Value::as_str)
                .map(str::to_string),
            evidence_ids: args
                .get("evidence_ids")
                .and_then(Value::as_array)
                .map(|_| evidence_ids),
            verified_by: Some("agent".to_string()),
            ..FindingVerificationPatch::default()
        };
        let review = self
            .state
            .store
            .update_finding_verification(id, patch)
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
        let additions = Self::str_array(args.get("evidence_ids"));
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
        let status_code = args.get("status_code").and_then(Value::as_u64).map(|v| v as i64);
        let evidence = self
            .state
            .store
            .write_evidence(
                &self.state.paths.evidence_dir,
                NewEvidence {
                    session_id: session_id.clone(),
                    run_id: None,
                    tool_call_id: None,
                    kind: "traffic".into(),
                    bytes: raw.as_bytes().to_vec(),
                    mime: Some("text/plain".into()),
                    meta_json: Some(json!({"direction": direction, "endpoint": endpoint}).to_string()),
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
        let assets = self
            .state
            .store
            .list_assets(&self.session_id, None, 500)
            .await
            .map_err(|error| error.to_string())?;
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
        let mut covered = Vec::new();
        let mut uncovered = Vec::new();
        for asset in &assets {
            let has_facts = !self
                .state
                .store
                .list_asset_facts(&asset.id)
                .await
                .map_err(|error| error.to_string())?
                .is_empty();
            let has_traffic = tested_endpoints.keys().any(|endpoint| {
                endpoint.contains(&asset.value) || asset.value.contains(endpoint.as_str())
            });
            let item = json!({
                "id": asset.id,
                "kind": asset.kind,
                "value": asset.value,
                "facts": has_facts,
                "traffic": has_traffic,
            });
            if has_facts || has_traffic || asset.evidence_id.is_some() {
                covered.push(item);
            } else {
                uncovered.push(item);
            }
        }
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
        let filter_ids: BTreeSet<String> = Self::str_array(args.get("finding_ids")).into_iter().collect();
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
            .list_assets(&self.session_id, None, 200)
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
            format!("- 资产：{} 条 / 证据：{} 条 / 发现：{} 条", assets.len(), evidence.len(), findings.len()),
            String::new(),
            "## 发现与审核".to_string(),
            String::new(),
        ];
        for finding in &findings {
            if !filter_ids.is_empty() && !filter_ids.contains(&finding.id) {
                continue;
            }
            let review = reviews.iter().find(|review| review.finding_id == finding.id);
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
            lines.push(format!("- `{}` {}（{}）", asset.kind, asset.value, asset.id));
        }
        lines.push(String::new());
        lines.push("## 证据索引".to_string());
        lines.push(String::new());
        for item in evidence.iter().take(100) {
            lines.push(format!("- `{}` {} ({} B) {}", item.id, item.kind, item.bytes, item.sha256));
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
            if relative.is_absolute() || relative.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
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
                if let Ok(value) = self.evidence_get(json!({"id": evidence_id, "limit": 4000})).await {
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
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let current = self
            .state
            .store
            .get_finding_review(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("finding 不存在: {id}"))?;
        let mut evidence_ids = current.evidence_ids.clone();
        for item in Self::str_array(args.get("evidence_ids")) {
            if !evidence_ids.contains(&item) {
                evidence_ids.push(item);
            }
        }
        let status = match verdict {
            "fixed" => "verified",
            _ => "needs_retest",
        };
        let now = wc_core::clock::now_rfc3339();
        let review = self
            .state
            .store
            .update_finding_verification(
                id,
                FindingVerificationPatch {
                    verification_status: Some(status.to_string()),
                    verification_note: Some(format!("复测结论（{verdict}）：{summary}")),
                    evidence_ids: Some(evidence_ids.clone()),
                    verified_by: Some("agent".to_string()),
                    verified_at: Some(now.clone()),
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
                from_status: Some(current.verification_status),
                to_status: status.to_string(),
                poe_level: Some(review.poe_level.clone()),
                note: Some(summary),
                evidence_ids,
                actor: Some("agent".into()),
                task_id: None,
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({"review": review, "history": history}))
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
            "finding_record" => self.finding_record(args).await,
            "finding_update" => self.finding_update(args).await,
            "finding_bind_evidence" => self.finding_bind_evidence(args).await,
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
        }
    }
}
