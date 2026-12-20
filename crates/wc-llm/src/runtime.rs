//! `ModelRuntime`：角色解析、降级链、调用（流式 / JSON / 文本）与熔断（§4.2 / §4.3）。
//!
//! 不碰数据库：profile、密钥（已解密的明文只在内存里走）、绑定由调用方组装好传进来。

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use serde::de::DeserializeOwned;

use wc_core::profile::ModelProfile;
use wc_core::profile::Protocol;
use wc_core::roles::{Role, RoleBinding, RoleChain, resolve_chain};

use crate::error::LlmError;
use crate::recorder::{LlmRecord, LlmRecorder};
use crate::types::{
    AssistantEvent, ChatMessage, ChatRequest, Provider, ProviderStream, ToolCallAccumulator, Usage,
};

/// 连续失败多少次熔断（§4.7.3）。
const CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
/// 熔断持续时间。
const CIRCUIT_OPEN_FOR: Duration = Duration::from_secs(60);

/// 一个可用 profile 及其 Provider。
pub struct ProfileHandle {
    pub profile: ModelProfile,
    pub provider: Arc<dyn Provider>,
}

impl ProfileHandle {
    pub fn new(profile: ModelProfile, provider: Arc<dyn Provider>) -> Self {
        Self { profile, provider }
    }
}

/// 一次角色调用的元信息（写用量台账 / 发通道事件用）。
#[derive(Debug, Clone, PartialEq)]
pub struct CallMeta {
    pub role: Role,
    pub profile: String,
    pub model: String,
    pub is_local: bool,
    pub usage: Usage,
    /// 降级过程中被跳过/失败的 profile 名（按发生顺序）。
    pub fallbacks: Vec<String>,
}

/// 带元信息的流式结果。
pub struct RoleStream {
    pub meta_role: Role,
    pub profile: String,
    pub model: String,
    pub is_local: bool,
    pub fallbacks: Vec<String>,
    pub stream: ProviderStream,
}

impl RoleStream {
    /// 消费前的元信息快照（usage 还不知道）。
    pub fn meta(&self, usage: Usage) -> CallMeta {
        CallMeta {
            role: self.meta_role,
            profile: self.profile.clone(),
            model: self.model.clone(),
            is_local: self.is_local,
            usage,
            fallbacks: self.fallbacks.clone(),
        }
    }
}

#[derive(Debug, Default)]
struct Circuit {
    failures: u32,
    open_until: Option<Instant>,
}

/// 多角色模型运行时。
pub struct ModelRuntime {
    handles: BTreeMap<String, ProfileHandle>,
    bindings: Vec<RoleBinding>,
    active: Option<String>,
    available: Vec<String>,
    circuits: Mutex<HashMap<String, Circuit>>,
    recorder: Option<Arc<dyn LlmRecorder>>,
}

impl ModelRuntime {
    /// 直接用现成的 Provider 组装（测试与注入用）。
    pub fn new(
        handles: Vec<ProfileHandle>,
        bindings: Vec<RoleBinding>,
        active: Option<String>,
    ) -> Self {
        let mut map = BTreeMap::new();
        let mut available = Vec::new();
        for handle in handles {
            if handle.profile.enabled {
                available.push(handle.profile.name.clone());
            }
            map.insert(handle.profile.name.to_ascii_lowercase(), handle);
        }
        Self {
            handles: map,
            bindings,
            active,
            available,
            circuits: Mutex::new(HashMap::new()),
            recorder: None,
        }
    }

    /// 挂上一个模型调用记录器（创建后末挂者为准）。
    pub fn set_recorder(&mut self, recorder: Option<Arc<dyn LlmRecorder>>) {
        self.recorder = recorder;
    }

    /// 登记当前 run 上下文（转交给记录器）。
    pub fn set_run_context(&self, run_id: Option<&str>, subagent_id: Option<&str>) {
        if let Some(recorder) = &self.recorder {
            recorder.set_run(run_id, subagent_id);
        }
    }

    /// 取出已挂的记录器（用于包装直连 Provider 的调用方，如 executor）。
    pub fn recorder(&self) -> Option<Arc<dyn LlmRecorder>> {
        self.recorder.clone()
    }

    /// 由 profile 列表 + 已解密的密钥构造（`keys` 按 profile id 索引）。
    pub fn from_profiles(
        profiles: Vec<ModelProfile>,
        keys: &HashMap<i64, Option<String>>,
        bindings: Vec<RoleBinding>,
        active: Option<String>,
    ) -> Result<Self, LlmError> {
        let mut handles = Vec::new();
        for profile in profiles {
            let key = keys.get(&profile.id).cloned().flatten();
            let provider = crate::runtime::build_provider(&profile, key)?;
            handles.push(ProfileHandle::new(profile, provider));
        }
        Ok(Self::new(handles, bindings, active))
    }

    /// 可用（存在且启用）的 profile 名。
    pub fn available_profiles(&self) -> &[String] {
        &self.available
    }

    /// 某角色的降级链（含 missing / truncated 诊断）。
    pub fn chain(&self, role: Role) -> RoleChain {
        resolve_chain(
            role,
            &self.bindings,
            self.active.as_deref(),
            &self.available,
        )
    }

