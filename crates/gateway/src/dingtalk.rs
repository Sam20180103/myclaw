//! Outbound DingTalk Stream adapter. No public HTTP route or callback listener.
use std::{
    collections::HashSet,
    env,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{OwnedSemaphorePermit, Semaphore},
    time,
};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Message as WsMessage},
    WebSocketStream,
};
use tracing::{info, warn};

use crate::{content_to_text, event_is_new, Content, Envelope, Gateway, Message, Role};

const OPEN: &str = "https://api.dingtalk.com/v1.0/gateway/connections/open";
const TOPIC: &str = "/v1.0/im/bot/messages/get";
const MAX_FRAME: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

struct Config {
    client_id: String,
    client_secret: String,
    corp: String,
    users: HashSet<String>,
    groups: HashSet<String>,
}

impl Config {
    fn from_env() -> Option<Self> {
        let val = |key: &str| env::var(key).unwrap_or_default().trim().to_owned();
        let list = |key: &str| {
            val(key)
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let cfg = Self {
            client_id: val("RUSTCLAW_DINGTALK_CLIENT_ID"),
            client_secret: val("RUSTCLAW_DINGTALK_CLIENT_SECRET"),
            corp: val("RUSTCLAW_DINGTALK_CORP_ID"),
            users: list("RUSTCLAW_DINGTALK_ALLOWED_USERS"),
            groups: list("RUSTCLAW_DINGTALK_ALLOWED_GROUPS"),
        };
        (!cfg.client_id.is_empty()
            && !cfg.client_secret.is_empty()
            && !cfg.corp.is_empty()
            && !cfg.users.is_empty())
        .then_some(cfg)
    }

    fn allows(&self, msg: &BotMessage) -> bool {
        msg.sender_corp_id == self.corp
            && self.users.contains(&msg.sender_staff_id)
            && match msg.conversation_type.as_str() {
                "1" => true,
                "2" => msg.is_in_at_list && self.groups.contains(&msg.conversation_id),
                _ => false,
            }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotMessage {
    msg_id: String,
    #[serde(rename = "msgtype")]
    msg_type: String,
    sender_corp_id: String,
    sender_staff_id: String,
    conversation_id: String,
    conversation_type: String,
    #[serde(default)]
    is_in_at_list: bool,
    session_webhook: String,
    #[serde(default)]
    session_webhook_expired_time: Option<u64>,
    #[serde(default)]
    text: Option<Text>,
}

#[derive(Deserialize)]
struct Text {
    content: String,
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    headers: Headers,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Headers {
    topic: String,
    #[serde(default)]
    message_id: String,
}

#[derive(Deserialize)]
struct Ticket {
    endpoint: String,
    ticket: String,
}

fn trusted_url(raw: &str, scheme: &str, host: &str, path: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (url.scheme() == scheme
        && url.host_str() == Some(host)
        && url.path() == path
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.fragment().is_none())
    .then_some(url)
}

fn ack(message_id: &str, code: u16, message: &str, data: &str) -> WsMessage {
    WsMessage::Text(
        json!({
            "code": code,
            "message": message,
            "headers": { "messageId": message_id, "contentType": "application/json" },
            "data": data
        })
        .to_string(),
    )
}

fn text_payload(content: &str) -> Value {
    let mut end = content.len().min(8_000);
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    let content = if end < content.len() {
        format!("{}\n[回复过长，已截断]", &content[..end])
    } else {
        content.to_owned()
    };
    json!({ "msgtype": "text", "text": { "content": content } })
}

pub(super) fn start(gateway: Arc<Gateway>) {
    if env::var("RUSTCLAW_DINGTALK_ENABLED").ok().as_deref() != Some("1") {
        return;
    }
    let Some(config) = Config::from_env() else {
        warn!("DingTalk disabled: app credentials, corp ID and user allowlist are required");
        return;
    };
    let Ok(client) = Client::builder()
        .timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        warn!("DingTalk disabled: unable to initialize HTTPS client");
        return;
    };
    tokio::spawn(async move {
        // Shared across reconnects; an existing Agent request can still finish and reply.
        let slots = Arc::new(Semaphore::new(8));
        let mut delay = 1;
        loop {
            let started = Instant::now();
            if let Err(stage) = connect_once(&config, &client, &gateway, &slots).await {
                // Network errors can contain signed URLs. Log only a static stage name.
                warn!(stage, "DingTalk Stream disconnected; reconnecting");
            }
            let (wait, next) = reconnect_delay(delay, started.elapsed());
            time::sleep(Duration::from_secs(wait)).await;
            delay = next;
        }
    });
}

fn reconnect_delay(delay: u64, online: Duration) -> (u64, u64) {
    let wait = if online >= Duration::from_secs(60) {
        1
    } else {
        delay
    };
    (wait, (wait * 2).min(30))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn reply_destination(msg: &BotMessage, now: u64) -> Option<Url> {
    if msg
        .session_webhook_expired_time
        .is_some_and(|expiry| expiry <= now)
    {
        return None;
    }
    trusted_url(
        &msg.session_webhook,
        "https",
        "oapi.dingtalk.com",
        "/robot/sendBySession",
    )
    .filter(|url| {
        url.query_pairs()
            .any(|(k, v)| k == "session" && !v.is_empty())
    })
}

fn make_envelope(msg: &BotMessage, text: &str) -> Envelope {
    // Length-prefixed conversation avoids collisions even if an ID contains a separator.
    let session = format!(
        "dingtalk:{}:{}:{}:{}",
        msg.sender_corp_id,
        msg.conversation_id.len(),
        msg.conversation_id,
        msg.sender_staff_id
    );
    let mut env = Envelope::new(
        "dingtalk",
        &session,
        Message {
            role: Role::User,
            content: Content::text(text),
        },
    )
    .with_principal(format!(
        "dingtalk:{}:{}",
        msg.sender_corp_id, msg.sender_staff_id
    ));
    env.id.clone_from(&msg.msg_id);
    env
}

async fn run_message(gw: Arc<Gateway>, client: Client, msg: BotMessage, text: String) {
    let Some(destination) = reply_destination(&msg, now_millis()) else {
        warn!("DingTalk ignored a missing, expired or untrusted reply URL");
        return;
    };
    let event_key = format!("dingtalk:{}:{}", msg.sender_corp_id, msg.msg_id);
    if !event_is_new(&gw.store, &event_key) {
        return;
    }
    let envelope = make_envelope(&msg, &text);
    let reply = if matches!(text.as_str(), "/stop" | "/cancel" | "/clear") {
        gw.handle_chat_command(&envelope.session_key, &text)
            .unwrap_or_default()
    } else {
        match gw.agent.process_text_only(envelope).await {
            Ok(response) => content_to_text(response.message.content),
            Err(_) => {
                warn!("DingTalk agent processing failed");
                "处理失败，请稍后重试。".to_owned()
            }
        }
    };
    if msg
        .session_webhook_expired_time
        .is_some_and(|expiry| expiry <= now_millis())
    {
        warn!("DingTalk session reply URL expired during processing");
        return;
    }
    let reply = if reply.trim().is_empty() {
        "这次没有生成可发送的文本。"
    } else {
        reply.trim()
    };
    let response = client
        .post(destination)
        .json(&text_payload(reply))
        .send()
        .await;
    let ok = match response {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(body) => body.get("errcode").and_then(Value::as_i64) == Some(0),
            Err(_) => false,
        },
        _ => false,
    };
    if !ok {
        warn!("DingTalk session reply failed");
    }
}

async fn connect_once(
    cfg: &Config,
    client: &Client,
    gateway: &Arc<Gateway>,
    slots: &Arc<Semaphore>,
) -> Result<(), &'static str> {
    let ticket: Ticket = client
        .post(OPEN)
        .json(&json!({
            "clientId": cfg.client_id,
            "clientSecret": cfg.client_secret,
            "ua": "RustClaw/1.0",
            "subscriptions": [{ "type": "CALLBACK", "topic": TOPIC }],
        }))
        .send()
        .await
        .map_err(|_| "ticket_request")?
        .error_for_status()
        .map_err(|_| "ticket_http_status")?
        .json()
        .await
        .map_err(|_| "ticket_format")?;
    let mut endpoint = trusted_url(
        &ticket.endpoint,
        "wss",
        "wss-open-connection.dingtalk.com",
        "/connect",
    )
    .filter(|url| url.query().is_none())
    .ok_or("untrusted_stream_endpoint")?;
    if ticket.ticket.is_empty() {
        return Err("empty_ticket");
    }
    endpoint
        .query_pairs_mut()
        .append_pair("ticket", &ticket.ticket);
    let config = WebSocketConfig {
        max_message_size: Some(MAX_FRAME),
        max_frame_size: Some(MAX_FRAME),
        ..Default::default()
    };
    let (socket, _) = time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(endpoint.as_str(), Some(config), false),
    )
    .await
    .map_err(|_| "connect_timeout")?
    .map_err(|_| "connect_failed")?;
    info!("DingTalk Stream connected");
    consume_frames(socket, cfg, slots, |slot, msg, text| {
        let gw = gateway.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let _slot = slot;
            run_message(gw, client, msg, text).await;
        });
    })
    .await
}

