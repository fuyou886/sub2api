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
- 视频按秒计费（Grok）/ 按 token 计费（Seedance）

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
计费: 任务 succeeded 后按 usage.completion_tokens 计费；Redis 保存任务绑定默认 24h。

### 3) OpenAI 视频读取桥（Codex 账号）

- backend/internal/service/codex_video_read_bridge.go
- account.extra 键: codex_video_read_bridge（旧名 codex_video_read_bridge_enabled）
- 通过 OpenAI video_read 工具桥接，可 per-account 配置开关

## 三、视频计费相关

- backend/internal/service/video_billing.go
- backend/internal/service/video_billing_resolution.go
- migrations: 170_add_grok_video_pricing_controls.sql / 172_video_per_second_billing_metadata.sql /
  217_group_video_model_prices.sql / 220_clear_non_grok_video_generation_config.sql
- Grok 视频按秒计费；Seedance 按 token 计费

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
- backend/internal/handler/seedance.go
- docs/seedance-api.md

## 六、构建

见 README 的 Method 4: Build from Source
(Go + Node.js/pnpm 构建前端 -> 内嵌 dist -> 构建后端; PostgreSQL 15+, Redis 7+)