    /// 角色是否有可用目标。
    pub fn has_role(&self, role: Role) -> bool {
        !self.chain(role).is_empty()
    }

    /// 该角色是否有**显式绑定**（不是靠 executor / 激活 profile 兜底来的）。
    ///
    /// 用于「没配 planner 就不要生成计划」这类判定。
    pub fn is_explicitly_bound(&self, role: Role) -> bool {
        self.bindings
            .iter()
            .any(|binding| binding.role == role && !binding.profile.trim().is_empty())
    }

    /// 取某个 profile 的 Provider（按名字，大小写不敏感）。
    pub fn provider_named(&self, name: &str) -> Option<Arc<dyn Provider>> {
        self.handles
            .get(&name.to_ascii_lowercase())
            .map(|handle| handle.provider.clone())
    }

    /// 取某个 profile。
    pub fn profile_named(&self, name: &str) -> Option<&ModelProfile> {
        self.handles
            .get(&name.to_ascii_lowercase())
            .map(|handle| &handle.profile)
    }

    /// executor 链头的 Provider（M1 的单模型路径等价物）。
    pub fn executor_provider(&self) -> Option<Arc<dyn Provider>> {
        let chain = self.chain(Role::Executor);
        let target = chain.targets.first()?;
        self.provider_named(&target.profile)
    }

    /// executor 链头的 profile。
    pub fn executor_profile(&self) -> Option<&ModelProfile> {
        let chain = self.chain(Role::Executor);
        let target = chain.targets.first()?;
        self.profile_named(&target.profile)
    }

    // ---------------- 熔断 ----------------

    fn circuit_open(&self, profile: &str) -> bool {
        let Ok(circuits) = self.circuits.lock() else {
            return false;
        };
        circuits
            .get(&profile.to_ascii_lowercase())
            .and_then(|circuit| circuit.open_until)
            .is_some_and(|until| until > Instant::now())
    }

    fn record_success(&self, profile: &str) {
        if let Ok(mut circuits) = self.circuits.lock() {
            circuits.remove(&profile.to_ascii_lowercase());
        }
    }

    fn record_failure(&self, profile: &str) {
        if let Ok(mut circuits) = self.circuits.lock() {
            let entry = circuits.entry(profile.to_ascii_lowercase()).or_default();
            entry.failures += 1;
            if entry.failures >= CIRCUIT_FAILURE_THRESHOLD {
                entry.open_until = Some(Instant::now() + CIRCUIT_OPEN_FOR);
            }
        }
    }

    // ---------------- 调用 ----------------

    /// 走降级链的流式调用（首字节之前的失败会换下一个 profile）。
    pub async fn stream(&self, role: Role, request: ChatRequest) -> Result<RoleStream, LlmError> {
        self.stream_skipping(role, request, &[]).await
    }