async fn consume_frames<S, F>(
    mut socket: WebSocketStream<S>,
    cfg: &Config,
    slots: &Arc<Semaphore>,
    mut dispatch: F,
) -> Result<(), &'static str>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(OwnedSemaphorePermit, BotMessage, String),
{
    loop {
        let frame = match time::timeout(Duration::from_secs(120), socket.next()).await {
            Ok(Some(Ok(WsMessage::Text(raw)))) => match serde_json::from_str::<Frame>(&raw) {
                Ok(frame) => frame,
                Err(_) => {
                    warn!("DingTalk skipped an unparseable stream frame");
                    continue;
                }
            },
            Ok(Some(Ok(WsMessage::Ping(_)))) => {
                // tungstenite queues the matching PONG when reading a Ping.
                time::timeout(CONNECT_TIMEOUT, socket.flush())
                    .await
                    .map_err(|_| "pong_timeout")?
                    .map_err(|_| "pong_failed")?;
                continue;
            }
            Ok(Some(Ok(WsMessage::Close(_))) | None) => return Err("socket_closed"),
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => return Err("read_failed"),
            Err(_) => return Err("idle_timeout"),
        };
        if frame.kind == "SYSTEM" && frame.headers.topic == "disconnect" {
            return Err("server_disconnect");
        }
        if frame.headers.message_id.is_empty() {
            continue;
        }
        let mut work = None;
        let response = match (frame.kind.as_str(), frame.headers.topic.as_str()) {
            ("SYSTEM", "ping") => ack(&frame.headers.message_id, 200, "OK", &frame.data),
            ("CALLBACK", TOPIC) => {
                match serde_json::from_str::<BotMessage>(&frame.data) {
                    Ok(msg)
                        if cfg.allows(&msg)
                            && !msg.msg_id.is_empty()
                            && !msg.conversation_id.is_empty()
                            && msg.msg_type == "text" =>
                    {
                        if let Some(text) = msg
                            .text
                            .as_ref()
                            .map(|t| t.content.trim())
                            .filter(|t| !t.is_empty())
                        {
                            if text.len() <= 16_000 {
                                if let Ok(slot) = slots.clone().try_acquire_owned() {
                                    let text = text.to_owned();
                                    work = Some((slot, msg, text));
                                } else {
                                    warn!(
                                        "DingTalk ignored a message because all workers are busy"
                                    );
                                    time::timeout(
                                        CONNECT_TIMEOUT,
                                        socket.send(ack(
                                            &frame.headers.message_id,
                                            500,
                                            "Busy",
                                            "{}",
                                        )),
                                    )
                                    .await
                                    .map_err(|_| "ack_timeout")?
                                    .map_err(|_| "ack_failed")?;
                                    continue;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                ack(&frame.headers.message_id, 200, "OK", r#"{"response":null}"#)
            }
            _ => continue,
        };
        time::timeout(CONNECT_TIMEOUT, socket.send(response))
            .await
            .map_err(|_| "ack_timeout")?
            .map_err(|_| "ack_failed")?;
        if let Some((slot, msg, text)) = work {
            dispatch(slot, msg, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn callback() -> BotMessage {
        serde_json::from_value(json!({
            "msgId":"id-1","msgtype":"text","senderCorpId":"corp-test",
            "senderStaffId":"user-1","conversationType":"1","conversationId":"chat-1",
            "sessionWebhook":"https://oapi.dingtalk.com/robot/sendBySession?session=fake",
            "sessionWebhookExpiredTime":10000,"text":{"content":"你好"}
        }))
        .unwrap()
    }

    fn config() -> Config {
        Config {
            client_id: "id".into(),
            client_secret: "secret".into(),
            corp: "corp-test".into(),
            users: ["user-1".to_owned()].into(),
            groups: HashSet::new(),
        }
    }

    #[test]
    fn only_allowed_corp_staff_and_explicit_group_mentions() {
        let mut cfg = config();
        let mut msg = callback();
        assert!(cfg.allows(&msg));
        msg.sender_staff_id = "other".into();
        assert!(!cfg.allows(&msg));
        msg.sender_staff_id = "user-1".into();
        msg.sender_corp_id = "other-corp".into();
        assert!(!cfg.allows(&msg));
        msg.sender_corp_id = "corp-test".into();
        msg.conversation_type = "2".into();
        msg.is_in_at_list = true;
        assert!(!cfg.allows(&msg));
        cfg.groups.insert("chat-1".into());
        assert!(cfg.allows(&msg));
        msg.is_in_at_list = false;
        assert!(!cfg.allows(&msg));
    }

    #[test]
    fn session_keys_isolate_conversations_and_senders() {
        let mut msg = callback();
        let first = make_envelope(&msg, "x");
        assert_eq!(first.id, "id-1");
        assert_eq!(
            first.principal.as_deref(),
            Some("dingtalk:corp-test:user-1")
        );
        msg.sender_staff_id = "user-2".into();
        assert_ne!(first.session_key, make_envelope(&msg, "x").session_key);
        msg.sender_staff_id = "user-1".into();
        msg.conversation_id = "chat-2".into();
        assert_ne!(first.session_key, make_envelope(&msg, "x").session_key);
    }

    #[test]
    fn reply_destination_rejects_wrong_hosts_paths_ports_and_expiry() {
        let mut msg = callback();
        assert!(reply_destination(&msg, 1).is_some());
        assert!(reply_destination(&msg, 10000).is_none());
        for bad in [
            "https://example.com/robot/sendBySession?session=foo",
            "https://oapi.dingtalk.com.example.com/robot/sendBySession?session=foo",
            "https://oapi.dingtalk.com:444/robot/sendBySession?session=foo",
            "http://oapi.dingtalk.com/robot/sendBySession?session=foo",
            "https://name:secret@oapi.dingtalk.com/robot/sendBySession?session=foo",
            "https://oapi.dingtalk.com/robot/sendBySession?session=",
            "https://oapi.dingtalk.com/other?session=foo",
        ] {
            msg.session_webhook = bad.into();
            assert!(reply_destination(&msg, 1).is_none(), "{bad}");
        }
    }

    #[test]
    fn ack_echoes_frame_id_and_ping_data() {
        let result = ack("frame-1", 200, "OK", r#"{"opaque":"ping-1"}"#);
        let val: Value = serde_json::from_str(result.to_text().unwrap()).unwrap();
        assert_eq!(val["headers"]["messageId"], "frame-1");
        assert_eq!(val["code"], 200);
        assert_eq!(val["data"], r#"{"opaque":"ping-1"}"#);
    }

    #[tokio::test]
    async fn stream_acks_ping_and_message_then_handles_disconnect() {
        use tokio_tungstenite::tungstenite::protocol::Role as WsRole;
        let (client, server) = tokio::io::duplex(MAX_FRAME);
        let cli = WebSocketStream::from_raw_socket(client, WsRole::Client, None).await;
        let mut srv = WebSocketStream::from_raw_socket(server, WsRole::Server, None).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let runner = tokio::spawn(async move {
            consume_frames(
                cli,
                &config(),
                &Arc::new(Semaphore::new(1)),
                |_, msg, text| {
                    tx.send((msg.msg_id, text)).unwrap();
                },
            )
            .await
        });
        let send = |kind: &str, topic: &str, id: &str, data: &str| {
            WsMessage::Text(
                json!({
                    "type":kind,"headers":{"topic":topic,"messageId":id},"data":data
                })
                .to_string(),
            )
        };
        srv.send(send("SYSTEM", "ping", "p", r#"{"opaque":"test"}"#))
            .await
            .unwrap();
        let pong = time::timeout(Duration::from_secs(2), srv.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let pong: Value = serde_json::from_str(pong.to_text().unwrap()).unwrap();
        assert_eq!(pong["data"], r#"{"opaque":"test"}"#);

        let payload = json!({
            "msgId":"event-1","msgtype":"text","senderCorpId":"corp-test",
            "senderStaffId":"user-1","conversationType":"1","conversationId":"chat-1",
            "sessionWebhook":"https://oapi.dingtalk.com/robot/sendBySession?session=fake",
            "text":{"content":" 你好 "}
        });
        let mut denied = payload.clone();
        denied["senderStaffId"] = json!("unlisted");
        srv.send(send("CALLBACK", TOPIC, "denied", &denied.to_string()))
            .await
            .unwrap();
        let rejected_ack = time::timeout(Duration::from_secs(2), srv.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let rejected_ack: Value = serde_json::from_str(rejected_ack.to_text().unwrap()).unwrap();
        assert_eq!(rejected_ack["headers"]["messageId"], "denied");
        assert!(rx.try_recv().is_err());

        srv.send(send("CALLBACK", TOPIC, "frame-2", &payload.to_string()))
            .await
            .unwrap();
        let response = time::timeout(Duration::from_secs(2), srv.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(response.to_text().unwrap()).unwrap();
        assert_eq!(response["headers"]["messageId"], "frame-2");
        assert_eq!(response["code"], 200);
        assert_eq!(
            time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
            ("event-1".to_owned(), "你好".to_owned())
        );

        srv.send(send("SYSTEM", "disconnect", "", "{}"))
            .await
            .unwrap();
        assert_eq!(
            time::timeout(Duration::from_secs(2), runner)
                .await
                .unwrap()
                .unwrap(),
            Err("server_disconnect")
        );
    }

    #[test]
    fn retry_delay_is_bounded_and_resets_after_stable_connection() {
        assert_eq!(reconnect_delay(1, Duration::ZERO), (1, 2));
        assert_eq!(reconnect_delay(16, Duration::ZERO), (16, 30));
        assert_eq!(reconnect_delay(30, Duration::ZERO), (30, 30));
        assert_eq!(reconnect_delay(30, Duration::from_secs(60)), (1, 2));
    }

    #[test]
    fn dedupe_is_by_business_message_id_not_transport_id() {
        let store = Some(Arc::new(
            crate::SQLiteSessionStore::new(":memory:").unwrap(),
        ));
        let mut msg = callback();
        assert!(event_is_new(
            &store,
            &format!("dingtalk:{}:{}", msg.sender_corp_id, msg.msg_id)
        ));
        assert!(!event_is_new(
            &store,
            &format!("dingtalk:{}:{}", msg.sender_corp_id, msg.msg_id)
        ));
        msg.msg_id = "another-event".into();
        assert!(event_is_new(
            &store,
            &format!("dingtalk:{}:{}", msg.sender_corp_id, msg.msg_id)
        ));
    }

    #[test]
    fn reply_truncation_preserves_unicode() {
        let body = text_payload(&"钉".repeat(3000));
        let content = body["text"]["content"].as_str().unwrap();
        assert!(content.ends_with("[回复过长，已截断]"));
        assert!(content.len() < 8100);
    }
}
