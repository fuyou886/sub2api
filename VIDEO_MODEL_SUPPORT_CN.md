# sub2api 视频模型支持说明（视频直调）

> 本文件由 AI 整理，仅作说明文档，不修改上游代码。
> 上游仓库: https://github.com/Wei-Shaw/sub2api
> Fork 基准提交: fd2cd2e02eb9d99059b4f32a175a044f060eb21f (2026-12-19)
> 许可证: LGPL-3.0

## 一、结论

sub2api (Wei-Shaw/sub2api) 已原生支持「直接调用视频模型」：

- OpenAI 风格视频接口 `/v1/videos*`（xAI Grok 视频生成协议）
- 火山方舟 Seedance 原生异步视频任务接口
- OpenAI Codex 账号的 video_read 桥接
- 视频计费：Grok 默认按秒；渠道级可配按次；Seedance 按 token

（正文中的视频接口/计费细节见下；文末附录三为所有文本模型的¥价格表）

## 二、可用视频接口

### 1) OpenAI 风格 / xAI Grok 视频
（路由定义: backend/internal/server/routes/gateway.go）

- POST /v1/videos
- POST /v1/videos/generations
- POST /v1/videos/edits
- POST /v1/videos/extensions
- GET /v1/videos/{request_id}
- GET /v1/videos/{request_id}/content
- GET /v1/videos/generations/{request_id}
- GET /v1/videos/generations/{request_id}/content
- GET /v1/videos/edits/{request_id}
- GET /v1/videos/edits/{request_id}/content
- GET /v1/videos/extensions/{request_id}
- GET /v1/videos/extensions/{request_id}/content

（同时提供去掉 /v1 前缀的根路径别名）

Grok 媒体模型:
- grok-imagine-video
- grok-imagine-video-1.5
- grok-imagine
- grok-imagine-image / grok-imagine-image-quality / grok-imagine-image-2.0 / grok-imagine-edit

说明: Grok 分组需开启「允许图片生成」媒体权限；生成/编辑/扩展请求需要分组权限。

### 2) 火山方舟 Seedance 原生视频 API
文档: docs/seedance-api.md

- POST /api/v3/contents/generations/tasks  (创建任务)
- GET /api/v3/contents/generations/tasks/{TASK_ID}  (查询)
- DELETE /api/v3/contents/generations/tasks/{TASK_ID}  (删除)

（也支持 /v3、/v1 和无版本前缀）

配置要点: OpenAI 平台 API Key 账号 + Base URL https://ark.cn-beijing.volces.com/api/v3
+ 端点能力勾选 Seedance (Ark) + 模型映射（如 seedance-video -> doubao-seedance-* / ep-*）
+ 分组「允许图片生成」权限。
计费: 任务 succeeded 后按 usage.completion_tokens 计费（token）；Redis 保存任务绑定默认 24h。

### 3) OpenAI 视频读取桥（Codex 账号）

- backend/internal/service/codex_video_read_bridge.go
- account.extra 键: codex_video_read_bridge（旧名 codex_video_read_bridge_enabled）
- 通过 OpenAI video_read 工具桥接，可 per-account 配置开关

## 三、视频计费（按秒 / 按次）

### 1) 默认：按秒（xAI 口径）
- 分组级 `video_price_480p / video_price_720p / video_price_1080p` 与 `video_model_prices`（按模型族×分辨率）都是 **USD/s 每秒单价**
- 总价 = 每秒价 × 时长(秒) × 数量，见 `billing_service.go` 的 `CalculateVideoCost`
- migration 172 明确：`groups.video_price_*` = USD/s 每秒单价
- 默认时长 8 秒（1~15 秒），见 video_billing_resolution.go

### 2) 渠道级可配「按次」
- `channel_model_pricing.billing_mode` 可选 token / per_request / image / video
  - per_request 或 image: 按请求次数计费，**不乘视频时长**（units = videoCount）
  - video: units = videoCount × durationSeconds，按秒
- 代码证据: `backend/internal/service/openai_gateway_usage.go`
  `// 渠道 per_request/image 定价保持"按请求次数"口径（价格由管理员按次配置），不乘视频时长。`
- 渠道 per_request 还支持 tier_label（如分辨率）分层按次价（GetRequestTierPrice）
- 注意: 分组级视频价优先于渠道价；要用渠道按次价，分组 video 价需留空/不配

### 3) Seedance: 按 token
- 任务 succeeded 后按上游 `usage.completion_tokens` 计费（不走 Grok 的按秒价）

