---
name: port-service-enum
description: 端口与服务发现：port_scan → service_fingerprint → 证书/资产登记
intents: 端口, 端口扫描, 开放端口, 服务识别, 服务指纹, 服务版本, 端口清单, port, scan, nmap, test-netconnection
stages: recon
tool_chain: host_discover, udp_scan, port_scan, service_fingerprint, cert_inspect, tls_audit, asset_upsert, record_fact
---

# 端口与服务发现

## 步骤
1. 确认目标已授权（`scope_list`，必要时 `scope_add`）。
2. `port_scan { target, ports, rate, concurrency }`：
   - `target` 支持单 IP/主机名/IPv4 CIDR；`ports` 支持 `22,80,443` 或 `1-1024`；
   - 用 `rate` / `concurrency` 控制噪声；逐个目标自动校验授权范围。
3. 存活发现可先用 `host_discover { target, ports }`（TCP connect，无需 ICMP）；UDP 服务用 `udp_scan { target, ports }`，无响应标记为 open|filtered 需复核。
4. 对发现端口调用 `service_fingerprint { host, ports }` 识别服务类型与版本。
5. 对 TLS/HTTPS 端口补充 `cert_inspect { host, port }` 与 `tls_audit { host, port }`。
6. 结果写回数据底座：`asset_upsert` 登记服务资产，`record_fact` 记录关键结论。
7. 把端口清单与指纹结论汇总到回答/任务结果中（报告要求包含端口清单）。

## 反模式（不要做）
- 不要用 `powershell` 的 `Test-NetConnection` / `netstat` 或 `nmap` / `nc` / `masscan` 自己拼端口扫描命令；它们绕过授权校验、限速与证据留存。
- 不要对同一目标重复全量扫描；先看 `asset_query` 是否已有结果。
- 不要扫描未授权网段。

## 失败处理
- `ScopeViolation` → 回到 `scope_list` / `scope_add`，不要切换 shell。
- 端口无响应 → 记录否定事实（`record_fact`）后转向已发现端口，不要无脑重试。
