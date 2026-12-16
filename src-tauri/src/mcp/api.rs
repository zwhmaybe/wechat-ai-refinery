use std::sync::Arc;

use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{LoadConfig, Options};
use crate::{ai, config};

const BODY_LIMIT: usize = 1024 * 1024;

type Failure = (StatusCode, &'static str);

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Input {
    /// 要提炼的对话或文档正文，最多 120000 字。
    text: String,
    /// 可选的附加要求，例如“按负责人整理待办”，最多 2000 字。
    #[serde(default)]
    extra_prompt: String,
}

pub(super) struct Api {
    pub shared: watch::Sender<Option<String>>,
    pub cancel: CancellationToken,
    load: LoadConfig,
    slots: Semaphore,
}

impl Api {
    pub fn new(load: LoadConfig) -> Self {
        Self {
            shared: watch::channel(None).0,
            cancel: CancellationToken::new(),
            load,
            slots: Semaphore::new(2),
        }
    }

    fn provider(cfg: &config::AppConfig) -> Option<&config::Provider> {
        cfg.providers
            .iter()
            .find(|p| p.id == cfg.active_provider)
            .or_else(|| cfg.providers.first())
            .filter(|p| !p.base_url.trim().is_empty() && !p.model.trim().is_empty())
    }

    fn status(&self) -> Value {
        json!({"provider_ready": Self::provider(&(self.load)()).is_some(),
               "result_shared": self.shared.borrow().is_some()})
    }

    fn result(&self) -> Result<String, Failure> {
        self.shared
            .borrow()
            .clone()
            .ok_or((StatusCode::NOT_FOUND, "当前没有共享的提炼结果"))
    }

    async fn refine(&self, args: Input) -> Result<String, Failure> {
        if args.text.trim().is_empty() || args.text.chars().count() > 120_000 {
            return Err((
                StatusCode::BAD_REQUEST,
                "text 必须为 1 到 120000 字的有效文本",
            ));
        }
        if args.extra_prompt.chars().count() > 2000 {
            return Err((StatusCode::BAD_REQUEST, "extra_prompt 最多 2000 字"));
        }
        let _slot = self.slots.try_acquire().map_err(|_| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                "正在提炼其他内容，请稍后重试",
            )
        })?;
        let cfg = (self.load)();
        let provider = Self::provider(&cfg).ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "请先在桌面端设置 AI 供应商",
        ))?;
        let user = if args.extra_prompt.trim().is_empty() {
            args.text
        } else {
            format!(
                "额外要求：{}\n\n【待提炼内容】\n{}",
                args.extra_prompt.trim(),
                args.text
            )
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err((StatusCode::SERVICE_UNAVAILABLE, "服务已停止或设置已更改")),
            reply = ai::chat(provider, &cfg.refine_prompt, &user) => {
                reply.ok().filter(|s| !s.trim().is_empty())
                    .ok_or((StatusCode::BAD_GATEWAY, "AI 提炼失败，请在桌面端测试当前供应商"))
            }
        }
    }
}

#[derive(Clone)]
struct Tools {
    api: Arc<Api>,
    tool_router: ToolRouter<Self>,
}

fn tool_result(result: Result<String, Failure>) -> CallToolResult {
    match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err((_, message)) => CallToolResult::error(vec![ContentBlock::text(message)]),
    }
}

#[tool_router]
impl Tools {
    #[tool(description = "检查当前是否已配置 AI 供应商和共享结果，不调用模型。")]
    fn get_status(&self) -> String {
        self.api.status().to_string()
    }

    #[tool(
        description = "使用桌面端当前供应商和提炼提示词分析提交的文本。会调用 AI 并消耗供应商额度。"
    )]
    async fn refine_text(&self, Parameters(args): Parameters<Input>) -> CallToolResult {
        tool_result(self.api.refine(args).await)
    }

    #[tool(description = "读取桌面端主动共享的一份提炼结果快照。不会触发新的模型调用。")]
    fn get_shared_result(&self) -> CallToolResult {
        tool_result(self.api.result())
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "wechat-ai-refinery",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions("提炼调用方提供的文本，或读取桌面端明确共享的一份摘要。")
    }
}

fn error((code, message): Failure) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}

fn web_result(result: Result<String, Failure>) -> Response {
    match result {
        Ok(text) => Json(json!({"text": text})).into_response(),
        Err(reason) => error(reason),
    }
}

async fn refine(State(api): State<Arc<Api>>, body: Result<Json<Input>, JsonRejection>) -> Response {
    match body {
        Ok(Json(input)) => web_result(api.refine(input).await),
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            error((e.status(), "请求体最多 1 MiB"))
        }
        Err(_) => error((
            StatusCode::BAD_REQUEST,
            "需要 JSON 字段 text 和可选的 extra_prompt",
        )),
    }
}

struct Access {
    host: String,
    origins: Vec<String>,
    token: String,
    cancel: CancellationToken,
}

async fn authorize(State(access): State<Arc<Access>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if headers.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(access.host.as_str()) {
        return error((StatusCode::FORBIDDEN, "仅支持设置中显示的本机地址"));
    }
    let origin = headers.get(header::ORIGIN).cloned();
    if let Some(value) = &origin {
        if headers.get_all(header::ORIGIN).iter().count() != 1
            || !access.origins.iter().any(|o| value == o.as_str())
        {
            return error((StatusCode::FORBIDDEN, "请在桌面端添加该网页来源"));
        }
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"));
    let mut response = if req.method() == Method::OPTIONS && origin.is_some() {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Authorization, Content-Type, Accept, MCP-Protocol-Version, MCP-Session-Id, Last-Event-ID, MCP-Method, MCP-Name"));
        if headers
            .get("access-control-request-private-network")
            .is_some_and(|v| v == "true")
        {
            h.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
        }
        r
    } else if !auth
        .is_some_and(|(_, token)| bool::from(token.as_bytes().ct_eq(access.token.as_bytes())))
    {
        let mut r = error((StatusCode::UNAUTHORIZED, "请检查访问令牌"));
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        r
    } else {
        tokio::select! {
            biased;
            _ = access.cancel.cancelled() => error((StatusCode::SERVICE_UNAVAILABLE, "服务已停止")),
            r = next.run(req) => r,
        }
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.append(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(value) = origin {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("MCP-Session-Id, MCP-Protocol-Version"),
        );
    }
    response
}

pub(super) fn router(api: Arc<Api>, options: &Options, token: String) -> Router {
    let access = Arc::new(Access {
        host: format!("127.0.0.1:{}", options.port),
        origins: options.origins.clone(),
        token,
        cancel: api.cancel.clone(),
    });
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(BODY_LIMIT)
        .with_cancellation_token(api.cancel.child_token());
    let tools = Tools {
        api: api.clone(),
        tool_router: Tools::tool_router(),
    };
    let mcp = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/mcp", mcp)
        .route(
            "/api/status",
            get(|State(api): State<Arc<Api>>| async move { Json(api.status()) }),
        )
        .route(
            "/api/result",
            get(|State(api): State<Arc<Api>>| async move { web_result(api.result()) }),
        )
        .route("/api/refine", post(refine))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(access, authorize))
        .with_state(api)
}
