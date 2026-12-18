//! AMD Token Factory —— OpenAI 兼容接口的透传插件（developer.amd.com.cn）。
//!
//! 上游的 SSE 流除了 `data:` 行，还会带独立的 `id:` 事件和一个只有 `event: done`、
//! 没有 data 的空事件；严格的 OpenAI 客户端会对空事件做 JSON.parse 而报错。
//! 这里用 SDK 的 `SseDecoder` 只取 `data:` 行，由插件自己重写成标准的
//! `data: {...}\n\n` + `data: [DONE]\n\n`，其余字段一律丢弃。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};
use sha2::{Digest, Sha256};

sdk::export_provider!(handle);

const PROVIDER_ID: &str = "amd-token-factory";
const LABEL: &str = "AMD Token Factory";
const BASE: &str = "https://developer.amd.com.cn/radeon/api/v1";
const CATALOG_TTL_MS: i64 = 10 * 60 * 1000;
/// 官方平台准入的典型值是每个 API Key 每分钟 30 次、同时最多 8 个请求；
/// 实际 RPM 以 `GET /v1/usage` 返回的 `rpm_limit` 为准。并发层交给宿主：
/// `account_features.concurrency_default = 8` 由宿主选路/准入执行，插件不记并发。
/// 宿主没有插件级默认 RPM 的扩展点，因此 RPM 由插件按账号做 60 秒滑动窗口：
/// 默认 30，查询到真实 `rpm_limit` 后按该值执行（对话与目录刷新共用）；超限返回
/// 429 并由宿主按 reset_at 冷却/切号。新建账号时的在线校验尚在落库前，不进入窗口。
const DEFAULT_RPM_LIMIT: usize = 30;
const RPM_WINDOW_MS: i64 = 60_000;
/// 查询到的 `rpm_limit` 策略缓存时长；到期后回退到默认值，等待下一次用量查询重新学习。
const RPM_POLICY_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 防止异常响应把持久化状态撑大；高于此值按默认上限执行，不放大窗口。
const MAX_OBSERVED_RPM: u64 = 10_000;
const CONCURRENCY_DEFAULT: u32 = 8;

fn metadata() -> Value {
    use sdk::error_rules::attach;
    let meta = json!({
        "id": PROVIDER_ID,
        "label": LABEL,
        "order": 60,
        "capabilities": {
            "chat": true, "stateful": false, "refresh": false, "model_refresh": true,
            "usage": true, "checkin": false, "claims": false, "web_login": false,
            "sse_model_rewrite": false, "sse_strip_newline_chunks": false,
            "anonymous_default_session": false, "system_proxy_when_unset": false,
            "refresh_uses_account": true, "supports_default_model": false, "env_credentials": false
        },
        "login_methods": [
            { "kind": "token", "label": "API Key", "placeholder": "粘贴 AMD Token Factory 的 API Key", "extra_fields": [] }
        ],
        "account_features": {
            "usage": true, "identifier": ["tokenTail"], "long_lived": true,
            "concurrency_default": CONCURRENCY_DEFAULT,
            // 余额格旁挂「积分明细」入口：后端 query_usage 会产出 credits[]（今日剩余 / 已用 / 上限 /
            // Token / 请求数 / 档位），点开一定有逐行读数。
            "credit_detail": true,
            // 明确声明没有缺省余额规则：Token Factory 的每日 pts 是可用额度，
            // 不应被宿主「余额低于阈值就跳过」的通用兜底提前停用；用户要限制可自行配置。
            "default_limiters": []
        },
        "refusal_finishes": [], "refusal_markers": [],
        // 不内置硬编码兜底清单：模型目录完全来自上游 /models 的刷新结果。
        "default_models": []
    });
    attach(meta, vec![], vec![])
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "admin.action" if params["action"] == "auth.methods" => Ok(auth_methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "account.normalize" => normalize(&params),
        "account.view" => Ok(view(&params["secret"])),
        "account.identity" => Ok(json!(identity(&params["secret"])?)),
        // 长期 API Key 没有续期接口：只回读同一份凭据，不伪造续期。
        // 宿主约定：token.ensure / token.refresh 必须返回字符串（不是 secret 对象）。
        "token.ensure" | "token.refresh" => {
            let record = sdk::account()?;
            Ok(Value::String(token(&record["secret"])?))
        }
        "token.expiring" => Ok(json!(false)),
        "usage.query" => query_usage(),
        "models.list" => models_list(&params),
        "models.refresh" => models_refresh(&params),
        "conversation" => {
            conversation(params)?;
            Ok(Value::Null)
        }
        "classify" => Ok(classify(status_of(&params), &params["body"])),
        "is_error_response" => Ok(json!(
            status_of(&params) >= 400 || has_error(&params["body"])
        )),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(retry_decision(&params)),
        "retry_advice" => Ok(Value::Null),
        "refusal_markers" => Ok(json!({ "finishes": [], "markers": [] })),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "reasoning_patch" => Ok(json!({
            "action": "skip", "reason": "按原始请求透传思考参数，不按模型名猜测"
        })),
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        _ => Err(Error::unsupported()),
    }
}

// ---------------------------------------------------------------- 账号

fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

fn clean_token(raw: &str) -> String {
    let mut token = raw.trim().to_string();
    while token
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        token = token[7..].trim().to_string();
    }
    token
}

/// 凭据可能是纯字符串，也可能是带 token / apiKey / accessToken 等字段的对象。
fn token_from(value: &Value) -> String {
    match value {
        Value::String(raw) => clean_token(raw),
        Value::Object(_) => clean_token(&text(
            value,
            &[
                "token",
                "apiKey",
                "api_key",
                "accessToken",
                "access_token",
                "key",
            ],
        )),
        _ => String::new(),
    }
}

fn token(secret: &Value) -> Result<String> {
    let token = token_from(secret);
    if token.is_empty() {
        Err(Error::http(
            401,
            "AMD Token Factory 账号缺少 API Key，请重新粘贴",
        ))
    } else if token.len() > 8192
        || !token.is_ascii()
        || token.bytes().any(|byte| {
            byte.is_ascii_whitespace() || byte.is_ascii_control() || matches!(byte, b';' | b',')
        })
    {
        Err(Error::http(
            400,
            "API Key 格式无效，请只粘贴 Key 本身（不要带 Bearer、Cookie 或多余内容）",
        ))
    } else {
        Ok(token)
    }
}

fn token_tail(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

/// 身份用 Key 的 SHA-256 前 16 位十六进制：不泄露 Key，且不同 Key 不会撞名。
fn identity(secret: &Value) -> Result<String> {
    let token = token(secret)?;
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("amd-{}", &hex[..16]))
}

fn view(secret: &Value) -> Value {
    let token = token_from(secret);
    let name = text(secret, &["name"]);
    json!({
        "name": if name.is_empty() || (!token.is_empty() && name.contains(&token)) {
            format!("{LABEL} {}", token_tail(&token))
        } else {
            name
        },
        "tokenTail": token_tail(&token),
        "hasToken": !token.is_empty(),
        "canRefresh": false
    })
}

fn auth_methods(locale: &str) -> Value {
    let (paste, placeholder, instructions, import, credential, import_hint) = if locale
        .starts_with("en")
    {
        (
                "Enter API key",
                "Paste your AMD Token Factory API key",
                "Paste an AMD Token Factory API key to add the account. The key is verified online and the model catalog is fetched when the account is added.",
                "Import credentials text",
                "Credentials JSON or API key",
                "Select or paste credentials text (JSON or a plain key) to import the account.",
            )
    } else {
        (
            "粘贴 API Key",
            "粘贴 AMD Token Factory 的 API Key",
            "粘贴 AMD Token Factory 的 API Key 即可添加账号；添加时会联网校验 Key 并拉取模型目录。",
            "导入凭证文本",
            "凭证 JSON 或 API Key",
            "选择或粘贴凭证文本（JSON 或纯 Key）即可导入账号。",
        )
    };
    json!({ "methods": [
        { "methodIndex": 0, "type": "api", "label": paste, "prompts": [
            { "key": "token", "type": "text", "label": "API Key", "secret": true, "placeholder": placeholder }
          ], "instructions": instructions },
        { "methodIndex": 1, "type": "api", "label": import, "prompts": [
            { "key": "credentialText", "type": "text", "label": credential, "secret": true }
          ], "instructions": import_hint }
    ] })
}

fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let mut raw = String::new();
    match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            if let Some(index) = payload.get("methodIndex") {
                if !index.as_u64().is_some_and(|index| index <= 1) {
                    return Err(Error::http(400, "登录方式已变化，请重新选择"));
                }
            }
            let inputs = payload
                .get("inputs")
                .filter(|value| value.is_object())
                .unwrap_or(payload);
            raw = token_from(inputs);
            if raw.is_empty() {
                raw = token_from(payload);
            }
            if raw.is_empty() {
                for key in ["credentialText", "credentialJson"] {
                    let text = payload
                        .get(key)
                        .or_else(|| inputs.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty());
                    if let Some(text) = text {
                        raw = match serde_json::from_str::<Value>(text) {
                            Ok(value) => token_from(&value),
                            Err(_) => clean_token(text),
                        };
                        break;
                    }
                }
            }
        }
        Some("file_text") => {
            let text = source["content"].as_str().unwrap_or("").trim();
            raw = match serde_json::from_str::<Value>(text) {
                Ok(value) => token_from(&value),
                Err(_) => clean_token(text),
            };
        }
        Some("file_base64") | Some("desktop") => {
            return Err(Error::http(
                400,
                "AMD Token Factory 只支持粘贴 API Key 或导入文本凭证",
            ))
        }
        _ => {}
    }
    if raw.is_empty() {
        raw = token_from(&params["secret"]);
    }
    if raw.is_empty() {
        raw = token_from(params);
    }
    let token = token(&Value::String(raw))?;
    // 添加账号是显式登录：联网校验 Key，并确认能读到模型目录。
    let payload = fetch_models(&token).map_err(|mut error| {
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        error
    })?;
    let _count = model_rows(&payload).map(Vec::len).unwrap_or(0);
    let mut name = text(params, &["name"]);
    if name.contains(&token) {
        name.clear();
    }
    if name.is_empty() {
        name = format!("{LABEL} {}", token_tail(&token));
    }
    let secret = json!({ "token": token, "name": name });
    Ok(json!({
        "identity": identity(&secret)?,
        "public": view(&secret),
        "secret": secret,
        "desktop": false
    }))
}

// ---------------------------------------------------------------- 模型目录

fn model_rows(payload: &Value) -> Option<&Vec<Value>> {
    payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array())
}

fn fetch_models(token: &str) -> Result<Value> {
    let response = http::open(
        "GET",
        &format!("{BASE}/models"),
        json!({ "Authorization": format!("Bearer {token}"), "Accept": "application/json" }),
        None,
    )
    .map_err(|mut error| {
        error.message = format!("模型目录查询失败：{}", error.message);
        error
    })?;
    let status = response.status;
    let header_reset = retry_reset_from_headers(&response.headers, sdk::now());
    let bytes = response.bytes(4 * 1024 * 1024)?;
    if !(200..300).contains(&status) {
        return Err(error_from_bytes_with_reset(status, &bytes, header_reset));
    }
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::http(502, "模型目录查询未返回有效 JSON"))?;
    if has_error(&payload) {
        return Err(http_error(502, &payload));
    }
    Ok(payload)
}

fn empty_catalog() -> Value {
    json!({ "models": [], "meta": { "remote": false, "refreshed_at": 0 } })
}

fn models_list(params: &Value) -> Result<Value> {
    // 目录按账号隔离；没有账号时不能借用别人的目录。
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(empty_catalog());
    }
    let value = sdk::catalog::cached()?;
    Ok(if value["models"].is_array() && value["meta"].is_object() {
        value
    } else {
        empty_catalog()
    })
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

fn bounded_text(value: &Value, max_chars: usize) -> Option<String> {
    let raw = value.as_str()?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.chars().take(max_chars).collect())
    }
}

/// 把上游 /models 的一条记录映射成网关认识的模型能力字段（继承上游，不猜）。
/// - 只收输出模态含 text 的对话模型：上游目录里的 embedding / decision 专用模型跳过；
/// - maxInputTokens ← context_length（上游为 0 视为未声明，不写脏值）；
/// - supportsToolCall / supportsImages / supportsReasoning / supportsVideo ←
///   providers[].tools/vision/reasoning/video 或 supported_parameters / 输入模态；
/// - 上游没有声明输出上限（top_provider 无 max_completion_tokens），所以不写 maxOutputTokens。
/// - 文档列出的附加元数据同时保留在目录记录里：文本/列表/布尔展示字段放在顶层
///   （复合开关用 `jsonOutput` / `structuredOutputs`），完整原始字段放进 `upstream`，
///   避免把上游每 token 的 pts 价格误当成网关的货币定价。
fn catalog_entry(row: &Value) -> Option<Value> {
    let id = row["id"].as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let outputs = row
        .pointer("/architecture/output_modalities")
        .and_then(Value::as_array)
        .or_else(|| row["output"].as_array());
    if let Some(outputs) = outputs {
        let is_text = outputs.iter().any(|item| {
            item.as_str()
                .is_some_and(|m| m.eq_ignore_ascii_case("text"))
        });
        if !is_text {
            return None;
        }
    }
    let providers = row["providers"].as_array();
    let any_provider = |key: &str| {
        providers.is_some_and(|list| {
            list.iter()
                .any(|provider| provider[key].as_bool() == Some(true))
        })
    };
    let params = row["supported_parameters"].as_array();
    let has_param = |names: &[&str]| {
        params.is_some_and(|list| {
            list.iter().any(|param| {
                param
                    .as_str()
                    .is_some_and(|text| names.iter().any(|name| text.eq_ignore_ascii_case(name)))
            })
        })
    };
    let inputs = row
        .pointer("/architecture/input_modalities")
        .and_then(Value::as_array);
    let has_input = |name: &str| {
        inputs.is_some_and(|list| {
            list.iter()
                .any(|item| item.as_str().is_some_and(|m| m.eq_ignore_ascii_case(name)))
        })
    };
    let name = row["name"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(id);
    let mut model = json!({
        "id": id,
        "name": name,
        "supportsToolCall": any_provider("tools") || has_param(&["tools", "tool_choice"]),
        "supportsImages": any_provider("vision") || has_input("image"),
        "supportsVideo": any_provider("video") || has_input("video"),
        "supportsReasoning": any_provider("reasoning") || has_param(&["reasoning_effort", "reasoning"])
    });
    if let Some(context) = row["context_length"].as_u64().filter(|value| *value >= 1) {
        model["maxInputTokens"] = json!(context);
    }
    let output_limit = row["max_output_tokens"]
        .as_u64()
        .or_else(|| row["maxOutputTokens"].as_u64())
        .or_else(|| {
            row.pointer("/top_provider/max_completion_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            providers.and_then(|list| {
                list.iter()
                    .filter_map(|provider| provider["max_output_tokens"].as_u64())
                    .max()
            })
        })
        .filter(|value| *value >= 1);
    if let Some(limit) = output_limit {
        model["maxOutputTokens"] = json!(limit);
    }
    if let Some(description) = bounded_text(&row["description"], 4096) {
        model["description"] = json!(description);
    }
    if let Some(family) = bounded_text(&row["family"], 256) {
        model["family"] = json!(family);
    }
    if let Some(stability) = bounded_text(&row["stability"], 64) {
        model["stability"] = json!(stability);
    }
    if let Some(aliases) = row["aliases"].as_array() {
        let aliases: Vec<String> = aliases
            .iter()
            .filter_map(|alias| bounded_text(alias, 512))
            .take(128)
            .collect();
        if !aliases.is_empty() {
            model["aliases"] = json!(aliases);
        }
    }
    if let Some(free) = row["free"].as_bool() {
        model["free"] = json!(free);
    }
    if let Some(json_output) = row["json_output"].as_bool() {
        model["jsonOutput"] = json!(json_output);
    }
    if let Some(structured_outputs) = row["structured_outputs"].as_bool() {
        model["structuredOutputs"] = json!(structured_outputs);
    }
    let mut upstream = serde_json::Map::new();
    for key in [
        "description",
        "family",
        "aliases",
        "architecture",
        "providers",
        "pricing",
        "context_length",
        "supported_parameters",
        "json_output",
        "structured_outputs",
        "free",
        "stability",
    ] {
        if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
            upstream.insert(key.to_string(), value.clone());
        }
    }
    if !upstream.is_empty() {
        model["upstream"] = Value::Object(upstream);
    }
    Some(model)
}

