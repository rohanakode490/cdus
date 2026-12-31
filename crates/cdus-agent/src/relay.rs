use crate::store::Store;
use anyhow::Result;
use base64::{engine::general_purpose, Engine as _};
use cdus_common::IpcMessage;
use ed25519_dalek::{Signer, SigningKey};
use flume::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use tungstenite::{client::IntoClientRequest, connect, stream::MaybeTlsStream, Message};
use ureq;

#[derive(Serialize)]
struct RegisterRequest {
    uuid: String,
    public_key: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    revokers: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SignalMessage {
    pub source_uuid: String,
    pub target_uuid: String,
    pub payload: String, // Base64 encoded from Go
}

#[derive(Deserialize, Debug, Clone)]
pub struct TurnCredentials {
    pub username: String,
    pub password: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum RelayIncomingMessage {
    Signal(SignalMessage),
    Revocation(RevocationEvent),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RevocationEvent {
    pub revoked_uuid: String,
}

/// Relay used when none is configured. Release builds set `CDUS_DEFAULT_RELAY_URL`.
pub const DEFAULT_RELAY_URL: &str = match option_env!("CDUS_DEFAULT_RELAY_URL") {
    Some(url) if !url.is_empty() => url,
    _ => "http://localhost:8080",
};

/// The relay rejects larger requests.
const MAX_BODY_BYTES: usize = 64 << 10;

/// The longest start of `s` that takes at most `room` bytes once escaped as JSON.
fn fit_json(s: &str, mut room: usize) -> &str {
    for (i, c) in s.char_indices() {
        let size = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => c.len_utf8(),
        };
        if size > room {
            return &s[..i];
        }
        room -= size;
    }
    s
}

#[derive(Clone)]
pub struct RelayManager {
    node_id: String,
    relay_url: String,
    tx: Sender<IpcMessage>,
    outgoing_tx: Sender<SignalMessage>,
    identity: Option<(SigningKey, Arc<Store>)>,
}

impl RelayManager {
    pub fn new(
        node_id: String,
        relay_url: String,
        tx: Sender<IpcMessage>,
    ) -> (Self, Receiver<SignalMessage>) {
        let (outgoing_tx, outgoing_rx) = flume::unbounded();
        (
            Self {
                node_id,
                relay_url: relay_url.trim().trim_end_matches('/').to_string(),
                tx,
                outgoing_tx,
                identity: None,
            },
            outgoing_rx,
        )
    }

    /// Signs requests with the device key and reports paired devices to the
    /// relay. A real relay rejects everything without this.
    pub fn with_identity(mut self, private_key: &[u8], store: Arc<Store>) -> Self {
        match private_key.try_into() {
            Ok(seed) => self.identity = Some((SigningKey::from_bytes(&seed), store)),
            Err(_) => error!("Relay: device key is not 32 bytes, requests will be rejected"),
        }
        self
    }

    /// Headers proving this request comes from the owner of `node_id`.
    fn auth_headers(&self, method: &str, path: &str, body: &[u8]) -> Vec<(&'static str, String)> {
        let Some((key, _)) = &self.identity else {
            return Vec::new();
        };
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut message = format!("{method}\n{path}\n{time}\n").into_bytes();
        message.extend_from_slice(body);
        vec![
            ("X-CDUS-Device", self.node_id.clone()),
            ("X-CDUS-Time", time.to_string()),
            (
                "X-CDUS-Signature",
                general_purpose::STANDARD.encode(key.sign(&message).to_bytes()),
            ),
        ]
    }

    /// Paired devices, which the relay will let revoke this one.
    fn revokers(&self) -> Vec<String> {
        let Some((_, store)) = &self.identity else {
            return Vec::new();
        };
        let mut ids: Vec<String> = store
            .get_paired_devices()
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.node_id)
            .collect();
        ids.sort();
        ids
    }

    fn signed(&self, mut request: ureq::Request, path: &str, body: &[u8]) -> ureq::Request {
        for (name, value) in self.auth_headers(request.method().to_string().as_str(), path, body) {
            request = request.set(name, &value);
        }
        request
    }

    /// Sends user feedback, cut to fit the relay's request limit: `logs` first, then `content`.
    pub fn send_feedback(&self, content: &str, logs: &str) -> Result<()> {
        self.upload("/v1/feedback", self.feedback_body(content, logs))
    }

