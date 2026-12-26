//! 问答登记表（§5.5）：把 `ask_question` 挂起等人工回答，同时落 `questions` 表。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use wc_agent::{QuestionHandler, QuestionRequest};
use wc_store::{NewQuestion, SqliteStore};

/// 一条挂起的提问。
#[derive(Debug, Clone)]
pub struct PendingQuestion {
    pub request: QuestionRequest,
    pub created_at_ms: u64,
}

/// 回答失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    /// 没有这条挂起的提问（已回答/超时/重启丢失）。
    NotFound,
    /// 已经回答过（重复提交）。
    AlreadyAnswered,
}

/// 回答成功后的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerSummary {
    pub question_id: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub answer: String,
}

/// 进程内的待回答登记表（落库交给 `wc-store::questions`）。
type PendingMap = HashMap<String, (PendingQuestion, oneshot::Sender<String>)>;

pub struct QuestionRegistry {
    pending: Arc<Mutex<PendingMap>>,
    store: Arc<SqliteStore>,
}

/// 提问 future 被 drop/取消时的清理守卫：移除内存挂起项并把 DB 行标 `cancelled`。
struct AskCleanupGuard {
    pending: Arc<Mutex<PendingMap>>,
    store: Arc<SqliteStore>,
    question_id: String,
    armed: bool,
}

impl Drop for AskCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&self.question_id);
        }
        let store = self.store.clone();
        let question_id = self.question_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = store.finish_question(&question_id, "cancelled").await;
            });
        }
    }
}

impl QuestionRegistry {
    /// 新建（过期清理的时限由 `list_pending` 的调用方传入，跟 `limits.question_timeout_seconds` 一致）。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            store,
        }
    }

    /// 当前挂起的提问（`timeout` 之后仍未回答的条目会被清理）。
    pub fn list_pending(
        &self,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Vec<PendingQuestion> {
        let deadline = timeout;
        let Ok(mut guard) = self.pending.lock() else {
            return Vec::new();
        };
        let expired: Vec<String> = guard
            .iter()
            .filter(|(_, (pending, sender))| sender.is_closed() || pending.age() > deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            guard.remove(&id);
        }
        let mut list: Vec<PendingQuestion> = guard
            .values()
            .map(|(pending, _)| pending.clone())
            .filter(|pending| match session_id {
                Some(session) => pending.request.session_id == session,
                None => true,
            })
            .collect();
        list.sort_by_key(|pending| pending.created_at_ms);
        list
    }

    /// 回答一条提问。
    pub fn answer(&self, question_id: &str, answer: String) -> Result<AnswerSummary, AnswerError> {
        let mut guard = self.pending.lock().map_err(|_| AnswerError::NotFound)?;
        let Some((pending, sender)) = guard.remove(question_id) else {
            return Err(AnswerError::NotFound);
        };
        if sender.is_closed() || sender.send(answer.clone()).is_err() {
            return Err(AnswerError::NotFound);
        }
        Ok(AnswerSummary {
            question_id: pending.request.question_id,
            session_id: pending.request.session_id,
            tool_call_id: pending.request.tool_call_id,
            answer,
        })
    }

    /// 取消某个会话的所有挂起提问（删会话/取消运行时）；等待方会收到 `None`。
    pub fn cancel_for_session(&self, session_id: &str) -> usize {
        let Ok(mut guard) = self.pending.lock() else {
            return 0;
        };
        let ids: Vec<String> = guard
            .iter()
            .filter(|(_, (pending, _))| pending.request.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            guard.remove(id);
        }
        ids.len()
    }

    /// 挂起数量（诊断/测试用）。
    pub fn pending_count(&self) -> usize {
        self.pending.lock().map(|guard| guard.len()).unwrap_or(0)
    }
}

impl PendingQuestion {
    fn age(&self) -> Duration {
        let now = wc_core::clock::now_ms();
        Duration::from_millis(now.saturating_sub(self.created_at_ms))
    }
}

