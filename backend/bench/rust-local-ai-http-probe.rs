use http_body_util::{BodyExt, Full};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    error::Error,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, time::timeout};

async fn probe(stream: bool) -> Result<Value, Box<dyn Error>> {
    let start = Instant::now();
    let payload = json!({
        "model":"qwen4-35b-a3b", "stream":stream, "temperature":0, "max_tokens":256,
        "messages":[{"role":"user","content":"Offline synthetic connectivity test. Reply with exactly VERIQORN_FIXTURE_OK."}]
    }).to_string();
    let socket = TcpStream::connect("127.0.0.1:1234").await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(socket)).await?;
    let driver = tokio::spawn(connection);
    let request = Request::post("/v1/chat/completions")
        .header("Host", "127.0.0.1:1234")
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(payload)))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let (mut frames, mut data) = (0, Vec::new());
    let mut body = response.into_body();
    while let Some(frame) = body.frame().await {
        let frame = frame?;
        if let Some(bytes) = frame.data_ref() {
            if bytes.len() > 256 * 1024 - data.len() {
                return Err("model response exceeded fixture limit".into());
            }
            frames += 1;
            data.extend_from_slice(bytes);
        }
    }
    driver.abort();
    let raw = String::from_utf8(data)?;
    let (reply, terminated) = if stream {
        let mut text = String::new();
        let mut complete = false;
        for data in raw.lines().filter_map(|line| line.strip_prefix("data: ")) {
            if data == "[DONE]" {
                complete = true;
                continue;
            }
            let chunk: Value = serde_json::from_str(data)?;
            if let Some(delta) = chunk
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                text.push_str(delta);
            }
        }
        (text, complete)
    } else {
        let message: Value = serde_json::from_str(&raw)?;
        let text = message
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        (text.to_owned(), message.get("choices").is_some())
    };
    Ok(
        json!({"stream":stream,"status":status.as_u16(),"contentType":content_type,
        "latencyMs":start.elapsed().as_millis(),"frames":frames,"bytes":raw.len(),
        "complete":terminated,"reply":reply.trim()}),
    )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut failed = false;
    for stream in [false, true] {
        let result = timeout(Duration::from_secs(90), probe(stream)).await??;
        println!("{result}");
        failed |= result["status"] != 200
            || result["reply"] != "VERIQORN_FIXTURE_OK"
            || result["complete"] != true;
    }
    if failed {
        return Err("synthetic model result differed from the expected reply".into());
    }
    Ok(())
}
