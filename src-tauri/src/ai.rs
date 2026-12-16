// AI 供应商调用（OpenAI 兼容 / Anthropic / 自定义）
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::config::Provider;

fn url_join(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// 调用 OpenAI 兼容的音频转写接口（/audio/transcriptions）。
pub async fn transcribe_voice(provider: &Provider, wav: Vec<u8>, model: &str) -> Result<String> {
    if provider.protocol == "anthropic" {
        return Err(anyhow!("当前供应商协议不支持音频转写，请切换到支持 /audio/transcriptions 的 OpenAI 兼容供应商"));
    }
    if provider.base_url.trim().is_empty() || provider.api_key.trim().is_empty() {
        return Err(anyhow!("请先在设置中配置当前 AI 供应商的接口地址和 API Key"));
    }
    if model.trim().is_empty() {
        return Err(anyhow!("转写模型名称为空，请在设置中填写模型名称"));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()?;
    let part = reqwest::multipart::Part::bytes(wav)
        .file_name("voice.wav")
        .mime_str("audio/wav")?;
    let form = reqwest::multipart::Form::new()
        .text("model", model.trim().to_string())
        .part("file", part);
    let mut req = client
        .post(url_join(&provider.base_url, "audio/transcriptions"))
        .bearer_auth(&provider.api_key)
        .multipart(form);
    for h in &provider.extra_headers {
        if h.len() == 2 {
            req = req.header(&h[0], &h[1]);
        }
    }
    let resp = req.send().await.map_err(|e| anyhow!("语音转写请求失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        let code = status.as_u16();
        if code == 404 || code == 405 || code == 501 {
            return Err(anyhow!(
                "当前供应商没有音频转写接口（HTTP {code}）。请到「设置 → 语音转写」换成支持 whisper 的供应商，或在本机网关启用 /audio/transcriptions"
            ));
        }
        return Err(anyhow!("转写接口返回 HTTP {}：{}", status, truncate_chars(&text, 600)));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| anyhow!("转写接口返回格式无效：{e}"))?;
    let result = value.get("text").and_then(Value::as_str).unwrap_or_default().trim();
    if result.is_empty() {
        return Err(anyhow!("转写接口没有返回文字"));
    }
    Ok(result.to_string())
}

/// 从供应商的 /models 列表里筛出音频类模型，用于提前判断能否转写。
pub async fn audio_models(provider: &Provider) -> Result<Vec<String>> {
    if provider.protocol == "anthropic" {
        return Ok(Vec::new());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let mut req = client
        .get(url_join(&provider.base_url, "models"))
        .bearer_auth(&provider.api_key);
    for h in &provider.extra_headers {
        if h.len() == 2 {
            req = req.header(&h[0], &h[1]);
        }
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let v: Value = resp.json().await?;
    let mut out = Vec::new();
    if let Some(items) = v.get("data").and_then(Value::as_array) {
        for it in items {
            let id = it.get("id").and_then(Value::as_str).unwrap_or_default();
            let kind = it.get("kind").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
            let lower = format!("{id} {kind}").to_ascii_lowercase();
            if kind == "audio"
                || ["whisper", "transcri", "asr", "speech-to-text", "sensevoice", "paraformer"]
                    .iter()
                    .any(|k| lower.contains(k))
            {
                out.push(id.to_string());
            }
        }
    }
    Ok(out)
}

pub async fn chat(provider: &Provider, system: &str, user: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()?;

    let mut req = match provider.protocol.as_str() {
        "anthropic" => {
            let body = json!({
                "model": provider.model,
                "max_tokens": provider.max_tokens,
                "temperature": provider.temperature,
                "system": system,
                "messages": [{"role": "user", "content": user}]
            });
            client
                .post(url_join(&provider.base_url, "v1/messages"))
                .header("x-api-key", &provider.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
        }
        _ => {
            let body = json!({
                "model": provider.model,
                "temperature": provider.temperature,
                "max_tokens": provider.max_tokens,
                "messages": [
                    {"role": "system", "content": system},
                    {"role": "user", "content": user}
                ]
            });
            client
                .post(url_join(&provider.base_url, "chat/completions"))
                .bearer_auth(&provider.api_key)
                .json(&body)
        }
    };

    for h in &provider.extra_headers {
        if h.len() == 2 {
            req = req.header(&h[0], &h[1]);
        }
    }

    let resp = req.send().await.map_err(|e| anyhow!("请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status, truncate_chars(&text, 600)));
    }
    // 外部纯文本调用仅返回模型正文，避免把供应商的异常响应透传给调用方。
    reply_content(&text)?.ok_or_else(|| anyhow!("供应商未返回可识别的提炼文本"))
}

/// 多模态：文本 + 图片（base64 原图）
/// 兼容 OpenAI `image_url` 与 Anthropic `image` 块
pub async fn chat_rich(
    provider: &Provider,
    system: &str,
    user_text: &str,
    images: &[(Vec<u8>, String)], // (bytes, mime)
    timeout_secs: u64,
) -> Result<String> {
    use base64::Engine;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()?;

    let b64_list: Vec<String> = images
        .iter()
        .map(|(b, _)| base64::engine::general_purpose::STANDARD.encode(b))
        .collect();

    let mut req = match provider.protocol.as_str() {
        "anthropic" => {
            let mut content: Vec<Value> = Vec::new();
            for (i, (_, mime)) in images.iter().enumerate() {
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime,
                        "data": b64_list[i]
                    }
                }));
            }
            content.push(json!({"type": "text", "text": user_text}));
            let body = json!({
                "model": provider.model,
                "max_tokens": provider.max_tokens,
                "temperature": provider.temperature,
                "system": system,
                "messages": [{"role": "user", "content": content}]
            });
            client
                .post(url_join(&provider.base_url, "v1/messages"))
                .header("x-api-key", &provider.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
        }
        _ => {
            let mut content: Vec<Value> = vec![json!({"type": "text", "text": user_text})];
            for (i, (_, mime)) in images.iter().enumerate() {
                content.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{mime};base64,{}", b64_list[i])
                    }
                }));
            }
            let body = json!({
                "model": provider.model,
                "temperature": provider.temperature,
                "max_tokens": provider.max_tokens,
                "messages": [
                    {"role": "system", "content": system},
                    {"role": "user", "content": content}
                ]
            });
            client
                .post(url_join(&provider.base_url, "chat/completions"))
                .bearer_auth(&provider.api_key)
                .json(&body)
        }
    };

    for h in &provider.extra_headers {
        if h.len() == 2 {
            req = req.header(&h[0], &h[1]);
        }
    }

    let resp = req.send().await.map_err(|e| anyhow!("请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status, truncate_chars(&text, 600)));
    }
    parse_reply(&text)
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 解析 OpenAI / Anthropic 回复
fn parse_reply(text: &str) -> Result<String> {
    Ok(reply_content(text)?.unwrap_or_else(|| text.to_string()))
}

fn reply_content(text: &str) -> Result<Option<String>> {
    let v: Value = serde_json::from_str(text)?;
    if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
        let s = arr
            .iter()
            .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !s.is_empty() {
            return Ok(Some(s));
        }
    }
    Ok(v.pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

pub async fn list_models(provider: &Provider) -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let url = match provider.protocol.as_str() {
        "anthropic" => url_join(&provider.base_url, "v1/models"),
        _ => url_join(&provider.base_url, "models"),
    };
    let mut req = client.get(url);
    if provider.protocol == "anthropic" {
        req = req
            .header("x-api-key", &provider.api_key)
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.bearer_auth(&provider.api_key);
    }
    let resp = req.send().await?;
    let v: Value = resp.json().await?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
        for it in arr {
            if let Some(id) = it.get("id").and_then(|x| x.as_str()) {
                out.push(id.to_string());
            }
        }
    }
    if let Some(arr) = v.get("models").and_then(|d| d.as_array()) {
        for it in arr {
            if let Some(id) = it.get("id").and_then(|x| x.as_str()) {
                out.push(id.to_string());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod transcription_tests;
