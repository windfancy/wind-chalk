//! 审批登记表（M4）：把 agent 的审批请求挂起，等前端决定。
//!
//! 生命周期：`ApprovalHandler::decide` 注册一条 pending 并把 oneshot 交给 `ws`；
//! `/api/approvals/{id}/decide` 带 `args_hash` 校验收决定；调用方（agent）自己负责超时
//! （超时后 oneshot 被丢弃，`decide` 返回 `Deny`）；过期的 pending 在列表/决定时清理。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::oneshot;

use wc_tools::{ApprovalDecision, ApprovalHandler, ApprovalRequest};

/// 一条挂起的审批。
#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub request: ApprovalRequest,
    pub created_at: u64,
}

/// 决定失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideError {
    /// 没有这个 pending 审批（已决定/超时/重启丢失）。
    NotFound,
    /// 传回的 `args_hash` 与挂起时不一致（参数被改过）。
    ArgsHashMismatch,
    /// 审批已超时或已取消（等待方已不在）。
    Closed,
}

/// 进程内的待审批登记表。
#[derive(Default)]
pub struct ApprovalRegistry {
    pending: Mutex<HashMap<String, (PendingApproval, oneshot::Sender<ApprovalDecision>)>>,
}

impl ApprovalRegistry {
    /// 新建（过期清理的时限由 `list_pending` 的调用方传入，跟可配置的审批超时保持一致）。
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// 当前挂着的审批（`timeout` 之后仍未决定的条目会被清理）。
    pub fn list_pending(&self, timeout: Duration) -> Vec<PendingApproval> {
        let deadline = timeout;
        let Ok(mut guard) = self.pending.lock() else {
            return Vec::new();
        };
        let expired: Vec<String> = guard
            .iter()
            .filter(|(_, (pending, _))| pending.age() > deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            guard.remove(&id);
        }
        let mut list: Vec<PendingApproval> =
            guard.values().map(|(pending, _)| pending.clone()).collect();
        list.sort_by_key(|pending| pending.created_at);
        list
    }

    /// 作决定。`args_hash` 必须与挂起时一致，否则拒绝（防审批后改参数）。
    pub fn resolve(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
        args_hash: &str,
    ) -> Result<RequestSummary, DecideError> {
        let mut guard = self.pending.lock().map_err(|_| DecideError::NotFound)?;
        let Some((pending, sender)) = guard.remove(approval_id) else {
            return Err(DecideError::NotFound);
        };
        if sender.is_closed() {
            return Err(DecideError::Closed);
        }
        if pending.request.args_hash != args_hash {
            // 参数哈希不一致：直接按拒绝处理，且不放回 pending（避免反复尝试）。
            let _ = sender.send(ApprovalDecision::Deny);
            return Err(DecideError::ArgsHashMismatch);
        }
        if sender.send(decision).is_err() {
            return Err(DecideError::Closed);
        }
        Ok(RequestSummary {
            approval_id: pending.request.approval_id,
            session_id: pending.request.session_id,
            tool_call_id: pending.request.tool_call_id,
            tool_name: pending.request.tool_name,
            decision,
        })
    }

    /// 取消一条挂起的审批（超时/执行侧取消）：移除并唤醒等待方按拒绝处理。
    pub fn cancel(&self, approval_id: &str) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        let Some((_pending, sender)) = guard.remove(approval_id) else {
            return false;
        };
        let _ = sender.send(ApprovalDecision::Deny);
        true
    }

    /// 取消某个会话（可选限定 run）的全部挂起审批。
    pub fn cancel_for_session(&self, session_id: &str, run_id: Option<&str>) -> usize {
        let Ok(mut guard) = self.pending.lock() else {
            return 0;
        };
        let ids: Vec<String> = guard
            .iter()
            .filter(|(_, (pending, _))| {
                pending.request.session_id == session_id
                    && run_id.is_none_or(|run| pending.request.run_id.as_deref() == Some(run))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            if let Some((_pending, sender)) = guard.remove(id) {
                let _ = sender.send(ApprovalDecision::Deny);
            }
        }
        ids.len()
    }

    /// 挂起数量（健康检查/测试用）。
    pub fn pending_count(&self) -> usize {
        self.pending.lock().map(|guard| guard.len()).unwrap_or(0)
    }
}

/// `decide` 成功后的摘要。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestSummary {
    pub approval_id: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub decision: ApprovalDecision,
}

impl PendingApproval {
    fn age(&self) -> Duration {
        let now = wc_core::clock::now_ms();
        Duration::from_millis(now.saturating_sub(self.created_at))
    }
}