## 四、与 new-api 的对应关系

- new-api 的视频模型调用: OpenAI 兼容 /v1/video/generations（及任务查询），
  支持 Sora、Veo、Kling、Jimeng、Vidu 等渠道。
- sub2api 的对应实现: /v1/videos、/v1/videos/generations 等同一风格的
  视频生成/状态/内容接口（目前主要对接 Grok 视频模型），另加 Seedance 原生异步协议。

## 五、关键源码文件

- backend/internal/server/routes/gateway.go  (/v1/videos* 路由)
- backend/internal/handler/openai_video_files.go
- backend/internal/pkg/openaivideo/{files.go,remote.go,turn.go,errors.go}
- backend/internal/service/{video_billing.go,video_billing_resolution.go,codex_video_read_bridge.go,codex_video_read_apikey_relay.go}
- backend/internal/service/openai_gateway_usage.go  (视频计费分支: 按次/按秒)
- backend/internal/handler/seedance.go
- docs/seedance-api.md

## 六、构建

见 README 的 Method 4: Build from Source
(Go + Node.js/pnpm 构建前端 -> 内嵌 dist -> 构建后端; PostgreSQL 15+, Redis 7+)

## 附录一：人民币参考价（按 $1≈¥7.2 折算，仅供参考）

计费系统内部货币是 USD ($)，没有内置人民币价格表；CNY 仅用于支付模块（支付宝/微信等充值订单）。
以下是默认视频价的折算：

| 模型 | 分辨率 | 默认 USD/s | ≈CNY/s | 8秒(默认时长) ≈CNY/条 |
|---|---|---|---|---|
| grok-imagine-video | 480p | 0.05 | 0.36 | 2.88 |
| grok-imagine-video | 720p | 0.07 | 0.50 | 4.03 |
| grok-imagine-video-1.5 | 480p | 0.08 | 0.58 | 4.61 |
| grok-imagine-video-1.5 | 720p | 0.14 | 1.01 | 8.06 |
| grok-imagine-video-1.5 | 1080p | 0.25 | 1.80 | 14.40 |

- 公式: 费用 = USD/s × 时长(秒) × 数量; 默认时长 8 秒 (1~15 秒); 再乘分组/视频倍率。
- 想用人民币口径: 可以把分组倍率(rate_multiplier)设为汇率(如 7.2)，但显示符号仍是 $。

## 附录二：网上第三方人民币价格表（公开网页搜到，非 sub2api 官方）

极客智坊 GeekAI（docs.geekai.co / geekai.co/models/grok-video）

| 模型 | 480p | 720p | 1080p |
|---|---|---|---|
| grok-imagine-video-1.5 | ¥0.6/s | ¥1.05/s | ¥1.875/s |
| grok-imagine-video | ¥0.375/s | ¥0.525/s | — |

- 参考图 ¥0.075/张；「高可用速度优先」渠道 8 折（例: 1.5 720p 5 秒 = 1.05×5×0.8 ≈ ¥4.2）

ToAPIs（toapis.cn）

| 模型 | 480p | 720p | 1080p |
|---|---|---|---|
| grok-imagine-video-1.5 (Official) | ¥0.448/s | ¥0.784/s | ¥1.40/s |
| grok-imagine-video (Official) | ¥0.28/s 起 | — | — |

- 1.5 原价 ¥0.56/¥0.98/¥1.75（8折后如上）；输入图 ¥0.056/张

BiWu.Ai（biwu.ai，人民币展示，汇率日期 2026-12-19）

- grok-imagine-video: ¥0.34~0.47/s（对应 480p $0.05/s、720p $0.07/s）

> 注: 这些是第三方中转站自己的标价，不是 sub2api 官方价，也不是 xAI 官方人民币价。

## 附录三：全部模型人民币价格表（$1≈¥7.2 折算）

来源: `backend/internal/service/billing_service.go` 的 `fallbackPrices`（硬编码兜底价，USD per MTok）。
每 MTok = 每百万 token；¥价 = $价 × 7.2。

注意:
- 这是**兜底价**，不是渠道价；实际以管理后台的渠道/分组定价为准。
- **gpt-6.3-astra** 与 gpt-6.2-astra 同价: $8/$40 per 1M → ¥57.60/¥288.00。
- DeepSeek 为官方低谷价，高峰价 ×2（工作日 UTC 01:00–04:00、06:00–10:00）。
- 已并入别名: claude-opus-4.6/4.7/4.8/5、gpt-6.2-sol、gpt-6.3-astra。
- 不含缓存/priority 价与图片/视频价（见附录一/二）。