fn models_refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        // 主程序会为每个账号单独调度；尚未加号不是上游失败。
        return Ok(outcome(empty_catalog(), false, None));
    }
    let previous = models_list(params)?;
    let record = sdk::account()?;
    let token = token(&record["secret"])?;
    if params["force"].as_bool() != Some(true) {
        let age = sdk::now().saturating_sub(previous["meta"]["refreshed_at"].as_i64().unwrap_or(0));
        if previous["meta"]["remote"] == true && (0..CATALOG_TTL_MS).contains(&age) {
            return Ok(outcome(previous, false, None));
        }
    }
    // 官方文档：列出模型不占并发名额，但计入每分钟请求限额。目录刷新走同一个动态账号窗口；
    // 窗口已满时保留旧目录并把原因作为 message 返回，不把账号标成失败或冷却。
    if let Err(error) = acquire_rate_slot() {
        return Ok(outcome(previous, false, Some(error.message)));
    }
    let payload = match fetch_models(&token) {
        Ok(payload) => payload,
        Err(error) if matches!(error.code.as_deref(), Some("account_changed" | "forbidden")) => {
            return Err(error)
        }
        Err(error) => return Ok(outcome(previous, false, Some(error.message))),
    };
    let Some(rows) = model_rows(&payload) else {
        return Ok(outcome(
            previous,
            false,
            Some("模型目录格式无法识别（保留现有清单）".to_string()),
        ));
    };
    if rows.len() > 4096
        || rows.iter().any(|row| {
            row["id"].as_str().is_none_or(|id| {
                id.trim().is_empty() || id.len() > 512 || id.chars().any(char::is_control)
            })
        })
    {
        return Ok(outcome(
            previous,
            false,
            Some("模型目录条目无效或超过限制（保留现有清单）".to_string()),
        ));
    }
    let mut models: Vec<Value> = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(model) = catalog_entry(row) else {
            continue;
        };
        let id = model["id"].as_str().unwrap_or("");
        if models
            .iter()
            .any(|existing| existing["id"].as_str() == Some(id))
        {
            continue;
        }
        models.push(model);
    }
    if models.is_empty() {
        return Ok(outcome(
            previous,
            false,
            Some("上游目录里没有可用的文本对话模型（保留现有清单）".to_string()),
        ));
    }
    Ok(sdk::catalog::refreshed(models))
}

// ---------------------------------------------------------------- 用量 / 余额查询

fn amount(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        .filter(|number| number.is_finite())
}

fn count_of(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
}

