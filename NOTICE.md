# NOTICE —— 第三方依赖与许可

wind-chalk 自有代码采用 MIT License（见根目录 `LICENSE`）。本项目**不包含**任何 AGPL-3.0 代码
（如 artex 系项目）；`scripts/check-license.ps1` 会扫描 `crates/`、`src/`、`web/` 里的禁止特征串。

下面列出 `Cargo.toml` 直接依赖及其常见许可（均来自 crates.io 上的公开元数据；完整传递依赖清单以 `Cargo.lock` 与各自 crate 的
`LICENSE` 文件为准，发布二进制时应随附各依赖的许可文本）。

| crate | 用途 | 许可（上游） |
| --- | --- | --- |
| `anyhow` | 二进制错误处理 | MIT OR Apache-2.0 |
| `argon2` / `password-hash` | 口令哈希（Argon2id） | MIT OR Apache-2.0 |
| `async-trait` | 异步 trait | MIT OR Apache-2.0 |
| `axum` | HTTP 路由/SSE | MIT |
| `futures-util` | 异步流工具 | MIT OR Apache-2.0 |
| `getrandom` | OS 熵源 | MIT OR Apache-2.0 |
| `hex` | 十六进制编码 | MIT OR Apache-2.0 |
| `mime_guess` | 静态资源/附件 MIME | MIT |
| `regex` | 审批规则正则 | MIT OR Apache-2.0 |
| `rusqlite`（bundled SQLite） | SQLite 绑定 | MIT；SQLite 本体为 Public Domain |
| `rust-embed` | 编译期内嵌前端资源 | MIT |
| `serde` / `serde_json` | 序列化 | MIT OR Apache-2.0 |
| `sha2` | SHA-256 | MIT OR Apache-2.0 |
| `tempfile`（dev） | 测试临时目录 | MIT OR Apache-2.0 |
| `thiserror` | 错误类型派生 | MIT OR Apache-2.0 |
| `tokio` / `tokio-stream` / `tokio-util` | 异步运行时与工具 | MIT |
| `tracing` / `tracing-subscriber` | 日志 | MIT |
| `zip` | 导出归档 | MIT |
| `libc`（Unix only） | 进程组回收 | MIT OR Apache-2.0 |
| `aes-gcm` | API key 加密（主密钥） | MIT OR Apache-2.0 |
| `tower` / `http-body-util`（dev） | HTTP 测试 | MIT |

## 说明

- 前端零构建：`web/` 下没有第三方 JS/CSS 依赖，全部为项目自有代码。
- 未引入 wasm/插件运行时；MCP 通过外部进程 stdio 协议通信（外部 server 由其自身许可约束，不在本仓库分发）。
- 如需生成完整的机器可读清单，可在有网络的开发环境使用 `cargo metadata` / `cargo deny list` 等工具重新导出。
