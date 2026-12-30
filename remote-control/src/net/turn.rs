use serde_json::Value;
use std::time::Duration;
use webrtc::ice_transport::ice_server::RTCIceServer;

const MAX_BODY: usize = 8192;
const MAX_FIELD: usize = 512;
const MAX_URLS: usize = 8;
const UNSUPPORTED: &str = "TURN requires a plain UDP relay";

fn field(value: &Value) -> Result<String, &'static str> {
    value
        .as_str()
        .filter(|s| {
            !s.is_empty() && s.len() <= MAX_FIELD && s.bytes().all(|b| b.is_ascii_graphic())
        })
        .map(str::to_owned)
        .ok_or("Invalid TURN field")
}

fn turn_url(value: &Value) -> Result<String, &'static str> {
    let url = field(value)?;
    let address = url
        .strip_prefix("turn:")
        .or_else(|| url.strip_prefix("turns:"))
        .ok_or("Invalid TURN scheme")?;
    let (host, query) = address.split_once('?').unwrap_or((address, ""));
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        || !matches!(query, "" | "transport=tcp" | "transport=udp")
    {
        return Err("Invalid TURN URL");
    }
    Ok(url)
}

/// Parse the flat `/api/turn` response; never accept partial credentials.
pub fn parse_turn(value: &Value) -> Result<RTCIceServer, &'static str> {
    let urls = value["urls"]
        .as_array()
        .filter(|a| (1..=MAX_URLS).contains(&a.len()))
        .ok_or("Invalid TURN list")?;
    // webrtc-ice 0.12 only implements SchemeType::Turn with ProtoType::Udp.
    let mut urls = urls.iter().map(turn_url).collect::<Result<Vec<_>, _>>()?;
    urls.retain(|url| url.starts_with("turn:") && !url.ends_with("?transport=tcp"));
    if urls.is_empty() {
        return Err(UNSUPPORTED);
    }
    Ok(RTCIceServer {
        urls,
        username: field(&value["username"])?,
        credential: field(&value["credential"])?,
        ..Default::default()
    })
}

async fn fetch(server: &str) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let url = format!(
        "{}/api/turn?userId=rc-{}",
        server.trim_end_matches('/'),
        uuid::Uuid::new_v4()
    );
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_BODY {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

/// Preserve direct connectivity if the server cannot issue relay credentials.
pub async fn servers(server: &str) -> Result<Vec<RTCIceServer>, &'static str> {
    let mut servers = vec![RTCIceServer {
        urls: vec!["stun:stun.l.google.com:19302".into()],
        ..Default::default()
    }];
    match fetch(server).await.as_ref().map(parse_turn) {
        Some(Ok(turn)) => servers.push(turn),
        Some(Err(UNSUPPORTED)) => return Err(UNSUPPORTED),
        _ => tracing::warn!("TURN unavailable; using STUN only"),
    }
    Ok(servers)
}