    /// 同 [`Self::stream`]，但跳过 `skip` 里的 profile（契约校验不过时升级到下一跳用）。
    pub async fn stream_skipping(
        &self,
        role: Role,
        request: ChatRequest,
        skip: &[String],
    ) -> Result<RoleStream, LlmError> {
        let chain = self.chain(role);
        if chain.is_empty() {
            return Err(LlmError::Config(format!(
                "角色 {role} 没有可用的模型 profile（请在设置里绑定并激活一个 profile）"
            )));
        }
        let mut fallbacks: Vec<String> = Vec::new();
        let mut last_error: Option<LlmError> = None;

        for target in &chain.targets {
            if skip
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&target.profile))
            {
                continue;
            }
            if self.circuit_open(&target.profile) {
                fallbacks.push(format!("{}（熔断中）", target.profile));
                continue;
            }
            let Some(handle) = self.handles.get(&target.profile.to_ascii_lowercase()) else {
                fallbacks.push(target.profile.clone());
                continue;
            };
            let request = self.request_for(&target.profile, &handle.profile, &request, target);
            let request_snapshot = record_request(&request);
            let started = Instant::now();
            match handle.provider.stream(request).await {
                Ok(stream) => {
                    self.record_success(&target.profile);
                    let stream = wrap_stream_with_recorder(
                        stream,
                        self.recorder.clone(),
                        StreamRecordMeta {
                            role: role.as_str().to_string(),
                            profile: handle.profile.name.clone(),
                            model: handle.profile.model.clone(),
                            request: request_snapshot,
                            started,
                        },
                    );
                    return Ok(RoleStream {
                        meta_role: role,
                        profile: handle.profile.name.clone(),
                        model: handle.profile.model.clone(),
                        is_local: handle.profile.is_local(),
                        fallbacks,
                        stream,
                    });
                }
                Err(error) => {
                    if let Some(recorder) = &self.recorder {
                        recorder.record(LlmRecord {
                            role: role.as_str().to_string(),
                            profile: handle.profile.name.clone(),
                            model: handle.profile.model.clone(),
                            request: request_snapshot,
                            response_text: String::new(),
                            tool_calls: serde_json::Value::Array(Vec::new()),
                            input_tokens: 0,
                            output_tokens: 0,
                            duration_ms: started.elapsed().as_millis() as u64,
                            status: "error".to_string(),
                            error: Some(error.summary()),
                        });
                    }
                    tracing::warn!(
                        role = %role,
                        profile = %handle.profile.name,
                        %error,
                        "角色调用失败，尝试降级链的下一跳"
                    );
                    self.record_failure(&target.profile);
                    fallbacks.push(target.profile.clone());
                    last_error = Some(error);
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| LlmError::Config(format!("角色 {role} 的降级链全部不可用"))))
    }

    /// 把角色覆盖参数 + profile 的模型名套到请求上。
    fn request_for(
        &self,
        target_profile: &str,
        profile: &ModelProfile,
        request: &ChatRequest,
        target: &wc_core::roles::RoleTarget,
    ) -> ChatRequest {
        let _ = target_profile;
        ChatRequest {
            model: profile.model.clone(),
            temperature: target
                .temperature
                .or(request.temperature)
                .or(profile.temperature),
            max_output: target
                .max_output
                .or(request.max_output)
                .or(profile.max_output),
            thinking: target
                .thinking
                .clone()
                .or_else(|| request.thinking.clone())
                .or_else(|| profile.thinking.clone()),
            messages: request.messages.clone(),
            tools: request.tools.clone(),
        }
    }

    /// 文本补全（非流式聚合）：用于 compactor / digest / planner / judge / memory 角色。
    pub async fn complete_text(
        &self,
        role: Role,
        messages: Vec<ChatMessage>,
        max_output: Option<u32>,
    ) -> Result<(String, CallMeta), LlmError> {
        let request = ChatRequest {
            messages,
            max_output,
            ..ChatRequest::default()
        };
        let mut stream = self.stream(role, request).await?;
        let mut text = String::new();
        let mut usage = Usage::default();
        while let Some(item) = stream.stream.next().await {
            match item? {
                AssistantEvent::TextDelta(delta) => text.push_str(&delta),
                AssistantEvent::Usage(reported) => usage = reported,
                _ => {}
            }
        }
        Ok((text, stream.meta(usage)))
    }

    /// JSON 补全：提取围栏 → 解析 → schema 校验 → 修复重试 1 次 → 再失败换下一个 profile。
    pub async fn complete_json<T: DeserializeOwned>(
        &self,
        role: Role,
        system: &str,
        user: &str,
        max_output: Option<u32>,
    ) -> Result<(T, CallMeta), LlmError> {
        self.complete_json_messages(
            role,
            vec![ChatMessage::system(system), ChatMessage::user(user)],
            max_output,
            &[],
        )
        .await
    }

    /// 同 [`Self::complete_json`]，但额外跑一个调用方校验器（校验不过也走修复重试与升级）。
    pub async fn complete_json_validated<T: DeserializeOwned>(
        &self,
        role: Role,
        system: &str,
        user: &str,
        max_output: Option<u32>,
        validate: impl Fn(&T) -> Result<(), String> + Send + Sync,
    ) -> Result<(T, CallMeta), LlmError> {
        self.complete_json_inner(
            role,
            vec![ChatMessage::system(system), ChatMessage::user(user)],
            max_output,
            &[],
            &validate,
        )
        .await
    }

    /// 同 [`Self::complete_json`]，但调用方自备消息与要跳过的 profile。
    pub async fn complete_json_messages<T: DeserializeOwned>(
        &self,
        role: Role,
        messages: Vec<ChatMessage>,
        max_output: Option<u32>,
        skip: &[String],
    ) -> Result<(T, CallMeta), LlmError> {
        self.complete_json_inner(role, messages, max_output, skip, &|_| Ok(()))
            .await
    }

    async fn complete_json_inner<T: DeserializeOwned>(
        &self,
        role: Role,
        messages: Vec<ChatMessage>,
        max_output: Option<u32>,
        skip: &[String],
        validate: &(dyn Fn(&T) -> Result<(), String> + Send + Sync),
    ) -> Result<(T, CallMeta), LlmError> {
        let chain = self.chain(role);
        if chain.is_empty() {
            return Err(LlmError::Config(format!(
                "角色 {role} 没有可用的模型 profile"
            )));
        }
        let mut fallbacks: Vec<String> = Vec::new();
        let mut last_error: Option<LlmError> = None;

        for target in &chain.targets {
            if skip
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&target.profile))
            {
                fallbacks.push(target.profile.clone());
                continue;
            }
            if self.circuit_open(&target.profile) {
                fallbacks.push(format!("{}（熔断中）", target.profile));
                continue;
            }
            let Some(handle) = self.handles.get(&target.profile.to_ascii_lowercase()) else {
                fallbacks.push(target.profile.clone());
                continue;
            };
            let mut messages = messages.clone();
            for attempt in 0..2 {
                let request = self.request_for(
                    &target.profile,
                    &handle.profile,
                    &ChatRequest {
                        messages: messages.clone(),
                        max_output,
                        ..ChatRequest::default()
                    },
                    target,
                );
                let request_snapshot = record_request(&request);
                let started = Instant::now();
                let mut stream = match handle.provider.stream(request).await {
                    Ok(stream) => stream,
                    Err(error) => {
                        if let Some(recorder) = &self.recorder {
                            recorder.record(LlmRecord {
                                role: role.as_str().to_string(),
                                profile: handle.profile.name.clone(),
                                model: handle.profile.model.clone(),
                                request: request_snapshot,
                                response_text: String::new(),
                                tool_calls: serde_json::Value::Array(Vec::new()),
                                input_tokens: 0,
                                output_tokens: 0,
                                duration_ms: started.elapsed().as_millis() as u64,
                                status: "error".to_string(),
                                error: Some(error.summary()),
                            });
                        }
                        self.record_failure(&target.profile);
                        fallbacks.push(target.profile.clone());
                        last_error = Some(error);
                        break; // 换下一个 profile
                    }
                };
                let mut text = String::new();
                let mut usage = Usage::default();
                let mut stream_error: Option<LlmError> = None;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(AssistantEvent::TextDelta(delta)) => text.push_str(&delta),
                        Ok(AssistantEvent::Usage(reported)) => usage = reported,
                        Ok(_) => {}
                        Err(error) => {
                            stream_error = Some(error);
                            break;
                        }
                    }
                }
                if let Some(recorder) = &self.recorder {
                    recorder.record(LlmRecord {
                        role: role.as_str().to_string(),
                        profile: handle.profile.name.clone(),
                        model: handle.profile.model.clone(),
                        request: request_snapshot,
                        response_text: text.clone(),
                        tool_calls: serde_json::Value::Array(Vec::new()),
                        input_tokens: usage.input,
                        output_tokens: usage.output,
                        duration_ms: started.elapsed().as_millis() as u64,
                        status: if stream_error.is_some() {
                            "error"
                        } else {
                            "ok"
                        }
                        .to_string(),
                        error: stream_error.as_ref().map(LlmError::summary),
                    });
                }
                if let Some(error) = stream_error {
                    self.record_failure(&target.profile);
                    fallbacks.push(target.profile.clone());
                    last_error = Some(error);
                    break;
                }

                let parsed =
                    parse_json_lenient::<T>(&text).and_then(|value| match validate(&value) {
                        Ok(()) => Ok(value),
                        Err(message) => Err(LlmError::JsonInvalid(message)),
                    });
                match parsed {
                    Ok(value) => {
                        self.record_success(&target.profile);
                        return Ok((
                            value,
                            CallMeta {
                                role,
                                profile: handle.profile.name.clone(),
                                model: handle.profile.model.clone(),
                                is_local: handle.profile.is_local(),
                                usage,
                                fallbacks,
                            },
                        ));
                    }
                    Err(error) => {
                        let message = error.summary();
                        tracing::warn!(
                            role = %role,
                            profile = %handle.profile.name,
                            attempt,
                            "模型输出不是合法 JSON，准备修复重试"
                        );
                        if attempt == 0 {
                            messages.push(ChatMessage::assistant(text.clone()));
                            messages.push(ChatMessage::user(format!(
                                "上一次输出不是合法 JSON（{message}）。只输出 JSON，不要解释，不要代码围栏。"
                            )));
                        } else {
                            last_error = Some(LlmError::JsonRepairFailed(message));
                            fallbacks.push(target.profile.clone());
                            self.record_failure(&target.profile);
                        }
                    }
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| LlmError::Config(format!("角色 {role} 的 JSON 调用全部失败"))))
    }
}

