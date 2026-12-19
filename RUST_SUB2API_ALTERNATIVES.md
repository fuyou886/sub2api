# sub2api 替代品调研（Rust 重写版）

> 调研时间：2026-12-20（北京时间）
> 结论：**没有官方或知名的「sub2api Rust 重写版」**。以下为 GitHub 上功能最接近的 Rust 项目。

## 为什么说没有
- `Wei-Shaw/sub2api` 官方仓库为 Go + Vue3（无 Rust 目录/分支）。
- GitHub 搜索 `sub2api language:Rust` 共 28 个仓库，全部是客户端/监控/桌面小工具（sub2api-batch-tester、cpa-bridge、sub2api-settlement 等），没有服务端重写。
- GitHub 代码搜索 `sub2api language:Rust` 命中 1348 个文件，均为第三方 Rust 项目对 sub2api 的集成（CodexPlusPlus、Aether、Hook、pane 等）。
- Gitee 搜索 sub2api：0 条。

## 最接近：MuxRelay
- 仓库：https://github.com/Gululu8023/muxrelay
- 语言：Rust（Tokio + Axum + SQLx），前端 Vue 3 + Vite + TS，PostgreSQL 18 + Redis 8，Apache-2.0
- 定位：把多个 AI 订阅账号合成一个账号池，通过同一个网关分发给各类 AI 客户端
- 能力：账号池 / 分组 / 客户端密钥（日限额、7 日限额、并发、RPM）/ 四种选号策略 / 会话亲和 / 排队 / 安全重试 / 故障隔离 / 额度观测 / 代理管理 / 用量与费用 / models.dev 定价 / Prompt 审查 / Claude Veil 脱敏 / 审计日志 / S3·R2 备份 / 在线更新
- 协议：Codex Responses（HTTP/SSE/WebSocket）、Chat Completions、Claude 原生 Messages（/claude）、生图改图、联网搜索、语音、视頑上传与读取
- 支持账号：ChatGPT（Codex）OAuth/导入（可导入带代理信息的 sub2api 导出��）、Claude Pro/Max OAuth
- 局限：目前仅支持 ChatGPT 和 Claude（不支持 Gemini / Grok）；不是 sub2api 的官方重写，派生自 zyycn/codex-proxy-rs
- 状态：2026-12-05 创建，2026-12-19 仍在更新，Stars 约 26（新项目，谨慎用于生产）

## 其他相关 Rust 项目
| 项目 | 说明 | Stars |
|---|---|---|
| [zyycn/codex-proxy-rs](https://github.com/zyycn/codex-proxy-rs) | Rust 多账号透明代理网关（2api / Antigravity / Codex / Gemini / Grok），MuxRelay 上游，Apache-2.0 | ~1604 |
| [XeanYu/grok2api-rs](https://github.com/XeanYu/grok2api-rs) | grok2api 的 Rust 重构版（Grok 专用） | ~178 |
| [zzispp/Hook](https://github.com/zzispp/Hook) | Rust AI API gateway：模型路由、token/RBAC、计费、供应商管理、监控，MIT | ~21 |
| [roviix/nexus](https://github.com/roviix/nexus) | Rust/Tauri 本地 AI 订阅网关：18 平台账号池、五协议、子密钥账本、nexusd 无头服务（Docker），MIT | ~9 |
| [Xerxes-2/clewdr](https://github.com/Xerxes-2/clewdr) | Rust Claude 反代；waylon256yhw/clewdr-hub 为基于它的多用户 Claude 共享网关 | ~1323 |
| [yukkcat/aigate](https://github.com/yukkcat/aigate) | Rust 单二进制多协议网关（含 sub2api 余额监控，非重写） | ~9 |

## 建议
若需要「Claude / OpenAI / Gemini / Grok 订阅 + 视频直调」的 Rust 完整重写版，目前无现成项目；可 fork MuxRelay 补 Gemini / Grok / 视頑接口，或从零实现。
