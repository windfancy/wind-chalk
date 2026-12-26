//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `PATCH /api/findings/{id}/verification` 的请求体。
#[derive(Debug, Deserialize)]
pub struct FindingVerificationBody {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub poe_level: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub evidence_ids: Option<Vec<String>>,
    #[serde(default)]
    pub actor: Option<String>,
}

/// 一次验证状态迁移的完整决定：handler 只负责把 `patch` 落库并追加一条 `verification`。
#[derive(Debug, Clone)]
pub struct VerificationDecision {
    pub status: String,
    pub poe_level: String,
    /// 写入历史表的动作：`verify` / `false_positive` / `needs_retest` / `reopen`
    pub action: &'static str,
    /// verified / false_positive 时才写入 verified_by / verified_at
    pub verified: bool,
    /// 写入历史表的有效备注（空 = None）
    pub effective_note: String,
    pub effective_evidence: Vec<String>,
    pub patch: wc_store::FindingVerificationPatch,
}

/// 状态 → 历史动作名（单一映射，供验证与重测共用）。
pub fn verification_action(status: &str) -> &'static str {
    match status {
        "verified" => "verify",
        "false_positive" => "false_positive",
        "needs_retest" => "needs_retest",
        _ => "reopen",
    }
}

/// 把请求体归一化成 actor（trim / 截断 64 / 空 → human）。
fn normalize_actor(raw: Option<&str>) -> String {
    let actor = raw
        .map(|actor| actor.trim().to_string())
        .filter(|actor| !actor.is_empty())
        .unwrap_or_else(|| "human".to_string());
    actor.chars().take(64).collect()
}

/// 归一化证据 id 列表：trim、去空、去重、单项 ≤200 字符、最多 50 个。
fn normalize_evidence_ids(ids: Vec<String>) -> Vec<String> {
    let mut deduped: Vec<String> = Vec::new();
    for item in ids {
        let trimmed = item.trim();
        if !trimmed.is_empty()
            && trimmed.chars().count() <= 200
            && !deduped.iter().any(|existing| existing == trimmed)
        {
            deduped.push(trimmed.to_string());
        }
        if deduped.len() >= 50 {
            break;
        }
    }
    deduped
}

/// 验证状态迁移的唯一决策函数（纯函数，无 IO）：
/// 校验状态/POE 合法、verified / false_positive 的必填依据，并算出落库补丁。
pub fn plan_verification(
    current: &wc_store::FindingReview,
    body: &FindingVerificationBody,
    actor: &str,
    now: &str,
) -> Result<VerificationDecision, Vec<FieldProblem>> {
    let status = body
        .status
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| current.verification_status.clone());
    if !wc_store::FINDING_VERIFICATION_STATUSES.contains(&status.as_str()) {
        return Err(vec![FieldProblem::new(
            "status",
            format!(
                "status 只能是 {}",
                wc_store::FINDING_VERIFICATION_STATUSES.join(" / ")
            ),
        )]);
    }
    let poe_level = body
        .poe_level
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| current.poe_level.clone());
    if !wc_store::FINDING_POE_LEVELS.contains(&poe_level.as_str()) {
        return Err(vec![FieldProblem::new(
            "poe_level",
            format!(
                "poe_level 只能是 {}",
                wc_store::FINDING_POE_LEVELS.join(" / ")
            ),
        )]);
    }

    let note_field = body.note.as_deref().map(|note| note.trim().to_string());
    let evidence_field = body
        .evidence_ids
        .as_ref()
        .map(|ids| normalize_evidence_ids(ids.clone()));
    let effective_note = note_field
        .clone()
        .or_else(|| current.verification_note.clone())
        .unwrap_or_default();
    let effective_evidence = evidence_field
        .clone()
        .unwrap_or_else(|| current.evidence_ids.clone());

    // verified 要求「本次请求」给出说明或证据（不能只靠历史备注）；false_positive 要求说明。
    let provided_note = note_field
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let provided_evidence = evidence_field.as_ref().is_some_and(|ids| !ids.is_empty());
    if status == "verified" && effective_note.trim().is_empty() && effective_evidence.is_empty() {
        return Err(vec![FieldProblem::new(
            "note",
            "标记 verified 需要填写验证说明或至少一个证据 id",
        )]);
    }
    if status == "verified" && provided_note.is_empty() && !provided_evidence {
        return Err(vec![FieldProblem::new(
            "note",
            "标记 verified 需要在本次请求里填写验证说明或至少一个证据 id",
        )]);
    }
    if status == "false_positive" && provided_note.is_empty() {
        return Err(vec![FieldProblem::new(
            "note",
            "标记 false_positive 需要填写原因说明",
        )]);
    }

    let verified = matches!(status.as_str(), "verified" | "false_positive");
    let action = verification_action(&status);
    let patch = wc_store::FindingVerificationPatch {
        verification_status: Some(status.clone()),
        poe_level: Some(poe_level.clone()),
        verification_note: note_field,
        evidence_ids: evidence_field,
        verified_by: Some(if verified {
            actor.to_string()
        } else {
            String::new()
        }),
        verified_at: Some(if verified {
            now.to_string()
        } else {
            String::new()
        }),
        ..Default::default()
    };
    Ok(VerificationDecision {
        status,
        poe_level,
        action,
        verified,
        effective_note,
        effective_evidence,
        patch,
    })
}