/// 把 `ChatRequest` 抓成可落库的 JSON 快照。
fn record_request(request: &ChatRequest) -> serde_json::Value {
    serde_json::json!({
        "model": request.model,
        "temperature": request.temperature,
        "max_output": request.max_output,
        "thinking": request.thinking,
        "messages": request.messages,
        "tools": request.tools,
    })
}

/// 包装一个 Provider：把每次 `stream` 调用（成功/失败）记到给定角色名下。
pub fn recording_provider(
    inner: Arc<dyn Provider>,
    recorder: Arc<dyn LlmRecorder>,
    role: Role,
    profile: &str,
    model: &str,
) -> Arc<dyn Provider> {
    Arc::new(RecordingProvider {
        inner,
        recorder,
        role,
        profile: profile.to_string(),
        model: model.to_string(),
    })
}

struct RecordingProvider {
    inner: Arc<dyn Provider>,
    recorder: Arc<dyn LlmRecorder>,
    role: Role,
    profile: String,
    model: String,
}

#[async_trait]
impl Provider for RecordingProvider {
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError> {
        let snapshot = record_request(&request);
        let started = Instant::now();
        match self.inner.stream(request).await {
            Ok(stream) => Ok(wrap_stream_with_recorder(
                stream,
                Some(self.recorder.clone()),
                StreamRecordMeta {
                    role: self.role.as_str().to_string(),
                    profile: self.profile.clone(),
                    model: self.model.clone(),
                    request: snapshot,
                    started,
                },
            )),
            Err(error) => {
                self.recorder.record(LlmRecord {
                    role: self.role.as_str().to_string(),
                    profile: self.profile.clone(),
                    model: self.model.clone(),
                    request: snapshot,
                    response_text: String::new(),
                    tool_calls: serde_json::Value::Array(Vec::new()),
                    input_tokens: 0,
                    output_tokens: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    status: "error".to_string(),
                    error: Some(error.summary()),
                });
                Err(error)
            }
        }
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// 流式调用的记录上下文。
struct StreamRecordMeta {
    role: String,
    profile: String,
    model: String,
    request: serde_json::Value,
    started: Instant,
}

/// 流式调用累积的响应状态。
#[derive(Default)]
struct StreamCapture {
    text: String,
    tool_calls: ToolCallAccumulator,
    usage: Usage,
    error: Option<LlmError>,
    forced_status: Option<&'static str>,
    done: bool,
}

impl StreamCapture {
    fn take_record(&mut self, meta: &StreamRecordMeta) -> Option<LlmRecord> {
        if self.done {
            return None;
        }
        self.done = true;
        let calls = std::mem::take(&mut self.tool_calls).finish();
        let status = if self.error.is_some() {
            "error"
        } else {
            self.forced_status.unwrap_or("ok")
        };
        Some(LlmRecord {
            role: meta.role.clone(),
            profile: meta.profile.clone(),
            model: meta.model.clone(),
            request: meta.request.clone(),
            response_text: self.text.clone(),
            tool_calls: serde_json::to_value(calls).unwrap_or_else(|_| serde_json::json!([])),
            input_tokens: self.usage.input,
            output_tokens: self.usage.output,
            duration_ms: meta.started.elapsed().as_millis() as u64,
            status: status.to_string(),
            error: self.error.as_ref().map(LlmError::summary),
        })
    }
}

/// 包装 ProviderStream：转发事件的同时累积文本/工具调用/用量，流结束/报错/提前丢弃时回调记录器。
fn wrap_stream_with_recorder(
    stream: ProviderStream,
    recorder: Option<Arc<dyn LlmRecorder>>,
    meta: StreamRecordMeta,
) -> ProviderStream {
    let Some(recorder) = recorder else {
        return stream;
    };
    Box::pin(RecordingStream {
        inner: stream,
        recorder,
        meta,
        capture: StreamCapture::default(),
    })
}

struct RecordingStream {
    inner: ProviderStream,
    recorder: Arc<dyn LlmRecorder>,
    meta: StreamRecordMeta,
    capture: StreamCapture,
}

impl Stream for RecordingStream {
    type Item = Result<AssistantEvent, LlmError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(event))) => {
                match &event {
                    AssistantEvent::TextDelta(delta) => this.capture.text.push_str(delta),
                    AssistantEvent::Usage(usage) => this.capture.usage = *usage,
                    AssistantEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => {
                        this.capture.tool_calls.apply(
                            *index,
                            id.as_deref(),
                            name.as_deref(),
                            arguments_delta,
                        );
                    }
                    _ => {}
                }
                Poll::Ready(Some(Ok(event)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.capture.error = Some(error.clone());
                // 调用方遇到 Err 通常直接 break/提前返回，不等 None；这里立即落记录。
                if let Some(record) = this.capture.take_record(&this.meta) {
                    this.recorder.record(record);
                }
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                if let Some(record) = this.capture.take_record(&this.meta) {
                    this.recorder.record(record);
                }
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for RecordingStream {
    fn drop(&mut self) {
        // 取消/提前丢弃流时，尽量把已收到的半截响应也落一条记录。
        if !self.capture.done {
            if self.capture.error.is_none() {
                self.capture.forced_status = Some("cancelled");
            }
            if let Some(record) = self.capture.take_record(&self.meta) {
                self.recorder.record(record);
            }
        }
    }
}

/// 宽松 JSON 解析：剥掉代码围栏、截取第一个 `{`/`[` 到最后一个 `}`/`]`。
pub fn parse_json_lenient<T: DeserializeOwned>(text: &str) -> Result<T, LlmError> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<T>(trimmed) {
        return Ok(value);
    }
    // 代码围栏 ```json ... ```
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let after = after.strip_prefix("json").unwrap_or(after);
        if let Some(end) = after.find("```") {
            let inner = after[..end].trim();
            if let Ok(value) = serde_json::from_str::<T>(inner) {
                return Ok(value);
            }
        }
    }
    // 从第一个 { 或 [ 到最后一个 } 或 ]
    let first = trimmed
        .find(['{', '['])
        .ok_or_else(|| LlmError::JsonInvalid(format!("输出里没有 JSON: {}", preview(trimmed))))?;
    let last = trimmed.rfind(['}', ']']).ok_or_else(|| {
        LlmError::JsonInvalid(format!("输出里没有 JSON 结束符: {}", preview(trimmed)))
    })?;
    if last <= first {
        return Err(LlmError::JsonInvalid(format!(
            "JSON 区间不合法: {}",
            preview(trimmed)
        )));
    }
    let slice = &trimmed[first..=last];
    serde_json::from_str::<T>(slice)
        .map_err(|error| LlmError::JsonInvalid(format!("JSON 解析失败: {error}")))
}

fn preview(text: &str) -> String {
    let cleaned: String = text.chars().take(120).collect();
    cleaned.replace('\n', " ")
}

/// 从 `Value` 里读 usage（测试/兼容用）。
pub fn usage_from_event(event: &AssistantEvent) -> Option<Usage> {
    match event {
        AssistantEvent::Usage(usage) => Some(*usage),
        _ => None,
    }
}

/// 把模型名解析回协议（诊断用）。
pub fn protocol_of(profile: &ModelProfile) -> Protocol {
    profile.protocol
}

/// 按 profile 构造 Provider（四协议均已实现）。
pub fn build_provider(
    profile: &ModelProfile,
    api_key: Option<String>,
) -> Result<Arc<dyn Provider>, LlmError> {
    match profile.protocol {
        Protocol::OpenAi => Ok(Arc::new(crate::openai::OpenAiProvider::new(
            profile, api_key,
        )?)),
        Protocol::Anthropic => Ok(Arc::new(crate::anthropic::AnthropicProvider::new(
            profile, api_key,
        )?)),
        Protocol::Google => Ok(Arc::new(crate::google::GoogleProvider::new(
            profile, api_key,
        )?)),
        Protocol::Bedrock => Ok(Arc::new(crate::bedrock::BedrockProvider::new(
            profile, api_key,
        )?)),
    }
}

/// 连通性测试结果（`POST /api/model-profiles/{id}/test` 的响应体）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestReport {
    pub ok: bool,
    pub model: String,
    /// 从发出请求到流结束的总耗时（毫秒）。
    pub latency_ms: u64,
    /// 首字节（首个事件）耗时；本地 prefill 基准就看它。
    pub first_byte_ms: Option<u64>,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

impl TestReport {
    fn failure(model: &str, latency_ms: u64, error: &LlmError) -> Self {
        Self {
            ok: false,
            model: model.to_string(),
            latency_ms,
            first_byte_ms: None,
            error: Some(error.summary()),
            error_code: Some(error.code().as_str().to_string()),
        }
    }
}

/// 发一条极小请求验证「连通 + 能出流」。
pub async fn test_connectivity(provider: &Arc<dyn Provider>, model: &str) -> TestReport {
    let started = Instant::now();
    let request = ChatRequest {
        model: model.to_string(),
        messages: vec![ChatMessage::user("ping")],
        tools: Vec::new(),
        temperature: Some(0.0),
        max_output: Some(16),
        thinking: None,
    };

    let mut stream = match provider.stream(request).await {
        Ok(stream) => stream,
        Err(error) => {
            return TestReport::failure(model, started.elapsed().as_millis() as u64, &error);
        }
    };

    let mut first_byte_ms = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(_) => {
                if first_byte_ms.is_none() {
                    first_byte_ms = Some(started.elapsed().as_millis() as u64);
                }
            }
            Err(error) => {
                return TestReport::failure(model, started.elapsed().as_millis() as u64, &error);
            }
        }
    }