#[async_trait]
impl QuestionHandler for QuestionRegistry {
    async fn ask(&self, request: QuestionRequest) -> Option<String> {
        let question_id = request.question_id.clone();
        let (sender, receiver) = oneshot::channel();
        // 先插入内存 pending，再落库，确保接收端任何时刻都能在内存表里找到。
        {
            let Ok(mut guard) = self.pending.lock() else {
                return None;
            };
            guard.insert(
                question_id.clone(),
                (
                    PendingQuestion {
                        request: request.clone(),
                        created_at_ms: wc_core::clock::now_ms(),
                    },
                    sender,
                ),
            );
        }
        let mut cleanup = AskCleanupGuard {
            pending: self.pending.clone(),
            store: self.store.clone(),
            question_id: question_id.clone(),
            armed: true,
        };
        let prompt_json = request.prompt.to_string();
        let expires_at = wc_core::clock::format_ms(request.expires_at_ms);
        if let Err(error) = self
            .store
            .insert_question(NewQuestion {
                id: question_id.clone(),
                session_id: request.session_id.clone(),
                run_id: request.run_id.clone(),
                tool_call_id: Some(request.tool_call_id.clone()),
                prompt_json,
                expires_at,
            })
            .await
        {
            tracing::warn!(%error, "问答记录落库失败");
            cleanup.armed = false;
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&question_id);
            }
            return None;
        }
        let _ = self
            .store
            .prune_expired_questions(&wc_core::clock::now_rfc3339())
            .await;

        match receiver.await {
            Ok(answer) => {
                cleanup.armed = false;
                let answer_json = serde_json::json!({ "answer": answer }).to_string();
                if let Err(error) = self.store.answer_question(&question_id, &answer_json).await {
                    tracing::warn!(%error, "问答回答落库失败");
                }
                Some(answer)
            }
            Err(_) => {
                // 调用方超时/取消，或会话被删：库里标 timeout（已被取消的写 cancelled 会无操作）
                cleanup.armed = false;
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&question_id);
                }
                let _ = self.store.finish_question(&question_id, "timeout").await;
                None
            }
        }
    }
}

impl From<AnswerError> for wc_core::ApiError {
    fn from(error: AnswerError) -> Self {
        match error {
            AnswerError::NotFound => wc_core::ApiError::new(
                wc_core::ErrorCode::NotFound,
                "提问不存在或已结束（可能已回答/超时/重启丢失）",
            ),
            AnswerError::AlreadyAnswered => {
                wc_core::ApiError::new(wc_core::ErrorCode::Conflict, "该提问已经回答过")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn registry() -> (Arc<QuestionRegistry>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = wc_store::Db::open(&dir.path().join("test.db")).unwrap();
        db.run_sync(wc_store::migrations::apply).unwrap();
        let store = Arc::new(SqliteStore::new(db));
        store
            .create_session("s_1", Some("测试"), None)
            .await
            .unwrap();
        let registry = Arc::new(QuestionRegistry::new(store));
        (registry, dir)
    }

    fn request(id: &str) -> QuestionRequest {
        QuestionRequest {
            question_id: id.to_string(),
            session_id: "s_1".into(),
            run_id: Some("r_1".into()),
            tool_call_id: "call_1".into(),
            prompt: json!({ "question": "选 A 还是 B？", "options": ["A", "B"] }),
            expires_at_ms: wc_core::clock::now_ms() + 60_000,
        }
    }

    #[tokio::test]
    async fn answer_resolves_waiting_handler_and_persists() {
        let (registry, _dir) = registry().await;
        let waiter = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.ask(request("q_1")).await })
        };
        for _ in 0..100 {
            if registry.pending_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pending = registry.list_pending(Some("s_1"), Duration::from_secs(60));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request.prompt["question"], "选 A 还是 B？");
        assert!(
            registry
                .list_pending(Some("s_other"), Duration::from_secs(60))
                .is_empty()
        );

        let summary = registry.answer("q_1", "A".to_string()).unwrap();
        assert_eq!(summary.answer, "A");
        assert_eq!(waiter.await.unwrap().as_deref(), Some("A"));
        assert_eq!(registry.pending_count(), 0);

        let row = registry.store.get_question("q_1").await.unwrap().unwrap();
        assert_eq!(row.status, "answered");
        assert!(row.answer_json.unwrap().contains("\"A\""));
    }

    #[test]
    fn answering_unknown_id_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let db = wc_store::Db::open(&dir.path().join("t.db")).unwrap();
        db.run_sync(wc_store::migrations::apply).unwrap();
        let registry = QuestionRegistry::new(Arc::new(SqliteStore::new(db)));
        let error = registry.answer("nope", "x".into()).unwrap_err();
        assert_eq!(error, AnswerError::NotFound);
        let api: wc_core::ApiError = error.into();
        assert_eq!(api.code, wc_core::ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn cancel_for_session_unblocks_waiter_with_none() {
        let (registry, _dir) = registry().await;
        let waiter = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.ask(request("q_2")).await })
        };
        for _ in 0..100 {
            if registry.pending_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(registry.cancel_for_session("s_1"), 1);
        assert_eq!(waiter.await.unwrap(), None, "取消后应返回未回答");
    }
}
