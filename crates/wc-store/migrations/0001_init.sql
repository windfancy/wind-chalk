-- 0001_init.sql — wind-chalk 初始 schema（§6.1）
-- down: 开发期直接删除 data/wind-chalk.db（无历史数据；正式版不提供 down 迁移）
--
-- 约定：
--   * 所有时间字段为 RFC3339 UTC 毫秒文本（2026-12-20T09:46:18.123Z）
--   * 业务 ID 为 `<前缀>_<26 位 Crockford Base32>`（wc_core::ids::new_id）
--   * 运行时配置唯一事实源是本库（config.json 只保留启动引导项）

-- 账户与鉴权（非回环绑定 / auth=required 时才用到）
CREATE TABLE users(
    id INTEGER PRIMARY KEY,
    username TEXT UNIQUE NOT NULL,
    password_hash TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE web_sessions(
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL
);

-- 模型与角色
CREATE TABLE model_profiles(
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    protocol TEXT NOT NULL,          -- openai / anthropic / google / bedrock
    preset TEXT,                     -- 厂商预设（llama_cpp / ollama / deepseek / ...）
    base_url TEXT NOT NULL,
    model TEXT NOT NULL,
    api_key_cipher BLOB,
    api_key_env TEXT,
    context_window INTEGER,          -- 有效工作窗口（阈值与估算用）
    model_max_context INTEGER,       -- 物理上限（仅校验与 doctor 报告）
    max_output INTEGER,
    temperature REAL,
    thinking TEXT,
    params_json TEXT,                -- 协议专属参数（num_ctx / extra_body 等）
    timeouts_json TEXT,              -- {connect, first_byte, total}
    concurrency INTEGER,
    caps_json TEXT,                  -- 能力矩阵（tools/json_schema/vision/thinking/cache/price）
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE role_bindings(
    role TEXT PRIMARY KEY,           -- executor/planner/compactor/memory/judge/digest/worker
    profile_id INTEGER NOT NULL REFERENCES model_profiles(id),
    temperature REAL,
    max_output INTEGER,
    thinking TEXT,
    fallbacks_json TEXT,             -- ["profile-name", ...]
    updated_at TEXT NOT NULL
);

-- 会话与运行
CREATE TABLE sessions(
    id TEXT PRIMARY KEY,
    title TEXT,
    cwd TEXT,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    parent_id TEXT,
    next_seq INTEGER NOT NULL DEFAULT 0,       -- 会话级唯一递增序号（消息与通道共用）
    active_run_id TEXT,                         -- 非空 = 有活动运行（会话互斥）
    cwd_trusted INTEGER NOT NULL DEFAULT 0      -- 项目目录是否已信任（§5.1 信任门）
);

CREATE TABLE runs(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    goal TEXT NOT NULL,
    status TEXT NOT NULL,
    error TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    budget_tokens INTEGER,
    budget_turns INTEGER,
    spent_tokens INTEGER NOT NULL DEFAULT 0,
    spent_turns INTEGER NOT NULL DEFAULT 0,
    checkpoint_json TEXT                        -- {last_node_key, turns, evidence_ids[], plan_revision}
);

CREATE TABLE messages(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    channel_seq INTEGER NOT NULL,               -- 指向 channel_messages.seq（唯一序号空间）
    role TEXT NOT NULL,                         -- user/assistant/system/tool
    content_json TEXT NOT NULL,
    provider TEXT,
    model TEXT,
    agent_role TEXT,
    usage_json TEXT,
    client_msg_id TEXT,                         -- 幂等发送键（可选）
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_messages_client ON messages(session_id, client_msg_id)
    WHERE client_msg_id IS NOT NULL;
CREATE INDEX idx_messages_session ON messages(session_id, channel_seq);

-- 共享数据通道（跨模块消息的唯一事实源；SSE 从其投影）
CREATE TABLE channel_messages(
    seq INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    run_id TEXT,
    channel TEXT NOT NULL,           -- plan / execution / eval / context / system
    kind TEXT NOT NULL,
    actor TEXT NOT NULL,
    task_id TEXT,
    corr_id TEXT,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(session_id, seq)
);
CREATE INDEX idx_channel_session ON channel_messages(session_id, channel, seq);
CREATE INDEX idx_channel_corr ON channel_messages(session_id, corr_id);
CREATE INDEX idx_channel_task ON channel_messages(session_id, task_id);
CREATE INDEX idx_channel_kind ON channel_messages(session_id, kind, seq);

-- 各管理器/UI 的消费游标（幂等，§3.5）
CREATE TABLE channel_cursors(
    session_id TEXT NOT NULL,
    consumer TEXT NOT NULL,
    last_seq INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY(session_id, consumer)
);

-- 评估管理器结果（同时回写 plan_nodes.verdict_json；此处保留历史）
CREATE TABLE evaluations(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    task_id TEXT,
    criterion_id TEXT,
    passed INTEGER NOT NULL,
    evidence_refs_json TEXT,
    reason TEXT,
    source TEXT NOT NULL,            -- deterministic / judge
    created_at TEXT NOT NULL
);
CREATE INDEX idx_eval_task ON evaluations(session_id, task_id);

-- 各管理器上下文压缩记录
CREATE TABLE context_compactions(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    manager TEXT NOT NULL,           -- plan / execution / eval
    threshold INTEGER NOT NULL,
    tokens_before INTEGER,
    tokens_after INTEGER,
    messages_before INTEGER,
    messages_after INTEGER,
    status TEXT NOT NULL,            -- done / skipped
    reason TEXT,
    created_at TEXT NOT NULL
);

-- 计划与验收
CREATE TABLE plans(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    objective TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    analysis_json TEXT,
    criteria_json TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE plan_nodes(
    id INTEGER PRIMARY KEY,
    plan_id TEXT NOT NULL REFERENCES plans(id),
    node_key TEXT NOT NULL,
    title TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    depends_on_json TEXT,
    tool_hint TEXT,
    acceptance_json TEXT,
    verdict_json TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    started_at TEXT,
    finished_at TEXT,
    position INTEGER NOT NULL,
    UNIQUE(plan_id, node_key)
);

-- 工具、审批、证据
CREATE TABLE tool_calls(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    message_id INTEGER,
    tool_name TEXT NOT NULL,
    args_json TEXT NOT NULL,
    risk TEXT NOT NULL,
    status TEXT NOT NULL,
    approval_id TEXT,
    evidence_id TEXT,
    started_at TEXT,
    ended_at TEXT,
    duration_ms INTEGER
);
CREATE INDEX idx_tool_calls_run ON tool_calls(session_id, run_id);

CREATE TABLE approvals(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_call_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    args_hash TEXT NOT NULL,
    args_json TEXT NOT NULL,
    risk TEXT NOT NULL,
    status TEXT NOT NULL,
    decided_by TEXT,                 -- human / rule / system / timeout
    decided_at TEXT,
    reason TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX idx_approvals_pending ON approvals(session_id, status);

-- 会话级审批授权（不跨会话，会话结束即失效）
CREATE TABLE approval_grants(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    granted_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, tool_name, scope_key)
);

-- 问答通道（ask_question）
CREATE TABLE questions(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_call_id TEXT,
    prompt_json TEXT NOT NULL,
    status TEXT NOT NULL,            -- pending/answered/timeout/cancelled
    answer_json TEXT,
    answered_at TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX idx_questions_pending ON questions(session_id, status);

-- run 排队与插话（steer / followup）
CREATE TABLE run_queue(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    kind TEXT NOT NULL,              -- steer / followup
    content_json TEXT NOT NULL,
    consumed_at TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE evidence(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_call_id TEXT,
    kind TEXT NOT NULL,              -- tool_output / file / artifact / test / attachment
    path TEXT NOT NULL,              -- data/evidence/<sha256>
    sha256 TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    mime TEXT,
    meta_json TEXT,
    created_at TEXT NOT NULL,
    ref_count INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_evidence_sha ON evidence(sha256);

-- 附件
CREATE TABLE attachments(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    message_id INTEGER,
    sha256 TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    mime TEXT NOT NULL,
    name TEXT NOT NULL,
    created_at TEXT NOT NULL
);

-- 工具源配置（env 加密存储；项目级来源存于文件，需信任门）
CREATE TABLE mcp_servers(
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    command TEXT NOT NULL,
    args_json TEXT NOT NULL,
    env_cipher BLOB,
    enabled INTEGER NOT NULL DEFAULT 1,
    source TEXT NOT NULL,            -- global / project
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE cli_tools(
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    command TEXT NOT NULL,
    args_template_json TEXT,
    params_schema_json TEXT,
    risk TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    source TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE project_trusts(
    dir TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    approved_at TEXT NOT NULL
);

-- 记忆（L1–L3；字段沿用 wind-pi MemoryEntry，含 entity/aliases/relation 可选扩展）
CREATE TABLE memory_entries(
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,             -- session / daily / long_term
    session_id TEXT,
    day TEXT,
    layer TEXT,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    entity TEXT,
    aliases_json TEXT,
    relation_json TEXT,
    status TEXT NOT NULL,            -- candidate / accepted / rejected
    source_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

-- 用量与配置
CREATE TABLE usage_ledger(
    id INTEGER PRIMARY KEY,
    session_id TEXT,
    run_id TEXT,
    role TEXT NOT NULL,
    profile_id INTEGER,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cost_usd REAL,
    price_version TEXT,
    status TEXT,                     -- ok / fallback / error
    created_at TEXT NOT NULL
);
CREATE INDEX idx_usage_run ON usage_ledger(session_id, run_id, role);

CREATE TABLE config_kv(
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