    TestReport {
        ok: true,
        model: model.to_string(),
        latency_ms: started.elapsed().as_millis() as u64,
        first_byte_ms,
        error: None,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeProvider, FakeReply};
    use crate::types::ToolCallAccumulator;
    use serde::Deserialize;

    fn profile(name: &str, model: &str, local: bool) -> ModelProfile {
        ModelProfile {
            id: if local { 1 } else { 2 },
            name: name.into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: if local {
                "http://127.0.0.1:8080/v1".into()
            } else {
                "https://api.example.com/v1".into()
            },
            model: model.into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(if local { 32_000 } else { 128_000 }),
            model_max_context: Some(128_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: wc_core::profile::Caps {
                cache: wc_core::profile::CacheMode::Automatic,
                ..wc_core::profile::Caps::default()
            },
            enabled: true,
        }
    }

    fn binding(role: Role, profile: &str, fallbacks: &[&str]) -> RoleBinding {
        RoleBinding {
            role,
            profile: profile.to_string(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: fallbacks.iter().map(|name| name.to_string()).collect(),
        }
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Simple {
        answer: String,
    }

    #[test]
    fn explicit_binding_is_distinguished_from_fallback() {
        let runtime = ModelRuntime::new(
            vec![ProfileHandle::new(
                profile("exec", "exec-model", false),
                Arc::new(FakeProvider::new("exec-model", vec![])),
            )],
            vec![binding(Role::Executor, "exec", &[])],
            Some("exec".into()),
        );
        assert!(runtime.is_explicitly_bound(Role::Executor));
        assert!(!runtime.is_explicitly_bound(Role::Planner));
        // 但降级链仍能给 planner 一个目标（兜底到 executor）
        assert!(runtime.has_role(Role::Planner));
    }

    #[test]
    fn chain_resolution_falls_back_to_executor_then_active() {
        let runtime = ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("pro", "pro-model", false),
                    Arc::new(FakeProvider::new("pro-model", vec![])),
                ),
                ProfileHandle::new(
                    profile("exec", "exec-model", false),
                    Arc::new(FakeProvider::new("exec-model", vec![])),
                ),
            ],
            vec![binding(Role::Executor, "exec", &[])],
            Some("exec".into()),
        );
        let chain = runtime.chain(Role::Compactor);
        assert_eq!(
            chain
                .targets
                .iter()
                .map(|target| target.profile.as_str())
                .collect::<Vec<_>>(),
            vec!["exec"]
        );
        assert!(runtime.has_role(Role::Executor));
        assert_eq!(runtime.executor_profile().unwrap().name, "exec");
    }