/// `PATCH /api/findings/{id}/verification`：设置 finding 的验证状态 / POE / 备注 / 证据。
pub async fn update_finding_verification(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<FindingVerificationBody>,
) -> Result<Json<Value>, HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let rv = state
        .store
        .get_finding_review(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 审核状态不存在"))?;
    let actor = normalize_actor(body.actor.as_deref());
    let now = wc_core::clock::now_rfc3339();
    let decision = plan_verification(&rv, &body, &actor, &now).map_err(validation)?;
    let updated = state
        .store
        .update_finding_verification(&id, wc_store::VerificationActor::Human, decision.patch)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verification = state
        .store
        .add_finding_verification(wc_store::NewFindingVerification {
            finding_id: id,
            action: decision.action.to_string(),
            from_status: Some(rv.verification_status),
            to_status: decision.status,
            poe_level: Some(decision.poe_level),
            note: (!decision.effective_note.trim().is_empty()).then_some(decision.effective_note),
            evidence_ids: decision.effective_evidence,
            actor: Some(actor),
            task_id: None,
        })
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "finding": finding_with_review(&finding, &updated),
        "verification": verification,
    })))
}

/// 把 finding 正文与审核状态合成前端期望的单个对象（0.1.1 API 形状不变）。
pub fn finding_with_review(
    finding: &wc_store::BoardFinding,
    review: &wc_store::FindingReview,
) -> Value {
    json!({
        "id": finding.id,
        "session_id": finding.session_id,
        "run_id": finding.run_id,
        "task_id": finding.task_id,
        "kind": finding.kind,
        "content": finding.content,
        "source": finding.source,
        "created_at": finding.created_at,
        "verification_status": review.verification_status,
        "fix_status": finding.fix_status,
        "poe_level": review.poe_level,
        "verification_note": review.verification_note,
        "evidence_ids": review.evidence_ids,
        "verified_by": review.verified_by,
        "verified_at": review.verified_at,
        "retest_count": review.retest_count,
        "retest_task_id": review.retest_task_id,
        "last_retested_at": review.last_retested_at,
    })
}

/// `POST /api/findings/{id}/retest` 的请求体。
#[derive(Debug, Deserialize)]
pub struct RetestFindingBody {
    #[serde(default)]
    pub instruction: Option<String>,
}

