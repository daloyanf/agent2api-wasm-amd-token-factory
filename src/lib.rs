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
/// 官方限流有两层：平台准入「每个 API Key 每分钟 30 次、同时最多 8 个请求」。
/// 并发这层交给宿主：在 `account_features.concurrency_default` 申报 8 后，宿主选路时
/// 把它当成该账号的 `maxConcurrent`（v3.7.1 `store_util::max_concurrent_public_for`
/// → `routing::max_concurrent_of`），在途满了自动跳过/排队，不需要插件自己记账。
/// 宿主没有插件级默认 RPM 的扩展点（`maxRpm` 是账号级、只能面板设置），
/// 所以每分钟 30 次由插件按账号用 60 秒滑动窗口自己限（对话与目录刷新共用；新建账号时
/// 那次在线校验发生在账号落库前，无法记入账号状态）；超了返回 429，宿主按限流规则切号并按 reset_at 冷却。
const RPM_LIMIT: usize = 30;
const RPM_WINDOW_MS: i64 = 60_000;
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
        "is_error_response" => Ok(json!(status_of(&params) >= 400 || has_error(&params["body"]))),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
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
            &["token", "apiKey", "api_key", "accessToken", "access_token", "key"],
        )),
        _ => String::new(),
    }
}

fn token(secret: &Value) -> Result<String> {
    let token = token_from(secret);
    if token.is_empty() {
        Err(Error::http(401, "AMD Token Factory 账号缺少 API Key，请重新粘贴"))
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
    let (paste, placeholder, instructions, import, credential, import_hint) =
        if locale.starts_with("en") {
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
    let bytes = response.bytes(4 * 1024 * 1024)?;
    if !(200..300).contains(&status) {
        return Err(error_from_bytes(status, &bytes));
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

/// 把上游 /models 的一条记录映射成网关认识的模型能力字段（继承上游，不猜）。
/// - 只收输出模态含 text 的对话模型：上游目录里的 embedding / decision 专用模型跳过；
/// - maxInputTokens ← context_length（上游为 0 视为未声明，不写脏值）；
/// - supportsToolCall / supportsImages / supportsReasoning / supportsVideo ←
///   providers[].tools/vision/reasoning/video 或 supported_parameters / 输入模态；
/// - 上游没有声明输出上限（top_provider 无 max_completion_tokens），所以不写 maxOutputTokens。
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
        let is_text = outputs
            .iter()
            .any(|item| item.as_str().is_some_and(|m| m.eq_ignore_ascii_case("text")));
        if !is_text {
            return None;
        }
    }
    let providers = row["providers"].as_array();
    let any_provider = |key: &str| {
        providers.is_some_and(|list| {
            list.iter().any(|provider| provider[key].as_bool() == Some(true))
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
    let inputs = row.pointer("/architecture/input_modalities").and_then(Value::as_array);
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
        .or_else(|| row.pointer("/top_provider/max_completion_tokens").and_then(Value::as_u64))
        .or_else(|| {
            providers.and_then(|list| {
                list.iter().filter_map(|provider| provider["max_output_tokens"].as_u64()).max()
            })
        })
        .filter(|value| *value >= 1);
    if let Some(limit) = output_limit {
        model["maxOutputTokens"] = json!(limit);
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
    // 官方文档：列出模型不占并发名额，但计入每分钟 30 次限额。目录刷新也走同一个账号窗口；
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
        if models.iter().any(|existing| existing["id"].as_str() == Some(id)) {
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
/// 验证 Key 是否有效、报告剩余/已用/总量与重置时间，不做任何推断或补零。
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
    let bytes = response.bytes(4 * 1024 * 1024)?;
    if !(200..300).contains(&status) {
        let mut error = error_from_bytes(status, &bytes);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::http(502, "AMD Token Factory 用量接口未返回有效 JSON"))?;
    if has_error(&payload) {
        let mut error = http_error(502, &payload);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    usage_report(&payload)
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
        return Err(Error::http(502, "AMD Token Factory 用量响应缺少今日用量摘要"));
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
        let label = if id.eq_ignore_ascii_case("pro") { "兑换档" } else { "基础档" };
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
        report["availableView"] = json!(format!("{} pts · {tier_label}", compact_number(remaining)));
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
            return Err(Error::http(502, "AMD Token Factory 上游返回了网页而不是模型回答"));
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

/// 账号级 60 秒滑动窗口限流（每分钟 RPM_LIMIT 次）。状态按账号隔离，
/// 用宿主的 compare_exchange 保证并发下不超发；抢不到就放行，由上游自己的 429 兜底。
fn acquire_rate_slot() -> Result<()> {
    let now = sdk::now();
    for _ in 0..16 {
        let snapshot = sdk::state::get(sdk::state::Scope::Account, "rpm", 1)?;
        let mut stamps: Vec<i64> = snapshot.value["stamps"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        stamps.retain(|stamp| now.saturating_sub(*stamp) < RPM_WINDOW_MS);
        if stamps.len() >= RPM_LIMIT {
            let reset_at = stamps
                .iter()
                .min()
                .copied()
                .unwrap_or(now)
                .saturating_add(RPM_WINDOW_MS);
            return Err(Error::http(
                429,
                format!("AMD Token Factory 限流：每分钟最多 {RPM_LIMIT} 次请求"),
            )
            .with_code("rate_limit_exceeded")
            .with_reset(Some(reset_at)));
        }
        stamps.push(now);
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
    Ok(())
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
        let bytes = response.bytes(1024 * 1024)?;
        let mut error = error_from_bytes(status, &bytes);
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
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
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
    value
        .get("error")
        .is_some_and(|error| !error.is_null() && error != &Value::Bool(false))
}

fn error_message(body: &Value) -> String {
    for value in [body.get("error"), Some(body)].into_iter().flatten() {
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

fn upstream_code(body: &Value) -> Option<i64> {
    [body.get("error"), Some(body)]
        .into_iter()
        .flatten()
        .find_map(|value| value.get("code").or_else(|| value.get("Code")).and_then(number))
}

fn classify(status: u16, body: &Value) -> Value {
    let raw = error_message(body);
    let message = format!("AMD Token Factory 上游返回 {status}: {raw}");
    let kind = if matches!(status, 401 | 403) {
        "token_expired"
    } else if status == 429 {
        "quota_limited"
    } else {
        "fatal"
    };
    json!({
        "kind": kind, "status": status, "message": message,
        "upstream_code": upstream_code(body), "reset_at": Value::Null
    })
}

fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) { status } else { 502 };
    let class = classify(status, body);
    let mut error = Error::http(
        status,
        class["message"].as_str().unwrap_or("AMD Token Factory 上游错误"),
    )
    .with_code("amd_upstream");
    error.upstream_code = class["upstream_code"].as_i64();
    error
}

fn error_from_bytes(status: u16, bytes: &[u8]) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error(status, &body)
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
        assert!(usage_report(&json!({"daily_cost_limit_usd": 2, "daily_cost_used_usd": 0.1})).is_err());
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
        assert!(view.contains("兑换档") && view.contains("每分钟 30 次") && view.contains("今日已用 1 积分"));
        assert!(report["credits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["key"] == "tier" && row["name"] == "今日档位 · 兑换档" && row["balance"] == 30));
        assert_eq!(report["availableView"], "1.8 pts · 兑换档");

        // 已开启兑换、今天还没调用：仍是基础档，提示首次调用后升档
        let mut pending = redeemed.clone();
        pending["tf_credits_tier"] = json!("base");
        pending["tf_credits_paid_today"] = json!(false);
        let report = usage_report(&pending).unwrap();
        assert_eq!(report["tier"]["label"], "基础档");
        assert!(report["tier"]["note"].as_str().unwrap().contains("尚未调用"));

        // 上游没有档位字段：不出 tier 键，也不显示档位
        let mut bare = redeemed.clone();
        for key in ["tf_credits_tier", "tf_credits_plan_pro", "tf_credits_paid_today", "tf_credits_unfunded_until", "tf_credits_day"] {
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
}