/// 余额格展示串用的紧凑数字：最多 4 位小数，去掉尾随的 0。
fn compact_number(value: f64) -> String {
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

/// 上游 GET /v1/usage（文档：用量和配额）。它按 API Key 返回每日 pts 额度、
/// 今日摘要与按模型统计；字段名带 _usd，但单位是 Token Factory 的 pts，不是钱、也不扣积分。
/// 另外带上游返回的 tf_credits_* 档位字段（今日档位）。
/// 报告上游返回的每日额度、今日摘要与档位扩展。成功响应里的 `rpm_limit`
/// 同时写入账号策略，作为后续实际限流上限（默认值仅在尚未观测到时使用）。
fn query_usage() -> Result<Value> {
    let record = sdk::account()?;
    let token = token(&record["secret"])?;
    let response = http::open(
        "GET",
        &format!("{BASE}/usage"),
        json!({ "Authorization": format!("Bearer {token}"), "Accept": "application/json" }),
        None,
    )
    .map_err(|mut error| {
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        error
    })?;
    let status = response.status;
    let header_reset = retry_reset_from_headers(&response.headers, sdk::now());
    let bytes = response.bytes(4 * 1024 * 1024)?;
    if !(200..300).contains(&status) {
        let mut error = error_from_bytes_with_reset(status, &bytes, header_reset);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::http(502, "AMD Token Factory 用量接口未返回有效 JSON"))?;
    if has_error(&payload) {
        let mut error = http_error_with_reset(502, &payload, header_reset);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let report = usage_report(&payload)?;
    if let Some(limit) = report["rpmLimit"].as_u64() {
        // 用量查询本身成功即可返回；策略缓存写入失败不篡改额度读数，下次查询再学。
        let _ = save_observed_rpm_limit(limit);
    }
    Ok(report)
}

fn usage_report(payload: &Value) -> Result<Value> {
    let total = amount(&payload["daily_cost_limit_usd"])
        .ok_or_else(|| Error::http(502, "AMD Token Factory 用量响应缺少每日额度上限"))?;
    let used = amount(&payload["daily_cost_used_usd"])
        .ok_or_else(|| Error::http(502, "AMD Token Factory 用量响应缺少今日已用额度"))?;
    let remaining = amount(&payload["daily_cost_remaining_usd"]).unwrap_or((total - used).max(0.0));
    let reset_at = count_of(&payload["daily_reset_epoch"])
        .and_then(|seconds| seconds.checked_mul(1000))
        .map(|ms| json!(ms))
        .unwrap_or(Value::Null);
    let rpm_limit = count_of(&payload["rpm_limit"]);
    let today = &payload["today"];
    if !today.is_object() {
        return Err(Error::http(
            502,
            "AMD Token Factory 用量响应缺少今日用量摘要",
        ));
    }
    let requests = count_of(&today["requests"]).unwrap_or(0);
    let total_tokens = count_of(&today["total_tokens"]).unwrap_or(0);

    let mut credits = vec![
        json!({ "key": "daily-remaining", "name": "今日剩余额度", "balance": remaining, "unit": "pts", "snapshot": true }),
        json!({ "key": "daily-used", "name": "今日已用", "used": used, "unit": "pts", "daily": true, "snapshot": true }),
        json!({ "key": "daily-limit", "name": "每日额度上限", "balance": total, "unit": "pts", "snapshot": true }),
        json!({ "key": "today-tokens", "name": "今日 Token", "balance": total_tokens, "unit": "tokens", "snapshot": true }),
        json!({ "key": "today-requests", "name": "今日请求", "balance": requests, "unit": "次", "snapshot": true }),
    ];
    if let Some(errors) = count_of(&today["errors"]).filter(|errors| *errors > 0) {
        credits.push(json!({ "key": "today-errors", "name": "今日错误请求", "balance": errors, "unit": "次", "snapshot": true }));
    }
    // 今日档位：上游 /v1/usage 的 tf_credits_* 字段。官方文档没有列出它们，这里按字段名
    // 与控制台「积分兑换」的说明解读，原始值原样带出；上游没返回就不出这个键。
    //   tf_credits_plan_pro   已开启「积分兑换」
    //   tf_credits_paid_today 今天已用掉 1 积分（当天首次调用之后额度翻倍）
    //   tf_credits_tier       当前档位标识（"pro" = 兑换档，其余按基础档展示）
    //   tf_credits_day        扣积分所属自然日
    let tier_id = payload["tf_credits_tier"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let plan_pro = payload["tf_credits_plan_pro"].as_bool();
    let paid_today = payload["tf_credits_paid_today"].as_bool();
    let mut tier_label = "";
    let tier = tier_id.map(|id| {
        let label = if id.eq_ignore_ascii_case("pro") {
            "兑换档"
        } else {
            "基础档"
        };
        tier_label = label;
        let note = match (plan_pro, paid_today) {
            (Some(true), Some(true)) => "今日已用 1 积分",
            (Some(true), _) => "今日尚未调用，首次调用后升为兑换档",
            (Some(false), _) => "未开启积分兑换",
            _ => "",
        };
        json!({
            "id": id, "label": label, "note": note,
            "planPro": plan_pro, "paidToday": paid_today,
            "day": payload["tf_credits_day"].clone(),
            "unfundedUntil": payload["tf_credits_unfunded_until"].clone()
        })
    });
    // 面板的余额格默认只显示「可用 X pts」，credits / wallets 属于悬停提示里的明细。
    // 所以档位另外写进 `availableView`（余额格直接显示），并在「积分明细」里占一行：
    // 行名带档位，数值用每分钟请求上限（明细行只认数值，非数字会显示成「—」）。
    match (tier.is_some(), rpm_limit) {
        (true, Some(rpm)) => credits.push(json!({
            "key": "tier", "name": format!("今日档位 · {tier_label}"), "balance": rpm, "unit": "次/分钟", "snapshot": true
        })),
        (false, Some(rpm)) => credits.push(json!({
            "key": "rpm-limit", "name": "每分钟请求上限", "balance": rpm, "unit": "次/分钟", "snapshot": true
        })),
        _ => {}
    }
    let mut wallets = Vec::new();
    if let Some(tier) = &tier {
        let mut view = tier["label"].as_str().unwrap_or("").to_string();
        if let Some(rpm) = rpm_limit {
            view.push_str(&format!("，每分钟 {rpm} 次"));
        }
        if let Some(note) = tier["note"].as_str().filter(|note| !note.is_empty()) {
            view.push_str(&format!("（{note}）"));
        }
        wallets.push(json!({ "type": "tier", "displayName": "今日档位", "balanceView": view }));
    }
    let quota_sources = vec![json!({
        "id": "account", "label": "Token Factory 每日额度", "provider": PROVIDER_ID,
        "unit": "pts", "remaining": remaining, "total": total, "used": used,
        "unlimited": false, "resetsAt": reset_at.clone()
    })];
    let mut report = json!({
        "provider": PROVIDER_ID,
        "available": remaining,
        "unlimited": false,
        "unit": "pts",
        "credits": credits,
        "wallets": wallets,
        "tier": tier,
        "quotaSources": quota_sources,
        "warnings": [],
        "rpmLimit": rpm_limit,
        "today": today,
        "byModel": payload["by_model"].clone(),
        "dailyResetAt": reset_at,
        "raw": payload,
    });
    // 明确告诉界面：额度已用尽时剩余为 0（而上游返回其它形状时上面已经报错，不伪装成 0）。
    if remaining <= 0.0 {
        report["exhausted"] = json!(true);
    }
    if tier.is_none() {
        if let Some(object) = report.as_object_mut() {
            object.remove("tier");
        }
    } else {
        report["availableView"] =
            json!(format!("{} pts · {tier_label}", compact_number(remaining)));
    }
    Ok(report)
}

// ---------------------------------------------------------------- 对话转发

#[derive(Default)]
struct Output {
    started: bool,
    complete: bool,
}

impl Output {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        Ok(())
    }

    /// 收到一个上游 data 事件：原样转发其 JSON，只重写 SSE 外壳。
    fn event(&mut self, data: &str) -> Result<()> {
        if self.complete {
            return Ok(());
        }
        if data.trim() == "[DONE]" {
            self.start()?;
            sdk::stream_bytes(b"data: [DONE]\n\n")?;
            self.complete = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| Error::http(502, "AMD Token Factory 上游流式事件不是有效 JSON"))?;
        if has_error(&value) {
            return Err(upstream_error(&value));
        }
        self.start()?;
        sdk::stream_bytes(format!("data: {data}\n\n").as_bytes())
    }

    fn consume(&mut self, mut response: http::Response) -> Result<()> {
        let content_type = response.headers["content-type"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("application/json") {
            // 上游没按流式返回：把完整回答折成单个 chunk，再补 [DONE]。
            let bytes = response.bytes(4 * 1024 * 1024)?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| Error::http(502, "AMD Token Factory 上游未返回有效的模型响应"))?;
            if has_error(&value) {
                return Err(upstream_error(&value));
            }
            let choices = value["choices"]
                .as_array()
                .ok_or_else(|| Error::http(502, "AMD Token Factory 上游模型响应缺少 choices"))?;
            let mut deltas = Vec::with_capacity(choices.len());
            for (index, choice) in choices.iter().enumerate() {
                let mut choice = choice.clone();
                let mut delta = choice["message"].clone();
                if let Some(calls) = delta["tool_calls"].as_array_mut() {
                    for (index, call) in calls.iter_mut().enumerate() {
                        if call.is_object() {
                            call["index"] = json!(index);
                        }
                    }
                }
                choice["delta"] = delta;
                if choice["index"].is_null() {
                    choice["index"] = json!(index);
                }
                if let Some(choice) = choice.as_object_mut() {
                    choice.remove("message");
                }
                deltas.push(choice);
            }
            value["object"] = json!("chat.completion.chunk");
            value["choices"] = json!(deltas);
            self.event(&value.to_string())?;
            return self.event("[DONE]");
        }
        if content_type.contains("text/html") {
            return Err(Error::http(
                502,
                "AMD Token Factory 上游返回了网页而不是模型回答",
            ));
        }
        let mut decoder = SseDecoder::default();
        while let Some(bytes) = response.read()? {
            for data in decoder.push(&bytes)? {
                self.event(&data)?;
            }
            if self.complete {
                return Ok(());
            }
        }
        // 允许最后的 [DONE] 没带空行；仍不能把缺少结束标志的断流算成功。
        for data in decoder.push(b"\n\n")? {
            self.event(&data)?;
        }
        if self.complete {
            Ok(())
        } else {
            Err(Error::http(
                502,
                "AMD Token Factory 上游流提前中断，未收到完整结束标记",
            ))
        }
    }
}

/// 只接受可安全用于分钟窗口计数的正上限；上游异常返回的 0 或放大值不会写入状态。
fn usable_rpm_limit(limit: u64) -> Option<usize> {
    (1..=MAX_OBSERVED_RPM)
        .contains(&limit)
        .then_some(limit as usize)
}

/// 把 `/v1/usage` 返回的 `rpm_limit` 记为账号策略，后续对话/模型刷新按它限流。
/// 文档说明不同 Key 的限额可能不同；默认 30 只用于尚未查到真实值的账号。
fn save_observed_rpm_limit(limit: u64) -> Result<()> {
    let Some(limit) = usable_rpm_limit(limit) else {
        return Ok(());
    };
    for _ in 0..16 {
        let snapshot = sdk::state::get(sdk::state::Scope::Account, "rpm_policy", 1)?;
        if snapshot.value["rpm_limit"].as_u64() == Some(limit as u64) {
            return Ok(());
        }
        let updated = sdk::state::compare_exchange(
            sdk::state::Scope::Account,
            "rpm_policy",
            1,
            snapshot.revision,
            json!({ "rpm_limit": limit }),
            RPM_POLICY_TTL_MS,
        )?;
        if updated {
            return Ok(());
        }
    }
    Err(Error::new("限流策略并发更新未提交"))
}

/// 读取已学到的 RPM 策略；状态尚未写入、已过期或不可读时回退到默认 30，避免不限流放行。
fn effective_rpm_limit() -> usize {
    sdk::state::get(sdk::state::Scope::Account, "rpm_policy", 1)
        .ok()
        .and_then(|snapshot| snapshot.value["rpm_limit"].as_u64())
        .and_then(usable_rpm_limit)
        .unwrap_or(DEFAULT_RPM_LIMIT)
}

/// 在给定窗口快照上申请一个时间戳，不修改传入的旧状态：
/// 过期记录先剔除；未满额时返回追加了 `now_ms` 的新数组，满额时返回最早记录滑出窗口的
/// 恢复时刻，由调用方把它作为 429 的 `reset_at`。CAS 冲突后的重试必须基于最新快照重算。
/// 纯函数形式的滑动窗口准入：CAS 冲突后每次都拿最新快照调用它重新判断。
fn reserve_rate_slot(
    stamps: &[i64],
    now_ms: i64,
    limit: usize,
) -> std::result::Result<Vec<i64>, i64> {
    let mut active: Vec<i64> = stamps
        .iter()
        .copied()
        .filter(|stamp| now_ms.saturating_sub(*stamp) < RPM_WINDOW_MS)
        .collect();
    if active.len() >= limit {
        let reset_at = active
            .iter()
            .min()
            .copied()
            .unwrap_or(now_ms)
            .saturating_add(RPM_WINDOW_MS);
        return Err(reset_at);
    }
    active.push(now_ms);
    Ok(active)
}

/// 账号级 60 秒滑动窗口限流。数量优先取上游 `/v1/usage` 最近一次返回的
/// `rpm_limit`，尚未观测到时用文档典型值 30。状态按账号隔离，每次准入都由
/// compare_exchange 原子提交；竞争耗尽也必须拒绝，不能在未记账时放行。
fn acquire_rate_slot() -> Result<()> {
    let now = sdk::now();
    let limit = effective_rpm_limit();
    for _ in 0..64 {
        let snapshot = sdk::state::get(sdk::state::Scope::Account, "rpm", 1)?;
        let stamps: Vec<i64> = snapshot.value["stamps"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let stamps = match reserve_rate_slot(&stamps, now, limit) {
            Ok(stamps) => stamps,
            Err(reset_at) => {
                return Err(Error::http(
                    429,
                    format!("AMD Token Factory 限流：每分钟最多 {limit} 次请求"),
                )
                .with_code("rate_limit_exceeded")
                .with_reset(Some(reset_at)));
            }
        };
        let updated = sdk::state::compare_exchange(
            sdk::state::Scope::Account,
            "rpm",
            1,
            snapshot.revision,
            json!({ "stamps": stamps }),
            RPM_WINDOW_MS * 2,
        )?;
        if updated {
            return Ok(());
        }
    }
    Err(Error::http(
        503,
        "AMD Token Factory 限流状态正被并发更新，本次请求未放行，请稍后重试",
    )
    .with_code("rate_limit_state_busy")
    .with_reset(Some(now.saturating_add(1_000))))
}

fn conversation(mut params: Value) -> Result<()> {
    let record = sdk::account()?;
    let token = token(&record["secret"])?;
    let mut body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::http(400, "请求体必须是 JSON 对象"))?;
    object.insert("stream".to_string(), json!(true));
    let mut options = object
        .get("stream_options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    options.insert("include_usage".to_string(), json!(true));
    object.insert("stream_options".to_string(), Value::Object(options));
    // 并发 8 由宿主按 account_features.concurrency_default 在选路层控制，这里只限 RPM。
    acquire_rate_slot()?;
    let response = http::open(
        "POST",
        &format!("{BASE}/chat/completions"),
        json!({
            "Authorization": format!("Bearer {token}"),
            "Accept": "text/event-stream",
            "Content-Type": "application/json"
        }),
        Some(&body),
    )?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let header_reset = retry_reset_from_headers(&response.headers, sdk::now());
        let bytes = response.bytes(1024 * 1024)?;
        let mut error = error_from_bytes_with_reset(status, &bytes, header_reset);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let mut output = Output::default();
    match output.consume(response) {
        Ok(()) => Ok(()),
        Err(mut error) => {
            error.message = error.message.replace(&token, "[凭据已隐藏]");
            if output.started {
                let _ = sdk::stream_event(&error_event(&error));
            }
            Err(error)
        }
    }
}

// ---------------------------------------------------------------- 错误分类

fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// 9999-12-31T23:59:59.999Z；高于这里的恢复时刻视为上游脏数据。
const MAX_DEADLINE_MS: i64 = 253_402_300_799_999;
const MAX_RETRY_AFTER_MS: f64 = 366.0 * 24.0 * 60.0 * 60.0 * 1000.0;

fn valid_deadline(value: i64) -> Option<i64> {
    (value > 0 && value <= MAX_DEADLINE_MS).then_some(value)
}

fn deadline_after(now_ms: i64, wait_ms: f64) -> Option<i64> {
    if !wait_ms.is_finite() || wait_ms <= 0.0 || wait_ms > MAX_RETRY_AFTER_MS {
        return None;
    }
    now_ms
        .checked_add(wait_ms.ceil() as i64)
        .and_then(valid_deadline)
}

/// 解析上游 HTTP 响应里的 `Retry-After-Ms` / `Retry-After`（秒），换算成毫秒时间戳。
/// 上游为中国站时文档给出的 `Retry-After` 是剩余秒数；毫秒头是常见的兼容扩展。
/// `Retry-After-Ms` 优先；只接受正的有限数值（小数秒向上取整），忽略 0、负数、
/// 非数字与超过 366 天的脏值。HTTP-date 写法不在当前上游契约内，不解析。
fn retry_reset_from_headers(headers: &Value, now_ms: i64) -> Option<i64> {
    let value = |name: &str| -> Option<f64> {
        let raw = headers.get(name)?;
        raw.as_f64()
            .or_else(|| raw.as_str()?.trim().parse::<f64>().ok())
    };
    if let Some(wait_ms) = value("retry-after-ms").and_then(|wait| deadline_after(now_ms, wait)) {
        return Some(wait_ms);
    }
    let seconds = value("retry-after")?;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > MAX_RETRY_AFTER_MS / 1000.0 {
        return None;
    }
    deadline_after(now_ms, seconds * 1000.0)
}

fn present_error(value: &Value) -> bool {
    !value.is_null() && value != &Value::Bool(false)
}

/// 错误可能位于 OpenAI 的顶层 `error`、平台准入的 `detail.error`、FastAPI 的
/// `detail`，或者本身就是错误对象。按“顶层 error → detail.error → detail → 整个 body”
/// 的优先级列出候选，供消息和业务码共用；这样嵌套在 `detail` 里的平台错误不会被当成
/// 无信息的“上游错误”，也不会把成功响应里的普通 `detail` 字段误当错误。
fn error_candidates(body: &Value) -> Vec<&Value> {
    let mut candidates = Vec::new();
    if let Some(error) = body.get("error").filter(|value| present_error(value)) {
        candidates.push(error);
    }
    if let Some(error) = body
        .pointer("/detail/error")
        .filter(|value| present_error(value))
    {
        candidates.push(error);
    }
    if let Some(detail) = body.get("detail").filter(|value| present_error(value)) {
        candidates.push(detail);
    }
    candidates.push(body);
    candidates
}

/// 提取文档里的字符串业务码（如 `invalid_api_key`、`token_rate_limit_exceeded`）。
/// 宿主归一化过的错误体会把原业务码放在 `providerCode`，因此它比通用的 `code` 优先；
/// 没有字符串码时再读 Anthropic 格式的 `error.type`。只接受短标识符，避免把任意消息或
/// 敏感正文写进错误码。数字状态码另外由 `upstream_code` 负责，二者并不互斥。
fn upstream_business_code(body: &Value) -> Option<String> {
    let candidates = error_candidates(body);
    for candidate in &candidates {
        // 宿主归一化过的错误体把原始业务码放在 providerCode；原始上游体没有该键。
        for key in ["providerCode", "provider_code", "code", "Code"] {
            let Some(value) = candidate.get(key) else {
                continue;
            };
            let raw = match value {
                Value::String(text) => Some(text.trim().to_string()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            };
            if let Some(raw) = raw.filter(|raw| {
                !raw.is_empty()
                    && raw.len() <= 128
                    && raw.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                    })
            }) {
                return Some(raw);
            }
        }
    }
    // Anthropic 格式的 error.type（authentication_error 等）是唯一的机器可读分类。
    for candidate in candidates {
        if let Some(kind) = candidate.get("type").and_then(Value::as_str) {
            let kind = kind.trim();
            if kind != "error"
                && !kind.is_empty()
                && kind.len() <= 128
                && kind
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            {
                return Some(kind.to_string());
            }
        }
    }
    None
}

fn status_of(params: &Value) -> u16 {
    ["status", "status_code", "code"]
        .iter()
        .find_map(|key| number(&params[*key]))
        .filter(|status| (100..600).contains(status))
        .map(|status| status as u16)
        .unwrap_or(502)
}

fn has_error(value: &Value) -> bool {
    value.get("error").is_some_and(present_error)
        || value.pointer("/detail/error").is_some_and(present_error)
}

fn error_message(body: &Value) -> String {
    for value in error_candidates(body) {
        if let Some(raw) = value.as_str().map(str::trim).filter(|raw| !raw.is_empty()) {
            return raw.chars().take(3000).collect();
        }
        for key in ["message", "Message", "msg", "detail"] {
            if let Some(raw) = value[key]
                .as_str()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            {
                return raw.chars().take(3000).collect();
            }
        }
    }
    "上游错误".to_string()
}

/// 提取上游的数字状态码（例如 `429`），保留 SDK 的 `upstream_code: Option<i64>` 语义；
/// 文档里的字符串业务码不会丢，见 `upstream_business_code`。
fn upstream_code(body: &Value) -> Option<i64> {
    error_candidates(body).into_iter().find_map(|value| {
        ["upstreamCode", "upstream_code", "code", "Code"]
            .iter()
            .find_map(|key| value.get(*key).and_then(number))
    })
}

/// 从错误体恢复绝对毫秒恢复时刻：优先宿主的 `resetAt` / `reset_at`，其次相对秒数
/// `retryAfterSecs` 等；忽略 0、负数、超出范围或溢出的值，绝不伪造“立刻可重试”。
fn reset_at_from_error_body(body: &Value, now_ms: i64) -> Option<i64> {
    if let Some(reset_at) = ["resetAt", "reset_at"]
        .iter()
        .find_map(|key| body.get(*key).and_then(number))
        .and_then(valid_deadline)
    {
        return Some(reset_at);
    }
    let seconds = [
        "retryAfterSecs",
        "retry_after_secs",
        "retryAfter",
        "retry_after",
    ]
    .iter()
    .find_map(|key| body.get(*key).and_then(number))?;
    if seconds <= 0 {
        return None;
    }
    now_ms
        .checked_add(seconds.checked_mul(1000)?)
        .and_then(valid_deadline)
}

/// 共享容量或入口 IP 类 429：换一个 API Key 不会增加模型、进程、全平台容量或改变出口 IP，
/// 因而不应冷却账号或切换账号。其余 429（Key 自己的 RPM/并发、长提示占用、账号日额度与
/// 未知 code）由宿主按账号冷却或切号处理。
fn shared_capacity_code(code: Option<&str>) -> bool {
    code.is_some_and(|code| {
        matches!(
            code,
            "ip_rate_limit_exceeded"
                | "model_concurrency_rate_limit_exceeded"
                | "process_concurrency_rate_limit_exceeded"
                | "global_concurrency_rate_limit_exceeded"
        )
    })
}

/// 生成宿主 `classify` 使用的错误分类。这里只有固定、不可续期的 API Key：
/// - 401/403 重试或再次读取同一凭据都不会成功，所以一律 Fatal，保留可读原因；
/// - 429 默认归入 `quota_limited`（account-key 限流、并发与日额度），只有明确属于
///   共享容量/IP 的 code 才作为 Fatal，避免模型或平台满载时误冷却账号；
/// - 其他错误保持 Fatal，由宿主自行决定是否向客户端呈现。
fn classify_at(status: u16, body: &Value, now_ms: i64) -> Value {
    let raw = error_message(body);
    let code = upstream_business_code(body);
    let mut message = format!("AMD Token Factory 上游返回 {status}: {raw}");
    if let Some(code) = code.as_deref().filter(|code| !raw.contains(*code)) {
        message.push_str(&format!(" [{code}]"));
    }
    // 这里只有固定 API Key，没有可续期的短期凭据：401/403 重试或“刷新”同一把
    // Key 都不会成功，应作为终态把可读原因交还客户端。
    let kind = match status {
        429 if !shared_capacity_code(code.as_deref()) => "quota_limited",
        _ => "fatal",
    };
    json!({
        "kind": kind, "status": status, "message": message,
        "upstream_code": upstream_code(body),
        "reset_at": reset_at_from_error_body(body, now_ms)
    })
}

fn classify(status: u16, body: &Value) -> Value {
    classify_at(status, body, sdk::now())
}

fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let class = classify(status, body);
    let mut error = Error::http(
        status,
        class["message"]
            .as_str()
            .unwrap_or("AMD Token Factory 上游错误"),
    )
    .with_code(upstream_business_code(body).unwrap_or_else(|| "amd_upstream".to_string()));
    error.upstream_code = class["upstream_code"].as_i64();
    error.reset_at = class["reset_at"].as_i64();
    error
}

/// 合并错误体自带的恢复时间与 HTTP 响应头的 `Retry-After`，两者都存在时取更晚者：
/// 宁可等到两处要求都满足后再重试，也不因较早的时间戳提前撞回限流。
fn http_error_with_reset(status: u16, body: &Value, header_reset: Option<i64>) -> Error {
    let mut error = http_error(status, body);
    if let Some(header_reset) = header_reset.and_then(valid_deadline) {
        error.reset_at = Some(
            error
                .reset_at
                .map_or(header_reset, |body_reset| body_reset.max(header_reset)),
        );
    }
    error
}

/// 非 2xx 响应的统一入口：JSON 解析失败时保留原始正文作为原因，不吞掉平台纯文本错误；
/// 状态码、字符串业务码、数字码与合并后的恢复时间一起写入 SDK 的 `Error`，
/// 宿主据此冷却/切号或展示给客户端。
fn error_from_bytes_with_reset(status: u16, bytes: &[u8], header_reset: Option<i64>) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error_with_reset(status, &body, header_reset)
}