### Anthropic Claude
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| claude-opus-4.5 | 5 | 25 | 36.00 | 180.00 |
| claude-sonnet-4 | 3 | 15 | 21.60 | 108.00 |
| claude-3-5-sonnet | 3 | 15 | 21.60 | 108.00 |
| claude-3-5-haiku | 1 | 5 | 7.20 | 36.00 |
| claude-3-opus | 15 | 75 | 108.00 | 540.00 |
| claude-3-haiku | 0.25 | 1.25 | 1.80 | 9.00 |
| claude-opus-4.6 | 5 | 25 | 36.00 | 180.00 |
| claude-opus-4.7 | 5 | 25 | 36.00 | 180.00 |
| claude-opus-4.8 | 5 | 25 | 36.00 | 180.00 |
| claude-opus-5 | 5 | 25 | 36.00 | 180.00 |
| claude-opus-5-5 | 4 | 20 | 28.80 | 144.00 |
| claude-sonnet-5-5 | 2 | 10 | 14.40 | 72.00 |
| claude-haiku-5-5 | 0.1 | 0.5 | 0.72 | 3.60 |
| claude-fable-5 | 10 | 50 | 72.00 | 360.00 |
| claude-fable-5-1 | 10 | 50 | 72.00 | 360.00 |

### Google Gemini
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| gemini-3.1-pro | 2 | 12 | 14.40 | 86.40 |
| gemini-3.6-flash | 0.75 | 3.75 | 5.40 | 27.00 |
| gemini-3.7-flash | 0.75 | 3.75 | 5.40 | 27.00 |
| gemini-3.8-flash | 0.75 | 3.75 | 5.40 | 27.00 |
| gemini-4-argon | 4 | 20 | 28.80 | 144.00 |
| gemini-4-carbon | 4 | 20 | 28.80 | 144.00 |
| gemini-4-argon-cyber-permissive | 4 | 20 | 28.80 | 144.00 |
| gemini-4-hydrogen | 1.5 | 7.5 | 10.80 | 54.00 |

### OpenAI GPT
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| gpt-5.4 | 2.5 | 15 | 18.00 | 108.00 |
| gpt-5.5 | 5 | 30 | 36.00 | 216.00 |
| gpt-5.5-pro | 30 | 180 | 216.00 | 1296.00 |
| gpt-6-astra | 10 | 50 | 72.00 | 360.00 |
| gpt-6.1-terra | 1 | 5 | 7.20 | 36.00 |
| gpt-6.2-astra | 8 | 40 | 57.60 | 288.00 |
| gpt-6.3-astra | 8 | 40 | 57.60 | 288.00 |
| gpt-6.1-sol | 2 | 10 | 14.40 | 72.00 |
| gpt-6.2-sol | 2 | 10 | 14.40 | 72.00 |
| gpt-6-sol | 2 | 10 | 14.40 | 72.00 |
| gpt-6-luna | 0.1 | 0.5 | 0.72 | 3.60 |
| gpt-5.6-sol | 5 | 30 | 36.00 | 216.00 |
| gpt-5.6-terra | 2 | 12 | 14.40 | 86.40 |
| gpt-5.6-luna | 0.2 | 1.2 | 1.44 | 8.64 |
| gpt-5.4-mini | 0.75 | 4.5 | 5.40 | 32.40 |
| gpt-5.4-nano | 0.2 | 1.25 | 1.44 | 9.00 |
| gpt-5.2 | 1.75 | 14 | 12.60 | 100.80 |
| gpt-5.3-codex | 1.5 | 12 | 10.80 | 86.40 |
| gpt-oss:120b | 0.15 | 0.6 | 1.08 | 4.32 |
| gpt-oss:20b | 0.07 | 0.3 | 0.50 | 2.16 |

### DeepSeek
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| deepseek-v4-pro | 0.66 | 1.98 | 4.75 | 14.26 |
| deepseek-v4-flash | 0.15 | 0.6 | 1.08 | 4.32 |
| deepseek-v4-flash-vision-exp | 0.15 | 0.6 | 1.08 | 4.32 |

