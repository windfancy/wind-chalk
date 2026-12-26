//! 内置工具能力元数据（选型目录）。
//!
//! 元数据描述「工具能做什么、属于哪个阶段、产出什么、优先于哪些退化路径」，
//! 供 `tool_search`、内置 skill 路由与系统提示使用；不参与风险门与授权校验。

use crate::registry::{ToolRegistry, ToolSpec};

/// 单个内置工具的能力元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolMeta {
    pub name: &'static str,
    /// 粗粒度分类：file / shell / scope / asset / evidence / graph / recon / web / port / tls / dns / vuln / session / traffic / finding / report / verify / task
    pub category: &'static str,
    pub summary: &'static str,
    /// 中文/英文意图关键词（小写匹配）。
    pub intents: &'static [&'static str],
    /// 适用阶段：scope / recon / probe / verify / report / support / "*"
    pub stages: &'static [&'static str],
    /// 产出类型：asset / service / endpoint / fact / evidence / finding / traffic / report / session / task
    pub produces: &'static [&'static str],
    /// 存在专用工具时应优先于这些退化路径（如 shell）。
    pub preferred_over: &'static [&'static str],
}

/// 内置 shell 命令中可被专用工具替代的典型模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellHint {
    pub tool: &'static str,
    pub reason: &'static str,
}

macro_rules! meta {
    ($name:literal, $cat:literal, $sum:literal, [$($intent:literal),* $(,)?], [$($stage:literal),* $(,)?], [$($prod:literal),* $(,)?], [$($over:literal),* $(,)?]) => {
        ToolMeta {
            name: $name,
            category: $cat,
            summary: $sum,
            intents: &[$($intent),*],
            stages: &[$($stage),*],
            produces: &[$($prod),*],
            preferred_over: &[$($over),*],
        }
    };
}

