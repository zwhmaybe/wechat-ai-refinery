use super::*;
use std::io::{Read, Write};

async fn request(status: &str, reply: &str) -> (Result<String>, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "没有收到测试请求");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 { break; }
            data.extend_from_slice(&buf[..n]);
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&data[..end]).to_lowercase();
                let size: usize = headers.lines().find_map(|line| line.strip_prefix("content-length:")).unwrap().trim().parse().unwrap();
                if data.len() >= end + 4 + size { break; }
            }
        }
        stream.write_all(response.as_bytes()).unwrap();
        String::from_utf8_lossy(&data).into_owned()
    });
    let provider = Provider {
        protocol: "openai".into(),
        base_url: format!("http://{address}/v1"),
        api_key: "test-only-token".into(),
        extra_headers: vec![vec!["X-Test".into(), "voice".into()]],
        ..Default::default()
    };
    let wav = crate::media::pcm_to_wav(&[0; 480], 24000);
    let result = transcribe_voice(&provider, wav, "test-asr-model").await;
    (result, server.join().unwrap())
}

#[tokio::test]
async fn multipart_upload_returns_text() {
    let (result, wire) = request("200 OK", r#"{"text":"  这是转写结果。  "}"#).await;
    assert_eq!(result.unwrap(), "这是转写结果。");
    assert!(wire.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
    assert!(wire.to_lowercase().contains("authorization: bearer test-only-token"));
    assert!(wire.to_lowercase().contains("x-test: voice"));
    assert!(wire.contains("name=\"model\"\r\n\r\ntest-asr-model"));
    assert!(wire.contains("filename=\"voice.wav\""));
    assert!(wire.contains("audio/wav"));
    assert!(wire.contains("RIFF"));
}

#[tokio::test]
async fn http_failure_is_not_returned_as_transcript() {
    let (result, _) = request("401 Unauthorized", r#"{"error":"bad credentials"}"#).await;
    assert!(result.unwrap_err().to_string().contains("401"));
}

#[tokio::test]
async fn empty_transcript_is_an_error() {
    let (result, _) = request("200 OK", r#"{"text":"  "}"#).await;
    assert!(result.unwrap_err().to_string().contains("没有返回文字"));
}

#[tokio::test]
async fn unsupported_protocol_fails_before_network() {
    let provider = Provider { protocol: "anthropic".into(), ..Default::default() };
    assert!(transcribe_voice(&provider, Vec::new(), "whisper-1").await.is_err());
}