### 智谱 GLM
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| glm-5.3-flash | 0.15 | 0.5 | 1.08 | 3.60 |
| glm-5.3 | 1.4 | 4.4 | 10.08 | 31.68 |
| glm-5.2 | 1.4 | 4.4 | 10.08 | 31.68 |
| glm-5.1 | 1.4 | 4.4 | 10.08 | 31.68 |
| glm-5 | 1 | 3.2 | 7.20 | 23.04 |
| glm-5-turbo | 1.2 | 4 | 8.64 | 28.80 |
| glm-4.7 | 0.6 | 2.2 | 4.32 | 15.84 |
| glm-4.7-flashx | 0.07 | 0.4 | 0.50 | 2.88 |
| glm-4.6 | 0.6 | 2.2 | 4.32 | 15.84 |
| glm-4.5 | 0.6 | 2.2 | 4.32 | 15.84 |
| glm-4.5-x | 2.2 | 8.9 | 15.84 | 64.08 |
| glm-4.5-air | 0.2 | 1.1 | 1.44 | 7.92 |
| glm-4.5-airx | 1.1 | 4.5 | 7.92 | 32.40 |
| glm-4-32b-0414-128k | 0.1 | 0.1 | 0.72 | 0.72 |
| glm-4.5-flash | 0 | 0 | 0.00 | 0.00 |
| glm-4.7-flash | 0 | 0 | 0.00 | 0.00 |

### 月之暗面 Kimi
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| kimi-k3 | 3 | 15 | 21.60 | 108.00 |
| kimi-k2.6 | 0.95 | 4 | 6.84 | 28.80 |
| kimi-for-coding | 0.95 | 4 | 6.84 | 28.80 |
| kimi-k2.5 | 0.6 | 3 | 4.32 | 21.60 |
| kimi-k2-thinking | 0.56 | 2.24 | 4.03 | 16.13 |
| kimi-k2 | 0.56 | 2.24 | 4.03 | 16.13 |

### MiniMax
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| minimax-m4 | 0.8 | 3.1 | 5.76 | 22.32 |
| minimax-m3 | 0.6 | 2.4 | 4.32 | 17.28 |
| minimax-m2.7 | 0.3 | 1.2 | 2.16 | 8.64 |
| minimax-m2.7-highspeed | 0.6 | 2.4 | 4.32 | 17.28 |
| minimax-m2.5 | 0.3 | 1.2 | 2.16 | 8.64 |
| minimax-m2.1 | 0.3 | 1.2 | 2.16 | 8.64 |
| minimax-m2 | 0.3 | 1.2 | 2.16 | 8.64 |

### Qwen 向量/排序
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| qwen3-embedding-8b | 0.04 | 0 | 0.29 | 0.00 |
| qwen3-embedding-4b | 0.02 | 0 | 0.14 | 0.00 |
| qwen3-embedding-0.6b | 0.01 | 0 | 0.07 | 0.00 |
| qwen3-reranker-8b | 0.04 | 0 | 0.29 | 0.00 |
| qwen3-reranker-4b | 0.02 | 0 | 0.14 | 0.00 |
| qwen3-reranker-0.6b | 0.01 | 0 | 0.07 | 0.00 |
| qwen3.5:397b | 0.6 | 3.6 | 4.32 | 25.92 |

### xAI Grok
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| grok-4.5 | 2 | 6 | 14.40 | 43.20 |
| grok-4.6 | 2 | 6 | 14.40 | 43.20 |
| grok-4.7 | 2 | 6 | 14.40 | 43.20 |
| grok-4.7-fast | 4 | 12 | 28.80 | 86.40 |
| grok-4.3 | 1.25 | 2.5 | 9.00 | 18.00 |
| grok-4.20 | 1.25 | 2.5 | 9.00 | 18.00 |
| grok-3-mini | 0.3 | 0.5 | 2.16 | 3.60 |
| grok-3-mini-fast | 0.6 | 4 | 4.32 | 28.80 |
| grok-build-0.1 | 1 | 2 | 7.20 | 14.40 |

### 其他
| 模型 | $/MTok 输入 | $/MTok 输出 | ¥/MTok 输入 | ¥/MTok 输出 |
|---|---|---|---|---|
| jev-latest | 0.042 | 0 | 0.30 | 0.00 |
| doubao-embedding-vision | 0.098 | 0 | 0.71 | 0.00 |
| gemma4:31b | 0.14 | 0.4 | 1.01 | 2.88 |
| mistral-large-3:675b | 0.5 | 1.5 | 3.60 | 10.80 |
| nemotron-3-super | 0.015 | 0.6 | 0.11 | 4.32 |
| nemotron-3-nano:30b | 0.06 | 0.24 | 0.43 | 1.73 |
| nemotron-3-ultra | 0.1 | 3 | 0.72 | 21.60 |
