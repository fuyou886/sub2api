# Sub2API Rust

这是 [Wei-Shaw/sub2api](https://github.com/Wei-Shaw/sub2api/tree/fd2cd2e02eb9d99059b4f32a175a044f060eb21f) 的独立 Rust 服务，沿用原仓库 [LGPL-3.0 许可证](../LICENSE)。包含多平台网关、部分管理接口和中文控制台。支持 SQLite 单机和 PostgreSQL + Redis 多节点两种部署方式，控制台页面和表单处理均由 Rust 服务端生成，无需浏览器脚本、Go 或 Node。原 Go 后端和 Vue 前端保留在仓库中，可继续按原方式部署。

**迁移范围**　Rust 使用独立 SQLite 库或 PostgreSQL 的独立 schema。请先并行测试，保留原服务和数据库。原版的全部 Vue 接口、完整支付与退款流程、第三方登录、厂商专有订阅客户端、完整的跨协议工具调用、跨连接 WebSocket 续接和批量图片作业仍需原服务。不能将旧 PostgreSQL 连接串写进本服务的 database 字段。

## 本地启动

在仓库根目录执行。使用 Rust 1.100.1 编译验证。构建需要 C 编译器来编译内置 SQLite。构建时会嵌入仓库中的图标和模型价格表，请保留完整仓库目录。

```bash
cd rust
cp config.example.toml config.toml
export SUB2API_ADMIN_TOKEN="$(openssl rand -hex 32)"
read -rsp 'OpenAI API Key: ' OPENAI_API_KEY && echo
export OPENAI_API_KEY
cargo run --release --locked -- config.toml
```

打开 [本地控制台](http://127.0.0.1:8080/)。管理员登录使用环境变量 `SUB2API_ADMIN_TOKEN` 的值。可以在启动前将它保存到自己的密码管理器，也可直接从已有密码管理器注入。示例命令生成的管理令牌仅在当前 shell 中有效，重新生成会改变下次启动的管理员凭据。

1. 在「API 密钥」创建密钥，选择 Default 分组。完整密钥只返回一次。列表仅显示前后缀。
2. 将客户端的 Base URL 设为 `http://127.0.0.1:8080/v1`，填入新密钥，模型填写 `fast` 或 `gpt-4.1-mini`。
3. 给其他用户开放服务时，在「用户管理」创建用户、指定分组和余额。也可以设置有期限的订阅，或在「订阅与兑换」生成余额兑换码。用户用邮箱和密码登录后自行创建密钥。

也可在另一个终端调用接口。以下请求只读取本地信息，不调用模型。

```bash
curl -fsS http://127.0.0.1:8080/health
read -rsp 'Gateway API key: ' KEY && echo
curl -fsS -H "Authorization: Bearer $KEY" http://127.0.0.1:8080/v1/models
curl -fsS -H "Authorization: Bearer $KEY" http://127.0.0.1:8080/v1/usage
unset KEY
```

## 多节点部署

在配置文件开头替换 SQLite 路径，启用以下设置。为 Rust 服务创建独立数据库和专用角色，首次启动需要建 schema 和表的权限。通过环境变量提供连接信息。所有节点必须使用相同的账号名称、并发限制、分组、价格、命名空间和后端数据库。

```toml
database = "postgres"
database_pool_size = 12
redis_namespace = "prod-v1"
```

- `SUB2API_DATABASE_URL` 接受 PostgreSQL 连接串。Rust 在 `sub2api_rust` 中建表，不复用 Go 的用户、密钥或余额。每个用户的并发、额度预留和扣款在事务内串行处理。节点每 10 秒更新心跳，超过 120 秒失联时，其他节点将其未结束的在线请求标记为 499，释放费用预留。网络分区超过该时限时可能少计费。
- `SUB2API_REDIS_URL` 接受 `redis://` 或 `rediss://`。设置命名空间后，轮询位置、上游并发占用和冷却时间由 Redis 共享。正常断流时主动释放占用，异常退出则在请求超时加 30 秒后过期。Redis 不可用时停止调度。省略命名空间时调度只在进程内生效。不要将同一份 SQLite 文件挂载到多个节点。
- `GET /health` 检查进程存活，`GET /ready` 检查已配置的数据库和 Redis，失败返回 503。反向代理应支持流式响应和 WebSocket Upgrade。此部署不包含数据库复制、Redis 主从切换或跨节点 OAuth 令牌刷新锁。请勿在多个节点上共享同一份会轮换的 refresh token。
- 从旧 Rust SQLite 版本升级时，先停服并备份整个数据目录，保留原配置路径即可。不会把数据自动复制到 PostgreSQL。

## 上游与分组

配置结构见 [config.example.toml](config.example.toml)。修改后重启。每个账号指定 `platform`、含版本路径的 `base_url`、凭据来源、分组 ID 列表和模型映射。左边是客户端模型别名，右边是发给上游的模型。只会转发已配置的映射。使用相同别名和分组可组成账号池，优先使用较小的 priority，同优先级轮询。连接建立失败或 429 时可选择其他可用账号。已发出请求后的超时、5xx 和已开始的流不会自动重发。

| 平台 | 主要入口 | 上游根路径示例 |
| --- | --- | --- |
| openai | `/v1/chat/completions`、`/v1/responses`、`/v1/responses/compact`、`/v1/responses/input_tokens`、`/v1/embeddings`、`/v1/images/generations`、`/v1/images/edits` | `https://api.openai.com/v1` |
| anthropic | `/v1/messages`、`/v1/messages/count_tokens` | `https://api.anthropic.com/v1` |
| gemini | `/v1beta/models`、`/v1beta/models/{model}:generateContent`、`:streamGenerateContent`、`:countTokens`、`:embedContent`、`:predict` | `https://generativelanguage.googleapis.com/v1beta` |
| grok | Chat、图片、`/v1/videos`、视频生成、编辑、延长、状态与内容、`/v1/tts`、`/v1/stt`、搜索 | `https://api.x.ai/v1` |
| seedance | 创建、查询、删除 `/api/v3/contents/generations/tasks`，兼容 v3、v1 及无版本前缀 | `https://ark.cn-beijing.volces.com/api/v3` |

OpenAI Chat 客户端也可通过 `/v1/chat/completions` 调用配置中的 Claude 和 Gemini 文本别名。支持多轮纯文本、开头的 system 和 developer 消息、输出上限、采样参数、停止序列、非流式 JSON 和流式 SSE。流式客户端可设置 `stream_options.include_usage`。此转换只处理单个候选结果，工具调用、图片输入等请使用对应的原生接口。

其余入口使用上游原生请求格式。分组设置 `allow_media = true` 后才可转发图像与视频。下游可用 Bearer、`x-api-key` 或 `x-goog-api-key`。仅 Gemini 原生路径兼容查询参数 key，建议使用请求头，避免密钥出现在代理日志中。上游凭据由服务端独立注入。访问控制使用直连对端 IP，部署在反向代理后请在代理层执行真实客户端 IP 限制。

### Responses WebSocket

客户端可使用 `GET /v1/responses`、`/responses` 或 `/backend-api/codex/responses` 升级连接，在握手头传入网关密钥。仅支持配置为 openai 且上游也支持 Responses WebSocket 的账号。每轮发送一个 JSON 文本帧，例如 `{"type":"response.create","model":"fast","input":"你好"}`，等待本轮结束后再发送下一轮。

每轮独立核验密钥、分组、额度和并发，按终态中的 usage 结算。可传同一连接上一轮返回的 `previous_response_id`，不接受其他连接的 ID。收到 `response.cancel` 后关闭该轮独占的上游连接并释放名额。未收到终态的请求可能有上游成本，网关不对本轮扣款。发出请求后不会自动换账号重放。不支持后台任务、存储的会话和提示模板。

### 使用原版账号导出文件

将原版管理员导出的 JSON 保存在仓库外的私有位置，或 `rust/data/` 内，设置 `SUB2API_ACCOUNT_EXPORT` 指向该文件。将对应账号的 `secret_env` **替换**为 `export_name = "原版账号名"`。程序接受原始 accounts 数组所在的对象和带 data 的响应，只读取匹配的直连 apikey 账号。平台和 URL 来源须匹配。重名、过期、指定代理、平台不符、来源不符都会拒绝加载。

账号分组、模型映射、价格、并发和地址仍由本地配置指定。原版用户、余额和旧网关密钥不会迁移。导出包可能包含其他账号的明文密钥和代理密码，请勿上传或提交。

### OAuth

已有合法授权的 Bearer 令牌可以通过 `secret_env` 传入，Anthropic 和 Gemini 另设 `bearer = true`。对于支持标准表单刷新流程的服务，可在对应 `[[accounts]]` 的所有字段之后添加下列配置。此时 `secret_env` 存放初始 refresh token。示例域名应替换成授权服务的实际地址。

```toml
[accounts.refresh]
token_url = "https://identity.example.org/oauth/token"
client_id = "your-client-id"
# client_secret_env = "PROVIDER_OAUTH_CLIENT_SECRET"
# scope = "your-scope"
# rotation_file = "data/primary.token"
```

每个账号串行刷新，复用未到期的访问令牌。需要返回 access_token 和以秒为单位的 expires_in。若服务会轮换 refresh token，配置独立的 rotation_file。该文件保存明文更新值，Unix 下创建权限为 0600，启动时优先读取。未配置就只在内存中替换。这里没有实现厂商专用的浏览器授权、设备注册或会话模拟。

## 费用与限制

- 按别名读取配置价格，缺省使用[上游价格表](../backend/resources/model-pricing/model_prices_and_context_window.json)中目标模型的标准令牌价格。多目标同名映射和未收录的模型需要显式配置。空价格表代表免费。没有自动套用长上下文、优先级、峰时或分辨率阶梯。
- 每次费用为令牌价格、固定请求费和视频秒费之和，再乘分组倍率，按百万分之一美元取整。下列单价只用于演示。
- 余额、总额度、5 小时、1 天、7 天滑动额度和订阅日限额在请求发出前检查。固定成本会预留。令牌费用按上游实际返回的 usage 结算，并发请求和最后一次请求可能超出预算。上游缺少用量、流中断或单行 SSE 超过 1 MiB 时可能少计。请在上游另设硬限额。
- 订阅按 UTC 自然日统计。有效订阅优先，已过期或超限不会自动扣余额。管理员自身免余额检查。余额兑换码在事务中一次性核销。
- 视频任务绑定发起密钥和账号，保留 24 小时。生成成功后由状态查询结算一次，Grok 也可在成功获取内容时结算。失败、取消或超时释放预留。未轮询的任务没有后台对账。Grok 按请求时长（默认 8 秒）和配置价格计算，Seedance 使用成功响应的令牌统计。请勿在未验证真实用量前用于对外收费。
- SQLite 模式单进程独占数据库。默认请求体上限 16 MiB，非流式响应上限 64 MiB，超时 300 秒。数据库保存用量、任务和凭据摘要，不保存请求正文。建议将数据目录权限设为 0700，定期备份。

```toml
[prices.video]
per_second = 0.10

[prices.custom]
input_cost_per_token = 0.000001
output_cost_per_token = 0.000005
cache_read_input_token_cost = 0.0000001
cache_creation_input_token_cost = 0.00000125
per_request = 0.0
```

## Stripe 余额充值

默认关闭。当前实现仅处理美元余额充值，支持银行卡 PaymentIntent、主动查单、取消未支付订单和签名回调。没有退款、争议处理、订阅商品或自动补单。仅通过本地模拟服务验证，未连接 Stripe 实际环境。不建议直接上线收款。

在独立测试环境的配置文件末尾添加以下表。通过环境变量传入 `SUB2API_STRIPE_SECRET`、`SUB2API_STRIPE_PUBLIC` 和 `SUB2API_STRIPE_WEBHOOK`。测试和实收必须使用不同数据库。首次启用会固定数据库的支付模式，后续模式不符将拒绝启动。测试支付也会增加本地可用余额，切勿连接真实计费上游。

```toml
[stripe]
live = false
min_cents = 100
max_cents = 10000
```

1. 普通用户登录后，使用会话令牌访问 `GET /api/v1/payment/config`。金额范围配置以美分为单位。下单请求中的 amount 为美元，最多两位小数。
2. 调用 `POST /api/v1/payment/orders`，请求体为 `{"payment_type":"stripe","order_type":"balance","amount":5.25}`。请求头传入唯一的 `Idempotency-Key`，建议使用 UUID。同一用户重试同一订单要复用该值。每用户一小时最多创建 20 笔新订单。上游创建结果未知时可在 23 小时内用原键重试，超过后需要人工核对。
3. 由集成方的支付页面用返回的 client_secret 和公钥完成确认。不要在网关收集卡号或记录 client_secret。内置控制台未集成银行卡输入组件。
4. 将对应测试端点指向 `POST /api/v1/payment/webhook/stripe`，接收 `payment_intent.succeeded` 和 `payment_intent.canceled`。校验原始请求体、签名和五分钟时间窗，再核对模式、订单号、上游 ID、币种、金额与实收金额。成功入账与审计在同一事务中写入。失败的付款尝试可继续使用待支付订单。
5. `POST /api/v1/payment/orders/verify` 使用 `{"order_id":"..."}` 向 Stripe 主动查单。也可用 `GET /api/v1/payment/orders/my`、`GET /api/v1/payment/orders/{id}` 和 `POST /api/v1/payment/orders/{id}/cancel` 管理本人的订单。管理员可以查看 `GET /api/v1/admin/payment/orders`、`GET /api/v1/admin/payment/dashboard`。

参考 [PaymentIntent](https://docs.stripe.com/api/payment_intents/create)、[幂等请求](https://docs.stripe.com/api/idempotent_requests) 和 [Webhook 签名](https://docs.stripe.com/webhooks)。

## 管理接口

JSON 接口的管理令牌和登录会话通过 Bearer 传递，不能作为网关推理密钥。列表支持 page 和 page_size，单页最多 100 条。管理接口成功响应采用 code、message、data 结构。

内置控制台由 Rust 使用 Maud 渲染 HTML，以标准表单提交操作。支持密钥管理、调用记录、订阅兑换、订单查看、查单与取消。管理员还可查看全站统计、账号池、用户、余额调整和操作审计。分页列表每页 50 条。创建密钥或兑换码后只显示一次完整内容，请直接选中并复制。

- 浏览器用 HttpOnly、SameSite=Strict 会话 Cookie 登录，管理员会话一小时有效，普通用户会话 24 小时有效。管理令牌轮换后，旧管理员会话无法继续使用。Cookie 仅用于页面路由，JSON 接口仍要求显式凭据。
- 除 localhost、127.0.0.1 和 [::1] 外，登录和表单提交要求 HTTPS。反向代理应保留原始 Host（含非标准端口）与 Origin，启用 TLS。页面表单会校验来源、会话、操作和一次性签名。表单一小时后过期，过期或重复提交请刷新。

| 功能 | 路径 |
| --- | --- |
| 登录、退出、当前用户 | `POST /api/v1/auth/login`、`POST /api/v1/auth/logout`、`GET /api/v1/auth/me` |
| 密钥管理 | `GET/POST /api/v1/keys`、`GET/PUT/DELETE /api/v1/keys/{id}` |
| 用量、分组 | `GET /api/v1/usage`、`/api/v1/usage/stats`、`/api/v1/groups/available` |
| 订阅、兑换 | `GET /api/v1/subscriptions`、`POST /api/v1/redeem`、`GET /api/v1/redeem/history` |
| 用户管理 | `GET/POST /api/v1/admin/users`、`GET/PUT /api/v1/admin/users/{id}`、`POST /api/v1/admin/users/{id}/balance` |
| 账号、分组、发码、订阅 | `GET /api/v1/admin/accounts`、`GET /api/v1/admin/groups/all`、`POST /api/v1/admin/redeem-codes/generate`、`POST /api/v1/admin/subscriptions/assign` |
| 站点统计 | `GET /api/v1/admin/dashboard/stats`，UTC 自然日，预留与实扣分开统计 |
| 操作审计 | `GET /api/v1/admin/audit-logs` 和 `/api/v1/admin/audit-logs/{id}`，列表可按 user_id、action 过滤 |
| 网关密钥自查 | `GET /v1/usage?days=7`、`GET /v1/sub2api/billing?include=group` |

用户、余额、订阅、兑换码、订单和密钥的主要变更与审计记录在同一事务中写入。审计中的 actor_id 为 0 表示系统，为 1 表示管理员。日志不包含明文密钥、密码、完整兑换码、支付凭据或请求正文。

管理员控制台登录按直连 IP 每分钟最多 10 次。普通用户登录按直连 IP 每分钟最多 60 次，同一 IP 和邮箱组合最多 10 次。每用户每分钟可尝试兑换 20 次，支付创建、查单和取消合计最多 30 次。启用 Redis 后多节点共用计数，单节点默认使用本地计数。反向代理后的多个用户会共享代理地址的登录限制。

## 构建与验证

在仓库根目录运行 `make test-rust` 或 `make build-rust`。测试使用临时 SQLite 数据库和本地 HTTP / WebSocket 上游，不依赖生产凭据。参考 [HTTP 集成测试](tests/service.rs) 获取完整请求示例。

多节点测试需要空的临时 PostgreSQL 数据库，库名须以 `sub2api_test_` 开头，并使用测试 Redis。将连接串分别写入环境变量 `TEST_POSTGRES_URL` 和 `TEST_REDIS_URL`，再执行 `make test-rust-cluster`。该测试会写入数据，结束后可清理临时库。

Docker 构建使用仓库根目录作为上下文。先准备 rust/config.toml，将监听改为 `0.0.0.0:8080`。以下命令只把端口映射到宿主机回环地址。对外开放时请在入口配置 HTTPS 和登录限流。

```bash
docker build -f rust/Dockerfile -t sub2api-rust .
docker run --rm -p 127.0.0.1:8080:8080 \
  -e SUB2API_ADMIN_TOKEN -e OPENAI_API_KEY \
  -v "$PWD/rust/config.toml:/app/config.toml:ro" \
  -v sub2api-data:/app/data sub2api-rust
```