fn upstream_error(value: &Value) -> Error {
    let status = ["status", "status_code", "code"]
        .iter()
        .find_map(|key| {
            [&value["error"][*key], &value[*key]]
                .into_iter()
                .find_map(|field| {
                    field
                        .as_u64()
                        .or_else(|| field.as_str().and_then(|text| text.parse().ok()))
                        .filter(|status| (400..600).contains(status))
                })
        })
        .unwrap_or(502) as u16;
    http_error(status, value)
}

/// 已开始输出后的流内错误帧，字段名与宿主错误元数据对齐（`reset_at` 为毫秒时间戳）。
fn error_event(error: &Error) -> Value {
    json!({ "error": {
        "message": error.message,
        "status": error.status.unwrap_or(502),
        "type": "upstream_error",
        "code": error.code,
        "upstream_code": error.upstream_code,
        "reset_at": error.reset_at,
        "credential_scope": error.credential_scope
    } })
}

/// 计算从 0 起第 `attempt` 次重试前的等待毫秒数。基础退避为 1s、2s、4s……最高封顶 64s；
/// 错误体带 `Retry-After` 时先加上它，再叠加基础退避与 0..25% 的抖动，绝不早于上游要求。
/// 抖动由时钟、状态码与尝试序号派生，避免同一时刻失败的请求再次形成流量尖峰，
/// 也无需声明 `random.v1` 权限。
fn retry_delay_ms(status: u16, body: &Value, attempt: u64, now_ms: i64) -> u64 {
    let exponent = attempt.min(6) as u32;
    let base = 1_000_u64.saturating_mul(1_u64 << exponent);
    let advised = reset_at_from_error_body(body, now_ms)
        .and_then(|reset| u64::try_from(reset.saturating_sub(now_ms)).ok())
        .filter(|delay| *delay > 0);
    // 先遵守 Retry-After；在其基础上再叠加 1s 起、按尝试次数翻倍的退避。
    let floor = advised.unwrap_or(0).saturating_add(base);
    // 用时钟和尝试次数产生确定性的 0..25% 抖动；不依赖未声明的随机数能力。
    let mut seed = (now_ms as u64)
        ^ (status as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (attempt + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    seed ^= seed >> 30;
    seed = seed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    seed ^= seed >> 27;
    let jitter = seed % (floor / 4).max(1);
    floor.saturating_add(jitter)
}

/// 生成宿主的 `retry.decision`（仅在宿主准备重试时调用）：
/// - `budget == 0` 或 429 以外的 4xx：`stop`，确定性错误不重试；
/// - Key/账号自身的 429：`default`，沿用 `quota_limited` 与 `reset_at` 的冷却/切号流程；
/// - 共享容量/IP 的 429，以及瞬时故障 502/503：`retry`，给出遵守 `Retry-After` 的退避时长；
/// - 其余状态码：`default`，交由宿主统一错误规则决定。
fn retry_decision_at(params: &Value, now_ms: i64) -> Value {
    if params.get("budget").and_then(Value::as_u64) == Some(0) {
        return json!({ "action": "stop", "reason": "宿主施加的重试预算已用尽" });
    }
    let body = &params["body"];
    let status = number(&params["status"])
        .or_else(|| number(&body["status"]))
        .filter(|status| (100..600).contains(status))
        .unwrap_or(502) as u16;
    let attempt = params["attempt"].as_u64().unwrap_or(0);
    if status == 429 {
        let code = upstream_business_code(body);
        if shared_capacity_code(code.as_deref()) {
            let delay_ms = retry_delay_ms(status, body, attempt, now_ms);
            return json!({
                "action": "retry", "delay_ms": delay_ms,
                "reason": format!("上游共享容量暂时拥堵（HTTP 429，{}），退避后重试", code.unwrap_or_default())
            });
        }
        // 账号/Key 类 429 由 quota_limited 与 reset_at 交给宿主冷却或切号。
        return json!({ "action": "default" });
    }
    if matches!(status, 502 | 503) {
        let delay_ms = retry_delay_ms(status, body, attempt, now_ms);
        let reason = if status == 502 {
            "上游模型网关或服务后端不可达（HTTP 502），退避后重试"
        } else {
            "上游容量暂时不足（HTTP 503），按 Retry-After 或指数退避后重试"
        };
        return json!({ "action": "retry", "delay_ms": delay_ms, "reason": reason });
    }
    if (400..500).contains(&status) {
        return json!({
            "action": "stop",
            "reason": format!("HTTP {status} 属于确定性客户端错误，不自动重试")
        });
    }
    json!({ "action": "default" })
}

fn retry_decision(params: &Value) -> Value {
    retry_decision_at(params, sdk::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_inherits_upstream_capabilities() {
        let row = json!({
            "id": "DeepSeek-V4.1-Flash", "name": "DeepSeek-V4.1-Flash",
            "output": ["text"], "architecture": {"output_modalities": ["text"], "input_modalities": ["text", "image"]},
            "providers": [{"tools": true, "vision": true, "reasoning": true, "streaming": true}],
            "context_length": 1048576,
            "supported_parameters": ["temperature", "tools", "reasoning_effort"]
        });
        let model = catalog_entry(&row).expect("chat model kept");
        assert_eq!(model["id"], "DeepSeek-V4.1-Flash");
        assert_eq!(model["maxInputTokens"], 1048576);
        assert_eq!(model["supportsToolCall"], true);
        assert_eq!(model["supportsImages"], true);
        assert_eq!(model["supportsReasoning"], true);
        assert_eq!(model["supportsVideo"], false);
        assert!(model.get("maxOutputTokens").is_none());
    }

    #[test]
    fn catalog_skips_embedding_and_decision_models() {
        for output in ["embedding", "decision"] {
            let row = json!({"id": "aux", "output": [output], "architecture": {"output_modalities": [output]}});
            assert!(catalog_entry(&row).is_none());
        }
        let mut row = json!({"id": "m", "output": ["text"], "context_length": 0});
        row["providers"] = json!([{"tools": false, "reasoning": false}]);
        let model = catalog_entry(&row).unwrap();
        assert_eq!(model["maxInputTokens"].is_null(), true);
        assert_eq!(model["supportsToolCall"], false);
    }

    #[test]
    fn usage_report_uses_upstream_points() {
        let payload = json!({
            "rpm_limit": 30, "daily_cost_limit_usd": 2, "daily_cost_used_usd": 0.25, "daily_cost_remaining_usd": 1.75,
            "daily_reset_epoch": 1797523200,
            "today": {"requests": 36, "errors": 0, "total_tokens": 3322061},
            "by_model": [{"model": "DeepSeek-V4.1-Flash", "requests": 34}], "recent": []
        });
        let report = usage_report(&payload).unwrap();
        assert_eq!(report["available"], 1.75);
        assert_eq!(report["unit"], "pts");
        assert_eq!(report["unlimited"], false);
        assert_eq!(report["quotaSources"][0]["remaining"], 1.75);
        assert_eq!(report["quotaSources"][0]["total"], 2.0);
        assert_eq!(report["dailyResetAt"], 1797523200000i64);
        assert_eq!(report["credits"][0]["unit"], "pts");
        assert_eq!(report["today"]["requests"], 36);
    }

    #[test]
    fn usage_report_rejects_missing_ledger() {
        assert!(usage_report(&json!({"today": {"requests": 1}})).is_err());
        assert!(
            usage_report(&json!({"daily_cost_limit_usd": 2, "daily_cost_used_usd": 0.1})).is_err()
        );
    }

    #[test]
    fn usage_report_exposes_today_tier() {
        let redeemed = json!({
            "rpm_limit": 30, "daily_cost_limit_usd": 2, "daily_cost_used_usd": 0.2, "daily_cost_remaining_usd": 1.8,
            "daily_reset_epoch": 1797523200, "today": {"requests": 5, "errors": 0, "total_tokens": 100},
            "tf_credits_tier": "pro", "tf_credits_plan_pro": true, "tf_credits_paid_today": true,
            "tf_credits_unfunded_until": null, "tf_credits_day": "2026-12-17"
        });
        let report = usage_report(&redeemed).unwrap();
        assert_eq!(report["tier"]["id"], "pro");
        assert_eq!(report["tier"]["label"], "兑换档");
        assert_eq!(report["tier"]["paidToday"], true);
        assert_eq!(report["tier"]["day"], "2026-12-17");
        assert_eq!(report["wallets"][0]["displayName"], "今日档位");
        let view = report["wallets"][0]["balanceView"].as_str().unwrap();
        assert!(
            view.contains("兑换档")
                && view.contains("每分钟 30 次")
                && view.contains("今日已用 1 积分")
        );
        assert!(report["credits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["key"] == "tier"
                && row["name"] == "今日档位 · 兑换档"
                && row["balance"] == 30));
        assert_eq!(report["availableView"], "1.8 pts · 兑换档");

        // 已开启兑换、今天还没调用：仍是基础档，提示首次调用后升档
        let mut pending = redeemed.clone();
        pending["tf_credits_tier"] = json!("base");
        pending["tf_credits_paid_today"] = json!(false);
        let report = usage_report(&pending).unwrap();
        assert_eq!(report["tier"]["label"], "基础档");
        assert!(report["tier"]["note"]
            .as_str()
            .unwrap()
            .contains("尚未调用"));

        // 上游没有档位字段：不出 tier 键，也不显示档位
        let mut bare = redeemed.clone();
        for key in [
            "tf_credits_tier",
            "tf_credits_plan_pro",
            "tf_credits_paid_today",
            "tf_credits_unfunded_until",
            "tf_credits_day",
        ] {
            bare.as_object_mut().unwrap().remove(key);
        }
        let report = usage_report(&bare).unwrap();
        assert!(report.get("tier").is_none());
        assert!(report.get("availableView").is_none());
        assert!(report["wallets"].as_array().unwrap().is_empty());
        assert!(report["credits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["key"] == "rpm-limit"));
    }

    #[test]
    fn compact_number_trims_trailing_zeros() {
        assert_eq!(compact_number(1.8114584191805534), "1.8115");
        assert_eq!(compact_number(2.0), "2");
        assert_eq!(compact_number(0.0), "0");
        assert_eq!(compact_number(0.5), "0.5");
    }

    #[test]
    fn catalog_preserves_documented_metadata_without_reinterpreting_pts() {
        let pricing = json!({
            "prompt": "0.000001",
            "completion": "0.000002",
            "input_cache_read": "0.0000005"
        });
        let row = json!({
            "id": "Muse-1",
            "name": " Muse 1 ",
            "description": "  Useful model  ",
            "family": "Muse",
            "aliases": ["m1", "", "  "],
            "architecture": {
                "input_modalities": ["text", "image", "video"],
                "output_modalities": ["text"],
                "tokenizer": "muse-tokenizer"
            },
            "providers": [{
                "tools": true, "vision": true, "video": true, "reasoning": true,
                "pricing": { "prompt": "0.000001" }
            }],
            "pricing": pricing,
            "free": true,
            "stability": "beta",
            "json_output": true,
            "structured_outputs": false,
            "supported_parameters": ["tools", "response_format"],
            "context_length": 131072
        });
        let model = catalog_entry(&row).expect("text model kept");
        assert_eq!(model["name"], "Muse 1");
        assert_eq!(model["description"], "Useful model");
        assert_eq!(model["family"], "Muse");
        assert_eq!(model["aliases"], json!(["m1"]));
        assert_eq!(model["free"], true);
        assert_eq!(model["stability"], "beta");
        assert_eq!(model["jsonOutput"], true);
        assert_eq!(model["structuredOutputs"], false);
        assert_eq!(model["supportsToolCall"], true);
        assert_eq!(model["supportsImages"], true);
        assert_eq!(model["supportsVideo"], true);
        assert_eq!(model["supportsReasoning"], true);
        assert_eq!(model["maxInputTokens"], 131072);
        // 上游价格以 pts 计，只原样保留在 upstream；不写入网关的货币定价字段。
        assert!(model.get("pricing").is_none());
        assert_eq!(model["upstream"]["pricing"], pricing);
        assert_eq!(
            model["upstream"]["architecture"]["tokenizer"],
            "muse-tokenizer"
        );
        assert_eq!(
            model["upstream"]["providers"][0]["pricing"]["prompt"],
            "0.000001"
        );
        assert_eq!(
            model["upstream"]["supported_parameters"],
            row["supported_parameters"]
        );
    }

    #[test]
    fn reserve_rate_slot_uses_sliding_window_and_reported_limit() {
        let now = 1_000_000_i64;
        let stamps = [now - 61_000, now - 30_000];
        // 61 秒前的记录已过期；默认上限 2 时还有最后一个名额。
        assert_eq!(
            reserve_rate_slot(&stamps, now, 2),
            Ok(vec![now - 30_000, now])
        );
        // 上限 1 时只剩两条有效记录也不能再放行，恢复时刻是最早记录滑出窗口。
        assert_eq!(
            reserve_rate_slot(&[now - 30_000, now - 10_000], now, 1),
            Err(now + 30_000)
        );
        // 上游返回更大的 rpm_limit 后，同一个窗口可放行更多请求。
        assert_eq!(
            reserve_rate_slot(&[now - 10_000], now, 2),
            Ok(vec![now - 10_000, now])
        );
        assert_eq!(usable_rpm_limit(0), None);
        assert_eq!(usable_rpm_limit(1), Some(1));
        assert_eq!(usable_rpm_limit(30), Some(30));
        assert_eq!(usable_rpm_limit(60), Some(60));
        assert_eq!(
            usable_rpm_limit(MAX_OBSERVED_RPM),
            Some(MAX_OBSERVED_RPM as usize)
        );
        assert_eq!(usable_rpm_limit(MAX_OBSERVED_RPM + 1), None);
    }

    #[test]
    fn retry_after_headers_and_body_deadlines_are_preserved() {
        let now = 1_800_000_000_000_i64;
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": "30" }), now),
            Some(now + 30_000)
        );
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": " 0.1 " }), now),
            Some(now + 100)
        );
        // 毫秒头优先；无效值不会被当成零等待。
        assert_eq!(
            retry_reset_from_headers(
                &json!({ "retry-after": "30", "retry-after-ms": "1500" }),
                now
            ),
            Some(now + 1_500)
        );
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": "0" }), now),
            None
        );
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": "-5" }), now),
            None
        );
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": "soon" }), now),
            None
        );
        assert_eq!(
            retry_reset_from_headers(&json!({ "retry-after": "1e30" }), now),
            None
        );
        assert_eq!(
            reset_at_from_error_body(&json!({ "retryAfterSecs": 7 }), now),
            Some(now + 7_000)
        );
        assert_eq!(
            reset_at_from_error_body(&json!({ "resetAt": 0 }), now),
            None
        );
    }

    #[test]
    fn platform_rate_limit_is_not_mistaken_for_a_generic_error() {
        let now = 1_800_000_000_000_i64;
        let body = json!({
            "detail": {
                "error": {
                    "message": "Model API rate limit exceeded; please retry later",
                    "type": "rate_limit_error",
                    "code": "token_rate_limit_exceeded"
                }
            }
        });
        let class = classify_at(429, &body, now);
        assert_eq!(class["kind"], "quota_limited");
        assert_eq!(class["status"], 429);
        assert_eq!(
            upstream_business_code(&body).as_deref(),
            Some("token_rate_limit_exceeded")
        );
        assert_eq!(upstream_code(&body), None);
        let message = class["message"].as_str().unwrap();
        assert!(message.contains("Model API rate limit exceeded"));
        assert!(message.contains("[token_rate_limit_exceeded]"));

        let error = http_error_with_reset(429, &body, Some(now + 22_000));
        assert_eq!(error.status, Some(429));
        assert_eq!(error.code.as_deref(), Some("token_rate_limit_exceeded"));
        assert_eq!(error.reset_at, Some(now + 22_000));
        let event = error_event(&error);
        assert_eq!(event["error"]["reset_at"], now + 22_000);
        assert_eq!(event["error"]["code"], "token_rate_limit_exceeded");

        let gateway = json!({
            "error": {
                "message": "Daily usage limit exceeded: maximum $2 per period for this OneClick user.",
                "type": "rate_limit_error",
                "param": null,
                "code": "rate_limit_exceeded"
            }
        });
        assert_eq!(classify_at(429, &gateway, now)["kind"], "quota_limited");
        assert_eq!(
            upstream_business_code(&gateway).as_deref(),
            Some("rate_limit_exceeded")
        );
    }

    #[test]
    fn shared_capacity_429_does_not_poison_an_account_and_retries_with_delay() {
        let now = 1_800_000_000_000_i64;
        let body = json!({
            "detail": {
                "error": {
                    "message": "This model is currently busy",
                    "type": "rate_limit_error",
                    "code": "model_concurrency_rate_limit_exceeded"
                }
            }
        });
        let class = classify_at(429, &body, now);
        assert_eq!(class["kind"], "fatal");
        assert!(class["message"]
            .as_str()
            .unwrap()
            .contains("model_concurrency_rate_limit_exceeded"));

        let reset_at = now + 5_000;
        let error = http_error_with_reset(429, &body, Some(reset_at));
        assert_eq!(error.status, Some(429));
        assert_eq!(
            error.code.as_deref(),
            Some("model_concurrency_rate_limit_exceeded")
        );
        assert_eq!(error.reset_at, Some(reset_at));

        let decision = retry_decision_at(
            &json!({
                "status": 429,
                "body": {
                    "providerCode": "model_concurrency_rate_limit_exceeded",
                    "resetAt": reset_at
                },
                "attempt": 0,
                "budget": 3
            }),
            now,
        );
        assert_eq!(decision["action"], "retry");
        let delay = decision["delay_ms"].as_u64().unwrap();
        assert!((6_000..7_500).contains(&delay), "unexpected delay {delay}");
        assert!(decision["reason"]
            .as_str()
            .unwrap()
            .contains("model_concurrency_rate_limit_exceeded"));

        // 自己 Key 的 RPM/账号日额度仍归入 quota_limited，由宿主冷却或切号。
        let own = retry_decision_at(
            &json!({
                "status": 429,
                "body": { "providerCode": "token_rate_limit_exceeded" },
                "attempt": 0,
                "budget": 3
            }),
            now,
        );
        assert_eq!(own["action"], "default");
    }

    #[test]
    fn authentication_and_client_errors_are_fatal_and_not_retried() {
        let now = 1_800_000_000_000_i64;
        let gateway = json!({
            "error": {
                "message": "Unauthorized: No API key provided.",
                "type": "invalid_request_error",
                "param": null,
                "code": "invalid_api_key"
            }
        });
        let class = classify_at(401, &gateway, now);
        assert_eq!(class["kind"], "fatal");
        let error = http_error_with_reset(401, &gateway, None);
        assert_eq!(error.status, Some(401));
        assert_eq!(error.code.as_deref(), Some("invalid_api_key"));
        assert!(error.message.contains("Unauthorized"));
        for status in [400, 401, 403, 404] {
            let decision = retry_decision_at(
                &json!({ "status": status, "body": gateway, "attempt": 0, "budget": 3 }),
                now,
            );
            assert_eq!(
                decision["action"], "stop",
                "HTTP {status} must not be retried"
            );
        }

        let anthropic = json!({
            "type": "error",
            "error": { "type": "authentication_error", "message": "Unauthorized: No API key provided." }
        });
        assert!(has_error(&anthropic));
        let error = http_error(401, &anthropic);
        assert_eq!(error.code.as_deref(), Some("authentication_error"));
        assert!(error.message.contains("Unauthorized"));
        assert_eq!(
            classify_at(
                403,
                &json!({ "error": { "code": "account_not_verified", "message": "Account pending review" } }),
                now
            )["kind"],
            "fatal"
        );

        let fastapi = json!({ "detail": "Each user can only have one active instance" });
        assert_eq!(
            error_message(&fastapi),
            "Each user can only have one active instance"
        );
        let error = error_from_bytes_with_reset(
            400,
            br#"{"detail":"Each user can only have one active instance"}"#,
            None,
        );
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some("amd_upstream"));
        assert!(error
            .message
            .contains("Each user can only have one active instance"));

        let error = error_from_bytes_with_reset(503, b"Model gateway is busy", Some(now + 5_000));
        assert_eq!(error.status, Some(503));
        assert_eq!(error.reset_at, Some(now + 5_000));
        assert!(error.message.contains("Model gateway is busy"));

        // 错误体自带的恢复时刻比响应头更晚时取更晚者，避免过早重试。
        let body = json!({ "error": { "message": "busy", "code": "rate_limit_exceeded" }, "resetAt": now + 20_000 });
        let error = http_error_with_reset(429, &body, Some(now + 5_000));
        assert_eq!(error.reset_at, Some(now + 20_000));
    }

    #[test]
    fn retries_are_bounded_exponential_and_only_for_transient_failures() {
        let now = 1_800_000_000_000_i64;
        for status in [502, 503] {
            let first = retry_decision_at(
                &json!({ "status": status, "body": {}, "attempt": 0, "budget": 3 }),
                now,
            );
            assert_eq!(first["action"], "retry");
            let delay = first["delay_ms"].as_u64().unwrap();
            assert!(
                (1_000..1_250).contains(&delay),
                "unexpected first delay {delay}"
            );
            let later = retry_decision_at(
                &json!({ "status": status, "body": {}, "attempt": 3, "budget": 3 }),
                now,
            );
            let delay = later["delay_ms"].as_u64().unwrap();
            assert!(
                (8_000..10_000).contains(&delay),
                "unexpected later delay {delay}"
            );
        }
        let advised = retry_decision_at(
            &json!({ "status": 503, "body": { "retryAfterSecs": 5 }, "attempt": 0, "budget": 3 }),
            now,
        );
        assert_eq!(advised["action"], "retry");
        let delay = advised["delay_ms"].as_u64().unwrap();
        // Retry-After 5s 之上叠加基础退避 1s 和至多 <25% 的抖动。
        assert!(
            (6_000..7_500).contains(&delay),
            "unexpected advised delay {delay}"
        );
        assert_eq!(
            retry_decision_at(
                &json!({ "status": 502, "body": {}, "attempt": 0, "budget": 0 }),
                now,
            )["action"],
            "stop"
        );
        assert_eq!(
            retry_decision_at(
                &json!({ "status": 500, "body": {}, "attempt": 0, "budget": 3 }),
                now
            )["action"],
            "default"
        );
        assert_eq!(
            retry_decision_at(
                &json!({ "status": 409, "body": {}, "attempt": 0, "budget": 3 }),
                now
            )["action"],
            "stop"
        );
    }
}
