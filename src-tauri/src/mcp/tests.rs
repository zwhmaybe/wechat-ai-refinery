use super::*;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio::net::TcpListener;

fn options(port: u16) -> Options {
    Options {
        enabled: true,
        port,
        origins: vec!["http://localhost:5173".into()],
    }
}

#[test]
fn defaults_and_origin_rules() {
    let defaults = Options::default();
    assert!(!defaults.enabled && defaults.origins.is_empty());
    let mut cfg = options(17861);
    cfg.origins = vec![
        "https://Demo.Example:443/".into(),
        "https://demo.example".into(),
    ];
    assert_eq!(cfg.validate().unwrap().origins, ["https://demo.example"]);
    for invalid in [
        "*",
        "null",
        "file:///local",
        "https://*.example",
        "https://app.example/test",
        "https://user@example.com",
        "https://a.example?x",
        "http://insecure.example",
    ] {
        let mut bad = options(17861);
        bad.origins = vec![invalid.into()];
        assert!(bad.validate().is_err(), "{invalid}");
    }
    assert!(options(0).validate().is_err());
}

async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn rpc(client: &Client, base: &str, token: &str, data: Value) -> Value {
    let response = client
        .post(format!("{base}/mcp"))
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-11-25")
        .json(&data)
        .send()
        .await
        .unwrap();
    let code = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(code, StatusCode::OK, "{body}");
    serde_json::from_str(&body).expect("应返回 JSON-RPC 响应")
}

#[tokio::test]
async fn mcp_and_web_share_the_same_tools() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model = format!("http://{}", upstream.local_addr().unwrap());
    let fake = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["model"], "本地测试");
            assert!(body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("提炼测试"));
            assert!(body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("周五"));
            axum::Json(json!({"choices":[{"message":{"content":"周五提交报告"}}]}))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(upstream, fake).await.unwrap() });
    let cfg = config::AppConfig {
        providers: vec![
            config::Provider::default(),
            config::Provider {
                id: "chosen".into(),
                model: "本地测试".into(),
                api_key: "fixture-only".into(),
                base_url: model,
                ..Default::default()
            },
        ],
        active_provider: "chosen".into(),
        refine_prompt: "提炼测试".into(),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::new(dir.path().join("mcp.json"), Arc::new(move || cfg.clone()));
    let port = free_port().await;
    server.apply(options(port), false).await.unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let token = server.token.clone();
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let init = rpc(&client, &base, &token, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).await;
    assert_eq!(init["result"]["serverInfo"]["name"], "wechat-ai-refinery");
    let list = rpc(
        &client,
        &base,
        &token,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    for name in ["refine_text", "get_shared_result", "get_status"] {
        assert!(tools.iter().any(|tool| tool["name"] == name));
    }
    let args = json!({"text":"周五交报告", "extra_prompt":"只列结论"});
    let result = rpc(&client, &base, &token, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"refine_text","arguments":args}})).await;
    assert_eq!(result["result"]["content"][0]["text"], "周五提交报告");
    let body: Value = client
        .post(format!("{base}/api/refine"))
        .bearer_auth(&token)
        .json(&args)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body, json!({"text":"周五提交报告"}));
    let get = || client.get(format!("{base}/api/result")).bearer_auth(&token);
    assert_eq!(get().send().await.unwrap().status(), StatusCode::NOT_FOUND);
    server.share(Some("主动分享".to_owned())).unwrap();
    let shared = rpc(&client, &base, &token, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_shared_result","arguments":{}}})).await;
    assert_eq!(shared["result"]["content"][0]["text"], "主动分享");
    assert_eq!(
        get().send().await.unwrap().json::<Value>().await.unwrap(),
        json!({"text":"主动分享"})
    );
    server.share(None).unwrap();
    assert_eq!(get().send().await.unwrap().status(), StatusCode::NOT_FOUND);
    server.stop().await;
    task.abort();
}

#[tokio::test]
async fn authorization_cors_limits_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.json");
    let load = Arc::new(config::AppConfig::default);
    let mut server = Server::new(path.clone(), load.clone());
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let port = free_port().await;
    let base = format!("http://127.0.0.1:{port}");
    server.apply(options(port), false).await.unwrap();
    let token = server.token.clone();
    assert!(!std::fs::read_to_string(&path).unwrap().contains(&token));
    let get = || client.get(format!("{base}/api/status")).bearer_auth(&token);
    for path in ["/mcp", "/api/status", "/api/result", "/api/refine"] {
        let denied = client.post(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    for bad in ["null", "https://unlisted.example", "http://localhost:5174"] {
        assert_eq!(
            get().header("Origin", bad).send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        get()
            .header("Host", "elsewhere.example")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let origin = "http://localhost:5173";
    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/refine"))
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "POST")
        .header(
            "Access-Control-Request-Headers",
            "authorization,content-type",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(preflight.headers()["access-control-allow-origin"], origin);
    let response = get().header("Origin", origin).send().await.unwrap();
    assert_eq!(response.headers()["access-control-allow-origin"], origin);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"provider_ready":false,"result_shared":false})
    );
    for (body, code) in [
        (json!({"text":" "}), 400),
        (json!({"text":"a".repeat(120001)}), 400),
        (json!({"text":"test","base_url":"bad"}), 400),
        (json!({"text":"test"}), 503),
    ] {
        let r = client
            .post(format!("{base}/api/refine"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), code);
    }
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert!(server
        .apply(options(taken.local_addr().unwrap().port()), false)
        .await
        .is_err());
    assert!(get().send().await.unwrap().status().is_success());
    server.share(Some("临时结果".into())).unwrap();
    server.apply(options(port), true).await.unwrap();
    assert_eq!(
        get().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let rotated = server.token.clone();
    assert!(!server.status().shared);
    server.stop().await;
    assert!(
        tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
    );
    let mut restored = Server::restore(path, load).await;
    assert!(restored.status().running && rotated == restored.token);
    let next = free_port().await;
    restored
        .apply(
            Options {
                origins: vec![],
                ..options(next)
            },
            false,
        )
        .await
        .unwrap();
    let moved = || {
        client
            .get(format!("http://127.0.0.1:{next}/api/status"))
            .bearer_auth(&rotated)
    };
    assert_eq!(moved().send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        moved()
            .header("Origin", origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    restored.apply(Options::default(), false).await.unwrap();
    assert!(!restored.status().running);
}