/// 全部内置工具元数据（8 个基础工具 + 71 个安全测试工具）。
pub static TOOL_META: &[ToolMeta] = &[
    // ---- 基础工具 ----
    meta!(
        "read",
        "file",
        "读取文件内容（支持分段）",
        ["读取", "查看", "文件", "read", "file"],
        ["*"],
        ["file_content"],
        []
    ),
    meta!(
        "write",
        "file",
        "新建或整体重写文件",
        ["写入", "新建", "保存", "write", "file"],
        ["*"],
        ["file"],
        []
    ),
    meta!(
        "edit",
        "file",
        "按唯一旧串精确替换修改文件",
        ["修改", "编辑", "替换", "edit", "patch"],
        ["*"],
        ["file"],
        []
    ),
    meta!(
        "grep",
        "file",
        "按正则检索文件内容",
        ["搜索", "检索", "grep", "搜索代码"],
        ["*"],
        ["match"],
        []
    ),
    meta!(
        "find",
        "file",
        "按文件名 glob 查找文件",
        ["查找文件", "定位文件", "find", "glob"],
        ["*"],
        ["path"],
        []
    ),
    meta!(
        "ls",
        "file",
        "列出目录条目",
        ["列目录", "浏览目录", "ls", "dir"],
        ["*"],
        ["path"],
        []
    ),
    meta!(
        "bash",
        "shell",
        "执行 bash 命令（非 Windows 环境；有专用工具时应优先用专用工具）",
        ["命令", "终端", "shell", "bash", "脚本", "script"],
        ["*"],
        ["command_output"],
        []
    ),
    meta!(
        "powershell",
        "shell",
        "执行 PowerShell 命令（Windows 环境；有专用工具时应优先用专用工具）",
        [
            "命令",
            "终端",
            "shell",
            "powershell",
            "windows",
            "脚本",
            "script"
        ],
        ["*"],
        ["command_output"],
        []
    ),
    // ---- 范围 / 资产 / 证据 / 图谱 ----
    meta!(
        "scope_list",
        "scope",
        "读取当前会话生效的授权目标范围",
        ["授权", "范围", "scope", "靶标", "目标范围"],
        ["scope"],
        ["scope"],
        []
    ),
    meta!(
        "scope_add",
        "scope",
        "把目标追加到授权范围（需审计理由，高风险）",
        ["授权", "添加范围", "scope_add", "加入范围", "靶标授权"],
        ["scope"],
        ["scope"],
        []
    ),
    meta!(
        "asset_upsert",
        "asset",
        "登记或刷新资产并附带指纹事实与证据（ip 支持 CIDR 网段，网段内 IP 自动复用网段资产）",
        ["资产", "登记", "资产入库", "asset", "upsert"],
        ["scope", "recon", "probe", "verify", "report"],
        ["asset"],
        []
    ),
    meta!(
        "asset_query",
        "asset",
        "查询本会话授权资产及其事实（ip 掩码：目标 IP 命中覆盖它的网段资产）",
        ["资产", "查询资产", "asset", "已有资产", "资产清单"],
        ["scope", "recon", "probe", "verify", "report"],
        ["asset"],
        []
    ),
    meta!(
        "evidence_get",
        "evidence",
        "按证据 ID 回读证据原文（分段）",
        ["证据", "回读", "原文", "evidence"],
        ["support", "verify", "report"],
        ["evidence"],
        []
    ),
    meta!(
        "evidence_search",
        "evidence",
        "按工具名或关键词检索证据索引",
        ["证据", "检索证据", "证据列表", "evidence", "日志"],
        ["support", "verify", "report"],
        ["evidence"],
        []
    ),
    meta!(
        "record_fact",
        "graph",
        "记录结构化事实或已否定方向，避免重复探测",
        ["事实", "结论", "记录", "否定", "fact", "情报"],
        ["scope", "recon", "probe", "verify", "report"],
        ["fact"],
        []
    ),
    meta!(
        "graph_overview",
        "graph",
        "查看探索态势：事实、覆盖、子代理摘要",
        ["态势", "总览", "进度", "graph", "overview"],
        ["support", "verify", "report"],
        ["summary"],
        []
    ),
    meta!(
        "node_detail",
        "graph",
        "查看计划节点或事实详情与血缘",
        ["节点", "详情", "血缘", "node", "detail"],
        ["support", "verify", "report"],
        ["summary"],
        []
    ),
    meta!(
        "task_overview",
        "task",
        "任务态势蒸馏摘要（计划进度/发现/资产/未覆盖）",
        ["任务", "态势", "摘要", "进度", "task", "overview"],
        ["*"],
        ["summary"],
        []
    ),
    meta!(
        "list_untested_assets",
        "graph",
        "列出尚未测试覆盖的资产",
        ["未测试", "未覆盖", "待测", "untested", "coverage"],
        ["verify", "report"],
        ["asset"],
        []
    ),
    // ---- 侦察：DNS / 子域 / 指纹 / 抓取 ----
    meta!(
        "dns_resolve",
        "dns",
        "解析域名 A/AAAA/CNAME/MX/TXT 等记录",
        ["dns", "域名解析", "解析", "resolve", "记录"],
        ["recon"],
        ["dns", "fact"],
        []
    ),
    meta!(
        "subdomain_enumerate",
        "dns",
        "枚举子域名并产出候选资产",
        ["子域", "子域名", "枚举", "subdomain", "爆破域名"],
        ["recon"],
        ["asset", "subdomain"],
        []
    ),
    meta!(
        "whois_asn",
        "dns",
        "查询 WHOIS 与 ASN 归属信息",
        ["whois", "asn", "归属", "注册信息", "ip归属"],
        ["recon"],
        ["fact"],
        []
    ),
    meta!(
        "web_fingerprint",
        "web",
        "识别 Web 技术栈、组件与框架指纹",
        ["指纹", "技术栈", "组件", "框架", "fingerprint", "whatweb"],
        ["recon"],
        ["fingerprint", "asset"],
        []
    ),
    meta!(
        "crawl",
        "web",
        "爬取站点链接与表单，发现可用端点",
        ["爬虫", "爬取", "链接", "crawl", "spider", "目录"],
        ["recon"],
        ["endpoint", "url"],
        []
    ),
    meta!(
        "api_discover",
        "web",
        "发现 API 文档、接口与路由线索",
        ["api", "接口", "接口发现", "swagger", "openapi"],
        ["recon"],
        ["endpoint"],
        []
    ),
    meta!(
        "endpoint_probe",
        "web",
        "探测单个端点的状态、响应与方法",
        ["端点", "接口探测", "endpoint", "探测路径"],
        ["recon", "probe"],
        ["endpoint", "evidence"],
        []
    ),
    meta!(
        "header_audit",
        "web",
        "审计安全响应头与配置缺陷",
        ["安全头", "响应头", "header", "csp", "hsts"],
        ["recon", "probe"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "http_fetch",
        "web",
        "受控 HTTP/HTTPS 请求（逐跳校验授权范围）",
        ["http", "请求", "抓取页面", "fetch", "url", "接口调用"],
        ["recon", "probe", "verify"],
        ["http_response", "evidence"],
        ["bash", "powershell"]
    ),
    // ---- 端口 / 服务 / 证书 ----
    meta!(
        "port_scan",
        "port",
        "纯 Rust TCP connect 端口探测（CIDR/端口范围/限速/随机化）",
        [
            "端口",
            "端口扫描",
            "开放端口",
            "port",
            "scan",
            "nmap",
            "test-netconnection",
            "masscan"
        ],
        ["recon"],
        ["service", "port"],
        ["bash", "powershell"]
    ),
    meta!(
        "service_fingerprint",
        "port",
        "识别端口上的服务类型与版本",
        [
            "服务识别",
            "服务指纹",
            "版本",
            "banner",
            "service",
            "fingerprint"
        ],
        ["recon"],
        ["service", "fingerprint"],
        ["bash", "powershell"]
    ),
    meta!(
        "cert_inspect",
        "tls",
        "查看 TLS 证书链与证书信息",
        ["证书", "cert", "证书链", "x509", "tls证书"],
        ["recon"],
        ["certificate", "fact"],
        ["bash", "powershell"]
    ),
    meta!(
        "tls_audit",
        "tls",
        "审计 TLS 协议/套件/配置弱点",
        ["tls", "ssl", "协议", "套件", "加密审计"],
        ["recon", "probe"],
        ["finding", "evidence"],
        ["bash", "powershell"]
    ),
    // ---- Web 漏洞探测 ----
    meta!(
        "param_fuzz",
        "vuln",
        "对参数做 fuzz，定位异常输入与潜在注入点",
        ["fuzz", "参数", "参数模糊", "param", "注入点"],
        ["probe"],
        ["finding", "evidence"],
        ["bash", "powershell"]
    ),
    meta!(
        "xss_probe",
        "vuln",
        "探测反射型/存储型 XSS 线索并给出证据",
        ["xss", "跨站", "脚本注入", "反射型", "存储型"],
        ["probe"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "ssrf_probe",
        "vuln",
        "探测 SSRF 与内网回连线索",
        ["ssrf", "服务端请求伪造", "回连", "内网探测"],
        ["probe"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "upload_probe",
        "vuln",
        "探测文件上传接口与校验缺陷",
        ["上传", "文件上传", "upload", "webshell"],
        ["probe"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "authz_diff",
        "vuln",
        "越权差分：对比不同身份/会话的访问结果",
        ["越权", "权限", "authz", "水平越权", "垂直越权", "idor"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "cve_match",
        "vuln",
        "根据指纹/组件匹配已知 CVE 线索",
        ["cve", "漏洞匹配", "组件漏洞", "已知漏洞", "nvd"],
        ["recon", "probe"],
        ["finding", "fact"],
        []
    ),
    meta!(
        "poc_runner",
        "vuln",
        "按受控 PoC 用例执行漏洞验证",
        ["poc", "验证", "exploit", "漏洞利用", "复现"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "secret_scan",
        "vuln",
        "扫描页面/响应中的密钥与敏感信息泄露",
        ["密钥", "泄露", "secret", "token", "aksk", "敏感信息"],
        ["recon", "probe"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "oob_listener",
        "vuln",
        "启动带外（OOB）回连监听并读取命中",
        ["oob", "带外", "回连", "dnslog", "监听"],
        ["probe", "verify"],
        ["evidence", "oob"],
        []
    ),
    // ---- 会话 / 流量 ----
    meta!(
        "session_manage",
        "session",
        "管理认证会话（Cookie/Token）供差分与复测复用",
        ["会话", "session", "cookie", "token", "登录态"],
        ["probe", "verify"],
        ["session"],
        []
    ),
    meta!(
        "traffic_capture",
        "traffic",
        "抓取并留存请求/响应流量记录",
        ["流量", "抓包", "traffic", "capture", "记录请求"],
        ["probe", "verify"],
        ["traffic"],
        []
    ),
    meta!(
        "traffic_search",
        "traffic",
        "检索已记录流量",
        ["流量", "检索流量", "traffic", "search"],
        ["support", "verify", "report"],
        ["traffic"],
        []
    ),
    meta!(
        "traffic_get",
        "traffic",
        "按 ID 回读流量详情",
        ["流量", "详情", "traffic", "get"],
        ["support", "verify", "report"],
        ["traffic"],
        []
    ),
    meta!(
        "request_replay",
        "verify",
        "重放请求并对比响应，用于复核与复测",
        ["重放", "复测", "replay", "复核", "验证请求"],
        ["verify"],
        ["evidence", "fact"],
        []
    ),
    // ---- 发现 / 覆盖 / 报告 ----
    meta!(
        "finding_record",
        "finding",
        "记录漏洞发现（标题/级别/描述/证据）",
        ["发现", "漏洞", "记录发现", "finding", "报告漏洞"],
        ["probe", "verify", "report"],
        ["finding"],
        []
    ),
    meta!(
        "finding_update",
        "finding",
        "更新发现的状态、级别或描述",
        ["发现", "更新发现", "finding", "状态"],
        ["verify", "report"],
        ["finding"],
        []
    ),
    meta!(
        "finding_bind_evidence",
        "finding",
        "把证据绑定到发现",
        ["发现", "证据", "绑定", "finding", "evidence"],
        ["verify", "report"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "retest_context",
        "verify",
        "汇总某发现的复测上下文（请求/证据/历史）",
        ["复测", "上下文", "retest", "复核"],
        ["verify"],
        ["summary", "fact"],
        []
    ),
    meta!(
        "retest_result",
        "verify",
        "记录复测结果并更新发现状态",
        ["复测", "结果", "retest", "修复验证"],
        ["verify"],
        ["finding", "fact"],
        []
    ),
    meta!(
        "coverage_report",
        "report",
        "生成测试覆盖率与未覆盖项报告",
        ["覆盖率", "覆盖", "coverage", "报告", "未覆盖"],
        ["report", "verify"],
        ["report"],
        []
    ),
    meta!(
        "report_render",
        "report",
        "渲染最终安全测试报告",
        ["报告", "输出报告", "report", "渲染", "汇总报告"],
        ["report"],
        ["report"],
        []
    ),
    // ---- 会话终端（PTY shell） ----
    meta!(
        "shell_open",
        "session",
        "打开受控交互式 Shell 会话",
        ["交互", "shell", "终端", "会话", "pty", "反弹shell"],
        ["probe", "verify"],
        ["session"],
        ["bash", "powershell"]
    ),
    meta!(
        "shell_send",
        "session",
        "向 Shell 会话发送命令/输入",
        ["shell", "命令", "发送", "输入", "pty"],
        ["probe", "verify"],
        ["command_output"],
        []
    ),
    meta!(
        "shell_read",
        "session",
        "读取 Shell 会话输出",
        ["shell", "读取输出", "终端", "pty"],
        ["probe", "verify"],
        ["command_output"],
        []
    ),
    meta!(
        "shell_list",
        "session",
        "列出当前 Shell 会话",
        ["shell", "会话列表", "pty"],
        ["support", "probe", "verify"],
        ["session"],
        []
    ),
    meta!(
        "shell_close",
        "session",
        "关闭 Shell 会话",
        ["shell", "关闭", "清理", "pty"],
        ["support", "probe", "verify"],
        ["session"],
        []
    ),
    // ---- P4 基础安全测试补齐 ----
    meta!(
        "host_discover",
        "recon",
        "TCP connect 主机存活发现（支持 CIDR，不依赖 ICMP）",
        ["存活", "主机发现", "host", "discover", "ping", "cidr"],
        ["recon"],
        ["asset"],
        ["nmap", "ping"]
    ),
    meta!(
        "udp_scan",
        "port",
        "UDP 端口探测（DNS/NTP/SSDP 等协议探测包）",
        ["udp", "udp扫描", "端口", "ntp", "snmp"],
        ["recon", "probe"],
        ["service"],
        ["nmap", "nc"]
    ),
    meta!(
        "sqli_probe",
        "vuln",
        "SQL 注入基础探测（报错/布尔/时间）",
        ["sql", "sqli", "注入", "sql注入", "布尔盲注"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["sqlmap"]
    ),
    meta!(
        "lfi_probe",
        "vuln",
        "路径穿越/文件包含探测（passwd/win.ini 特征）",
        ["lfi", "路径穿越", "文件包含", "目录遍历", "traversal"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "cmdi_probe",
        "vuln",
        "命令注入基础探测（回显标记）",
        ["cmdi", "命令注入", "rce", "command injection", "命令执行"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "ssti_probe",
        "vuln",
        "模板注入基础探测（算术表达式求值）",
        ["ssti", "模板注入", "template injection", "模板"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "xxe_probe",
        "vuln",
        "XXE 基础探测（内部实体/文件读取/外部回连）",
        ["xxe", "xml外部实体", "xml实体", "xml injection"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "exposure_probe",
        "web",
        "敏感暴露与配置错误探测（.git/.env/备份/调试端点）",
        ["敏感文件", "暴露", "备份", "git泄露", ".env", "exposure", "actuator", "配置错误"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["dirsearch", "gobuster"]
    ),
    meta!(
        "cors_audit",
        "web",
        "CORS 配置审计（Origin 反射/凭证/预检）",
        ["cors", "跨域", "origin", "allow-origin", "跨域配置"],
        ["probe", "verify"],
        ["finding", "evidence"],
        []
    ),
    meta!(
        "param_discover",
        "web",
        "隐藏参数发现（表单/链接提取 + 字典 + 标记差分）",
        ["参数发现", "隐藏参数", "param", "parameter", "参数"],
        ["probe"],
        ["endpoint", "evidence"],
        ["arjun", "paramspider"]
    ),
    meta!(
        "js_extract",
        "web",
        "前端 JS 线索提取（端点/参数/密钥候选）",
        ["js", "javascript", "前端", "端点提取", "密钥", "api提取"],
        ["recon", "probe"],
        ["endpoint", "finding", "evidence"],
        ["linkfinder", "gau"]
    ),
    meta!(
        "credential_probe",
        "auth",
        "弱口令/默认口令授权探测（表单/Basic，带次数上限与脱敏）",
        ["弱口令", "默认口令", "爆破", "credential", "password", "登录"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["hydra", "burp intruder"]
    ),
    meta!(
        "unauth_probe",
        "auth",
        "未授权访问探测（HTTP 对比 / Redis / FTP 匿名）",
        ["未授权", "unauth", "unauthorized", "redis未授权", "ftp匿名", "免认证"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["redis-cli", "ftp"]
    ),
    // ---- P5 Web 安全审计补齐 ----
    meta!(
        "jwt_audit",
        "auth",
        "JWT 安全审计（alg=none、弱 HMAC 密钥、过期与可疑头）",
        ["jwt", "token", "令牌", "alg none", "弱密钥", "json web token"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["jwt_audit", "hashcat"]
    ),
    meta!(
        "csrf_audit",
        "web",
        "CSRF 审计（表单 token、Cookie SameSite、Origin 复放校验）",
        ["csrf", "xsrf", "跨站请求伪造", "samesite", "origin"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["burp csrf"]
    ),
    meta!(
        "open_redirect_probe",
        "web",
        "开放重定向探测（Location / meta refresh / JS 跳转）",
        ["开放重定向", "open redirect", "redirect", "跳转", "url跳转"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["burp", "curl"]
    ),
    meta!(
        "graphql_probe",
        "web",
        "GraphQL 端点探测（introspection、mutation、字段建议）",
        ["graphql", "introspection", "graphql探测", "__schema"],
        ["recon", "probe"],
        ["endpoint", "finding", "evidence"],
        ["graphql-cop", "curl"]
    ),
    meta!(
        "subdomain_takeover",
        "dns",
        "子域接管检测（CNAME 链 + 托管服务指纹）",
        ["子域接管", "subdomain takeover", "悬挂cname", "dangling cname", "cname"],
        ["recon", "probe"],
        ["finding", "asset", "evidence"],
        ["subjack", "nuclei"]
    ),
    meta!(
        "dns_zone_transfer",
        "dns",
        "DNS 区域传送（AXFR）检测",
        ["axfr", "区域传送", "zone transfer", "dns传送"],
        ["recon", "probe"],
        ["finding", "evidence"],
        ["dig axfr", "nmap"]
    ),
    meta!(
        "waf_detect",
        "web",
        "WAF 识别（响应头/拦截页指纹 + 探针行为对比）",
        ["waf", "waf识别", "防火墙", "cloudflare", "modsecurity"],
        ["recon", "probe"],
        ["finding", "evidence"],
        ["wafw00f"]
    ),
    meta!(
        "http_method_audit",
        "web",
        "HTTP 方法审计（OPTIONS/TRACE/PUT/DELETE 可达性）",
        ["http方法", "方法审计", "trace", "options", "put", "delete"],
        ["probe", "verify"],
        ["finding", "evidence"],
        ["curl", "nmap http-methods"]
    ),
];

/// 查单个工具的能力元数据。
pub fn meta(name: &str) -> Option<&'static ToolMeta> {
    TOOL_META.iter().find(|item| item.name == name)
}

/// 全部内置工具元数据。
pub fn all() -> &'static [ToolMeta] {
    TOOL_META
}

/// 两个字符串的 CJK 二元组重合度（用于中文模糊匹配，避免依赖分词）。
fn cjk_bigrams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().filter(|ch| ch.is_alphanumeric()).collect();
    chars
        .windows(2)
        .filter(|pair| pair.iter().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(ch)))
        .map(|pair| pair.iter().collect::<String>())
        .collect()
}

fn score(meta: &ToolMeta, query_lower: &str, tokens: &[&str], query_bigrams: &[String]) -> i32 {
    let name_lower = meta.name.to_ascii_lowercase();
    let summary_lower = meta.summary.to_lowercase();
    let mut score = 0;
    if query_lower == name_lower {
        score += 100;
    }
    if query_lower.contains(&name_lower) || name_lower.contains(query_lower) {
        score += 20;
    }
    for token in tokens {
        if token.chars().count() < 2 {
            continue;
        }
        if name_lower.contains(token) {
            score += 25;
        }
        if meta.category.contains(token) {
            score += 12;
        }
        if summary_lower.contains(token) {
            score += 8;
        }
        for intent in meta.intents {
            let intent_lower = intent.to_lowercase();
            if intent_lower.contains(token) || token.contains(&intent_lower) {
                score += 15;
            }
        }
        for stage in meta.stages {
            if stage == token {
                score += 4;
            }
        }
    }
    if !query_bigrams.is_empty() {
        let haystack = format!(
            "{} {} {} {}",
            name_lower,
            meta.category,
            summary_lower,
            meta.intents
                .iter()
                .map(|intent| intent.to_lowercase())
                .collect::<Vec<_>>()
                .join(" ")
        );
        let haystack_bigrams = cjk_bigrams(&haystack);
        let hits = query_bigrams
            .iter()
            .filter(|pair| haystack_bigrams.iter().any(|item| item == *pair))
            .count();
        score += hits as i32 * 6;
    }
    score
}

/// 按意图检索内置工具（返回得分最高的前 `limit` 个）。
pub fn search(query: &str, limit: usize) -> Vec<&'static ToolMeta> {
    let query = query.trim().to_lowercase();
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let bigrams = cjk_bigrams(&query);
    let mut scored: Vec<(i32, &'static ToolMeta)> = TOOL_META
        .iter()
        .filter_map(|meta| {
            let value = score(meta, &query, &tokens, &bigrams);
            (value > 0).then_some((value, meta))
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(right.1.name))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, meta)| meta)
        .collect()
}

/// 在指定注册表中检索已注册且可用的工具规格。
pub fn search_registry(
    registry: &ToolRegistry,
    query: &str,
    limit: usize,
) -> Vec<(&'static ToolMeta, ToolSpec)> {
    search(query, limit.saturating_mul(3))
        .into_iter()
        .filter_map(|meta| registry.spec_by_name(meta.name).map(|spec| (meta, spec)))
        .take(limit)
        .collect()
}

/// 检测 shell 命令中可由内置专用工具替代的典型模式（软纠偏，不阻止执行）。
pub fn shell_scan_hint(command: &str) -> Option<ShellHint> {
    let lower = command.to_lowercase();
    let has = |pattern: &str| lower.contains(pattern);
    if has("test-netconnection")
        || has("tnc ")
        || has("nmap")
        || has("masscan")
        || has("zmap")
        || has("netcat")
        || has("nc -")
        || has("nc.exe")
        || has("netstat")
        || has("ss -")
    {
        return Some(ShellHint {
            tool: "port_scan",
            reason: "检测到端口/连接扫描命令；请优先使用内置 port_scan（支持 CIDR、端口范围、限速、随机化与授权范围校验）。",
        });
    }
    if has("openssl s_client") || has("openssl x509") {
        return Some(ShellHint {
            tool: "cert_inspect",
            reason: "检测到证书/TLS 命令；请优先使用内置 cert_inspect / tls_audit（自动留存证据）。",
        });
    }
    if has("axfr") || has("zone transfer") {
        return Some(ShellHint {
            tool: "dns_zone_transfer",
            reason: "检测到区域传送命令；请优先使用内置 dns_zone_transfer（自动解析 NS 并逐个尝试 AXFR、留存证据）。",
        });
    }
    if has("wafw00f") {
        return Some(ShellHint {
            tool: "waf_detect",
            reason: "检测到 WAF 识别命令；请优先使用内置 waf_detect（响应头/拦截页指纹 + 行为对比）。",
        });
    }
    if has("jwt_audit") || (has("hashcat") && has("jwt")) {
        return Some(ShellHint {
            tool: "jwt_audit",
            reason: "检测到 JWT 审计命令；请优先使用内置 jwt_audit（离线解码、alg=none/弱密钥/过期检查）。",
        });
    }
    if has("nslookup") || has("dig ") || has("resolve-dnsname") {
        return Some(ShellHint {
            tool: "dns_resolve",
            reason: "检测到 DNS 查询命令；请优先使用内置 dns_resolve（结构化结果可入资产/事实）。",
        });
    }
    if has("curl ") || has("wget ") || has("invoke-webrequest") || has("iwr ") {
        return Some(ShellHint {
            tool: "http_fetch",
            reason: "检测到 HTTP 请求命令；请优先使用内置 http_fetch（逐跳校验授权范围并留存证据）。",
        });
    }
    None
}

/// 渲染元数据为紧凑的一行（供 tool_search / tool_list / 提示使用）。
pub fn render_brief(meta: &ToolMeta) -> String {
    let stages = meta.stages.join("/");
    let produces = if meta.produces.is_empty() {
        String::new()
    } else {
        format!("；产出：{}", meta.produces.join(","))
    };
    format!(
        "- {} [{}｜{}]：{}{}",
        meta.name, meta.category, stages, meta.summary, produces
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_tool_has_metadata() {
        let registry = ToolRegistry::builtin();
        for name in registry.names() {
            assert!(meta(&name).is_some(), "内置工具缺少元数据: {name}");
        }
        assert_eq!(registry.names().len(), TOOL_META.len());
    }

    #[test]
    fn search_finds_port_and_web_tools() {
        let hits: Vec<_> = search("扫描端口", 5).into_iter().map(|m| m.name).collect();
        assert!(
            hits.contains(&"port_scan"),
            "端口扫描应命中 port_scan: {hits:?}"
        );
        let hits: Vec<_> = search("安全响应头", 5)
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert!(
            hits.contains(&"header_audit"),
            "安全头应命中 header_audit: {hits:?}"
        );
    }

    #[test]
    fn shell_hint_maps_scan_commands_to_builtin_tools() {
        assert_eq!(
            shell_scan_hint("Test-NetConnection 10.0.0.1 -Port 80").map(|h| h.tool),
            Some("port_scan")
        );
        assert_eq!(
            shell_scan_hint("nmap -p 1-1024 10.0.0.1").map(|h| h.tool),
            Some("port_scan")
        );
        assert_eq!(shell_scan_hint("echo hello").map(|h| h.tool), None);
    }
}