    fn feedback_body(&self, content: &str, logs: &str) -> serde_json::Value {
        let body = |content: &str, logs: &str| serde_json::json!({ "device_uuid": self.node_id, "content": content, "logs": logs });
        let room =
            |content: &str| MAX_BODY_BYTES.saturating_sub(body(content, "").to_string().len());
        let content = fit_json(content, room(""));
        body(content, fit_json(logs, room(content)))
    }

    pub fn send_telemetry(&self, payload: &str) -> Result<()> {
        self.upload(
            "/v1/telemetry",
            serde_json::json!({ "device_uuid": self.node_id, "payload": payload }),
        )
    }

    fn upload(&self, path: &str, body: serde_json::Value) -> Result<()> {
        let body = serde_json::to_vec(&body)?;
        let request = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build()
            .post(&format!("{}{}", self.relay_url, path))
            .set("Content-Type", "application/json");
        self.signed(request, path, &body).send_bytes(&body)?;
        Ok(())
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Describes a failed request, and locks this device out if the relay says it is revoked.
    /// Only the body tells: a proxy or another program on this address may answer 403 too.
    fn refusal(&self, what: &str, e: ureq::Error) -> anyhow::Error {
        let message = anyhow::anyhow!("{}: {}", what, e);
        if let ureq::Error::Status(403, resp) = e {
            let mut body = String::new();
            let read = resp.into_reader().take(64).read_to_string(&mut body);
            // 64 bytes read means there may be more.
            if matches!(read, Ok(n) if n < 64) && body.trim() == "revoked" {
                error!("Relay: {}: this device is REVOKED", what);
                let _ = self.tx.send(IpcMessage::RevokeDevice {
                    uuid: self.node_id.clone(),
                });
                return anyhow::anyhow!("Device is revoked by relay");
            }
        }
        message
    }

    pub fn get_turn_credentials(&self) -> Result<TurnCredentials> {
        let url = format!("{}/v1/turn?uuid={}", self.relay_url, self.node_id);
        info!("Fetching TURN credentials from relay at {}...", url);

        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();

        let resp = match self.signed(agent.get(&url), "/v1/turn", b"").call() {
            Ok(r) => r,
            Err(e) => return Err(self.refusal("Failed to fetch TURN credentials", e)),
        };

        if resp.status() == 200 {
            let creds: TurnCredentials = resp.into_json()?;
            Ok(creds)
        } else {
            let err_msg = resp
                .into_string()
                .unwrap_or_else(|_| "Unknown error".to_string());
            error!("Failed to fetch TURN credentials: {}", err_msg);
            Err(anyhow::anyhow!(
                "Failed to fetch TURN credentials: {}",
                err_msg
            ))
        }
    }

    pub fn send_signal(&self, target_uuid: String, payload: Vec<u8>) -> Result<()> {
        let b64_payload = general_purpose::STANDARD.encode(payload);
        let msg = SignalMessage {
            source_uuid: self.node_id.clone(),
            target_uuid,
            payload: b64_payload,
        };
        self.outgoing_tx
            .send(msg)
            .map_err(|e| anyhow::anyhow!("Failed to queue signaling message: {}", e))
    }

    #[tracing::instrument(skip(self))]
    pub fn register(&self) -> Result<()> {
        let url = format!("{}/v1/register", self.relay_url);
        let req = RegisterRequest {
            uuid: self.node_id.clone(),
            public_key: self.node_id.clone(),
            revokers: self.revokers(),
        };
        let body = serde_json::to_vec(&req)?;

        info!("Registering device with relay at {}...", url);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        let request = agent.post(&url).set("Content-Type", "application/json");
        let resp = match self
            .signed(request, "/v1/register", &body)
            .send_bytes(&body)
        {
            Ok(r) => r,
            Err(e) => return Err(self.refusal("Registration failed", e)),
        };

        if resp.status() == 201 || resp.status() == 200 {
            info!("Device registered successfully.");
            Ok(())
        } else {
            let err_msg = resp
                .into_string()
                .unwrap_or_else(|_| "Unknown error".to_string());
            error!("Failed to register device: {}", err_msg);
            Err(anyhow::anyhow!("Registration failed: {}", err_msg))
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn revoke_device(&self, uuid: String) -> Result<()> {
        let url = format!("{}/v1/revoke", self.relay_url);
        let req = serde_json::json!({ "uuid": uuid });

        info!("Revoking device {} with relay at {}...", uuid, url);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        let body = serde_json::to_vec(&req)?;
        let request = agent.post(&url).set("Content-Type", "application/json");
        let resp = self
            .signed(request, "/v1/revoke", &body)
            .send_bytes(&body)?;

        if resp.status() == 200 {
            info!("Device {} revoked successfully.", uuid);
            Ok(())
        } else {
            let err_msg = resp
                .into_string()
                .unwrap_or_else(|_| "Unknown error".to_string());
            error!("Failed to revoke device: {}", err_msg);
            Err(anyhow::anyhow!("Revocation failed: {}", err_msg))
        }
    }

    pub fn start_signaling_loop(&self, outgoing_rx: Receiver<SignalMessage>) {
        let base_url = self.relay_url.as_str();
        let ws_url = if base_url.starts_with("https://") {
            base_url.replace("https://", "wss://")
        } else if base_url.starts_with("http://") {
            base_url.replace("http://", "ws://")
        } else {
            format!("ws://{}", base_url)
        } + "/v1/signaling?uuid="
            + &self.node_id;

        let tx = self.tx.clone();
        let manager = self.clone();

        info!("Starting background relay signaling loop for {}", ws_url);

        thread::spawn(move || {
            loop {
                // Ensure device registration is refreshed/retried before or with signaling connection
                let mut reported = manager.revokers();
                if let Err(e) = manager.register() {
                    debug!("Relay: Registration retry probe: {}", e);
                    reported.clear();
                }

                info!("Relay: Attempting connection to {}...", ws_url);
                // Signed afresh each time: the signature carries the current time.
                let request = ws_url.as_str().into_client_request().map(|mut request| {
                    for (name, value) in manager.auth_headers("GET", "/v1/signaling", b"") {
                        if let Ok(value) = value.parse() {
                            request.headers_mut().insert(name, value);
                        }
                    }
                    request
                });
                match request.and_then(connect) {
                    Ok((mut socket, _response)) => {
                        info!("Relay: Connected successfully.");
                        let _ = tx.send(IpcMessage::RelayStatus {
                            connected: true,
                            error: None,
                        });

                        // Set read timeout on underlying socket (works for Plain or Rustls TLS)
                        match socket.get_mut() {
                            MaybeTlsStream::Plain(s) => {
                                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                            }
                            MaybeTlsStream::Rustls(s) => {
                                let _ = s.sock.set_read_timeout(Some(Duration::from_millis(100)));
                            }
                            _ => {}
                        }

                        let mut last_ping = Instant::now();

                        loop {
                            // 1. Check for incoming messages
                            match socket.read() {
                                Ok(msg) => {
                                    let data = match msg {
                                        Message::Binary(data) => Some(data),
                                        Message::Text(text) => Some(text.into_bytes()),
                                        Message::Ping(payload) => {
                                            let _ = socket.send(Message::Pong(payload));
                                            let _ = socket.flush();
                                            None
                                        }
                                        _ => None,
                                    };

                                    if let Some(data) = data {
                                        if let Ok(incoming) =
                                            serde_json::from_slice::<RelayIncomingMessage>(&data)
                                        {
                                            match incoming {
                                                RelayIncomingMessage::Signal(signal) => {
                                                    match general_purpose::STANDARD.decode(&signal.payload) {
                                                        Ok(decoded_payload) => {
                                                            info!("Relay: Received message from {} ({} bytes)", signal.source_uuid, decoded_payload.len());
                                                            let _ = tx.send(IpcMessage::RelayMessage {
                                                                source_uuid: signal.source_uuid,
                                                                payload: decoded_payload
                                                            });
                                                        }
                                                        Err(e) => error!("Relay: Failed to decode base64 from {}: {}", signal.source_uuid, e),
                                                    }
                                                }
                                                RelayIncomingMessage::Revocation(rev) => {
                                                    info!("Relay: Received revocation for {}", rev.revoked_uuid);
                                                    let _ = tx.send(IpcMessage::RevokeDevice { uuid: rev.revoked_uuid });
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    if let tungstenite::Error::Io(io_err) = &e {
                                        if io_err.kind() == std::io::ErrorKind::WouldBlock
                                            || io_err.kind() == std::io::ErrorKind::TimedOut
                                        {
                                            // Normal timeout, continue
                                        } else {
                                            let err_msg =
                                                format!("Connection lost (IO error: {})", e);
                                            error!("Relay: {}", err_msg);
                                            let _ = tx.send(IpcMessage::RelayStatus {
                                                connected: false,
                                                error: Some(err_msg),
                                            });
                                            break;
                                        }
                                    } else {
                                        let err_msg = format!("WebSocket error: {}", e);
                                        error!("Relay: {}", err_msg);
                                        let _ = tx.send(IpcMessage::RelayStatus {
                                            connected: false,
                                            error: Some(err_msg),
                                        });
                                        break;
                                    }
                                }
                            }

                            // 2. Periodic client heartbeat ping to keep connection alive and detect dead sockets
                            if last_ping.elapsed() >= Duration::from_secs(30) {
                                last_ping = Instant::now();
                                // A new pairing must reach the relay before the device is lost.
                                let paired = manager.revokers();
                                if paired != reported && manager.register().is_ok() {
                                    reported = paired;
                                }
                                if let Err(e) = socket.send(Message::Ping(vec![])) {
                                    let err_msg = format!("Ping failed: {}", e);
                                    error!("Relay: {}", err_msg);
                                    let _ = tx.send(IpcMessage::RelayStatus {
                                        connected: false,
                                        error: Some(err_msg),
                                    });
                                    break;
                                }
                                let _ = socket.flush();
                            }

                            // 3. Check for outgoing messages
                            let mut sent_any = false;
                            while let Ok(msg) = outgoing_rx.try_recv() {
                                if let Ok(json_msg) = serde_json::to_string(&msg) {
                                    if let Err(e) = socket.send(Message::Text(json_msg)) {
                                        error!("Relay: Failed to send message: {}", e);
                                        break;
                                    }
                                    sent_any = true;
                                }
                            }
                            if sent_any {
                                let _ = socket.flush();
                            }
                        }
                    }
                    Err(e) => {
                        if let tungstenite::Error::Http(ref resp) = e {
                            if resp.status() == tungstenite::http::StatusCode::FORBIDDEN {
                                // The body may be cut off here: registering gets the full answer
                                // and locks the device out if it is revoked.
                                let _ = manager.register();
                            }
                        }
                        let err_msg = format!("Connection failed: {}", e);
                        error!("Relay: {}. Retrying in 10s. (Note: Relay is optional for LAN discovery)", e);
                        let _ = tx.send(IpcMessage::RelayStatus {
                            connected: false,
                            error: Some(err_msg),
                        });
                    }
                }
                thread::sleep(Duration::from_secs(10));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flume;
    use httpmock::prelude::*;

    #[test]
    fn test_get_turn_credentials() {
        let server = MockServer::start();
        let node_id = "test-node".to_string();
        let (tx, _) = flume::unbounded();

        let relay = RelayManager {
            node_id: node_id.clone(),
            relay_url: server.base_url(),
            tx,
            outgoing_tx: flume::unbounded().0,
            identity: None,
        };

        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/v1/turn")
                .query_param("uuid", &node_id);
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"username":"user","password":"pass","urls":["turn:localhost:3478"]}"#);
        });

        let creds = relay.get_turn_credentials().unwrap();
        mock.assert();

        assert_eq!(creds.username, "user");
        assert_eq!(creds.password, "pass");
        assert_eq!(creds.urls[0], "turn:localhost:3478");
    }

    #[test]
    fn test_relay_incoming_message_deser() {
        // Test SignalMessage
        let signal_json = r#"{"source_uuid":"src","target_uuid":"dst","payload":"SGVsbG8="}"#;
        let msg: RelayIncomingMessage = serde_json::from_str(signal_json).unwrap();
        match msg {
            RelayIncomingMessage::Signal(s) => {
                assert_eq!(s.source_uuid, "src");
                assert_eq!(s.payload, "SGVsbG8=");
            }
            _ => panic!("Expected Signal"),
        }

        // Test RevocationEvent
        let rev_json = r#"{"revoked_uuid":"bad-node"}"#;
        let msg: RelayIncomingMessage = serde_json::from_str(rev_json).unwrap();
        match msg {
            RelayIncomingMessage::Revocation(r) => {
                assert_eq!(r.revoked_uuid, "bad-node");
            }
            _ => panic!("Expected Revocation"),
        }
    }

    #[test]
    fn test_revoke_device() {
        let server = MockServer::start();
        let (tx, _) = flume::unbounded();
        let relay = RelayManager {
            node_id: "me".to_string(),
            relay_url: server.base_url(),
            tx,
            outgoing_tx: flume::unbounded().0,
            identity: None,
        };

        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/revoke")
                .json_body(serde_json::json!({ "uuid": "target-node" }));
            then.status(200);
        });

        relay.revoke_device("target-node".to_string()).unwrap();
        mock.assert();
    }

    #[test]
    fn test_register_device() {
        let server = MockServer::start();
        let (tx, _) = flume::unbounded();
        let relay = RelayManager {
            node_id: "node-1".to_string(),
            relay_url: server.base_url(),
            tx,
            outgoing_tx: flume::unbounded().0,
            identity: None,
        };

        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/register")
                .json_body(serde_json::json!({
                    "uuid": "node-1",
                    "public_key": "node-1"
                }));
            then.status(201);
        });

        assert!(relay.register().is_ok());
        mock.assert();
    }

    #[test]
    fn test_register_is_signed_and_lists_paired_devices() {
        use ed25519_dalek::{Signature, Verifier};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::init(dir.path()).unwrap());
        store.add_paired_device("friend", "Friend", None).unwrap();
        let (node_id, key) = store.get_or_create_identity(dir.path()).unwrap();
        let relay = RelayManager::new(node_id, "http://localhost".into(), flume::unbounded().0)
            .0
            .with_identity(&key, store);

        let body = br#"{"a":1}"#;
        let headers: std::collections::HashMap<_, _> = relay
            .auth_headers("POST", "/v1/register", body)
            .into_iter()
            .collect();
        let message = format!(
            "POST\n/v1/register\n{}\n{}",
            headers["X-CDUS-Time"], r#"{"a":1}"#
        );
        let signature = general_purpose::STANDARD
            .decode(&headers["X-CDUS-Signature"])
            .unwrap();
        SigningKey::from_bytes(&key.try_into().unwrap())
            .verifying_key()
            .verify(
                message.as_bytes(),
                &Signature::from_slice(&signature).unwrap(),
            )
            .unwrap();
        assert_eq!(headers["X-CDUS-Device"], relay.node_id());
        assert_eq!(relay.revokers(), vec!["friend".to_string()]);
    }

    #[test]
    fn test_feedback_always_fits_the_relay_limit() {
        let relay = RelayManager::new("node".into(), "http://x".into(), flume::unbounded().0).0;
        for unit in [
            "a",
            "é",
            "😀",
            "\"",
            "\\",
            "\n",
            "\r\t",
            "\u{8}\u{c}",
            "\u{0}\u{1f}",
        ] {
            let long = unit.repeat(100_000);

            // Long logs are cut from the end, and never at the cost of the user's text.
            let body = relay.feedback_body("my \"text\"", &long);
            let size = body.to_string().len();
            assert!(
                size <= 64 << 10 && size > (64 << 10) - 16,
                "{unit:?}: {size}"
            );
            assert_eq!(body["content"], "my \"text\"");
            assert!(long.starts_with(body["logs"].as_str().unwrap()));

            // Long text pushes the logs out.
            let body = relay.feedback_body(&long, &long);
            let size = body.to_string().len();
            assert!(
                size <= 64 << 10 && size > (64 << 10) - 16,
                "{unit:?}: {size}"
            );
            let content = body["content"].as_str().unwrap();
            assert!(!content.is_empty() && long.starts_with(content));
        }
    }

    #[test]
    fn test_trailing_slash_in_relay_url_is_ignored() {
        let server = MockServer::start();
        let url = format!(" {}// ", server.base_url());
        let relay = RelayManager::new("node".into(), url, flume::unbounded().0).0;
        let ok = |path: &'static str, body: &'static str| {
            server.mock(|when, then| {
                when.path(path);
                then.status(200)
                    .header("content-type", "application/json")
                    .body(body);
            })
        };
        let mocks = [
            ok("/v1/register", ""),
            ok("/v1/revoke", ""),
            ok("/v1/turn", r#"{"username":"u","password":"p","urls":[]}"#),
            ok("/v1/feedback", ""),
            ok("/v1/telemetry", ""),
        ];

        relay.register().unwrap();
        relay.revoke_device("other".into()).unwrap();
        relay.get_turn_credentials().unwrap();
        relay.send_feedback("hello", "").unwrap();
        relay.send_telemetry("{}").unwrap();
        mocks.iter().for_each(|mock| mock.assert());
    }

    #[test]
    fn test_uploads_are_signed() {
        let server = MockServer::start();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::init(dir.path()).unwrap());
        let (node_id, key) = store.get_or_create_identity(dir.path()).unwrap();
        let relay = RelayManager::new(node_id.clone(), server.base_url(), flume::unbounded().0)
            .0
            .with_identity(&key, store);

        let feedback = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/feedback")
                .header("X-CDUS-Device", &node_id)
                .header_exists("X-CDUS-Signature")
                .json_body(serde_json::json!({
                    "device_uuid": node_id,
                    "content": "hi",
                    "logs": "log",
                }));
            then.status(200);
        });
        let telemetry = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/telemetry")
                .header_exists("X-CDUS-Signature")
                .json_body(serde_json::json!({ "device_uuid": node_id, "payload": "{}" }));
            then.status(200);
        });