    #[tokio::test]
    async fn role_call_uses_its_own_profile_and_model_name() {
        let compactor = Arc::new(FakeProvider::new(
            "cheap-model",
            vec![FakeReply::text("summary")],
        ));
        let executor = Arc::new(FakeProvider::new(
            "pro-model",
            vec![FakeReply::text("answer")],
        ));
        let runtime = ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("cheap", "cheap-model", true),
                    compactor.clone() as Arc<dyn Provider>,
                ),
                ProfileHandle::new(
                    profile("pro", "pro-model", false),
                    executor.clone() as Arc<dyn Provider>,
                ),
            ],
            vec![
                binding(Role::Executor, "pro", &[]),
                binding(Role::Compactor, "cheap", &["pro"]),
            ],
            Some("exec".into()),
        );

        let (text, meta) = runtime
            .complete_text(
                Role::Compactor,
                vec![ChatMessage::user("summarize")],
                Some(512),
            )
            .await
            .unwrap();
        assert_eq!(text, "summary");
        assert_eq!(meta.profile, "cheap");
        assert_eq!(meta.model, "cheap-model");
        assert!(meta.is_local);
        assert!(meta.fallbacks.is_empty());
        assert_eq!(compactor.calls().len(), 1);
        assert_eq!(compactor.calls()[0].model, "cheap-model");
        assert_eq!(executor.calls().len(), 0, "不应打扰 executor");

        // executor 走自己的 profile
        let (_text, meta) = runtime
            .complete_text(Role::Executor, vec![ChatMessage::user("hi")], None)
            .await
            .unwrap();
        assert_eq!(meta.profile, "pro");
        assert!(!meta.is_local);
    }

    #[tokio::test]
    async fn failed_profile_falls_back_to_next_in_chain() {
        let failing = Arc::new(FakeProvider::new(
            "cheap-model",
            vec![FakeReply::Error(LlmError::Transient("down".into()))],
        ));
        let backup = Arc::new(FakeProvider::new(
            "pro-model",
            vec![FakeReply::text("from backup")],
        ));
        let runtime = ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("cheap", "cheap-model", true),
                    failing as Arc<dyn Provider>,
                ),
                ProfileHandle::new(
                    profile("pro", "pro-model", false),
                    backup as Arc<dyn Provider>,
                ),
            ],
            vec![
                binding(Role::Executor, "pro", &[]),
                binding(Role::Compactor, "cheap", &["pro"]),
            ],
            None,
        );

        let (text, meta) = runtime
            .complete_text(Role::Compactor, vec![ChatMessage::user("x")], None)
            .await
            .unwrap();
        assert_eq!(text, "from backup");
        assert_eq!(meta.profile, "pro");
        assert_eq!(meta.fallbacks, vec!["cheap".to_string()]);
    }

    #[tokio::test]
    async fn circuit_breaker_skips_a_repeatedly_failing_profile() {
        let failing = Arc::new(FakeProvider::new(
            "cheap-model",
            vec![
                FakeReply::Error(LlmError::Transient("down".into())),
                FakeReply::Error(LlmError::Transient("down".into())),
                FakeReply::Error(LlmError::Transient("down".into())),
            ],
        ));
        let backup = Arc::new(FakeProvider::new(
            "pro-model",
            vec![
                FakeReply::text("b1"),
                FakeReply::text("b2"),
                FakeReply::text("b3"),
                FakeReply::text("b4"),
            ],
        ));
        let runtime = ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("cheap", "cheap-model", true),
                    failing.clone() as Arc<dyn Provider>,
                ),
                ProfileHandle::new(
                    profile("pro", "pro-model", false),
                    backup.clone() as Arc<dyn Provider>,
                ),
            ],
            vec![
                binding(Role::Executor, "pro", &[]),
                binding(Role::Compactor, "cheap", &["pro"]),
            ],
            None,
        );

        for _ in 0..3 {
            let (text, _) = runtime
                .complete_text(Role::Compactor, vec![ChatMessage::user("x")], None)
                .await
                .unwrap();
            assert!(text.starts_with('b'));
        }
        assert_eq!(failing.calls().len(), 3, "三次失败后应熔断");

        // 第四次：直接跳到 backup，不再打 cheap
        let (_, meta) = runtime
            .complete_text(Role::Compactor, vec![ChatMessage::user("x")], None)
            .await
            .unwrap();
        assert_eq!(failing.calls().len(), 3, "熔断期间不应再调用失败的 profile");
        assert!(
            meta.fallbacks.iter().any(|name| name.contains("熔断中")),
            "{:?}",
            meta.fallbacks
        );
    }

    #[tokio::test]
    async fn complete_json_parses_fenced_output() {
        let provider = Arc::new(FakeProvider::new(
            "pro-model",
            vec![FakeReply::text("```json\n{\"answer\":\"42\"}\n```")],
        ));
        let runtime = ModelRuntime::new(
            vec![ProfileHandle::new(
                profile("pro", "pro-model", false),
                provider,
            )],
            vec![binding(Role::Planner, "pro", &[])],
            Some("pro".into()),
        );
        let (value, meta) = runtime
            .complete_json::<Simple>(Role::Planner, "sys", "give me json", None)
            .await
            .unwrap();
        assert_eq!(
            value,
            Simple {
                answer: "42".into()
            }
        );
        assert_eq!(meta.role, Role::Planner);
    }

    #[tokio::test]
    async fn complete_json_repairs_once_then_falls_back_to_next_profile() {
        let planner = Arc::new(FakeProvider::new(
            "planner-model",
            vec![
                FakeReply::text("not json at all"),
                FakeReply::text("still not json"),
            ],
        ));
        let backup = Arc::new(FakeProvider::new(
            "backup-model",
            vec![FakeReply::text("{\"answer\":\"ok\"}")],
        ));
        let runtime = ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("planner", "planner-model", false),
                    planner.clone() as Arc<dyn Provider>,
                ),
                ProfileHandle::new(
                    profile("backup", "backup-model", false),
                    backup.clone() as Arc<dyn Provider>,
                ),
            ],
            vec![binding(Role::Planner, "planner", &["backup"])],
            None,
        );

        let (value, meta) = runtime
            .complete_json::<Simple>(Role::Planner, "sys", "u", None)
            .await
            .unwrap();
        assert_eq!(value.answer, "ok");
        assert_eq!(meta.profile, "backup");
        assert_eq!(planner.calls().len(), 2, "原始 + 一次修复重试");
        assert_eq!(backup.calls().len(), 1);
        // 修复请求里应带上一轮的坏输出与纠错提示
        let repair_messages = &planner.calls()[1].messages;
        assert!(
            repair_messages
                .iter()
                .any(|message| message.content.contains("不是合法 JSON")),
            "{repair_messages:?}"
        );
    }

    #[tokio::test]
    async fn complete_json_reports_repair_failure_when_nothing_parses() {
        let planner = Arc::new(FakeProvider::new(
            "planner-model",
            vec![FakeReply::text("nope"), FakeReply::text("nope again")],
        ));
        let runtime = ModelRuntime::new(
            vec![ProfileHandle::new(
                profile("planner", "planner-model", false),
                planner,
            )],
            vec![binding(Role::Planner, "planner", &[])],
            None,
        );
        let error = runtime
            .complete_json::<Simple>(Role::Planner, "sys", "u", None)
            .await
            .expect_err("应失败");
        assert!(
            matches!(
                error,
                LlmError::JsonRepairFailed(_) | LlmError::JsonInvalid(_)
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn streaming_respects_role_overrides_and_returns_meta() {
        let provider = Arc::new(FakeProvider::new(
            "pro-model",
            vec![FakeReply::Events(vec![
                AssistantEvent::TextDelta("hi".into()),
                AssistantEvent::Usage(Usage {
                    input: 10,
                    output: 2,
                    cache_read: 0,
                }),
            ])],
        ));
        let mut planner_binding = binding(Role::Planner, "pro", &[]);
        planner_binding.temperature = Some(0.0);
        planner_binding.max_output = Some(2048);
        planner_binding.thinking = Some("high".into());
        let runtime = ModelRuntime::new(
            vec![ProfileHandle::new(
                profile("pro", "pro-model", false),
                provider.clone() as Arc<dyn Provider>,
            )],
            vec![binding(Role::Executor, "pro", &[]), planner_binding],
            None,
        );

        let mut stream = runtime
            .stream(
                Role::Planner,
                ChatRequest {
                    messages: vec![ChatMessage::user("plan")],
                    ..ChatRequest::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(stream.profile, "pro");
        let mut accumulator = ToolCallAccumulator::new();
        let mut usage = Usage::default();
        while let Some(item) = stream.stream.next().await {
            match item.unwrap() {
                AssistantEvent::Usage(reported) => usage = reported,
                AssistantEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                } => accumulator.apply(index, id.as_deref(), name.as_deref(), &arguments_delta),
                _ => {}
            }
        }
        let meta = stream.meta(usage);
        assert_eq!(meta.usage.input, 10);
        assert_eq!(meta.role, Role::Planner);

        let sent = &provider.calls()[0];
        assert_eq!(sent.model, "pro-model");
        assert_eq!(sent.temperature, Some(0.0));
        assert_eq!(sent.max_output, Some(2048));
        assert_eq!(sent.thinking.as_deref(), Some("high"));
        assert!(accumulator.is_empty());
    }

    #[tokio::test]
    async fn missing_profiles_are_reported_in_the_chain() {
        let runtime = ModelRuntime::new(
            vec![ProfileHandle::new(
                profile("exec", "exec-model", false),
                Arc::new(FakeProvider::new("exec-model", vec![])),
            )],
            vec![
                binding(Role::Executor, "exec", &[]),
                binding(Role::Planner, "ghost", &["exec"]),
            ],
            None,
        );
        let chain = runtime.chain(Role::Planner);
        assert_eq!(chain.missing, vec!["ghost".to_string()]);
        assert_eq!(chain.targets.len(), 1);
    }

    #[test]
    fn lenient_json_parser_handles_fences_and_prose() {
        let direct: Simple = parse_json_lenient("{\"answer\":\"a\"}").unwrap();
        assert_eq!(direct.answer, "a");
        let fenced: Simple = parse_json_lenient("```json\n{\"answer\":\"b\"}\n```").unwrap();
        assert_eq!(fenced.answer, "b");
        let prose: Simple = parse_json_lenient("here you go: {\"answer\":\"c\"} thanks").unwrap();
        assert_eq!(prose.answer, "c");
        assert!(parse_json_lenient::<Simple>("no json here").is_err());
        assert!(parse_json_lenient::<Simple>("{\"wrong\":1}").is_err());
    }
}