/// `POST /api/findings/{id}/retest`：创建一条重测任务并把 finding 标为 `needs_retest`。
pub async fn retest_finding(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<RetestFindingBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let rv = state
        .store
        .get_finding_review(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 审核状态不存在"))?;
    let session = resolve_session(&state, &finding.session_id).await?;
    let instruction = body
        .instruction
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let summary: String = finding
        .content
        .replace('\n', " ")
        .chars()
        .take(48)
        .collect();
    let description = format!(
        "复测以下关键情报，实际复现/复核后给出结论（verified / false_positive / needs_retest）与依据，并把 finding 验证状态更新为对应状态（附 note 或 evidence_ids）。\n- finding_id: {}\n- 类型: {}\n- 内容: {}\n- 当前状态: {}（POE {}）\n- 之前备注: {}\n- 已有证据 id: {}\n{}",
        finding.id,
        finding.kind,
        finding.content,
        rv.verification_status,
        rv.poe_level,
        rv.verification_note.as_deref().unwrap_or("（无）"),
        if rv.evidence_ids.is_empty() {
            "（无）".to_string()
        } else {
            rv.evidence_ids.join(", ")
        },
        instruction
            .as_deref()
            .map(|text| format!("额外要求：{text}\n"))
            .unwrap_or_default(),
    );
    let task = state
        .store
        .create_board_task(wc_store::NewBoardTask {
            session_id: finding.session_id.clone(),
            run_id: session.active_run_id.clone(),
            plan_node_key: None,
            title: format!("重测：{summary}"),
            description: Some(description),
            acceptance: Some(format!(
                "finding {} 的验证状态已更新（verified / false_positive / needs_retest）并写明依据",
                finding.id
            )),
            status: Some("pending".to_string()),
            owner: None,
            priority: 1,
            created_by: Some("retest".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    let now = wc_core::clock::now_rfc3339();
    let updated = state
        .store
        .update_finding_verification(
            &id,
            wc_store::VerificationActor::Human,
            wc_store::FindingVerificationPatch {
                verification_status: Some("needs_retest".to_string()),
                retest_count: Some(rv.retest_count + 1),
                retest_task_id: Some(task.id.clone()),
                last_retested_at: Some(now),
                verified_by: Some(String::new()),
                verified_at: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verification = state
        .store
        .add_finding_verification(wc_store::NewFindingVerification {
            finding_id: id,
            action: "retest_requested".to_string(),
            from_status: Some(rv.verification_status),
            to_status: "needs_retest".to_string(),
            poe_level: Some(rv.poe_level),
            note: instruction,
            evidence_ids: rv.evidence_ids,
            actor: Some("human".to_string()),
            task_id: Some(task.id.clone()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "finding": finding_with_review(&finding, &updated),
            "task": task,
            "verification": verification,
        })),
    ))
}

/// `GET /api/findings/{id}/verifications`：finding 的验证/重测历史。
pub async fn list_finding_verifications(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verifications = state
        .store
        .list_finding_verifications(&id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "finding_id": finding.id,
        "verifications": verifications,
    })))
}

// ---------------------------------------------------------------- approver 模型核验建议（0.3.4）

/// `POST /api/evidence/{id}/model-verify`：让 approver 角色核验证据真实性（仅建议 + 审计）。
pub async fn verify_evidence_with_model(
    State(state): State<Arc<AppState>>,
    Path(evidence_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let evidence = state
        .store
        .get_evidence(&evidence_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("证据不存在: {evidence_id}")))?;
    let verdict =
        crate::approver::evaluate_evidence(&state, &evidence.session_id, &evidence).await?;
    Ok(Json(json!({
        "evidence_id": evidence.id,
        "verdict": verdict,
    })))
}

/// `POST /api/findings/{id}/model-review`：让 approver 角色审核 finding（写审计；
/// 置信 ≥0.8 时 accept→verified、reject→写拒绝备注，与创建时自动审核同一规则）。
pub async fn review_finding_with_model(
    State(state): State<Arc<AppState>>,
    Path(finding_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let finding = state
        .store
        .get_board_finding(&finding_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("finding 不存在: {finding_id}")))?;
    let outcome =
        crate::approver::evaluate_finding(&state, &finding.session_id, &finding).await?;
    Ok(Json(json!({
        "finding_id": finding.id,
        "assessment": outcome.assessment,
        "review": outcome.review,
        "applied": outcome.applied,
        "min_confidence": crate::approver::AUTO_REVIEW_MIN_CONFIDENCE,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(status: &str, poe: &str) -> wc_store::FindingReview {
        wc_store::FindingReview {
            finding_id: "find_1".into(),
            verification_status: status.into(),
            poe_level: poe.into(),
            verification_note: None,
            evidence_ids: vec![],
            verified_by: None,
            verified_at: None,
            retest_count: 0,
            retest_task_id: None,
            last_retested_at: None,
        }
    }

    fn body(value: Value) -> FindingVerificationBody {
        serde_json::from_value(value).expect("valid body")
    }

    fn fields(problems: &[FieldProblem]) -> Vec<&str> {
        problems.iter().map(|p| p.field.as_str()).collect()
    }

    #[test]
    fn verified_with_note_sets_actor_and_timestamps() {
        let current = review("unverified", "poc");
        let req = body(json!({ "status": "verified", "note": "  复现成功  " }));
        let decision = plan_verification(&current, &req, "alice", "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(decision.status, "verified");
        assert_eq!(decision.action, "verify");
        assert!(decision.verified);
        assert_eq!(decision.effective_note, "复现成功");
        let patch = &decision.patch;
        assert_eq!(patch.verified_by.as_deref(), Some("alice"));
        assert_eq!(patch.verified_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(patch.verification_note.as_deref(), Some("复现成功"));
        assert_eq!(
            patch.poe_level.as_deref(),
            Some("poc"),
            "未传时沿用当前 POE"
        );
    }

    #[test]
    fn verified_with_prior_note_only_is_rejected() {
        let mut current = review("unverified", "poc");
        current.verification_note = Some("旧备注".into());
        current.evidence_ids = vec!["ev_old".into()];
        // 本次请求没有 note / evidence：不能靠旧依据直接 verified
        let req = body(json!({ "status": "verified" }));
        let problems = plan_verification(&current, &req, "human", "now").unwrap_err();
        assert_eq!(fields(&problems), vec!["note"]);
        // 本次补一个 evidence 就通过
        let req = body(json!({ "status": "verified", "evidence_ids": ["ev_new"] }));
        let decision = plan_verification(&current, &req, "human", "now").unwrap();
        assert_eq!(decision.effective_evidence, vec!["ev_new".to_string()]);
        assert_eq!(
            decision.patch.verification_note, None,
            "未传 note 不覆盖旧值"
        );
    }

    #[test]
    fn false_positive_requires_note_and_clears_verified_fields() {
        let current = review("verified", "exploit");
        let mut current = current;
        current.verified_by = Some("old".into());
        current.verified_at = Some("yesterday".into());
        let req = body(json!({ "status": "false_positive" }));
        let problems = plan_verification(&current, &req, "human", "now").unwrap_err();
        assert_eq!(fields(&problems), vec!["note"]);
        let req = body(json!({ "status": "false_positive", "note": "环境差异误报" }));
        let decision = plan_verification(&current, &req, "bob", "now").unwrap();
        assert_eq!(decision.action, "false_positive");
        assert!(decision.verified);
        assert_eq!(decision.patch.verified_by.as_deref(), Some("bob"));
    }

    #[test]
    fn reopen_and_needs_retest_clear_verified_fields() {
        let current = review("verified", "poc");
        for (status, action) in [("needs_retest", "needs_retest"), ("unverified", "reopen")] {
            let req = body(json!({ "status": status }));
            let decision = plan_verification(&current, &req, "human", "now").unwrap();
            assert_eq!(decision.action, action);
            assert!(!decision.verified);
            assert_eq!(decision.patch.verified_by.as_deref(), Some(""));
            assert_eq!(decision.patch.verified_at.as_deref(), Some(""));
        }
    }

    #[test]
    fn invalid_status_and_poe_are_rejected() {
        let current = review("unverified", "poc");
        let req = body(json!({ "status": "done" }));
        let problems = plan_verification(&current, &req, "human", "now").unwrap_err();
        assert_eq!(fields(&problems), vec!["status"]);
        let req = body(json!({ "poe_level": "nuclear" }));
        let problems = plan_verification(&current, &req, "human", "now").unwrap_err();
        assert_eq!(fields(&problems), vec!["poe_level"]);
    }

    #[test]
    fn evidence_ids_are_trimmed_deduped_and_capped() {
        let current = review("unverified", "poc");
        let mut ids: Vec<String> = vec!["  ev_1  ".into(), "ev_1".into(), "".into()];
        ids.push("x".repeat(201));
        for index in 0..80 {
            ids.push(format!("ev_{index:02}"));
        }
        let req =
            body(json!({ "status": "verified", "evidence_ids": ids, "poe_level": " EXPLOIT " }));
        let decision = plan_verification(&current, &req, "human", "now").unwrap();
        assert_eq!(decision.poe_level, "exploit", "POE 归一化为小写");
        assert_eq!(decision.effective_evidence.len(), 50);
        assert_eq!(decision.effective_evidence[0], "ev_1");
        assert!(decision.effective_evidence.iter().all(|id| id.len() <= 200));
    }

    #[test]
    fn actor_is_trimmed_and_truncated() {
        assert_eq!(normalize_actor(None), "human");
        assert_eq!(normalize_actor(Some("   ")), "human");
        assert_eq!(normalize_actor(Some("  alice  ")), "alice");
        assert_eq!(normalize_actor(Some(&"a".repeat(100))).chars().count(), 64);
    }
}