        relay.send_feedback("hi", "log").unwrap();
        relay.send_telemetry("{}").unwrap();

        feedback.assert();
        telemetry.assert();
    }

    /// How `call` fails when a server answers 403 with `body`, and whether it locks the device out.
    fn refused(
        body: &str,
        call: impl FnOnce(&RelayManager) -> Result<()>,
    ) -> (String, Vec<IpcMessage>) {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.any_request();
            then.status(403).body(body);
        });
        let (tx, rx) = flume::unbounded();
        let relay = RelayManager::new("me".into(), server.base_url(), tx).0;
        (
            call(&relay).unwrap_err().to_string(),
            rx.try_iter().collect(),
        )
    }

    fn is_lock_out(message: &IpcMessage) -> bool {
        matches!(message, IpcMessage::RevokeDevice { uuid } if uuid == "me")
    }

    const OTHER_403_BODIES: [&str; 4] = [
        "",
        "not approved by that device\n",
        "<html>Your access was revoked</html>",
        // Too long to be read in full.
        "revoked                                                                 !",
    ];

    #[test]
    fn test_only_the_relays_own_403_locks_the_device_out() {
        let calls: [fn(&RelayManager) -> Result<()>; 2] = [
            |relay| relay.register(),
            |relay| relay.get_turn_credentials().map(|_| ()),
        ];
        for call in calls {
            for body in OTHER_403_BODIES {
                let (error, sent) = refused(body, call);
                assert!(sent.is_empty(), "{body:?}: {sent:?}");
                assert!(error.contains("403"), "{error}");
            }
            let (_, sent) = refused("revoked\n", call);
            assert!(sent.len() == 1 && is_lock_out(&sent[0]), "{sent:?}");
        }
    }

    /// What the signaling loop reports when the first registration works and everything
    /// after it is a 403 whose `body` arrives after the headers.
    fn refused_signaling(body: &'static str) -> Vec<IpcMessage> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut line, mut length) = (String::new(), 0);
                while stream.read_line(&mut line).unwrap() > 2 {
                    let header = line.to_lowercase();
                    if let Some(value) = header.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    line.clear();
                }
                stream.read_exact(&mut vec![0; length]).unwrap();
                let (status, body) = match i {
                    0 => ("201 Created", ""),
                    _ => ("403 Forbidden", body),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.get_mut().write_all(head.as_bytes()).unwrap();
                thread::sleep(Duration::from_millis(50));
                // The WebSocket client may have hung up already.
                let _ = stream.get_mut().write_all(body.as_bytes());
            }
        });

        let (tx, rx) = flume::unbounded();
        let (relay, outgoing_rx) = RelayManager::new("me".into(), url, tx);
        relay.start_signaling_loop(outgoing_rx);
        let mut seen = Vec::new();
        while !matches!(seen.last(), Some(IpcMessage::RelayStatus { .. })) {
            seen.push(rx.recv_timeout(Duration::from_secs(8)).unwrap());
        }
        seen
    }

    #[test]
    fn test_refused_signaling_locks_out_only_a_revoked_device() {
        for body in OTHER_403_BODIES {
            let seen = refused_signaling(body);
            assert!(
                matches!(&seen[..], [IpcMessage::RelayStatus { connected: false, error: Some(e) }] if e.contains("403")),
                "{body:?}: {seen:?}"
            );
        }
        let seen = refused_signaling("revoked\n");
        assert!(seen.len() == 2 && is_lock_out(&seen[0]), "{seen:?}");
    }
}
