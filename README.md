# AMD Token Factory — Agent2API 提供商插件

把 [AMD Radeon Cloud · Token Factory](https://developer.amd.com.cn/radeon/)（`https://developer.amd.com.cn/radeon/api/v1`，OpenAI 兼容、API Key 登录）接入 [Agent2API](https://github.com/aimod-cc/Agent2API) 的第三方提供商插件（WASM，ABI 1）。

对话走 `/v1/chat/completions`，流式与非流式客户端都可用。

## 解决什么问题

- **严格的 OpenAI 客户端解析失败。** 把 Token Factory 挂在 Agent2API 的「自定义提供商」下时，网关会原样透传上游 SSE。上游的流除了 `data:` 行，还带独立的 `id:` 事件，以及一个只有 `event: done`、没有 data 的空事件；严格的客户端（例如 DeepSeekRuntime / DSH）会对空事件做 `JSON.parse` 而报 `malformed server-sent event JSON`，此时上游其实已经答完、网关也记了 200。本插件只取 `data:` 行，重写成标准的 `data: {...}\n\n` + `data: [DONE]\n\n`。
- **账号、模型目录、用量成为网关的一等公民。** API Key 登录（添加时联网校验）、按账号隔离的模型目录、每日额度查询。
- **限流、错误分类与退避不再靠猜。** 尚未查到真实配额时按文档典型值每 Key 30 次/分钟执行账号级 60 秒滑动窗口；每次成功查询 `/v1/usage` 后改用该 Key 返回的 `rpm_limit`。同一 API Key 默认最多 8 个并发（向宿主申报 `concurrency_default`，可由宿主设置覆盖）。上游 `429` 的 `Retry-After` 会转成宿主冷却/重试时间，`502`/`503` 给出带抖动的退避，其他 `4xx` 不自动重试。

## 安装

需要 Agent2API v3.7.x（`protocol: 1` / `abi: 1`）。

1. **社区发现**：后台扫描到本仓库后，可在「插件 → 社区/发现」里搜索 `AMD Token Factory`。
2. **GitHub 直装**：「插件 → 更多操作 → 从 GitHub 仓库安装插件…」，填 `daloyanf/agent2api-wasm-amd-token-factory`。
3. **本地文件**：下载 Release 里的 `agent2api-wasm-amd-token-factory-<version>-wasm32-unknown-unknown.zip`（可对照同名 `.sha256`），「插件 → 更多操作 → 从文件安装…」。

## 使用

1. **添加账号**：插件页找到 AMD Token Factory → 添加账号 → 粘贴 API Key。添加时会联网校验 Key 并拉取模型目录。
2. **模型**：目录完全来自上游 `GET /models` 的刷新结果，插件不内置硬编码模型。只保留输出模态为 `text` 的对话模型（上游目录里的 embedding / decision 专用模型会被跳过）；上下文长度、工具调用、视觉、推理能力位继承上游声明，上游没给的不猜。文档中的 `description`、`family`、`aliases`、`free`、`stability` 另保留为顶层展示字段，两个输出能力开关按网关习惯写作 `jsonOutput` / `structuredOutputs`；完整的 `architecture`、`providers`、`pricing`、`supported_parameters` 等原始元数据保存在条目的 `upstream` 中。上游 `pricing` 以 pts/字符或 token 计，只作原始元数据保留，不冒充网关的货币定价。
3. **路由**：可以给模型起别名，例如把 `deepseek-v4.1-flash-1214-amd` 映射到本提供商的 `DeepSeek-V4.1-Flash`，与同名的其他提供商互不干扰。
4. **用量**：账号列表的余额格直接显示今日剩余和今日档位（例如 `1.8115 pts · 兑换档`）；点余额格打开「积分明细」，里面有今日剩余、今日已用、每日上限、今日 Token、今日请求数、今日档位与每分钟请求上限；鼠标悬停在余额格上也能看到全部明细。单位是 Token Factory 的 pts。

## 功能细节

| 能力 | 行为 |
|---|---|
| 对话 | 透传请求体，固定以流式向上游请求并强制 `stream_options.include_usage`；上游若返回非流式 JSON，会折成单个 chunk 再补 `[DONE]`。 |
| SSE 清洗 | 只转发 `data:` 行；`event:` / `id:` 行不进客户端。 |
| 每分钟限流 | 账号级 60 秒滑动窗口；对话与目录刷新共用。默认上限 30，成功查询 `/v1/usage` 后记录并采用返回的 `rpm_limit`（有效范围 1–10000，缓存 7 天）；超限返回 429 并带恢复时间，宿主按限流规则切号/冷却。 |
| 并发 | 通过 `account_features.concurrency_default = 8` 交给宿主在选路与准入层执行，插件内部不维护并发状态；8 是文档典型值，不随 `rpm_limit` 动态调整。 |
| 限流与重试 | 上游 `Retry-After-Ms` / `Retry-After` 换算成毫秒恢复时刻，随 `Error.reset_at`、流内错误及 `QuotaLimited.reset_at` 传递。账号/Key 自身限额归为 `quota_limited`；IP、模型、进程、全平台共享容量拥堵不冷却账号，由 `retry.decision` 给出带抖动的退避。`502`/`503` 重试；`429` 以外的其他 `4xx` 明确停止；重试预算为 0 时停止。 |
| 错误解析 | 识别 OpenAI 网关顶层 `error`、平台 `detail.error`、Anthropic `error.type` 和 FastAPI 字符串 `detail`；字符串业务码保存在 `Error.code` / 流内 `error.code`，数字码保存在 `upstream_code`，并在原因文本未包含业务码时将其补入消息。 |
| 用量查询 | `GET /v1/usage` 映射每日额度、今日剩余/已用/上限、Token/请求数、分钟上限及档位扩展；`today`、`byModel`、`raw` 保留其余上游字段。每日上限或今日已用缺失、或 `today` 不是对象时报错；`daily_cost_remaining_usd` 缺失时仍会按“上限−已用”兜底，`requests` / `total_tokens` 缺失时仍会显示 0，这是尚未对齐文档严格性的已知限制。 |
| 今日档位 | 上游 `/v1/usage` 的 `tf_credits_*` 字段（官方文档未列出，按字段名与控制台「积分兑换」说明解读）：`tf_credits_tier`（`pro` = 兑换档，其余按基础档展示）、`tf_credits_plan_pro`（已开启积分兑换）、`tf_credits_paid_today`（今天已用 1 积分）、`tf_credits_day`、`tf_credits_unfunded_until`。原始值原样带出，上游没返回就不显示档位。档位写进余额格展示串 `availableView`，并在 `credits[]` 里占一行（行名带档位，数值用每分钟请求上限）。 |
| 模型目录 | 上游 `/models` → `maxInputTokens` / `supportsToolCall` / `supportsImages` / `supportsVideo` / `supportsReasoning`；上游未声明输出上限时不写 `maxOutputTokens`。附加元数据映射到 `description`、`family`、`aliases`、`free`、`stability`、`jsonOutput`、`structuredOutputs`，并保留 `upstream` 原始子集。宿主最终向客户端公开哪些字段仍由宿主的模型输出 schema 决定。 |
| 账号 | 长期 API Key，无续期；身份用 Key 的 SHA-256 前 16 位，不落明文；错误信息里脱敏 Key。 |

## 编译与打包

需要 Rust 1.88+、`wasm32-unknown-unknown` 目标、Python 3（仅标准库）。

```bash
rustup target add wasm32-unknown-unknown
cargo test --lib
cargo build --release --target wasm32-unknown-unknown
python3 scripts/pack.py
```

或者 `bash scripts/build.sh`。产物在 `dist/`：

- `agent2api-wasm-amd-token-factory-<version>-wasm32-unknown-unknown.zip`
- 同名 `.sha256`（`sha256sum` 格式）

发版：把 `Cargo.toml` 与 `pack.json` 的 `version` 改成一致的值 → 提交并打 tag `v<version>` → 在 GitHub Release 上传 `dist/` 里的 zip 与 `.sha256`（不能是 Draft / Pre-release）→ 仓库 Topics 保持 `agent2api-plugin`。SDK 走 `ProvidersPlugin/Agent2Providers` 的 `beta` 分支，精确提交记录在 `Cargo.lock`。

## 目录结构

```text
.
├── Cargo.toml          # crate-type = cdylib，依赖 agent2api-wasm-sdk
├── pack.json           # 包清单（单提供商 amd-token-factory）
├── wasm.json           # 沙箱能力与联网白名单（仅 https://developer.amd.com.cn）
├── src/lib.rs          # 插件实现与单元测试
├── assets/logo.png     # 图标
└── scripts/
    ├── build.sh        # 测试 → 编译 → 打包
    ├── pack.py         # 打包 zip 与 .sha256
    └── logo.py         # 生成 assets/logo.png（纯标准库）
```

## 验证状态

**已在 Agent2API v3.7.1 上实测：**

- 流式与非流式对话、上游缓存 token 的解析。
- 插件侧 30 次/分钟限流：36 并发时前 30 个放行，后 6 个被插件以 429 拒绝。
- 模型目录：12 个对话模型，上下文长度与能力位继承上游；embedding / decision 专用模型被排除。
- 用量查询：宿主已存下每日额度读数。
- 并发默认值 8：36 并发时在途最多 8 个，上游没有出现 429。

**尚未在网关实测：**

- 余额格直接显示档位（`availableView`）与「积分明细」入口（`credit_detail`）；渲染方式对照面板前端源码确认过，没有实际看过界面。
- 目录刷新计入 RPM 窗口（已实现，未单独触发验证）。
- 从 `/v1/usage` 学到的动态 `rpm_limit` 在后续账号限流中生效（纯函数与编译已验证，未对真实网关做端到端配额变更测试）。
- 嵌套错误解析、`Retry-After` 透传、`502`/`503` 退避及共享容量 `429` 的宿主联动（13 项单元测试覆盖解析和决策，未注入真实上游故障）。

## 已知限制

- 只提供对话；不支持生图、embeddings、语音、决策接口、签到与 Key 续期。
- 限流窗口保存在账号的插件状态里，网关重启后归零；只统计对话与目录刷新，不统计用量查询与添加账号时的校验。`rpm_limit` 来自最近一次成功的用量查询并缓存 7 天，从未查询或缓存过期时回退到默认 30；并发 8 只是宿主默认值，不根据上游动态变化。文档另述的网关按账号 20 RPM 计量层没有独立可查询字段，插件不猜测该值，仍以上游实际 `429` 为准。
- 仅解析数字或小数的 `Retry-After` 秒数及 `Retry-After-Ms`，不解析 HTTP-date 格式；若 429 未携带可解析恢复时间，由宿主按限流规则兜底冷却。
- 重试只对插件在向客户端发送第一个正文事件之前收到的错误生效；已开始的 SSE 流不会透明重放，以免重复生成和计费。
- 并发超过 8 时由宿主排队，排队等待是网关级设置（默认约 10 秒，超时返回 503 `account_busy`），插件无法调整。
- 今日档位的字段名与含义来自上游返回与控制台说明，官方文档未列出；上游不返回这些字段时不显示档位。
- 上游的模型目录、限额与每日额度可能随时调整，不同账号的限额也不同，以 `GET /v1/usage` 的返回为准。
- 上游响应慢时插件不缓冲，原样转发。

## 使用须知

Token Factory 是 AMD 官方的免费试用与开发服务，官方条款写明不适合生产环境、禁止转售访问权限。使用本插件即表示你同意遵守 AMD 的[服务条款](https://developer.amd.com.cn/radeon/)；本项目与 AMD、Agent2API 官方均无关联。

## 许可证

[AGPL-3.0-only](./LICENSE)，与 `agent2api-wasm-sdk` 一致。

## Star History

<a href="https://www.star-history.com/?repos=daloyanf%2Fagent2api-wasm-amd-token-factory&type=date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=daloyanf/agent2api-wasm-amd-token-factory&type=date&theme=dark&legend=top-left" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=daloyanf/agent2api-wasm-amd-token-factory&type=date&legend=top-left" />
    <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=daloyanf/agent2api-wasm-amd-token-factory&type=date" />
  </picture>
</a>
