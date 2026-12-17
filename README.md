# AMD Token Factory — Agent2API 提供商插件

把 [AMD Radeon Cloud · Token Factory](https://developer.amd.com.cn/radeon/)（`https://developer.amd.com.cn/radeon/api/v1`，OpenAI 兼容、API Key 登录）接入 [Agent2API](https://github.com/aimod-cc/Agent2API) 的第三方提供商插件（WASM，ABI 1）。

对话走 `/v1/chat/completions`，流式与非流式客户端都可用。

## 解决什么问题

- **严格的 OpenAI 客户端解析失败。** 把 Token Factory 挂在 Agent2API 的「自定义提供商」下时，网关会原样透传上游 SSE。上游的流除了 `data:` 行，还带独立的 `id:` 事件，以及一个只有 `event: done`、没有 data 的空事件；严格的客户端（例如 DeepSeekRuntime / DSH）会对空事件做 `JSON.parse` 而报 `malformed server-sent event JSON`，此时上游其实已经答完、网关也记了 200。本插件只取 `data:` 行，重写成标准的 `data: {...}\n\n` + `data: [DONE]\n\n`。
- **账号、模型目录、用量成为网关的一等公民。** API Key 登录（添加时联网校验）、按账号隔离的模型目录、每日额度查询。
- **限流按官方文档内置。** 每分钟 30 次（插件按账号做 60 秒滑动窗口），同一 API Key 默认最多 8 个并发（向宿主申报 `concurrency_default`）。

## 安装

需要 Agent2API v3.7.x（`protocol: 1` / `abi: 1`）。

1. **社区发现**：后台扫描到本仓库后，可在「插件 → 社区/发现」里搜索 `AMD Token Factory`。
2. **GitHub 直装**：「插件 → 更多操作 → 从 GitHub 仓库安装插件…」，填 `daloyanf/agent2api-wasm-amd-token-factory`。
3. **本地文件**：下载 Release 里的 `agent2api-wasm-amd-token-factory-<version>-wasm32-unknown-unknown.zip`（可对照同名 `.sha256`），「插件 → 更多操作 → 从文件安装…」。

## 使用

1. **添加账号**：插件页找到 AMD Token Factory → 添加账号 → 粘贴 API Key。添加时会联网校验 Key 并拉取模型目录。
2. **模型**：目录完全来自上游 `GET /models` 的刷新结果，插件不内置硬编码模型。只保留输出模态为 `text` 的对话模型（上游目录里的 embedding / decision 专用模型会被跳过）；上下文长度、工具调用、视觉、推理能力位继承上游声明，上游没给的不猜。
3. **路由**：可以给模型起别名，例如把 `deepseek-v4.1-flash-1214-amd` 映射到本提供商的 `DeepSeek-V4.1-Flash`，与同名的其他提供商互不干扰。
4. **用量**：账号列表的余额格直接显示今日剩余和今日档位（例如 `1.8115 pts · 兑换档`）；点余额格打开「积分明细」，里面有今日剩余、今日已用、每日上限、今日 Token、今日请求数、今日档位与每分钟请求上限；鼠标悬停在余额格上也能看到全部明细。单位是 Token Factory 的 pts。

## 功能细节

| 能力 | 行为 |
|---|---|
| 对话 | 透传请求体，固定以流式向上游请求并强制 `stream_options.include_usage`；上游若返回非流式 JSON，会折成单个 chunk 再补 `[DONE]`。 |
| SSE 清洗 | 只转发 `data:` 行；`event:` / `id:` 行不进客户端。 |
| 每分钟限流 | 账号级 60 秒滑动窗口，30 次/分钟；对话与目录刷新共用；超限返回 429 并带恢复时间，宿主按限流规则切号/冷却。 |
| 并发 | 通过 `account_features.concurrency_default = 8` 交给宿主在选路与准入层执行，插件内部不维护并发状态。 |
| 用量查询 | `GET /v1/usage`，如实映射每日额度、今日摘要、按模型汇总；上游账本字段缺失时报错，不补零。 |
| 今日档位 | 上游 `/v1/usage` 的 `tf_credits_*` 字段（官方文档未列出，按字段名与控制台「积分兑换」说明解读）：`tf_credits_tier`（`pro` = 兑换档，其余按基础档展示）、`tf_credits_plan_pro`（已开启积分兑换）、`tf_credits_paid_today`（今天已用 1 积分）、`tf_credits_day`、`tf_credits_unfunded_until`。原始值原样带出，上游没返回就不显示档位。档位写进余额格展示串 `availableView`，并在 `credits[]` 里占一行（行名带档位，数值用每分钟请求上限）。 |
| 模型目录 | 上游 `/models` → `maxInputTokens` / `supportsToolCall` / `supportsImages` / `supportsVideo` / `supportsReasoning`；上游未声明输出上限时不写 `maxOutputTokens`。 |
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

## 已知限制

- 只提供对话；不支持生图、embeddings、语音、决策接口、签到与 Key 续期。
- 限流窗口保存在账号的插件状态里，网关重启后归零；只统计对话与目录刷新。
- 并发超过 8 时由宿主排队，排队等待是网关级设置（默认约 10 秒，超时返回 503 `account_busy`），插件无法调整。
- 今日档位的字段名与含义来自上游返回与控制台说明，官方文档未列出；上游不返回这些字段时不显示档位。
- 上游的模型目录、限额与每日额度可能随时调整，不同账号的限额也不同，以 `GET /v1/usage` 的返回为准。
- 上游响应慢时插件不缓冲，原样转发。

## 使用须知

Token Factory 是 AMD 官方的免费试用与开发服务，官方条款写明不适合生产环境、禁止转售访问权限。使用本插件即表示你同意遵守 AMD 的[服务条款](https://developer.amd.com.cn/radeon/)；本项目与 AMD、Agent2API 官方均无关联。

## 许可证

[AGPL-3.0-only](./LICENSE)，与 `agent2api-wasm-sdk` 一致。
