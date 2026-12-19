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
  （注释：按秒计费，与 xAI 口径一致；默认价 480p=0.05、720p=0.07、1.5 480p=0.08/720p=0.14/1080p=0.25）
- migration 172 明确：`groups.video_price_*` = USD/s 每秒单价

### 2) 渠道级可配「按次」
- `channel_model_pricing.billing_mode` 可选 token / per_request / image / video
  - per_request 或 image: 按请求次数计费，**不乘视频时长**（units = videoCount）
  - video: units = videoCount × durationSeconds，按秒
- 代码证据: `backend/internal/service/openai_gateway_usage.go`
  `// 渠道 per_request/image 定价保持"按请求次数"口径（价格由管理员按次配置），不乘视频时长。`
  另有 `units := float64(videoCount); if resolved.Mode == BillingModeVideo { units = float64(videoCount * durationSeconds) }`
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