#[async_trait]
impl ApprovalHandler for ApprovalRegistry {
    async fn decide(&self, request: ApprovalRequest) -> ApprovalDecision {
        let approval_id = request.approval_id.clone();
        let (sender, receiver) = oneshot::channel();
        {
            let Ok(mut guard) = self.pending.lock() else {
                return ApprovalDecision::Deny;
            };
            // 同一个 approval_id 重复挂起（不应发生）时覆盖旧的。
            guard.insert(
                approval_id.clone(),
                (
                    PendingApproval {
                        request,
                        created_at: wc_core::clock::now_ms(),
                    },
                    sender,
                ),
            );
        }
        match receiver.await {
            Ok(decision) => decision,
            // 调用方超时/取消：通道被丢弃 → 按拒绝处理。
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&approval_id);
                }
                ApprovalDecision::Deny
            }
        }
    }
}

impl From<DecideError> for wc_core::ApiError {
    fn from(error: DecideError) -> Self {
        match error {
            DecideError::NotFound => wc_core::ApiError::new(
                wc_core::ErrorCode::NotFound,
                "审批不存在或已结束（可能已被决定/超时/重启丢失）",
            ),
            DecideError::ArgsHashMismatch => wc_core::ApiError::new(
                wc_core::ErrorCode::ApprovalStale,
                "args_hash 与挂起的审批不一致：审批后参数被改过，已按拒绝处理",
            ),
            DecideError::Closed => wc_core::ApiError::new(
                wc_core::ErrorCode::Conflict,
                "审批已超时或已取消",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wc_tools::{RiskLevel, args_hash};

    fn request(id: &str) -> ApprovalRequest {
        let args = json!({ "command": "git push origin main" });
        ApprovalRequest {
            approval_id: id.to_string(),
            session_id: "s_1".into(),
            run_id: Some("r_1".into()),
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
            args_hash: args_hash("bash", &args),
            args,
            risk: RiskLevel::Medium,
            rule_hit: Some("push".into()),
            scope_key: "bash:git push".into(),
        }
    }

    #[tokio::test]
    async fn decide_resolves_the_waiting_handler() {
        let registry = std::sync::Arc::new(ApprovalRegistry::new());
        let request = request("ap_1");
        let hash = request.args_hash.clone();
        let waiter = {
            let registry = registry.clone();
            tokio::spawn(async move { ApprovalHandler::decide(&*registry, request).await })
        };
        // 等挂起出现
        for _ in 0..50 {
            if registry.pending_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pending = registry.list_pending(Duration::from_secs(60));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request.approval_id, "ap_1");
        assert_eq!(pending[0].request.scope_key, "bash:git push");

        let summary = registry
            .resolve("ap_1", ApprovalDecision::AllowOnce, &hash)
            .unwrap();
        assert_eq!(summary.decision, ApprovalDecision::AllowOnce);
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::AllowOnce);
        assert_eq!(registry.pending_count(), 0);
    }

    #[tokio::test]
    async fn wrong_args_hash_denies_and_removes_the_entry() {
        let registry = std::sync::Arc::new(ApprovalRegistry::new());
        let waiter = {
            let registry = registry.clone();
            tokio::spawn(async move { ApprovalHandler::decide(&*registry, request("ap_2")).await })
        };
        for _ in 0..50 {
            if registry.pending_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let error = registry
            .resolve("ap_2", ApprovalDecision::AllowOnce, "deadbeef")
            .unwrap_err();
        assert_eq!(error, DecideError::ArgsHashMismatch);
        assert_eq!(
            waiter.await.unwrap(),
            ApprovalDecision::Deny,
            "改过参数的审批必须按拒绝处理"
        );
        assert_eq!(registry.pending_count(), 0, "不一致后不再保留挂起项");
    }

    #[test]
    fn deciding_unknown_id_is_not_found() {
        let registry = ApprovalRegistry::new();
        let error = registry
            .resolve("nope", ApprovalDecision::Deny, "hash")
            .unwrap_err();
        assert_eq!(error, DecideError::NotFound);
        let api: wc_core::ApiError = error.into();
        assert_eq!(api.code, wc_core::ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn dropped_waiter_times_out_as_deny_and_is_pruned_on_list() {
        let registry = std::sync::Arc::new(ApprovalRegistry::new());
        let handle = {
            let registry = registry.clone();
            tokio::spawn(async move {
                // 80ms 超时：模拟 agent 自己的 timeout，期间 future 被丢弃
                tokio::time::timeout(
                    Duration::from_millis(80),
                    ApprovalHandler::decide(&*registry, request("ap_3")),
                )
                .await
            })
        };
        let result = handle.await.unwrap();
        assert!(result.is_err(), "应超时");
        // 过期的 pending 在下一次 list_pending 时被清掉（不会永久占着列表）
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(registry.list_pending(Duration::from_millis(20)).is_empty());
    }
}
