use crate::store::{PeerTrust, Store};
use anyhow::Result;
use cdus_common::{FileMessage, IpcMessage, SyncMessage, TransportType};
use flume::{Receiver, Sender};
use parking_lot::Mutex;
use snow::{params::NoiseParams, Builder, HandshakeState, TransportState};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use tungstenite::{accept, client, Message, WebSocket};

use crate::file_transfer::RelayFiles;
use crate::libp2p_manager::Libp2pManager;
use crate::relay::RelayManager;
use libp2p::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};

/// (node ID, secret, label, port, IPs, static key)
pub type ParsedQr = (String, String, String, u16, Vec<String>, Vec<u8>);

/// Sent instead of the confirmation to a paired device that our user disconnected.
const DISCONNECTED: u8 = 2;

/// How long a pairing may wait for an answer before others can use the slot.
pub(crate) const PAIRING_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 15 } else { 120 });

/// The start of the handshake hash, which both sides know and no other session has.
type SessionId = [u8; 8];

/// First byte of a relay message that belongs to a session. The others are JSON.
const SESSION_FRAME: u8 = 2;

/// What a scanned QR code promised: (node ID, one-time secret, static key).
type ScannedQr = Arc<Mutex<Option<(String, String, Vec<u8>)>>>;

#[derive(Serialize, Deserialize, Debug)]
pub enum RelaySignal {
    Noise(Vec<u8>),
    /// The sender's user agreed, and it is ready to sync in the session with this ID.
    Ready {
        session: SessionId,
    },
    Libp2pCandidate {
        multiaddr: Multiaddr,
    },
    PairingError {
        node_id: String,
        message: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HandshakeIntent {
    Pair,
    Reconnect,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HandshakePayload {
    pub label: String,
    pub node_id: String,
    pub libp2p_addresses: Vec<String>,
    pub oob_secret: Option<String>,
    pub intent: Option<HandshakeIntent>,
    /// Hex value behind the initiator's message 1 commitment (XX message 3 only).
    #[serde(default)]
    pub sas_nonce: Option<String>,
}

#[derive(Clone)]
pub struct ActivePairingState {
    pub pin: String,
    pub is_initiator: bool,
    pub remote_id: String,
    pub remote_label: String,
    pub confirmed: Arc<Mutex<Option<bool>>>,
    pub handshake: Arc<Mutex<Option<HandshakeState>>>,
    pub silent: bool,
    pub is_reconnect: bool,
    /// PIN commitment state between relay messages: the initiator's nonce, or
    /// the commitment the responder received.
    pub sas: Vec<u8>,
    /// Responder only: handshake hash after message 2, which the PIN covers.
    pub sas_hash: Vec<u8>,
    /// When the pairing was put on screen (relay: when the handshake began).
    pub started: Instant,
}

impl ActivePairingState {
    /// Declined or too old: not to be shown any more, and its place is free.
    pub fn is_over(&self) -> bool {
        *self.confirmed.lock() == Some(false) || self.started.elapsed() >= PAIRING_TIMEOUT
    }

    /// `None` until the handshake is complete.
    fn session_id(&self) -> Option<SessionId> {
        let handshake = self.handshake.lock();
        let noise = handshake.as_ref().filter(|n| n.is_handshake_finished())?;
        noise.get_handshake_hash()[..8].try_into().ok()
    }
}

pub struct SyncManager {
    peers: Mutex<HashMap<String, (Sender<SyncMessage>, TransportType)>>,
    libp2p: Mutex<Option<Libp2pLink>>,
    /// For sending files to devices that have a relay session.
    relay_files: Mutex<HashMap<String, Arc<RelayFiles>>>,
    /// Devices that the user disconnected. Nothing goes to or comes from them until
    /// this user connects them again.
    manually_disconnected: Arc<Mutex<HashSet<String>>>,
}

/// Reaches paired peers that have no LAN session.
struct Libp2pLink {
    store: Arc<Store>,
    tx: Sender<(PeerId, SyncMessage)>,
    connected: HashSet<PeerId>,
    retries: HashMap<PeerId, Retry>,
    manually_disconnected: Arc<Mutex<HashSet<String>>>,
}

/// When to greet a peer again that missed a message.
struct Retry {
    delay: Duration,
    due: Instant,
    waiting: bool,
}

/// A peer that never answers, or an old version that cannot, is tried less and less often.
const RETRY_DELAYS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(3600));

impl Libp2pLink {
    fn reaches(&self, peer: &PeerId) -> bool {
        let id = peer.to_string();
        self.connected.contains(peer)
            && !self.manually_disconnected.lock().contains(&id)
            && matches!(self.store.is_device_paired(&id), Ok(true))
    }

    /// libp2p is a direct connection, so only a LAN session comes before it.
    /// `Disconnect` is for the session itself.
    fn carries(&self, peer: &PeerId, session: Option<&TransportType>, msg: &SyncMessage) -> bool {
        let session_first = match session {
            Some(TransportType::Relay) => *msg == SyncMessage::Disconnect,
            Some(_) => true,
            None => false,
        };
        !session_first && self.reaches(peer)
    }
}

impl SyncManager {
    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            libp2p: Mutex::new(None),
            relay_files: Mutex::default(),
            manually_disconnected: Arc::default(),
        }
    }
}

impl Default for SyncManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncManager {
    pub(crate) fn mark_manually_disconnected(&self, node_id: &str) {
        let mut marked = self.manually_disconnected.lock();
        marked.insert(node_id.to_string());
    }

    /// Only for what this user asked for: connecting the device, or unpairing it.
    pub fn clear_manual_disconnect(&self, node_id: &str) {
        self.manually_disconnected.lock().remove(node_id);
    }

    pub fn is_manually_disconnected(&self, node_id: &str) -> bool {
        self.manually_disconnected.lock().contains(node_id)
    }

    #[tracing::instrument(skip(self, tx))]
    pub fn add_peer(&self, node_id: String, tx: Sender<SyncMessage>, transport: TransportType) {
        let mut peers = self.peers.lock();
        peers.insert(node_id, (tx, transport));
    }

    #[tracing::instrument(skip(self))]
    pub fn remove_peer(&self, node_id: &str) {
        let mut peers = self.peers.lock();
        peers.remove(node_id);
    }

    /// Cleans up after a session that has dropped its receiver. A newer session
    /// for the same peer stays.
    fn end_session(&self, node_id: String, ipc_tx: &Sender<IpcMessage>) {
        {
            let mut peers = self.peers.lock();
            match peers.get(&node_id) {
                Some((tx, _)) if !tx.is_disconnected() => return,
                _ => peers.remove(&node_id),
            };
        }
        let _ = ipc_tx.send(IpcMessage::PeerDisconnected { node_id });
    }

    pub(crate) fn attach_libp2p(&self, store: Arc<Store>, tx: Sender<(PeerId, SyncMessage)>) {
        *self.libp2p.lock() = Some(Libp2pLink {
            store,
            tx,
            connected: HashSet::new(),
            retries: HashMap::new(),
            manually_disconnected: Arc::clone(&self.manually_disconnected),
        });
    }

    pub(crate) fn set_libp2p_connected(&self, peer: PeerId, connected: bool) {
        if let Some(link) = self.libp2p.lock().as_mut() {
            if connected {
                link.connected.insert(peer);
            } else {
                link.connected.remove(&peer);
            }
        }
    }

    /// A message to a paired peer got lost on libp2p.
    pub(crate) fn delivery_failed(&self, peer: PeerId) {
        let mut link = self.libp2p.lock();
        let Some(link) = link.as_mut() else { return };
        let (first, longest) = RETRY_DELAYS;
        let now = Instant::now();
        let delay = match link.retries.get(&peer) {
            Some(retry) if retry.waiting => return,
            // A failure long after the last greeting has nothing to do with it.
            Some(retry) if retry.due + retry.delay + Duration::from_secs(60) > now => {
                (retry.delay * 2).min(longest)
            }
            _ => first,
        };
        let retry = Retry {
            delay,
            due: now + delay,
            waiting: true,
        };
        link.retries.insert(peer, retry);
    }

    /// The peers to greet again now. Each is returned once per failure.
    pub(crate) fn due_retries(&self) -> Vec<String> {
        let mut link = self.libp2p.lock();
        let now = Instant::now();
        let retries = link.iter_mut().flat_map(|l| l.retries.iter_mut());
        let due = retries.filter(|(_, r)| r.waiting && r.due <= now);
        due.map(|(peer, retry)| {
            retry.waiting = false;
            peer.to_string()
        })
        .collect()
    }

    #[cfg(test)]
    pub(crate) fn libp2p_connected(&self, peer: &PeerId) -> bool {
        let link = self.libp2p.lock();
        link.as_ref().is_some_and(|l| l.connected.contains(peer))
    }

    pub(crate) fn reaches_directly(&self, peer: &PeerId) -> bool {
        let link = self.libp2p.lock();
        link.as_ref().is_some_and(|l| l.reaches(peer))
    }

    pub(crate) fn relay_files(&self, node_id: &str) -> Option<Arc<RelayFiles>> {
        self.relay_files.lock().get(node_id).cloned()
    }

    /// Every paired peer that `send_to_peer` can reach now.
    pub fn peer_ids(&self) -> Vec<String> {
        let mut ids: HashSet<String> = self.peers.lock().keys().cloned().collect();
        if let Some(link) = self.libp2p.lock().as_ref() {
            let reachable = link.connected.iter().filter(|p| link.reaches(p));
            ids.extend(reachable.map(|p| p.to_string()));
        }
        ids.into_iter().collect()
    }

    #[tracing::instrument(skip(self, msg))]
    pub fn broadcast(&self, msg: SyncMessage) {
        let peers = self.peers.lock();
        // Decided here once for all, so that nobody gets the message twice.
        let mut over_libp2p = HashSet::new();
        if let Some(link) = self.libp2p.lock().as_ref() {
            for peer in &link.connected {
                let id = peer.to_string();
                if link.carries(peer, peers.get(&id).map(|(_, t)| t), &msg) {
                    let _ = link.tx.send((*peer, msg.clone()));
                    over_libp2p.insert(id);
                }
            }
        }
        for (id, (tx, _)) in peers.iter() {
            if over_libp2p.contains(id) {
                continue;
            }
            if let Err(e) = tx.send(msg.clone()) {
                error!("Failed to send sync message to peer {}: {}", id, e);
            }
        }
    }

    #[tracing::instrument(skip(self, msg))]
    pub fn send_to_peer(&self, node_id: &str, msg: SyncMessage) -> bool {
        let peers = self.peers.lock();
        let session = peers.get(node_id);
        if let (Some(link), Ok(peer)) = (self.libp2p.lock().as_ref(), node_id.parse::<PeerId>()) {
            if link.carries(&peer, session.map(|(_, t)| t), &msg) {
                return link.tx.send((peer, msg)).is_ok();
            }
        }
        if let Some((tx, _)) = session {
            if let Err(e) = tx.send(msg) {
                error!(
                    "Failed to send sync message to specific peer {}: {}",
                    node_id, e
                );
                false
            } else {
                true
            }
        } else {
            warn!("Attempted to send message to untracked peer {}", node_id);
            false
        }
    }

    pub fn is_connected(&self, node_id: &str) -> bool {
        let peers = self.peers.lock();
        peers.contains_key(node_id)
    }

    pub fn get_peer_transport(&self, node_id: &str) -> Option<TransportType> {
        let peers = self.peers.lock();
        peers.get(node_id).map(|(_, t)| t.clone())
    }
}

/// Unfinished relay handshakes of unknown devices that are kept at a time.
const MAX_UNFINISHED: usize = 64;

/// How long a QR code can be used after it was made.
const QR_LIFETIME: Duration = Duration::from_secs(600);

/// The secret in our QR code, and when it was made.
type QrSecret = Arc<Mutex<Option<(String, Instant)>>>;

/// Uses up the QR secret if the peer knows it. A wrong one changes nothing:
/// it is 128 random bits, so guessing is hopeless, but clearing it would let
/// any stranger cancel the real pairing.
fn use_qr_secret(active: &QrSecret, offered: Option<&String>) -> bool {
    let mut active = active.lock();
    active.take_if(|(_, made)| made.elapsed() >= QR_LIFETIME);
    active
        .take_if(|(secret, _)| Some(&*secret) == offered)
        .is_some()
}

type RelaySessions = Arc<Mutex<HashMap<String, (SessionId, Sender<Vec<u8>>)>>>;

type PairingSlot = Arc<Mutex<Option<ActivePairingState>>>;

/// Shows a pairing to the user, unless another one is still waiting for an answer.
fn claim_pairing(slot: &PairingSlot, state: ActivePairingState) -> Result<()> {
    let mut ap = slot.lock();
    if ap.as_ref().is_some_and(|s| !s.is_reconnect && !s.is_over()) {
        return Err(anyhow::anyhow!("Another pairing is in progress"));
    }
    *ap = Some(state);
    Ok(())
}

/// `confirmed` identifies the pairing, as the slot may have been reused since.
fn owns_pairing(slot: &PairingSlot, confirmed: &Arc<Mutex<Option<bool>>>) -> bool {
    slot.lock()
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&s.confirmed, confirmed))
}

fn release_pairing(slot: &PairingSlot, confirmed: &Arc<Mutex<Option<bool>>>) {
    slot.lock()
        .take_if(|s| Arc::ptr_eq(&s.confirmed, confirmed));
}

pub struct PairingManager {
    store: Arc<Store>,
    ipc_tx: Sender<IpcMessage>,
    node_id: String,
    private_key: Vec<u8>,
    port: u16,
    active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    /// Relay handshakes, by node ID, that have nothing to ask the user: with
    /// trusted devices, and unfinished ones. They never touch the pairing on screen.
    relay_background: Mutex<HashMap<String, PairingSlot>>,
    pub sync_manager: Arc<SyncManager>,
    relay_manager: Arc<RelayManager>,
    /// Running sessions over the relay by node ID, and where their messages go.
    relay_sessions: RelaySessions,
    pub libp2p_manager: Arc<Libp2pManager>,
    active_oob_secret: QrSecret,
    target_oob_secret: ScannedQr,
}

impl PairingManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        ipc_tx: Sender<IpcMessage>,
        node_id: String,
        private_key: Vec<u8>,
        port: u16,
        active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
        sync_manager: Arc<SyncManager>,
        relay_manager: Arc<RelayManager>,
        libp2p_manager: Arc<Libp2pManager>,
    ) -> Self {
        Self {
            store,
            ipc_tx,
            node_id,
            private_key,
            port,
            active_pairing,
            relay_background: Mutex::new(HashMap::new()),
            sync_manager,
            relay_manager,
            relay_sessions: Arc::default(),
            libp2p_manager,
            active_oob_secret: Arc::new(Mutex::new(None)),
            target_oob_secret: Arc::new(Mutex::new(None)),
        }
    }

    /// The user disconnects a paired device, until they connect it again.
    pub fn disconnect_device(&self, node_id: &str) {
        self.sync_manager.mark_manually_disconnected(node_id);
        if !self
            .sync_manager
            .send_to_peer(node_id, SyncMessage::Disconnect)
        {
            self.sync_manager.remove_peer(node_id);
        }
        self.libp2p_manager
            .get_transfer_manager()
            .cancel_all_transfers_for_peer(node_id);
        if let Ok(peer_id) = node_id.parse::<PeerId>() {
            self.libp2p_manager.disconnect_peer(peer_id);
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn relay_manager(&self) -> Arc<RelayManager> {
        Arc::clone(&self.relay_manager)
    }

    pub fn is_device_paired(&self, node_id: &str) -> bool {
        self.store.is_device_paired(node_id).unwrap_or(false)
    }

    /// Passes on the user's answer to the pairing with `node_id`. Returns false if that one
    /// is over, as another one may have taken its place on screen, or has no PIN to accept yet.
    pub fn answer_pairing(&self, node_id: &str, accepted: bool) -> bool {
        let on_screen = self.active_pairing.lock();
        let Some(state) = on_screen.as_ref().filter(|s| s.remote_id == node_id) else {
            return false;
        };
        if accepted && state.pin.is_empty() {
            return false;
        }
        if accepted {
            self.sync_manager.clear_manual_disconnect(node_id);
        }
        *state.confirmed.lock() = Some(accepted);
        true
    }

    /// Where the relay handshake with this device lives.
    pub(crate) fn relay_slot(&self, node_id: &str) -> PairingSlot {
        let on_screen = self.active_pairing.lock();
        if on_screen.as_ref().is_some_and(|s| s.remote_id == node_id) {
            return Arc::clone(&self.active_pairing);
        }
        let background = self.relay_background.lock();
        background.get(node_id).cloned().unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn relay_slot_count(&self) -> usize {
        self.relay_background.lock().len()
    }

    #[cfg(test)]
    pub(crate) fn forget_relay_session(&self, node_id: &str) {
        self.relay_sessions.lock().remove(node_id);
    }

    /// Keeps the handshake of an unknown device until it is complete. There is
    /// no PIN to show before that, so it must not keep others off the screen.
    fn keep_unfinished(&self, state: ActivePairingState) {
        let mut background = self.relay_background.lock();
        background.retain(|_, slot| slot.lock().as_ref().is_some_and(|s| !s.is_over()));
        let unfinished: Vec<_> = background
            .iter()
            .filter_map(|(id, slot)| {
                let state = slot.lock();
                let s = state.as_ref()?;
                let waiting = !s.is_initiator && !s.is_reconnect && s.pin.is_empty();
                waiting.then(|| (s.started, id.clone()))
            })
            .collect();
        if unfinished.len() >= MAX_UNFINISHED {
            if let Some((_, oldest)) = unfinished.into_iter().min() {
                background.remove(&oldest);
            }
        }
        background.insert(state.remote_id.clone(), Arc::new(Mutex::new(Some(state))));
    }

    /// Stores a relay handshake and watches over it until it ends.
    fn start_relay_pairing(&self, state: ActivePairingState, ask_user: bool) -> Result<()> {
        let remote_id = state.remote_id.clone();
        let confirmed = Arc::clone(&state.confirmed);
        let slot = if !ask_user {
            let mut background = self.relay_background.lock();
            // Both may ask at the same moment. Only one of the two handshakes may go on.
            let asking = state.is_initiator;
            let crossed = background.get(&remote_id).is_some_and(|slot| {
                slot.lock().as_ref().is_some_and(|s| {
                    s.is_initiator != asking
                        && s.started.elapsed() < Duration::from_secs(10)
                        && (asking || self.node_id > remote_id)
                })
            });
            if crossed {
                return Err(anyhow::anyhow!("Already connecting to {}", remote_id));
            }
            let slot = Arc::new(Mutex::new(Some(state)));
            background.insert(remote_id.clone(), Arc::clone(&slot));
            slot
        } else {
            claim_pairing(&self.active_pairing, state)?;
            Arc::clone(&self.active_pairing)
        };
        self.monitor_relay_pairing(remote_id, slot, confirmed);
        Ok(())
    }

    /// Must be called in the order in which the messages arrive.
    pub fn handle_relay_message(&self, source_uuid: String, payload: Vec<u8>) {
        if let Some((&SESSION_FRAME, frame)) = payload.split_first() {
            // Late messages of an earlier session have another ID.
            if let (Some((session, tx)), Some((id, data))) = (
                self.relay_sessions.lock().get(&source_uuid),
                frame.split_at_checked(8),
            ) {
                if id == session {
                    let _ = tx.send(data.to_vec());
                }
            }
            return;
        }
        if self.store.is_device_revoked(&self.node_id).unwrap_or(false) {
            warn!("Local device is revoked/locked out. Ignoring relay message.");
            return;
        }
        if self.store.is_device_revoked(&source_uuid).unwrap_or(false) {
            warn!(
                "Rejecting relay message from revoked device {}",
                source_uuid
            );
            return;
        }

        info!(
            "Processing relay signaling message from {} ({} bytes)",
            source_uuid,
            payload.len()
        );

        let signal: RelaySignal = match serde_json::from_slice(&payload) {
            Ok(s) => s,
            Err(e) => {
                // An older version still sends TURN addresses.
                return warn!("Ignoring relay message from {}: {}", source_uuid, e);
            }
        };

        match signal {
            RelaySignal::Noise(noise_payload) => {
                if let Err(e) = self.handle_noise_signal(source_uuid, noise_payload) {
                    error!("Relay Noise signaling error: {}", e);
                }
            }
            RelaySignal::PairingError { node_id, message } => {
                self.relay_slot(&source_uuid)
                    .lock()
                    .take_if(|s| s.remote_id == source_uuid);
                if message == "stale" && node_id == source_uuid {
                    warn!("Remote device {} reports stale pairing.", node_id);
                    let label = if let Ok(Some(device)) = self.store.get_paired_device(&node_id) {
                        device.label
                    } else {
                        "Unknown Device".to_string()
                    };
                    let _ = self
                        .ipc_tx
                        .send(IpcMessage::StalePairing { node_id, label });
                }
            }
            RelaySignal::Ready { session } => self.handle_ready(source_uuid, session),
            RelaySignal::Libp2pCandidate { multiaddr } => {
                self.handle_libp2p_candidate(source_uuid, multiaddr)
            }
        }
    }

    fn handle_noise_signal(&self, source_uuid: String, payload: Vec<u8>) -> Result<()> {
        let slot = self.relay_slot(&source_uuid);
        let mut ap = slot.lock();

        // 1. If no active pairing, this might be a new incoming pairing request (Responder Message 1)
        if ap.is_none() {
            drop(ap);
            info!(
                "Received potential new pairing request from {} via relay",
                source_uuid
            );

            if payload.is_empty() {
                return Err(anyhow::anyhow!("Received empty Noise message from relay"));
            }

            // Protocol Prefix: 0x00 = XX, 0x01 = IK
            let pattern_byte = payload[0];
            // XX accepts any bytes as its first message, so a late reply of another handshake
            // would be answered, and that answer too. Replies carry names and are longer.
            if pattern_byte > 1 || (pattern_byte == 0 && payload.len() > 128) {
                return Err(anyhow::anyhow!("Not a pairing request"));
            }
            let pattern = if pattern_byte == 0x01 {
                "Noise_IK_25519_ChaChaPoly_BLAKE2s"
            } else {
                "Noise_XX_25519_ChaChaPoly_BLAKE2s"
            };
            let use_ik = pattern.contains("_IK_");
            // XX may be a new pairing. Its last message tells.
            if use_ik && self.sync_manager.is_manually_disconnected(&source_uuid) {
                info!("Refusing {}: the user disconnected it", source_uuid);
                // Unanswered, its request would stay open and block one from our user.
                let refusal = RelaySignal::PairingError {
                    node_id: self.node_id.clone(),
                    message: "disconnected".to_string(),
                };
                let _ = self
                    .relay_manager
                    .send_signal(source_uuid, serde_json::to_vec(&refusal)?);
                return Ok(());
            }
            let noise_data = &payload[1..];

            let params: NoiseParams = pattern.parse().unwrap();
            let mut builder = Builder::new(params);
            builder = builder.local_private_key(&self.private_key);

            let mut remote_static = None;
            if use_ik {
                if let Ok(Some(device)) = self.store.get_paired_device(&source_uuid) {
                    remote_static = device.static_key;
                }

                if let Some(ref rs) = remote_static {
                    info!(
                        "Using known static key for IK responder via relay: {}",
                        source_uuid
                    );
                    builder = builder.remote_public_key(rs);
                } else {
                    warn!("Received IK handshake from unknown/unpaired device {} via relay. It will likely fail decryption.", source_uuid);
                }
            }

            let mut noise = builder.build_responder().unwrap();

            let mut initiator_payload_buf = [0u8; 4096];
            match noise.read_message(noise_data, &mut initiator_payload_buf) {
                Ok(payload_len) => {
                    info!(
                        "Decrypted Noise message 1 from relay using {}",
                        if use_ik { "IK" } else { "XX" }
                    );

                    let mut initiator_label = "Unknown Device".to_string();
                    let mut remote_node_id = source_uuid.clone();
                    let mut initiator_payload_opt: Option<HandshakePayload> = None;

                    if use_ik && payload_len > 0 {
                        let payload_slice = &initiator_payload_buf[..payload_len];
                        if let Ok(initiator_payload) =
                            serde_json::from_slice::<HandshakePayload>(payload_slice)
                        {
                            initiator_label = initiator_payload.label.clone();
                            remote_node_id = initiator_payload.node_id.clone();
                            initiator_payload_opt = Some(initiator_payload.clone());

                            // Peer Exchange: Inject libp2p addresses
                            if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                                for addr_str in initiator_payload.libp2p_addresses {
                                    if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                                        self.libp2p_manager.inject_address(peer_id, addr);
                                    }
                                }
                            }
                        }
                    }

                    // Relay candidates are keyed by source_uuid, so the two must agree.
                    if remote_node_id != source_uuid {
                        return Err(anyhow::anyhow!("Relay peer claims another node ID"));
                    }
                    // XX has not revealed the initiator's key yet, so it is never trusted here.
                    let trust = self
                        .store
                        .peer_trust(&remote_node_id, noise.get_remote_static())?;
                    if trust == PeerTrust::KeyMismatch {
                        return Err(anyhow::anyhow!("Key mismatch for {}", remote_node_id));
                    }

                    // For XX, message 1 carries only the PIN commitment.
                    let sas = if use_ik {
                        Vec::new()
                    } else {
                        initiator_payload_buf[..payload_len].to_vec()
                    };

                    // Stale pairing check
                    if let Some(HandshakeIntent::Reconnect) = initiator_payload_opt
                        .as_ref()
                        .and_then(|p| p.intent.clone())
                    {
                        if !self.is_device_paired(&remote_node_id) {
                            warn!("Stale pairing attempt from {}. Rejecting.", remote_node_id);
                            let err_sig = RelaySignal::PairingError {
                                node_id: self.node_id.clone(),
                                message: "stale".to_string(),
                            };
                            let _ = self
                                .relay_manager
                                .send_signal(source_uuid, serde_json::to_vec(&err_sig).unwrap());
                            return Ok(());
                        }
                    }

                    // IK leaves no room for the commitment, so it is for known keys only.
                    if use_ik && trust != PeerTrust::Trusted {
                        return Err(anyhow::anyhow!("Unknown device tried IK pairing"));
                    }

                    let self_label = self
                        .store
                        .get_state("device_name")
                        .unwrap()
                        .unwrap_or_else(|| "Unknown Device".to_string());
                    let self_payload = HandshakePayload {
                        label: self_label,
                        node_id: self.node_id.clone(),
                        libp2p_addresses: self
                            .libp2p_manager
                            .get_listen_addresses()
                            .into_iter()
                            .map(|a| a.to_string())
                            .collect(),
                        oob_secret: None,
                        intent: Some(if use_ik {
                            HandshakeIntent::Reconnect
                        } else {
                            HandshakeIntent::Pair
                        }),
                        sas_nonce: None,
                    };
                    let self_payload_bytes = serde_json::to_vec(&self_payload).unwrap();
                    let mut out_buf = [0u8; 4096];
                    match noise.write_message(&self_payload_bytes, &mut out_buf) {
                        Ok(n) => {
                            info!(
                                "Sending handshake response (step 2) to {} via relay",
                                source_uuid
                            );
                            let sig = RelaySignal::Noise(out_buf[..n].to_vec());
                            let sig_bytes = serde_json::to_vec(&sig).unwrap();

                            // Initialize active pairing state
                            let sas_hash = noise.get_handshake_hash().to_vec();

                            let trusted = trust == PeerTrust::Trusted;

                            // Stored before replying, so the peer's answer finds it.
                            let confirmed = Arc::new(Mutex::new(trusted.then_some(true)));
                            let state = ActivePairingState {
                                pin: String::new(),
                                is_initiator: false,
                                remote_id: remote_node_id,
                                remote_label: initiator_label,
                                confirmed: Arc::clone(&confirmed),
                                handshake: Arc::new(Mutex::new(Some(noise))),
                                silent: trusted,
                                is_reconnect: trusted,
                                sas,
                                sas_hash,
                                started: Instant::now(),
                            };
                            if trusted {
                                self.start_relay_pairing(state, false)?;
                            } else {
                                self.keep_unfinished(state);
                            }
                            if let Err(e) = self
                                .relay_manager
                                .send_signal(source_uuid.clone(), sig_bytes)
                            {
                                error!("Failed to send handshake response via relay: {}", e);
                                release_pairing(&self.relay_slot(&source_uuid), &confirmed);
                            }
                        }
                        Err(e) => {
                            error!("Failed to write Noise message (step 2): {}", e);
                        }
                    }
                }
                Err(e) => error!("Failed to read Noise message (step 1) from relay: {}", e),
            }
            return Ok(());
        }

        // 2. If active pairing exists, check if it's the next step
        if let Some(ref mut state) = *ap {
            if state.remote_id != source_uuid {
                warn!(
                    "Received relay message from {} while busy pairing with {}",
                    source_uuid, state.remote_id
                );
                return Ok(());
            }
            let disconnected = self.sync_manager.is_manually_disconnected(&source_uuid);
            if disconnected && state.is_initiator {
                info!("Dropping handshake: the user disconnected {}", source_uuid);
                *ap = None;
                return Ok(());
            }

            let mut handshake_lock = state.handshake.lock();
            if let Some(ref mut noise) = *handshake_lock {
                let mut buf = [0u8; 4096];
                match noise.read_message(&payload, &mut buf) {
                    Ok(len) => {
                        if noise.is_handshake_finished() {
                            info!("Handshake finished via relay with {}", source_uuid);

                            // IK only: the peer's key was pinned, no PIN is compared.
                            let h = noise.get_handshake_hash();
                            state.pin = derive_pin(h);

                            if state.is_initiator {
                                let payload: HandshakePayload = serde_json::from_slice(&buf[..len])
                                    .map_err(|e| {
                                        error!(
                                            "Failed to parse handshake payload from relay: {}",
                                            e
                                        );
                                        anyhow::anyhow!("Invalid handshake payload")
                                    })?;
                                let remote_node_id = payload.node_id;
                                let remote_label = payload.label;

                                // Peer Exchange: Inject libp2p addresses
                                if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                                    for addr_str in payload.libp2p_addresses {
                                        if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                                            self.libp2p_manager.inject_address(peer_id, addr);
                                        }
                                    }
                                }

                                if remote_node_id != source_uuid
                                    || self
                                        .store
                                        .peer_trust(&remote_node_id, noise.get_remote_static())?
                                        == PeerTrust::KeyMismatch
                                {
                                    drop(handshake_lock);
                                    *ap = None;
                                    return Err(anyhow::anyhow!("Untrusted relay peer"));
                                }

                                info!(
                                    "Relay pairing with {} ({}) successful.",
                                    remote_label, remote_node_id
                                );
                                state.remote_id = remote_node_id;
                                state.remote_label = remote_label;
                            } else {
                                let payload: HandshakePayload = serde_json::from_slice(&buf[..len])
                                    .map_err(|e| {
                                        error!(
                                            "Failed to parse handshake payload from relay: {}",
                                            e
                                        );
                                        anyhow::anyhow!("Invalid handshake payload")
                                    })?;
                                let remote_node_id = payload.node_id;
                                let remote_label = payload.label;

                                let trust = self
                                    .store
                                    .peer_trust(&remote_node_id, noise.get_remote_static())?;
                                if remote_node_id != source_uuid || trust == PeerTrust::KeyMismatch
                                {
                                    drop(handshake_lock);
                                    *ap = None;
                                    return Err(anyhow::anyhow!("Untrusted relay peer"));
                                }

                                if disconnected && payload.intent != Some(HandshakeIntent::Pair) {
                                    drop(handshake_lock);
                                    *ap = None;
                                    return Ok(());
                                }
                                // Our user disconnected it, so they have to agree again.
                                let trusted = trust == PeerTrust::Trusted && !disconnected;

                                let nonce = check_reveal(
                                    &state.sas,
                                    payload.sas_nonce.as_deref(),
                                    noise.get_remote_static(),
                                );
                                if !trusted && nonce.is_none() {
                                    drop(handshake_lock);
                                    *ap = None;
                                    return Err(anyhow::anyhow!("PIN commitment not met"));
                                }
                                if let Some(nonce) = nonce {
                                    state.pin = sas_pin(&state.sas_hash, &nonce);
                                }

                                // Stale pairing check
                                if let Some(HandshakeIntent::Reconnect) = payload.intent {
                                    if !self.is_device_paired(&remote_node_id) {
                                        warn!(
                                            "Stale XX pairing attempt from {}. Rejecting.",
                                            remote_node_id
                                        );
                                        let err_sig = RelaySignal::PairingError {
                                            node_id: self.node_id.clone(),
                                            message: "stale".to_string(),
                                        };
                                        let _ = self.relay_manager.send_signal(
                                            source_uuid,
                                            serde_json::to_vec(&err_sig).unwrap(),
                                        );
                                        drop(handshake_lock);
                                        *ap = None;
                                        return Ok(());
                                    }
                                }

                                // Peer Exchange: Inject libp2p addresses
                                if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                                    for addr_str in payload.libp2p_addresses {
                                        if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                                            self.libp2p_manager.inject_address(peer_id, addr);
                                        }
                                    }
                                }

                                info!(
                                    "Relay pairing with {} ({}) successful.",
                                    remote_label, remote_node_id
                                );
                                state.remote_id = remote_node_id;
                                state.remote_label = remote_label;

                                if use_qr_secret(
                                    &self.active_oob_secret,
                                    payload.oob_secret.as_ref(),
                                ) {
                                    info!("Relay OOB pairing: secret matched! Auto-confirming.");
                                    // Our user showed it the code.
                                    self.sync_manager.clear_manual_disconnect(&source_uuid);
                                    state.silent = true;
                                }
                                // Auto-confirm a paired device that proved its key
                                if trusted {
                                    info!("Device {} is already paired. Auto-confirming relay pairing.", state.remote_id);
                                    state.silent = true;
                                }
                                if state.silent {
                                    *state.confirmed.lock() = Some(true);
                                }

                                // The handshake is complete: ask the user, unless it proved enough.
                                drop(handshake_lock);
                                let Some(mut state) = ap.take() else {
                                    return Ok(());
                                };
                                drop(ap);
                                state.started = Instant::now();
                                let ask_user = !state.silent;
                                if let Err(e) = self.start_relay_pairing(state, ask_user) {
                                    let busy = RelaySignal::PairingError {
                                        node_id: self.node_id.clone(),
                                        message: "busy".to_string(),
                                    };
                                    let _ = self
                                        .relay_manager
                                        .send_signal(source_uuid, serde_json::to_vec(&busy)?);
                                    return Err(e);
                                }
                                return Ok(());
                            }
                        } else {
                            if state.is_initiator {
                                let payload: HandshakePayload = serde_json::from_slice(&buf[..len])
                                    .map_err(|e| {
                                        error!(
                                            "Failed to parse handshake payload from relay: {}",
                                            e
                                        );
                                        anyhow::anyhow!("Invalid handshake payload")
                                    })?;
                                let remote_node_id = payload.node_id;
                                let remote_label = payload.label;

                                // Peer Exchange: Inject libp2p addresses
                                if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                                    for addr_str in payload.libp2p_addresses {
                                        if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                                            self.libp2p_manager.inject_address(peer_id, addr);
                                        }
                                    }
                                }

                                let trust = self
                                    .store
                                    .peer_trust(&remote_node_id, noise.get_remote_static())?;
                                if remote_node_id != source_uuid || trust == PeerTrust::KeyMismatch
                                {
                                    drop(handshake_lock);
                                    *ap = None;
                                    return Err(anyhow::anyhow!("Untrusted relay peer"));
                                }

                                info!(
                                    "Received responder payload via relay: {} ({})",
                                    remote_label, remote_node_id
                                );
                                state.remote_id = remote_node_id.clone();
                                state.remote_label = remote_label;

                                let sas_hash = noise.get_handshake_hash().to_vec();

                                let mut oob_secret = None;
                                {
                                    let target = self.target_oob_secret.lock().clone();
                                    if let Some((node_id, secret, key)) = target {
                                        if node_id == state.remote_id {
                                            if noise.get_remote_static() != Some(key.as_slice()) {
                                                drop(handshake_lock);
                                                *ap = None;
                                                return Err(anyhow::anyhow!(
                                                    "Key differs from the scanned QR code"
                                                ));
                                            }
                                            info!(
                                                "Using OOB secret for relay pairing with {}",
                                                state.remote_id
                                            );
                                            oob_secret = Some(secret);
                                        }
                                    }
                                }
                                let matches_qr = oob_secret.is_some();

                                let self_label = self
                                    .store
                                    .get_state("device_name")
                                    .unwrap()
                                    .unwrap_or_else(|| "Unknown Device".to_string());
                                let is_reconnect = self.is_device_paired(&state.remote_id);
                                let self_payload = HandshakePayload {
                                    label: self_label,
                                    node_id: self.node_id.clone(),
                                    libp2p_addresses: self
                                        .libp2p_manager
                                        .get_listen_addresses()
                                        .into_iter()
                                        .map(|a| a.to_string())
                                        .collect(),
                                    oob_secret,
                                    intent: Some(if is_reconnect {
                                        HandshakeIntent::Reconnect
                                    } else {
                                        HandshakeIntent::Pair
                                    }),
                                    sas_nonce: Some(hex::encode(&state.sas)),
                                };
                                let self_payload_bytes = serde_json::to_vec(&self_payload).unwrap();
                                let mut out_buf = [0u8; 4096];
                                match noise.write_message(&self_payload_bytes, &mut out_buf) {
                                    Ok(n) => {
                                        info!(
                                            "Sending handshake step 3 to {} via relay",
                                            source_uuid
                                        );
                                        let sig = RelaySignal::Noise(out_buf[..n].to_vec());
                                        let sig_bytes = serde_json::to_vec(&sig).unwrap();
                                        let _ = self
                                            .relay_manager
                                            .send_signal(source_uuid.clone(), sig_bytes);

                                        if noise.is_handshake_finished() {
                                            info!("Handshake finished via relay with {} (after sending step 3)", source_uuid);
                                            state.pin = sas_pin(&sas_hash, &state.sas);
                                            info!(
                                                "Relay pairing with {} ({}) successful.",
                                                state.remote_label, state.remote_id
                                            );

                                            // Auto-confirm a paired device that proved its key
                                            if trust == PeerTrust::Trusted || matches_qr {
                                                info!("Device {} is already paired. Auto-confirming relay pairing.", state.remote_id);
                                                let mut conf = state.confirmed.lock();
                                                *conf = Some(true);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        error!("Failed to write Noise message (step 3): {}", e);
                                        drop(handshake_lock);
                                        *ap = None;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        error!("Failed to read Noise message during relay handshake: {}", e);
                        // Both asked at once, or the peer was offline when we did: only one
                        // side may give way, or both requests are lost.
                        if state.is_initiator && self.node_id > source_uuid {
                            info!("Waiting for {} to answer our request.", source_uuid);
                            return Ok(());
                        }
                        drop(handshake_lock);
                        *ap = None;
                        drop(ap);
                        // Not an answer, so it may be a new request.
                        return self.handle_noise_signal(source_uuid, payload);
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_ready(&self, source_uuid: String, session: SessionId) {
        if self.sync_manager.is_manually_disconnected(&source_uuid) {
            return;
        }
        // If the local user has not accepted yet, the peer hears of it when they do.
        let ready = self.relay_slot(&source_uuid).lock().take_if(|s| {
            s.remote_id == source_uuid
                && *s.confirmed.lock() == Some(true)
                && s.session_id() == Some(session)
        });
        let Some(state) = ready else { return };
        if let Err(e) = self.start_relay_session(source_uuid, session, state) {
            error!("Failed to start relay session: {}", e);
        }
    }

    fn start_relay_session(
        &self,
        source_uuid: String,
        session: SessionId,
        state: ActivePairingState,
    ) -> Result<()> {
        let Some(noise) = state.handshake.lock().take() else {
            return Ok(());
        };
        let remote_static = noise.get_remote_static().map(|s| s.to_vec());
        let transport = noise.into_transport_mode()?;

        // Saved first: the session only talks to paired devices.
        save_pairing(
            &self.store,
            &self.node_id,
            &source_uuid,
            &state.remote_label,
            remote_static.as_deref(),
        )?;

        // The peer may send as soon as it hears that we are ready.
        let (tx, frames) = flume::unbounded();
        self.relay_sessions
            .lock()
            .insert(source_uuid.clone(), (session, tx));
        self.relay_manager.send_signal(
            source_uuid.clone(),
            serde_json::to_vec(&RelaySignal::Ready { session })?,
        )?;
        if !state.is_reconnect {
            let _ = self.ipc_tx.send(IpcMessage::PairingResult {
                success: true,
                node_id: source_uuid.clone(),
                label: state.remote_label.clone(),
                error: None,
            });
        }

        let (files, files_out) = RelayFiles::new();
        let link = RelayLink {
            relay: Arc::clone(&self.relay_manager),
            node_id: source_uuid.clone(),
            session,
            transport,
            waiting: VecDeque::new(),
            unconfirmed: 0,
            incoming: Vec::new(),
            files,
            files_out,
            waiting_file: VecDeque::new(),
            incoming_file: Vec::new(),
        };
        let sessions = Arc::clone(&self.relay_sessions);
        let sync_manager = Arc::clone(&self.sync_manager);
        let ipc_tx = self.ipc_tx.clone();
        let store = Arc::clone(&self.store);
        let libp2p_manager = Arc::clone(&self.libp2p_manager);
        thread::spawn(move || {
            if let Err(e) = run_relay_session(
                link,
                frames,
                state.remote_label,
                sync_manager,
                ipc_tx,
                store,
                libp2p_manager,
            ) {
                error!("Relay session error for {}: {}", source_uuid, e);
            }
            let mut sessions = sessions.lock();
            if sessions
                .get(&source_uuid)
                .is_some_and(|(id, _)| *id == session)
            {
                sessions.remove(&source_uuid);
            }
        });
        Ok(())
    }

    fn handle_libp2p_candidate(&self, source_uuid: String, multiaddr: Multiaddr) {
        info!(
            "Received Libp2p candidate from {}: {}",
            source_uuid, multiaddr
        );
        // In the future, we could bridge this to Libp2pManager to dial directly
    }

    fn monitor_relay_pairing(
        &self,
        remote_uuid: String,
        slot: PairingSlot,
        confirmed: Arc<Mutex<Option<bool>>>,
    ) {
        let relay_manager = Arc::clone(&self.relay_manager);

        thread::spawn(move || {
            info!("Monitoring relay pairing for {}", remote_uuid);
            let deadline = Instant::now() + PAIRING_TIMEOUT;
            let mut ready_sent = false;
            while owns_pairing(&slot, &confirmed) {
                let status = *confirmed.lock();
                if status == Some(false) || Instant::now() >= deadline {
                    info!("Relay pairing for {} declined or timed out.", remote_uuid);
                    release_pairing(&slot, &confirmed);
                    break;
                }

                let session = slot.lock().as_ref().and_then(|s| s.session_id());
                if let (Some(true), Some(session), false) = (status, session, ready_sent) {
                    ready_sent = true;
                    info!("Relay pairing confirmed locally for {}.", remote_uuid);
                    let signal = serde_json::to_vec(&RelaySignal::Ready { session }).unwrap();
                    if let Err(e) = relay_manager.send_signal(remote_uuid.clone(), signal) {
                        error!("Failed to tell {} that we are ready: {}", remote_uuid, e);
                    }
                    // The session starts in handle_ready when the peer answers.
                }
                thread::sleep(Duration::from_millis(200));
            }
        });
    }

    pub fn initiate_remote_pairing(&self, target_uuid: String) {
        if self.store.is_device_revoked(&self.node_id).unwrap_or(false) {
            warn!("Local device is revoked/locked out. Cannot initiate remote pairing.");
            return;
        }
        if self.store.is_device_revoked(&target_uuid).unwrap_or(false) {
            warn!(
                "Target device {} is revoked. Cannot initiate remote pairing.",
                target_uuid
            );
            return;
        }

        if self.store.is_device_paired(&target_uuid).unwrap_or(false) {
            info!(
                "Device {} is already paired. Skipping new remote pairing initiation.",
                target_uuid
            );
            return;
        }

        info!("Initiating remote pairing with {} via relay", target_uuid);
        self.start_relay_handshake(target_uuid, false);
    }

    pub fn reconnect_known_device(&self, target_uuid: String) {
        if self.sync_manager.is_manually_disconnected(&target_uuid) {
            info!("Not reconnecting: the user disconnected {}", target_uuid);
            return;
        }
        if self.store.is_device_revoked(&self.node_id).unwrap_or(false)
            || self.store.is_device_revoked(&target_uuid).unwrap_or(false)
        {
            warn!(
                "Cannot reconnect: device is revoked (local or target: {})",
                target_uuid
            );
            return;
        }

        if !self.store.is_device_paired(&target_uuid).unwrap_or(false) {
            warn!(
                "reconnect_known_device called for unpaired device {}",
                target_uuid
            );
            return;
        }
        info!("Reconnecting to known device {} via relay", target_uuid);
        self.start_relay_handshake(target_uuid, true);
    }

    fn start_relay_handshake(&self, target_uuid: String, is_reconnect: bool) {
        let mut remote_static = None;
        if let Ok(Some(device)) = self.store.get_paired_device(&target_uuid) {
            remote_static = device.static_key;
        }

        let use_ik = remote_static.is_some();
        let pattern = if use_ik {
            "Noise_IK_25519_ChaChaPoly_BLAKE2s"
        } else {
            "Noise_XX_25519_ChaChaPoly_BLAKE2s"
        };

        let params: NoiseParams = pattern.parse().unwrap();
        let mut builder = Builder::new(params);
        builder = builder.local_private_key(&self.private_key);
        if let Some(ref rs) = remote_static {
            builder = builder.remote_public_key(rs);
        }
        let mut noise = builder.build_initiator().unwrap();

        let initiator_payload = HandshakePayload {
            label: self
                .store
                .get_state("device_name")
                .unwrap()
                .unwrap_or_else(|| "Unknown Device".to_string()),
            node_id: self.node_id.clone(),
            libp2p_addresses: self
                .libp2p_manager
                .get_listen_addresses()
                .into_iter()
                .map(|a| a.to_string())
                .collect(),
            oob_secret: None,
            // Only IK sends this payload here, and IK is only for known keys.
            intent: Some(HandshakeIntent::Reconnect),
            sas_nonce: None,
        };
        let initiator_payload_bytes = serde_json::to_vec(&initiator_payload).unwrap();

        let nonce: [u8; 32] = rand::random();
        let first = if use_ik {
            initiator_payload_bytes
        } else {
            match local_static_key(&self.private_key) {
                Ok(key) => sas_commit(&nonce, &key).to_vec(),
                Err(e) => return error!("Cannot commit to PIN: {}", e),
            }
        };

        let mut buf = [0u8; 4096];
        match noise.write_message(&first, &mut buf) {
            Ok(n) => {
                info!(
                    "Sending handshake initiation (step 1) to {} via relay using {}",
                    target_uuid,
                    if use_ik { "IK" } else { "XX" }
                );
                // Protocol Prefix: 0x00 = XX, 0x01 = IK
                let prefix = if use_ik { 0x01 } else { 0x00 };
                let mut prefixed_msg = vec![prefix];
                prefixed_msg.extend_from_slice(&buf[..n]);

                let sig = RelaySignal::Noise(prefixed_msg);
                let sig_bytes = serde_json::to_vec(&sig).unwrap();

                let matches_qr = !is_reconnect
                    && self
                        .target_oob_secret
                        .lock()
                        .as_ref()
                        .is_some_and(|(id, _, _)| id == &target_uuid);
                let label = if is_reconnect {
                    "Known Device"
                } else {
                    "Remote Device (Relay)"
                };
                let confirmed = Arc::new(Mutex::new(use_ik.then_some(true)));
                let state = ActivePairingState {
                    pin: String::new(),
                    is_initiator: true,
                    remote_id: target_uuid.clone(),
                    remote_label: label.to_string(),
                    confirmed: Arc::clone(&confirmed),
                    handshake: Arc::new(Mutex::new(Some(noise))),
                    silent: use_ik || matches_qr,
                    is_reconnect,
                    sas: nonce.to_vec(),
                    sas_hash: Vec::new(),
                    started: Instant::now(),
                };
                if let Err(e) = self.start_relay_pairing(state, !use_ik) {
                    return warn!("Not connecting to {}: {}", target_uuid, e);
                }
                if let Err(e) = self
                    .relay_manager
                    .send_signal(target_uuid.clone(), sig_bytes)
                {
                    error!("Failed to send handshake initiation via relay: {}", e);
                    release_pairing(&self.relay_slot(&target_uuid), &confirmed);
                }
            }
            Err(e) => error!("Failed to write Noise message (step 1): {}", e),
        }
    }

    pub fn start_auto_reconnect_loop(self: Arc<Self>) {
        info!("Auto-reconnect loop started");
        let mut last_attempts: std::collections::HashMap<String, std::time::Instant> =
            std::collections::HashMap::new();

        loop {
            std::thread::sleep(std::time::Duration::from_secs(15));

            let paired_devices = match self.store.get_paired_devices() {
                Ok(devices) => devices,
                Err(e) => {
                    error!(
                        "Auto-reconnect loop: failed to retrieve paired devices: {}",
                        e
                    );
                    continue;
                }
            };

            for device in paired_devices {
                if self.sync_manager.is_manually_disconnected(&device.node_id) {
                    continue;
                }
                let is_connected = self.sync_manager.is_connected(&device.node_id);
                if !is_connected {
                    let should_retry = match last_attempts.get(&device.node_id) {
                        Some(last_attempt) => {
                            last_attempt.elapsed() >= std::time::Duration::from_secs(30)
                        }
                        None => true,
                    };

                    if should_retry {
                        last_attempts.insert(device.node_id.clone(), std::time::Instant::now());
                        info!(
                            "Auto-reconnect: initiating retry for offline paired device {}",
                            device.node_id
                        );

                        let pm = Arc::clone(&self);
                        let target_uuid = device.node_id.clone();
                        let ips = device.last_known_ips.clone();
                        let port = device.last_known_port;

                        std::thread::spawn(move || {
                            // Verify the device is still paired before starting connection
                            if !pm.store.is_device_paired(&target_uuid).unwrap_or(false) {
                                debug!(
                                    "Auto-reconnect: device {} was unpaired, aborting reconnect",
                                    target_uuid
                                );
                                return;
                            }

                            let mut success = false;

                            if let (Some(ip_list), Some(p)) = (ips, port) {
                                for ip in ip_list {
                                    if let Ok(ip_addr) = ip.parse() {
                                        let addr = std::net::SocketAddr::new(ip_addr, p);
                                        // Re-check before each connection attempt
                                        if !pm.store.is_device_paired(&target_uuid).unwrap_or(false)
                                        {
                                            return;
                                        }
                                        debug!(
                                            "Auto-reconnect: trying LAN connection for {} at {}",
                                            target_uuid, addr
                                        );
                                        if pm.initiate_pairing(addr, Some(target_uuid.clone())) {
                                            info!(
                                                "Auto-reconnect: LAN connection to {} succeeded",
                                                target_uuid
                                            );
                                            success = true;
                                            break;
                                        }
                                    }
                                }
                            }

                            if !success && pm.store.is_device_paired(&target_uuid).unwrap_or(false)
                            {
                                debug!("Auto-reconnect: LAN connection failed or unavailable for {}, falling back to remote relay...", target_uuid);
                                pm.reconnect_known_device(target_uuid);
                            }
                        });
                    }
                } else {
                    last_attempts.remove(&device.node_id);
                }
            }
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn start_listener(&self) {
        use socket2::{Domain, Protocol, Socket, Type};

        let addr: SocketAddr = format!("0.0.0.0:{}", self.port).parse().unwrap();

        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
            .expect("Failed to create socket");
        socket
            .set_reuse_address(true)
            .expect("Failed to set reuse_address");
        #[cfg(not(windows))]
        socket.set_reuse_port(true).ok(); // Best effort for reuse_port

        socket.bind(&addr.into()).expect("Failed to bind socket");
        socket.listen(128).expect("Failed to listen on socket");

        let listener: TcpListener = socket.into();
        info!("Pairing listener active on {}", addr);

        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let store = Arc::clone(&self.store);
                    let ipc_tx = self.ipc_tx.clone();
                    let priv_key = self.private_key.clone();
                    let active_pairing = Arc::clone(&self.active_pairing);
                    let node_id = self.node_id.clone();
                    let sync_manager = Arc::clone(&self.sync_manager);
                    let libp2p_manager = Arc::clone(&self.libp2p_manager);
                    let active_oob_secret = Arc::clone(&self.active_oob_secret);
                    let target_oob_secret = Arc::clone(&self.target_oob_secret);

                    thread::spawn(move || {
                        if let Err(e) = handle_incoming_connection(
                            stream,
                            store,
                            ipc_tx,
                            priv_key,
                            active_pairing,
                            node_id,
                            sync_manager,
                            libp2p_manager,
                            active_oob_secret,
                            target_oob_secret,
                        ) {
                            error!("Error in incoming connection: {}", e);
                        }
                    });
                }
                Err(e) => error!("Failed to accept connection: {}", e),
            }
        }
    }

    pub fn generate_qr_payload(&self) -> Result<String> {
        let secret: String = (0..16)
            .map(|_| format!("{:02x}", rand::random::<u8>()))
            .collect();
        *self.active_oob_secret.lock() = Some((secret.clone(), Instant::now()));

        let label = self
            .store
            .get_state("device_name")?
            .unwrap_or_else(|| "Unknown".to_string());

        let mut ips = Vec::new();
        for addr in self.libp2p_manager.get_listen_addresses() {
            let addr_str = addr.to_string();
            // Extract IP from multiaddr e.g. /ip4/192.168.1.5/tcp/12345
            if let Some(ip) = addr_str.split('/').nth(2) {
                if !ips.contains(&ip.to_string()) && ip != "127.0.0.1" && !ip.starts_with("172.17.")
                {
                    ips.push(ip.to_string());
                }
            }
        }

        let payload = format!(
            "cdus://pair?v=1&id={}&k={}&s={}&l={}&p={}&a={}",
            self.node_id,
            hex::encode(local_static_key(&self.private_key)?),
            secret,
            urlencoding::encode(&label),
            self.port,
            urlencoding::encode(&ips.join(","))
        );
        Ok(payload)
    }

    pub fn set_target_oob_secret(&self, node_id: String, secret: String, key: Vec<u8>) {
        *self.target_oob_secret.lock() = Some((node_id, secret, key));
    }

    pub fn parse_qr_payload(&self, payload: &str) -> Result<ParsedQr> {
        let url = url::Url::parse(payload).map_err(|_| anyhow::anyhow!("Invalid QR format"))?;
        if url.scheme() != "cdus" {
            return Err(anyhow::anyhow!("Not a CDUS pairing QR"));
        }

        let is_pair =
            url.path() == "/pair" || url.host_str() == Some("pair") || url.path() == "pair";
        if !is_pair {
            return Err(anyhow::anyhow!("Invalid CDUS QR path"));
        }

        let mut node_id = String::new();
        let mut secret = String::new();
        let mut label = String::new();
        let mut port = 5200;
        let mut ips = Vec::new();
        let mut static_key = Vec::new();

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "id" => node_id = value.into_owned(),
                "s" => secret = value.into_owned(),
                "k" => static_key = hex::decode(value.as_ref()).unwrap_or_default(),
                "l" => label = value.into_owned(),
                "p" => port = value.parse().unwrap_or(5200),
                "a" => {
                    ips = value
                        .split(',')
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                }
                _ => {}
            }
        }

        if node_id.is_empty() || secret.is_empty() {
            return Err(anyhow::anyhow!("Missing required fields in QR"));
        }

        if static_key.len() != 32 {
            return Err(anyhow::anyhow!(
                "QR code has no device key. Update the app that shows it."
            ));
        }

        Ok((node_id, secret, label, port, ips, static_key))
    }

    pub fn pair_with_qr(&self, payload: String) -> Result<()> {
        info!("Processing scanned QR payload");
        let (node_id, secret, label, _port, _ips, key) = self.parse_qr_payload(&payload)?;

        if self.store.is_device_revoked(&self.node_id).unwrap_or(false) {
            return Err(anyhow::anyhow!("Local device is revoked/locked out"));
        }
        if self.store.is_device_revoked(&node_id).unwrap_or(false) {
            return Err(anyhow::anyhow!("Scanned device {} is revoked", node_id));
        }

        if self.store.is_device_paired(&node_id).unwrap_or(false) {
            info!(
                "QR scan for {} ({}) — already paired, nothing to do.",
                label, node_id
            );
            let _ = self
                .ipc_tx
                .send(IpcMessage::AlreadyPaired { node_id, label });
            return Ok(());
        }

        info!("Scanned QR for new device: {} ({})", label, node_id);
        self.set_target_oob_secret(node_id.clone(), secret, key);

        // Start pairing attempt
        self.initiate_remote_pairing(node_id);

        Ok(())
    }

    pub fn initiate_pairing(
        &self,
        target_addr: SocketAddr,
        target_node_id: Option<String>,
    ) -> bool {
        if let Some(ref tid) = target_node_id {
            if self.sync_manager.is_manually_disconnected(tid) {
                info!("Not connecting: the user disconnected {}", tid);
                return false;
            }
            if self.store.is_device_revoked(tid).unwrap_or(false) {
                warn!("Cannot initiate pairing: target device {} is revoked", tid);
                return false;
            }
        }
        if self.store.is_device_revoked(&self.node_id).unwrap_or(false) {
            warn!("Cannot initiate pairing: local device is revoked/locked out");
            return false;
        }

        let stream = match TcpStream::connect_timeout(&target_addr, Duration::from_secs(5)) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to connect to target {}: {}", target_addr, e);
                return false;
            }
        };

        let store = Arc::clone(&self.store);
        let ipc_tx = self.ipc_tx.clone();
        let priv_key = self.private_key.clone();
        let active_pairing = Arc::clone(&self.active_pairing);
        let self_node_id = self.node_id.clone();
        let sync_manager = Arc::clone(&self.sync_manager);
        let libp2p_manager = Arc::clone(&self.libp2p_manager);
        let active_oob_secret = Arc::clone(&self.active_oob_secret);
        let target_oob_secret = Arc::clone(&self.target_oob_secret);

        thread::spawn(move || {
            // Upgrade to WebSocket
            let url = format!("ws://{}/pairing", target_addr);
            match client(url, stream) {
                Ok((ws, _)) => {
                    if let Err(e) = handle_outgoing_connection(
                        ws,
                        store,
                        ipc_tx,
                        priv_key,
                        active_pairing,
                        self_node_id,
                        sync_manager,
                        libp2p_manager,
                        active_oob_secret,
                        target_oob_secret,
                        target_node_id,
                    ) {
                        error!("Error in outgoing connection: {}", e);
                    }
                }
                Err(e) => error!("WebSocket client handshake failed: {}", e),
            }
        });
        true
    }
}

/// Largest message a peer accepts: tungstenite takes frames of up to 16 MiB,
/// which also have to hold the Noise tags. Fits clipboard images.
pub(crate) const MAX_SYNC_MESSAGE: usize = (16 << 20) - (64 << 10);

const NOISE_MAX: usize = 65535;
const NOISE_TAG: usize = 16;

/// Passes a paired peer's message on to the daemon. What concerns the
/// connection itself (peer exchange, ping, disconnect) is up to the caller.
pub(crate) fn dispatch_sync_message(
    msg: SyncMessage,
    node_id: &str,
    clipboard_source: String,
    ipc_tx: &Sender<IpcMessage>,
) {
    let ipc_msg = match msg {
        SyncMessage::ClipboardUpdate { content, timestamp } => {
            info!(
                "Received clipboard update from {} ({} bytes)",
                node_id,
                content.len()
            );
            IpcMessage::SetClipboard {
                content,
                timestamp,
                source: clipboard_source,
            }
        }
        SyncMessage::NotificationMirror(payload) => IpcMessage::NotificationMirrored(payload),
        SyncMessage::NotificationDismiss { key } => IpcMessage::NotificationDismissed { key },
        SyncMessage::SettingsUpdate { settings } => {
            info!(
                "Received settings update from {} ({} settings)",
                node_id,
                settings.len()
            );
            for setting in settings {
                let _ = ipc_tx.send(IpcMessage::SettingChanged {
                    key: setting.key,
                    value: setting.value,
                    timestamp: setting.timestamp,
                });
            }
            return;
        }
        SyncMessage::DeviceRevocation {
            device_id,
            revoked_by,
            ..
        } => {
            info!(
                "Received revocation of {} (by {}) from {}",
                device_id, revoked_by, node_id
            );
            IpcMessage::RevokeDevice { uuid: device_id }
        }
        SyncMessage::NoteSync {
            doc_id,
            sync_message,
        } => IpcMessage::ApplyNoteSync {
            doc_id,
            sync_message,
            source: node_id.to_string(),
        },
        SyncMessage::NoteDelete { doc_id } => IpcMessage::ApplyNoteDelete {
            doc_id,
            source: node_id.to_string(),
        },
        SyncMessage::PeerExchange { .. }
        | SyncMessage::Disconnect
        | SyncMessage::Ping
        | SyncMessage::Pong => return,
    };
    let _ = ipc_tx.send(ipc_msg);
}

fn inject_pex(libp2p_manager: &Libp2pManager, peers: Vec<cdus_common::PeerExchangeRecord>) {
    for peer in peers {
        if let Ok(peer_id) = peer.node_id.parse::<PeerId>() {
            for addr_str in peer.addresses {
                if let Ok(addr) = addr_str.parse::<Multiaddr>() {
                    libp2p_manager.inject_address(peer_id, addr);
                }
            }
        }
    }
}

/// These end the session with `node_id` once they are handled.
fn ends_session(msg: &SyncMessage, node_id: &str) -> bool {
    match msg {
        SyncMessage::Disconnect => true,
        SyncMessage::DeviceRevocation { device_id, .. } => device_id == node_id,
        _ => false,
    }
}

/// Saves a pairing, unless this device was locked out while it was being made.
fn save_pairing(
    store: &Store,
    self_id: &str,
    node_id: &str,
    label: &str,
    static_key: Option<&[u8]>,
) -> Result<()> {
    store.add_paired_device(node_id, label, static_key)?;
    // Checked afterwards: a lockout that starts only now clears it itself.
    if store.is_device_revoked(self_id)? {
        store.remove_paired_device(node_id)?;
        return Err(anyhow::anyhow!("Local device is locked out"));
    }
    Ok(())
}

/// An unpaired device may still be told that it was removed, and nothing else.
pub(crate) fn may_send(store: &Store, node_id: &str, msg: &SyncMessage) -> bool {
    matches!(
        msg,
        SyncMessage::Disconnect | SyncMessage::DeviceRevocation { .. }
    ) || matches!(store.is_device_paired(node_id), Ok(true))
}

/// Our latest clipboard, for a peer that just connected.
pub(crate) fn initial_clipboard(store: &Store) -> Option<SyncMessage> {
    let timestamp = store.get_state("last_sync_timestamp").ok()??.parse();
    let timestamp = timestamp.ok()?;
    let content = store.get_state("last_clipboard_content").ok()??;
    crate::may_share_clipboard(store, &content)
        .then_some(SyncMessage::ClipboardUpdate { content, timestamp })
}

/// How to reach us and our other devices.
fn known_peers(store: &Store, libp2p_manager: &Libp2pManager, node_id: &str) -> SyncMessage {
    let mut peers = vec![cdus_common::PeerExchangeRecord {
        node_id: libp2p_manager.get_peer_id().to_string(),
        addresses: libp2p_manager
            .get_listen_addresses()
            .into_iter()
            .map(|a| a.to_string())
            .collect(),
    }];
    for device in store.get_paired_devices().unwrap_or_default() {
        let (Some(ips), Some(port)) = (device.last_known_ips, device.last_known_port) else {
            continue;
        };
        if device.node_id != node_id && !ips.is_empty() {
            peers.push(cdus_common::PeerExchangeRecord {
                node_id: device.node_id,
                addresses: ips
                    .iter()
                    .map(|ip| format!("/ip4/{}/tcp/{}", ip, port))
                    .collect(),
            });
        }
    }
    SyncMessage::PeerExchange { peers }
}

/// Part of a message in one relay frame. The relay takes up to 32 KB, base64 included.
const RELAY_CHUNK: usize = 16 << 10;
/// Frames under way that the peer has not confirmed. The relay drops a device for
/// which 256 are waiting.
const RELAY_WINDOW: usize = 16;
/// Marks the first and the last part of a message.
const FIRST: u8 = 1;
const LAST: u8 = 2;
/// Marks the parts of a `FileMessage`. They may come between those of a `SyncMessage`.
const FILE: u8 = 4;

/// Cuts a message into parts for the relay.
fn relay_parts(kind: u8, data: &[u8]) -> VecDeque<Vec<u8>> {
    let count = data.len().div_ceil(RELAY_CHUNK);
    let parts = data.chunks(RELAY_CHUNK).enumerate().map(|(i, chunk)| {
        let first = if i == 0 { FIRST } else { 0 };
        let last = if i + 1 == count { LAST } else { 0 };
        [&[kind | first | last], chunk].concat()
    });
    parts.collect()
}

enum Received {
    Sync(SyncMessage),
    File(FileMessage),
}

/// An encrypted session through the relay's web connection, which keeps the order.
/// A lost frame cannot be repaired: the peers then connect again.
struct RelayLink {
    relay: Arc<RelayManager>,
    node_id: String,
    session: SessionId,
    transport: TransportState,
    /// Parts that have not left yet.
    waiting: VecDeque<Vec<u8>>,
    unconfirmed: usize,
    /// The parts so far of the message that is arriving.
    incoming: Vec<u8>,
    files: Arc<RelayFiles>,
    /// Files only use what the other messages leave free.
    files_out: Receiver<FileMessage>,
    waiting_file: VecDeque<Vec<u8>>,
    incoming_file: Vec<u8>,
}

impl RelayLink {
    fn queue(&mut self, msg: &SyncMessage) -> Result<()> {
        let data = msg.to_vec()?;
        if data.len() > MAX_SYNC_MESSAGE {
            warn!("Skipping message of {} bytes: too large", data.len());
            return Ok(());
        }
        self.waiting.append(&mut relay_parts(0, &data));
        Ok(())
    }

    fn has_waiting(&self) -> bool {
        !self.waiting.is_empty() || !self.waiting_file.is_empty() || !self.files_out.is_empty()
    }

    fn next_part(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(part) = self.waiting.pop_front() {
            return Ok(Some(part));
        }
        if self.waiting_file.is_empty() {
            if let Ok(msg) = self.files_out.try_recv() {
                self.waiting_file = relay_parts(FILE, &msg.to_vec()?);
            }
        }
        Ok(self.waiting_file.pop_front())
    }

    /// Sends as much as the peer can take now.
    fn send_waiting(&mut self) -> Result<()> {
        while self.unconfirmed < RELAY_WINDOW {
            let Some(part) = self.next_part()? else {
                break;
            };
            self.send(&part)?;
            self.unconfirmed += 1;
        }
        Ok(())
    }

    /// The last message of a session does not wait for anything.
    fn send_last(&mut self, msg: &SyncMessage) -> Result<()> {
        self.waiting.clear();
        self.queue(msg)?;
        while let Some(part) = self.waiting.pop_front() {
            self.send(&part)?;
        }
        Ok(())
    }

    fn send(&mut self, part: &[u8]) -> Result<()> {
        let mut frame = [&[SESSION_FRAME], &self.session[..]].concat();
        let start = frame.len();
        frame.resize(start + part.len() + NOISE_TAG, 0);
        self.transport.write_message(part, &mut frame[start..])?;
        self.relay.send_signal(self.node_id.clone(), frame)
    }

    /// The message that this frame completes, if any.
    fn receive(&mut self, frame: &[u8]) -> Result<Option<Received>> {
        let mut part = vec![0u8; frame.len()];
        let n = self.transport.read_message(frame, &mut part)?;
        // An empty frame confirms one of ours.
        let Some((flags, chunk)) = part[..n].split_first() else {
            self.unconfirmed = self.unconfirmed.saturating_sub(1);
            return Ok(None);
        };
        self.send(&[])?;
        let is_file = flags & FILE != 0;
        let incoming = if is_file {
            &mut self.incoming_file
        } else {
            &mut self.incoming
        };
        if flags & FIRST != 0 {
            incoming.clear();
        }
        if incoming.len() + chunk.len() > MAX_SYNC_MESSAGE {
            return Err(anyhow::anyhow!("Message is too large"));
        }
        incoming.extend_from_slice(chunk);
        if flags & LAST == 0 {
            return Ok(None);
        }
        let data = std::mem::take(incoming);
        Ok(if is_file {
            FileMessage::from_slice(&data).ok().map(Received::File)
        } else {
            SyncMessage::from_slice(&data).ok().map(Received::Sync)
        })
    }
}

fn run_relay_session(
    link: RelayLink,
    frames: Receiver<Vec<u8>>,
    label: String,
    sync_manager: Arc<SyncManager>,
    ipc_tx: Sender<IpcMessage>,
    store: Arc<Store>,
    libp2p_manager: Arc<Libp2pManager>,
) -> Result<()> {
    let node_id = link.node_id.clone();
    if sync_manager.is_manually_disconnected(&node_id) {
        info!("No session: the user disconnected {}", node_id);
        return Ok(());
    }
    let (tx, rx) = flume::unbounded::<SyncMessage>();
    sync_manager.add_peer(node_id.clone(), tx.clone(), TransportType::Relay);
    let files = Arc::clone(&link.files);
    let all_files = &sync_manager.relay_files;
    all_files.lock().insert(node_id.clone(), Arc::clone(&files));
    let res = relay_sync_loop(
        link,
        frames,
        &label,
        rx,
        &ipc_tx,
        &store,
        &libp2p_manager,
        &sync_manager,
    );
    files.close();
    {
        // A newer session has put its own there.
        let mut all_files = all_files.lock();
        if all_files
            .get(&node_id)
            .is_some_and(|f| Arc::ptr_eq(f, &files))
        {
            all_files.remove(&node_id);
        }
    }
    sync_manager.end_session(node_id, &ipc_tx);
    res
}

#[allow(clippy::too_many_arguments)]
fn relay_sync_loop(
    mut link: RelayLink,
    frames: Receiver<Vec<u8>>,
    label: &str,
    rx: Receiver<SyncMessage>,
    ipc_tx: &Sender<IpcMessage>,
    store: &Store,
    libp2p_manager: &Libp2pManager,
    sync_manager: &SyncManager,
) -> Result<()> {
    let node_id = link.node_id.clone();
    info!("Relay session started for {} ({})", label, node_id);

    link.queue(&known_peers(store, libp2p_manager, &node_id))?;
    if let Some(msg) = initial_clipboard(store) {
        link.queue(&msg)?;
    }

    let ping_interval = Duration::from_secs(15);
    let peer_timeout = Duration::from_secs(60);
    let mut last_ping = Instant::now();
    let mut last_activity = Instant::now();

    loop {
        // 1. Outgoing messages
        if sync_manager.is_manually_disconnected(&node_id) {
            return link.send_last(&SyncMessage::Disconnect);
        }
        loop {
            match rx.try_recv() {
                Ok(msg) if ends_session(&msg, &node_id) => {
                    link.send_last(&msg)?;
                    if msg == SyncMessage::Disconnect {
                        info!("Sent Disconnect to peer {} over the relay", label);
                        return Ok(());
                    }
                }
                Ok(msg) => link.queue(&msg)?,
                Err(flume::TryRecvError::Empty) => break,
                Err(flume::TryRecvError::Disconnected) => {
                    info!("Closing relay session for {}", label);
                    return Ok(());
                }
            }
        }
        if last_ping.elapsed() >= ping_interval {
            last_ping = Instant::now();
            // Everything is confirmed, so while data moves there is no need to ask.
            if link.waiting.is_empty() && link.unconfirmed == 0 {
                link.queue(&SyncMessage::Ping)?;
            }
        }
        if link.has_waiting() {
            if !matches!(store.is_device_paired(&node_id), Ok(true)) {
                info!("Peer {} is no longer paired, closing session", label);
                return Ok(());
            }
            link.send_waiting()?;
        }

        // 2. Incoming messages
        match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(frame) => {
                let msg = link.receive(&frame)?;
                last_activity = Instant::now();
                let Some(msg) = msg else { continue };
                if !matches!(store.is_device_paired(&node_id), Ok(true)) {
                    info!("Peer {} is no longer paired, closing session", label);
                    return Ok(());
                }
                let msg = match msg {
                    Received::Sync(msg) => msg,
                    Received::File(msg) => {
                        if let Some(stream) = link.files.deliver(msg) {
                            info!("Incoming file from {} over the relay", label);
                            libp2p_manager.receive_file(node_id.clone(), stream);
                        }
                        continue;
                    }
                };
                let closing = ends_session(&msg, &node_id);
                match msg {
                    _ if sync_manager.is_manually_disconnected(&node_id) => {}
                    SyncMessage::PeerExchange { peers } => inject_pex(libp2p_manager, peers),
                    SyncMessage::Ping | SyncMessage::Pong => {}
                    msg => dispatch_sync_message(msg, &node_id, label.to_string(), ipc_tx),
                }
                if closing {
                    info!("Peer {} closed the relay session", label);
                    return Ok(());
                }
            }
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => {
                info!("A newer relay session replaces the one with {}", label);
                return Ok(());
            }
        }
        if last_activity.elapsed() >= peer_timeout {
            info!("Peer {} timed out over the relay, closing session", label);
            return Ok(());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_connection(
    stream: TcpStream,
    store: Arc<Store>,
    ipc_tx: Sender<IpcMessage>,
    priv_key: Vec<u8>,
    active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    self_node_id: String,
    sync_manager: Arc<SyncManager>,
    libp2p_manager: Arc<Libp2pManager>,
    active_oob_secret: QrSecret,
    target_oob_secret: ScannedQr,
) -> Result<()> {
    let res = handle_incoming_connection_inner(
        stream,
        Arc::clone(&store),
        ipc_tx.clone(),
        priv_key,
        Arc::clone(&active_pairing),
        self_node_id,
        Arc::clone(&sync_manager),
        libp2p_manager,
        active_oob_secret,
        target_oob_secret,
    );

    if let Err(e) = res {
        error!("Error in incoming connection: {}", e);
        // Ensure UI is notified of failure if it was an active pairing attempt
        let _ = ipc_tx.send(IpcMessage::PairingResult {
            success: false,
            node_id: "unknown".to_string(),
            label: "unknown".to_string(),
            error: Some(e.to_string()),
        });
        return Err(e);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_connection_inner(
    stream: TcpStream,
    store: Arc<Store>,
    ipc_tx: Sender<IpcMessage>,
    priv_key: Vec<u8>,
    active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    self_node_id: String,
    sync_manager: Arc<SyncManager>,
    libp2p_manager: Arc<Libp2pManager>,
    active_oob_secret: QrSecret,
    _target_oob_secret: ScannedQr,
) -> Result<()> {
    info!("Upgrading incoming connection to WebSocket");
    let mut ws = accept(stream)?;

    info!("Handling incoming Noise connection over WebSocket");

    let self_label = store
        .get_state("device_name")?
        .unwrap_or_else(|| "Unknown Device".to_string());

    let mut buf = [0u8; 2048];

    // 1. Read Prefix + Message 1
    let msg = ws.read()?;
    let (pattern, noise_data, remote_id_hint) = if let Message::Binary(ref data) = msg {
        if data.is_empty() {
            return Err(anyhow::anyhow!("Received empty Noise message"));
        }
        let pattern_byte = data[0];
        if pattern_byte == 0x01 {
            // IK Pattern: [0x01, node_id_len (1), node_id (n), noise_msg]
            if data.len() < 2 {
                return Err(anyhow::anyhow!("IK message too short for length byte"));
            }
            let id_len = data[1] as usize;
            if data.len() < 2 + id_len {
                return Err(anyhow::anyhow!("IK message truncated ID"));
            }
            let node_id = String::from_utf8_lossy(&data[2..2 + id_len]).to_string();
            (
                "Noise_IK_25519_ChaChaPoly_BLAKE2s",
                &data[2 + id_len..],
                Some(node_id),
            )
        } else {
            // XX Pattern: [0x00, noise_msg]
            ("Noise_XX_25519_ChaChaPoly_BLAKE2s", &data[1..], None)
        }
    } else {
        return Err(anyhow::anyhow!("Expected binary Noise message"));
    };

    let use_ik = pattern.contains("_IK_");

    let params: NoiseParams = pattern
        .parse()
        .map_err(|e: snow::Error| anyhow::anyhow!(e))?;
    let mut builder = Builder::new(params);
    builder = builder.local_private_key(&priv_key);

    let mut remote_static = None;
    if use_ik {
        if let Some(ref node_id) = remote_id_hint {
            if let Ok(Some(device)) = store.get_paired_device(node_id) {
                remote_static = device.static_key;
            }

            if let Some(ref rs) = remote_static {
                info!(
                    "Using known static key for IK responder (direct): {}",
                    node_id
                );
                builder = builder.remote_public_key(rs);
            } else {
                warn!(
                    "Received IK handshake from unknown device hint: {}",
                    node_id
                );
            }
        }
    }

    let mut noise = builder.build_responder().map_err(|e| anyhow::anyhow!(e))?;

    // Read Message 1
    let mut initiator_payload_buf = [0u8; 2048];
    let payload_len = noise
        .read_message(noise_data, &mut initiator_payload_buf)
        .map_err(|e| anyhow::anyhow!(e))?;

    // 2. Write Message 2
    // For XX: <- e, ee, s, es + payload
    // For IK: <- e, ee, se
    let self_payload = HandshakePayload {
        label: self_label.clone(),
        node_id: self_node_id.clone(),
        libp2p_addresses: libp2p_manager
            .get_listen_addresses()
            .into_iter()
            .map(|a| a.to_string())
            .collect(),
        oob_secret: None,
        intent: None, // Responder doesn't need to send intent
        sas_nonce: None,
    };
    let self_payload_bytes = serde_json::to_vec(&self_payload).map_err(|e| anyhow::anyhow!(e))?;

    // In IK, the responder can send a payload in Message 2
    let n = noise
        .write_message(&self_payload_bytes, &mut buf)
        .map_err(|e| anyhow::anyhow!(e))?;
    ws.send(Message::Binary(buf[..n].to_vec()))?;
    let sas_hash = noise.get_handshake_hash().to_vec();
    let mut sas_nonce = None;

    let mut initiator_label = "Unknown Device".to_string();
    let mut remote_node_id = String::new();
    let mut initiator_oob_secret = None;
    let mut initiator_intent = None;

    if !use_ik {
        // 3. Read Message 3 (Only for XX)
        // For XX: -> s, se + payload
        let mut msg3_payload_buf = [0u8; 2048];
        let msg = ws.read()?;
        if let Message::Binary(data) = msg {
            let msg3_len = noise
                .read_message(&data, &mut msg3_payload_buf)
                .map_err(|e| {
                    error!("Noise decryption failed for initiator payload: {}", e);
                    anyhow::anyhow!(e)
                })?;

            if msg3_len == 0 {
                return Err(anyhow::anyhow!("Initiator sent an empty handshake payload"));
            }

            let payload_slice = &msg3_payload_buf[..msg3_len];
            let initiator_payload: HandshakePayload = serde_json::from_slice(payload_slice)
                .map_err(|e| {
                    error!(
                        "Failed to parse initiator handshake payload. Len: {}. Error: {}",
                        msg3_len, e
                    );
                    anyhow::anyhow!("Invalid handshake payload format")
                })?;

            initiator_label = initiator_payload.label;
            remote_node_id = initiator_payload.node_id;
            initiator_oob_secret = initiator_payload.oob_secret;
            initiator_intent = initiator_payload.intent;
            sas_nonce = initiator_payload.sas_nonce;

            // Peer Exchange: Inject libp2p addresses
            if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                for addr_str in initiator_payload.libp2p_addresses {
                    if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                        libp2p_manager.inject_address(peer_id, addr);
                    }
                }
            }
        } else {
            return Err(anyhow::anyhow!("Expected binary Noise message (step 3)"));
        }
    } else {
        // For IK, the initiator can send a payload in Message 1
        if payload_len > 0 {
            let payload_slice = &initiator_payload_buf[..payload_len];
            let initiator_payload: HandshakePayload = serde_json::from_slice(payload_slice)
                .map_err(|e| {
                    error!("Failed to parse IK initiator handshake payload: {}", e);
                    anyhow::anyhow!("Invalid IK handshake payload")
                })?;
            initiator_label = initiator_payload.label;
            remote_node_id = initiator_payload.node_id;
            initiator_oob_secret = initiator_payload.oob_secret;
            initiator_intent = initiator_payload.intent;

            // Peer Exchange: Inject libp2p addresses
            if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                for addr_str in initiator_payload.libp2p_addresses {
                    if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                        libp2p_manager.inject_address(peer_id, addr);
                    }
                }
            }
        } else if let Some(rs) = noise.get_remote_static() {
            // Fallback to DB lookup if payload is empty
            if let Ok(Some(node_id)) = store.get_node_id_by_static_key(rs) {
                remote_node_id = node_id;
                if let Ok(Some(device)) = store.get_paired_device(&remote_node_id) {
                    initiator_label = device.label;
                }
            }
        }

        if remote_node_id.is_empty() {
            warn!("IK connection from unknown static key and no payload. Aborting.");
            return Err(anyhow::anyhow!("Unknown IK initiator"));
        }
    }

    // Verify Node ID
    if remote_node_id.is_empty() || remote_node_id.parse::<libp2p::PeerId>().is_err() {
        error!(
            "Remote node provided an invalid or missing Peer ID: {}",
            remote_node_id
        );
        return Err(anyhow::anyhow!("Invalid Peer ID format"));
    }

    // Handshake finished.
    let remote_static = noise.get_remote_static().map(|s| s.to_vec());

    info!(
        "Handshake comparison: self={} remote={}",
        self_node_id, remote_node_id
    );

    if remote_node_id == self_node_id {
        error!("Self-connection detected. Aborting.");
        return Err(anyhow::anyhow!("Self-pairing not allowed"));
    }

    if store.is_device_revoked(&self_node_id).unwrap_or(false) {
        error!("Incoming connection aborted: Local device is revoked/locked out.");
        return Err(anyhow::anyhow!("Local device is locked out"));
    }

    if store.is_device_revoked(&remote_node_id).unwrap_or(false) {
        warn!(
            "Incoming connection rejected: Remote device {} is revoked.",
            remote_node_id
        );
        return Err(anyhow::anyhow!("Remote device is revoked"));
    }

    let mut transport = noise
        .into_transport_mode()
        .map_err(|e| anyhow::anyhow!(e))?;

    let trust = store.peer_trust(&remote_node_id, remote_static.as_deref())?;
    if trust == PeerTrust::KeyMismatch {
        warn!("Rejecting {}: key does not match pairing.", remote_node_id);
        return Err(anyhow::anyhow!("Key mismatch"));
    }
    let disconnected = sync_manager.is_manually_disconnected(&remote_node_id);
    if disconnected && initiator_intent != Some(HandshakeIntent::Pair) {
        info!("Refusing {}: the user disconnected it", remote_node_id);
        write_ws_framed(&mut ws, &mut transport, &[DISCONNECTED])?;
        // Closing with its confirmation unread could discard our answer.
        let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        let _ = read_ws_framed(&mut ws, &mut transport);
        return Ok(());
    }
    // If it pairs anew, our user has to agree again.
    let is_paired = trust == PeerTrust::Trusted && !disconnected;

    // Stale pairing check
    if let Some(HandshakeIntent::Reconnect) = initiator_intent {
        if !is_paired {
            warn!(
                "Stale LAN pairing attempt from {}. Rejecting.",
                remote_node_id
            );
            // Send error code 0xFF framed
            write_ws_framed(&mut ws, &mut transport, &[0xFF])?;
            return Err(anyhow::anyhow!("Stale pairing"));
        }
    }

    // An unknown device must use XX and honour its commitment from message 1.
    let mut pin = String::new();
    if !is_paired {
        let nonce = check_reveal(
            &initiator_payload_buf[..payload_len],
            sas_nonce.as_deref(),
            remote_static.as_deref(),
        )
        .filter(|_| !use_ik)
        .ok_or_else(|| anyhow::anyhow!("PIN commitment not met"))?;
        pin = sas_pin(&sas_hash, &nonce);
    }

    if is_paired {
        info!(
            "Trusted device {} ({}) connected via {}. Auto-confirming sync session.",
            initiator_label,
            remote_node_id,
            if use_ik { "IK" } else { "XX" }
        );
        // Refresh the label
        save_pairing(
            &store,
            &self_node_id,
            &remote_node_id,
            &initiator_label,
            remote_static.as_deref(),
        )?;
    } else {
        info!(
            "New device {} ({}) requesting pairing.",
            initiator_label, remote_node_id
        );

        // Update state for UI
        let confirmed = Arc::new(Mutex::new(None));
        let state = ActivePairingState {
            pin,
            is_initiator: false,
            remote_id: remote_node_id.clone(),
            remote_label: initiator_label.clone(),
            confirmed: Arc::clone(&confirmed),
            handshake: Arc::new(Mutex::new(None)),
            silent: false, // Always show modal for first-time pairing
            is_reconnect: false,
            sas: Vec::new(),
            sas_hash: Vec::new(),
            started: Instant::now(),
        };
        if let Err(e) = claim_pairing(&active_pairing, state) {
            // Not an error for the UI, which is showing the other pairing.
            warn!("Refusing pairing with {}: {}", remote_node_id, e);
            let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
            return Ok(());
        }

        // The user still has to confirm, even if the secret matches
        if use_qr_secret(&active_oob_secret, initiator_oob_secret.as_ref()) {
            info!("OOB pairing: secret matched!");
        }

        // Wait for both local and remote confirmation
        let mut local_confirmed = false;
        let mut remote_confirmed = false;

        // With a read timeout, a peer that keeps trickling bytes would block the loop.
        ws.get_ref().set_nonblocking(true)?;

        let deadline = Instant::now() + PAIRING_TIMEOUT;
        loop {
            // Check local confirmation
            {
                let res = confirmed.lock();
                if let Some(accepted) = *res {
                    if accepted {
                        if !local_confirmed {
                            info!("Local user confirmed. Sending acceptance to initiator.");
                            if let Err(e) = write_ws_framed(&mut ws, &mut transport, &[1]) {
                                error!("Failed to send acceptance: {}", e);
                                break;
                            }
                            local_confirmed = true;
                            // Give it a moment to send before possibly closing or transitioning
                            thread::sleep(Duration::from_millis(200));
                        }
                    } else {
                        info!("Local user rejected pairing.");
                        let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
                        break;
                    }
                }
            }

            // Check remote confirmation
            match read_ws_framed(&mut ws, &mut transport) {
                Ok(data) => {
                    if !data.is_empty() && data[0] == 1 {
                        info!("Remote initiator confirmed pairing.");
                        remote_confirmed = true;
                    } else {
                        info!("Remote initiator rejected or closed pairing.");
                        break;
                    }
                }
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::WouldBlock
                        && e.kind() != std::io::ErrorKind::TimedOut
                    {
                        error!(
                            "Connection lost while waiting for pairing confirmation: {}",
                            e
                        );
                        break;
                    }
                }
            }

            if local_confirmed && remote_confirmed {
                break;
            }
            if Instant::now() >= deadline || !owns_pairing(&active_pairing, &confirmed) {
                info!("Pairing cancelled or timed out.");
                let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Clear UI state
        release_pairing(&active_pairing, &confirmed);

        if !local_confirmed || !remote_confirmed {
            return Err(anyhow::anyhow!("Pairing failed or rejected"));
        }

        info!("Both sides confirmed. Pairing successful.");
        save_pairing(
            &store,
            &self_node_id,
            &remote_node_id,
            &initiator_label,
            remote_static.as_deref(),
        )?;
        let _ = ipc_tx.send(IpcMessage::PairingResult {
            success: true,
            node_id: remote_node_id.clone(),
            label: initiator_label.clone(),
            error: None,
        });
    }

    // If we reach here, we are either trusted (skipped loop) or pairing was confirmed (loop finished)
    // Wait! We STILL need to send/receive the confirmation bytes even if trusted,
    // to keep the protocol consistent!
    if is_paired {
        // Send our confirmation
        write_ws_framed(&mut ws, &mut transport, &[1])?;
        // Wait for remote confirmation
        let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        match read_ws_framed(&mut ws, &mut transport) {
            Ok(data) if !data.is_empty() && data[0] == 1 => {
                info!("Remote side also trusted us. Session established.");
            }
            _ => {
                return Err(anyhow::anyhow!(
                    "Remote side did not confirm trusted session"
                ))
            }
        }
    }

    run_sync_session(
        ws,
        transport,
        remote_node_id.clone(),
        initiator_label.clone(),
        sync_manager,
        ipc_tx,
        store,
        libp2p_manager,
    )?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_outgoing_connection(
    ws: WebSocket<TcpStream>,
    store: Arc<Store>,
    ipc_tx: Sender<IpcMessage>,
    priv_key: Vec<u8>,
    active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    self_node_id: String,
    sync_manager: Arc<SyncManager>,
    libp2p_manager: Arc<Libp2pManager>,
    active_oob_secret: QrSecret,
    target_oob_secret: ScannedQr,
    target_node_id: Option<String>,
) -> Result<()> {
    let res = handle_outgoing_connection_inner(
        ws,
        Arc::clone(&store),
        ipc_tx.clone(),
        priv_key,
        Arc::clone(&active_pairing),
        self_node_id,
        Arc::clone(&sync_manager),
        libp2p_manager,
        active_oob_secret,
        target_oob_secret,
        target_node_id,
    );

    if let Err(e) = res {
        error!("Error in outgoing connection: {}", e);
        let _ = ipc_tx.send(IpcMessage::PairingResult {
            success: false,
            node_id: "unknown".to_string(),
            label: "unknown".to_string(),
            error: Some(e.to_string()),
        });
        return Err(e);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_outgoing_connection_inner(
    mut ws: WebSocket<TcpStream>,
    store: Arc<Store>,
    ipc_tx: Sender<IpcMessage>,
    priv_key: Vec<u8>,
    active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    self_node_id: String,
    sync_manager: Arc<SyncManager>,
    libp2p_manager: Arc<Libp2pManager>,
    _active_oob_secret: QrSecret,
    target_oob_secret: ScannedQr,
    target_node_id: Option<String>,
) -> Result<()> {
    info!("Initiating outgoing Noise connection over WebSocket");

    let self_label = store
        .get_state("device_name")?
        .unwrap_or_else(|| "Unknown Device".to_string());

    let mut remote_static = None;
    if let Some(ref node_id) = target_node_id {
        if let Ok(Some(device)) = store.get_paired_device(node_id) {
            remote_static = device.static_key;
        }
    }

    let use_ik = remote_static.is_some();
    let pattern = if use_ik {
        "Noise_IK_25519_ChaChaPoly_BLAKE2s"
    } else {
        "Noise_XX_25519_ChaChaPoly_BLAKE2s"
    };

    let params: NoiseParams = pattern
        .parse()
        .map_err(|e: snow::Error| anyhow::anyhow!(e))?;
    let mut builder = Builder::new(params);
    builder = builder.local_private_key(&priv_key);
    if let Some(ref rs) = remote_static {
        builder = builder.remote_public_key(rs);
    }
    let mut noise = builder.build_initiator().map_err(|e| anyhow::anyhow!(e))?;

    let mut buf = [0u8; 2048];

    // Protocol Prefix: 0x00 = XX, 0x01 = IK
    let prefix = if use_ik { 0x01 } else { 0x00 };

    // 1. Write Message 1
    // For XX: -> e
    // For IK: -> e, es, ss
    let is_reconnect = if let Some(ref tid) = target_node_id {
        store.is_device_paired(tid).unwrap_or(false)
    } else {
        false
    };

    let initiator_payload = if use_ik {
        Some(HandshakePayload {
            label: self_label.clone(),
            node_id: self_node_id.clone(),
            libp2p_addresses: libp2p_manager
                .get_listen_addresses()
                .into_iter()
                .map(|a| a.to_string())
                .collect(),
            oob_secret: None,
            intent: Some(HandshakeIntent::Reconnect),
            sas_nonce: None,
        })
    } else {
        None
    };

    let nonce: [u8; 32] = rand::random();
    let initiator_payload_bytes = if let Some(p) = initiator_payload {
        serde_json::to_vec(&p).map_err(|e| anyhow::anyhow!(e))?
    } else {
        sas_commit(&nonce, &local_static_key(&priv_key)?).to_vec()
    };

    let n = noise
        .write_message(&initiator_payload_bytes, &mut buf)
        .map_err(|e| anyhow::anyhow!(e))?;

    let mut prefixed_msg = vec![prefix];
    if use_ik {
        let node_id_bytes = self_node_id.as_bytes();
        prefixed_msg.push(node_id_bytes.len() as u8);
        prefixed_msg.extend_from_slice(node_id_bytes);
    }
    prefixed_msg.extend_from_slice(&buf[..n]);
    ws.send(Message::Binary(prefixed_msg))?;

    let mut responder_payload_buf = [0u8; 2048];
    let msg = ws.read()?;
    if let Message::Binary(data) = msg {
        let payload_len = noise
            .read_message(&data, &mut responder_payload_buf)
            .map_err(|e| {
                error!("Noise decryption failed for responder payload: {}", e);
                anyhow::anyhow!(e)
            })?;

        if payload_len == 0 && !use_ik {
            return Err(anyhow::anyhow!("Responder sent an empty handshake payload"));
        }

        let sas_hash = noise.get_handshake_hash().to_vec();
        let mut responder_label = "Unknown Device".to_string();
        let asked_for = target_node_id.clone();
        let mut remote_node_id = target_node_id.unwrap_or_default();

        if payload_len > 0 {
            let payload_slice = &responder_payload_buf[..payload_len];
            let responder_payload: HandshakePayload = serde_json::from_slice(payload_slice)
                .map_err(|e| {
                    error!(
                        "Failed to parse responder handshake payload. Len: {}. Error: {}",
                        payload_len, e
                    );
                    anyhow::anyhow!("Invalid handshake payload format from responder")
                })?;

            responder_label = responder_payload.label;
            remote_node_id = responder_payload.node_id;

            // Peer Exchange: Inject libp2p addresses
            if let Ok(peer_id) = remote_node_id.parse::<libp2p::PeerId>() {
                for addr_str in responder_payload.libp2p_addresses {
                    if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                        libp2p_manager.inject_address(peer_id, addr);
                    }
                }
            }

            // Verify Node ID is a valid PeerId
            if let Err(e) = remote_node_id.parse::<libp2p::PeerId>() {
                error!(
                    "Remote responder provided an invalid Peer ID: {}. Error: {}",
                    remote_node_id, e
                );
                return Err(anyhow::anyhow!("Invalid Peer ID format from responder"));
            }
        }

        let mut oob_secret = None;
        {
            let mut target = target_oob_secret.lock();
            if let Some((ref node_id, _, ref key)) = *target {
                // Keep the scan on failure, so a later attempt is checked too.
                if (node_id == &remote_node_id || asked_for.as_ref() == Some(node_id))
                    && noise.get_remote_static() != Some(key.as_slice())
                {
                    return Err(anyhow::anyhow!("Key differs from the scanned QR code"));
                }
            }
            if let Some((_, secret, _)) = target.take_if(|(id, _, _)| *id == remote_node_id) {
                info!("Using OOB secret for pairing with {}", remote_node_id);
                oob_secret = Some(secret);
            }
        }

        // 3. Write Message 3 (Only for XX)
        // For XX: -> s, se + payload
        // For IK: (Already finished)
        if !use_ik {
            // Connecting by address, only the handshake tells that it is a paired device.
            let trusted =
                store.peer_trust(&remote_node_id, noise.get_remote_static())? == PeerTrust::Trusted;
            let self_payload = HandshakePayload {
                label: self_label.clone(),
                node_id: self_node_id.clone(),
                libp2p_addresses: libp2p_manager
                    .get_listen_addresses()
                    .into_iter()
                    .map(|a| a.to_string())
                    .collect(),
                oob_secret: oob_secret.clone(),
                intent: Some(if is_reconnect || trusted {
                    HandshakeIntent::Reconnect
                } else {
                    HandshakeIntent::Pair
                }),
                sas_nonce: Some(hex::encode(nonce)),
            };
            let self_payload_bytes =
                serde_json::to_vec(&self_payload).map_err(|e| anyhow::anyhow!(e))?;
            let n = noise
                .write_message(&self_payload_bytes, &mut buf)
                .map_err(|e| anyhow::anyhow!(e))?;
            ws.send(Message::Binary(buf[..n].to_vec()))?;
        }

        // Handshake finished.
        // IK only reaches a pinned key, so its PIN is never compared.
        let pin = if use_ik {
            derive_pin(noise.get_handshake_hash())
        } else {
            sas_pin(&sas_hash, &nonce)
        };
        let remote_static = noise.get_remote_static().map(|s| s.to_vec());

        info!(
            "Handshake comparison: self={} remote={}",
            self_node_id, remote_node_id
        );

        if remote_node_id == self_node_id {
            error!("Self-connection detected. Aborting.");
            return Err(anyhow::anyhow!("Self-pairing not allowed"));
        }

        if store.is_device_revoked(&self_node_id).unwrap_or(false) {
            error!("Incoming connection aborted: Local device is revoked/locked out.");
            return Err(anyhow::anyhow!("Local device is locked out"));
        }

        if store.is_device_revoked(&remote_node_id).unwrap_or(false) {
            warn!(
                "Incoming connection rejected: Remote device {} is revoked.",
                remote_node_id
            );
            return Err(anyhow::anyhow!("Remote device is revoked"));
        }

        let mut transport = noise
            .into_transport_mode()
            .map_err(|e| anyhow::anyhow!(e))?;

        let trust = store.peer_trust(&remote_node_id, remote_static.as_deref())?;
        if trust == PeerTrust::KeyMismatch {
            warn!("Rejecting {}: key does not match pairing.", remote_node_id);
            return Err(anyhow::anyhow!("Key mismatch"));
        }
        let is_paired = trust == PeerTrust::Trusted;
        if asked_for.is_none() {
            // The user entered an address, and this is whose it is.
            sync_manager.clear_manual_disconnect(&remote_node_id);
        }

        if is_paired {
            info!(
                "Connecting to trusted device {} ({}) for sync.",
                responder_label, remote_node_id
            );
            // Refresh the label
            save_pairing(
                &store,
                &self_node_id,
                &remote_node_id,
                &responder_label,
                remote_static.as_deref(),
            )?;
        } else {
            info!(
                "Initiating pairing with {} ({}).",
                responder_label, remote_node_id
            );

            // Even for OOB pairing, we now require manual PIN confirmation to avoid ghost pairing.
            let mut local_confirmed = false;
            let mut remote_confirmed = false;

            // Update state for UI
            let confirmed = Arc::new(Mutex::new(None));
            let state = ActivePairingState {
                pin,
                is_initiator: true,
                remote_id: remote_node_id.clone(),
                remote_label: responder_label.clone(),
                confirmed: Arc::clone(&confirmed),
                handshake: Arc::new(Mutex::new(None)),
                silent: false, // Always show modal for first-time pairing
                is_reconnect: false,
                sas: Vec::new(),
                sas_hash: Vec::new(),
                started: Instant::now(),
            };
            if let Err(e) = claim_pairing(&active_pairing, state) {
                let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
                return Err(e);
            }

            // With a read timeout, a peer that keeps trickling bytes would block the loop.
            ws.get_ref().set_nonblocking(true)?;

            let deadline = Instant::now() + PAIRING_TIMEOUT;
            loop {
                // Check remote confirmation
                match read_ws_framed(&mut ws, &mut transport) {
                    Ok(data) => {
                        if !data.is_empty() && data[0] == 1 {
                            info!("Remote responder confirmed pairing.");
                            remote_confirmed = true;
                        } else {
                            info!("Remote responder rejected or closed pairing.");
                            break;
                        }
                    }
                    Err(e) => {
                        if e.kind() != std::io::ErrorKind::WouldBlock
                            && e.kind() != std::io::ErrorKind::TimedOut
                        {
                            error!("Error reading pairing response: {}", e);
                            break;
                        }
                    }
                }

                // Check local confirmation
                {
                    let res = confirmed.lock();
                    if let Some(accepted) = *res {
                        if accepted {
                            if !local_confirmed {
                                info!("Local user confirmed. Sending acceptance to responder.");
                                if let Err(e) = write_ws_framed(&mut ws, &mut transport, &[1]) {
                                    error!("Failed to send acceptance: {}", e);
                                    break;
                                }
                                local_confirmed = true;
                                // Give it a moment to send
                                thread::sleep(Duration::from_millis(200));
                            }
                        } else {
                            info!("User cancelled pairing locally.");
                            let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
                            break;
                        }
                    }
                }

                if local_confirmed && remote_confirmed {
                    break;
                }
                if Instant::now() >= deadline || !owns_pairing(&active_pairing, &confirmed) {
                    info!("Pairing cancelled or timed out.");
                    let _ = write_ws_framed(&mut ws, &mut transport, &[0]);
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }

            // Clear UI state
            release_pairing(&active_pairing, &confirmed);

            if local_confirmed && remote_confirmed {
                info!("Both sides confirmed. Pairing successful.");
                save_pairing(
                    &store,
                    &self_node_id,
                    &remote_node_id,
                    &responder_label,
                    remote_static.as_deref(),
                )?;
                let _ = ipc_tx.send(IpcMessage::PairingResult {
                    success: true,
                    node_id: remote_node_id.clone(),
                    label: responder_label.clone(),
                    error: None,
                });
            } else {
                info!(
                    "Pairing failed: local_confirmed={}, remote_confirmed={}",
                    local_confirmed, remote_confirmed
                );
                let _ = ipc_tx.send(IpcMessage::PairingResult {
                    success: false,
                    node_id: remote_node_id.clone(),
                    label: responder_label.clone(),
                    error: Some("Pairing confirmation failed or was rejected".to_string()),
                });
                return Err(anyhow::anyhow!("Pairing failed or rejected"));
            }
        }

        // If trusted, exchange confirmation bytes
        if is_paired {
            // Send our confirmation
            write_ws_framed(&mut ws, &mut transport, &[1])?;
            // Wait for remote confirmation
            let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
            match read_ws_framed(&mut ws, &mut transport) {
                Ok(data) if !data.is_empty() && data[0] == 1 => {
                    info!("Remote side also trusted us. Session established.");
                }
                Ok(data) if !data.is_empty() && data[0] == 0xFF => {
                    warn!("Remote device rejected reconnection (stale pairing).");
                    let label = if let Ok(Some(device)) = store.get_paired_device(&remote_node_id) {
                        device.label
                    } else {
                        responder_label.clone()
                    };
                    let _ = ipc_tx.send(IpcMessage::StalePairing {
                        node_id: remote_node_id.clone(),
                        label,
                    });
                    return Err(anyhow::anyhow!("Stale pairing"));
                }
                Ok(data) if data == [DISCONNECTED] => {
                    info!("The user of {} disconnected us", remote_node_id);
                    return Ok(());
                }
                _ => {
                    return Err(anyhow::anyhow!(
                        "Remote side did not confirm trusted session"
                    ))
                }
            }
        }

        run_sync_session(
            ws,
            transport,
            remote_node_id.clone(),
            responder_label.clone(),
            sync_manager,
            ipc_tx,
            store,
            libp2p_manager,
        )?;
    } else {
        return Err(anyhow::anyhow!("Expected binary Noise message"));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_sync_session(
    ws: WebSocket<TcpStream>,
    transport: TransportState,
    node_id: String,
    label: String,
    sync_manager: Arc<SyncManager>,
    ipc_tx: Sender<IpcMessage>,
    store: Arc<Store>,
    libp2p_manager: Arc<Libp2pManager>,
) -> Result<()> {
    if sync_manager.is_manually_disconnected(&node_id) {
        info!("No session: the user disconnected {}", node_id);
        return Ok(());
    }
    let (tx, rx) = flume::unbounded::<SyncMessage>();
    sync_manager.add_peer(node_id.clone(), tx.clone(), TransportType::Lan);

    let _ = ipc_tx.send(IpcMessage::PeerConnected {
        node_id: node_id.clone(),
    });
    let res = sync_loop(
        ws,
        transport,
        &node_id,
        &label,
        rx,
        &ipc_tx,
        &store,
        &libp2p_manager,
        &sync_manager,
    );
    sync_manager.end_session(node_id, &ipc_tx);
    res
}

#[allow(clippy::too_many_arguments)]
fn sync_loop(
    mut ws: WebSocket<TcpStream>,
    mut transport: TransportState,
    node_id: &str,
    label: &str,
    rx: Receiver<SyncMessage>,
    ipc_tx: &Sender<IpcMessage>,
    store: &Store,
    libp2p_manager: &Libp2pManager,
    sync_manager: &SyncManager,
) -> Result<()> {
    // Two peers sending large messages at once would block each other for good on
    // a blocking socket: what does not fit stays queued and the loop flushes it.
    ws.get_ref().set_nonblocking(true)?;

    info!(
        "Sync session started for {} ({}) over WebSocket",
        label, node_id
    );

    if let Ok(data) = known_peers(store, libp2p_manager, node_id).to_vec() {
        let _ = write_ws_framed(&mut ws, &mut transport, &data);
    }

    if let Some(msg) = initial_clipboard(store) {
        if let Ok(data) = msg.to_vec() {
            let _ = write_ws_framed(&mut ws, &mut transport, &data);
        }
    }

    let mut last_ping = Instant::now();
    let mut last_activity = Instant::now();
    let ping_interval = Duration::from_secs(10);
    let peer_timeout = Duration::from_secs(60);
    let (busy_wait, idle_wait) = (Duration::from_millis(1), Duration::from_millis(100));
    let mut wait = busy_wait;

    loop {
        let mut busy = matches!(ws.get_ref().peek(&mut [0]), Ok(1));
        if busy {
            // A large message takes longer than the timeout on a slow link.
            last_activity = Instant::now();
        }

        // 1. Check for incoming messages from peer
        match read_ws_framed(&mut ws, &mut transport) {
            Ok(data) => {
                last_activity = Instant::now();
                busy = true;
                if !data.is_empty() {
                    if let Ok(msg) = SyncMessage::from_slice(&data) {
                        if !matches!(store.is_device_paired(node_id), Ok(true)) {
                            info!("Peer {} is no longer paired, closing session", label);
                            break;
                        }
                        let closing = ends_session(&msg, node_id);
                        match msg {
                            _ if sync_manager.is_manually_disconnected(node_id) => {}
                            SyncMessage::PeerExchange { peers } => {
                                inject_pex(libp2p_manager, peers)
                            }
                            SyncMessage::Ping => {
                                write_ws_framed(
                                    &mut ws,
                                    &mut transport,
                                    &SyncMessage::Pong.to_vec()?,
                                )?;
                            }
                            msg => dispatch_sync_message(msg, node_id, label.to_string(), ipc_tx),
                        }
                        if closing {
                            info!("Peer {} closed the session", label);
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                if !is_timeout(&e) {
                    info!("Peer {} disconnected or error: {}", label, e);
                    break;
                }
            }
        }

        // 2. Periodic heartbeat ping to keep connection alive and detect dead sockets
        if last_ping.elapsed() >= ping_interval {
            last_ping = Instant::now();
            if let Err(e) = queued(ws.send(Message::Ping(vec![]))) {
                info!(
                    "Failed to send ping to peer {}: {}, closing session",
                    label, e
                );
                break;
            }
        }

        // 3. Inactivity watchdog: if no activity received within peer_timeout, consider connection lost
        if last_activity.elapsed() >= peer_timeout {
            info!(
                "Peer {} heartbeat timed out after {:?}, closing session",
                label, peer_timeout
            );
            break;
        }

        // 4. Check for outgoing messages
        // An older session of the peer never gets the Disconnect that the newest one gets.
        let next = if sync_manager.is_manually_disconnected(node_id) {
            Ok(SyncMessage::Disconnect)
        } else {
            rx.try_recv()
        };
        match next {
            Ok(msg) => {
                let is_disconnect = msg == SyncMessage::Disconnect;
                if !may_send(store, node_id, &msg) {
                    info!("Peer {} is no longer paired, closing session", label);
                    break;
                }
                let data = msg.to_vec()?;
                write_ws_framed(&mut ws, &mut transport, &data)?;
                busy = true;
                if is_disconnect {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !flushed(&mut ws)? && Instant::now() < deadline {
                        thread::sleep(busy_wait);
                    }
                    info!("Sent Disconnect to peer {}, closing session", label);
                    break;
                }
            }
            Err(flume::TryRecvError::Disconnected) => {
                info!(
                    "Outgoing channel disconnected, closing sync session for {}",
                    label
                );
                break;
            }
            Err(flume::TryRecvError::Empty) => {}
        }
        busy |= !flushed(&mut ws)?;

        // Short waits while data moves, longer and longer ones when idle.
        wait = if busy {
            busy_wait
        } else {
            (wait * 2).min(idle_wait)
        };
        thread::sleep(wait);
    }

    Ok(())
}

fn write_ws_framed(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut TransportState,
    data: &[u8],
) -> Result<()> {
    if data.len() > MAX_SYNC_MESSAGE {
        warn!("Skipping message of {} bytes: too large", data.len());
        return Ok(());
    }
    // One WebSocket message holds consecutive Noise messages, all but the last full.
    let mut out = Vec::with_capacity(data.len() + NOISE_TAG);
    for chunk in data.chunks(NOISE_MAX - NOISE_TAG) {
        let mut buf = vec![0u8; chunk.len() + NOISE_TAG];
        let n = transport
            .write_message(chunk, &mut buf)
            .map_err(|e| anyhow::anyhow!(e))?;
        out.extend_from_slice(&buf[..n]);
    }
    queued(ws.send(Message::Binary(out)))?;
    Ok(())
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Whether everything queued has left.
fn flushed(ws: &mut WebSocket<TcpStream>) -> Result<bool> {
    match ws.flush() {
        Err(tungstenite::Error::Io(e)) if is_timeout(&e) => Ok(false),
        res => Ok(res.map(|_| true)?),
    }
}

/// tungstenite keeps what did not fit into the socket and sends it on the next flush.
fn queued(res: tungstenite::Result<()>) -> Result<()> {
    match res {
        Err(tungstenite::Error::Io(e)) if is_timeout(&e) => Ok(()),
        res => Ok(res?),
    }
}

fn read_ws_framed(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut TransportState,
) -> Result<Vec<u8>, std::io::Error> {
    match ws.read() {
        Ok(Message::Binary(data)) => {
            let mut out = Vec::with_capacity(data.len());
            for chunk in data.chunks(NOISE_MAX) {
                let start = out.len();
                out.resize(start + chunk.len(), 0);
                let n = transport
                    .read_message(chunk, &mut out[start..])
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                out.truncate(start + n);
            }
            Ok(out)
        }
        Ok(Message::Ping(payload)) => {
            let _ = ws.send(Message::Pong(payload));
            let _ = ws.flush();
            Ok(Vec::new())
        }
        Ok(Message::Pong(_)) => Ok(Vec::new()),
        Ok(Message::Close(_)) => Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "Connection closed by peer",
        )),
        Ok(msg) => {
            info!("Ignoring non-binary message ({} bytes)", msg.len());
            Ok(Vec::new()) // Ignore other types or return error
        }
        Err(tungstenite::Error::Io(e)) => Err(e),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

// Short authentication string with commitment. Without it, a man in the middle
// can try keys until the PINs on both sides match. The initiator commits to a
// nonce before seeing the responder's ephemeral key and reveals it afterwards,
// so neither side of the PIN can be chosen after the other is known.
fn sas_commit(nonce: &[u8], static_key: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("cdus-v1-sas-commit");
    hasher.update(nonce);
    hasher.update(static_key);
    hasher.finalize().into()
}

fn local_static_key(private_key: &[u8]) -> Result<[u8; 32]> {
    let private: [u8; 32] = private_key.try_into()?;
    let secret = x25519_dalek::StaticSecret::from(private);
    Ok(x25519_dalek::PublicKey::from(&secret).to_bytes())
}

/// The revealed nonce, if it is what the peer committed to.
fn check_reveal(
    commitment: &[u8],
    nonce_hex: Option<&str>,
    static_key: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let nonce = hex::decode(nonce_hex?).ok()?;
    (commitment == sas_commit(&nonce, static_key?).as_slice()).then_some(nonce)
}

/// `hash` is the handshake hash right after message 2.
fn sas_pin(hash: &[u8], nonce: &[u8]) -> String {
    derive_pin(&[hash, nonce].concat())
}

fn derive_pin(h: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(h);
    hasher.update(b"SAS");
    let res = hasher.finalize();
    let bytes = res.as_bytes();
    let val = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    format!("{:04}", val % 10000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flume;

    #[test]
    fn test_derive_pin_consistency() {
        let h = b"test_handshake_hash";
        let pin1 = derive_pin(h);
        let pin2 = derive_pin(h);
        assert_eq!(pin1, pin2);
        assert_eq!(pin1.len(), 4);
    }

    #[test]
    fn test_sync_manager_peers() {
        let sm = SyncManager::new();
        let (tx, rx) = flume::unbounded();

        sm.add_peer("node1".to_string(), tx, TransportType::Lan);
        assert!(sm.is_connected("node1"));
        assert_eq!(sm.get_peer_transport("node1"), Some(TransportType::Lan));

        sm.broadcast(SyncMessage::ClipboardUpdate {
            content: "test".to_string(),
            timestamp: 123,
        });

        let received = rx.recv().unwrap();
        match received {
            SyncMessage::ClipboardUpdate { content, .. } => assert_eq!(content, "test"),
            _ => panic!("Expected ClipboardUpdate"),
        }

        sm.remove_peer("node1");
        assert!(!sm.is_connected("node1"));
    }

    fn noise_transport() -> TransportState {
        let params: NoiseParams = "Noise_NN_25519_ChaChaPoly_BLAKE2s".parse().unwrap();
        let mut a = Builder::new(params.clone()).build_initiator().unwrap();
        let mut b = Builder::new(params).build_responder().unwrap();
        let (mut m, mut p) = ([0u8; 128], [0u8; 128]);
        let n = a.write_message(&[], &mut m).unwrap();
        b.read_message(&m[..n], &mut p).unwrap();
        let n = b.write_message(&[], &mut m).unwrap();
        a.read_message(&m[..n], &mut p).unwrap();
        a.into_transport_mode().unwrap()
    }

    /// A session over a real socket. Returns the peer's end, and the session's socket.
    fn session(
        id: &str,
    ) -> (
        Arc<SyncManager>,
        flume::Receiver<IpcMessage>,
        TcpStream,
        TcpStream,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::init(dir.path()).unwrap());
        store.add_paired_device(id, "Peer", None).unwrap();
        let (ipc_tx, ipc) = flume::unbounded();
        let ftm = crate::file_transfer::FileTransferManager::new(
            Arc::clone(&store),
            flume::unbounded().0,
        );
        let lm = Arc::new(
            Libp2pManager::new(
                vec![0u8; 32],
                ipc_tx.clone(),
                Arc::clone(&store),
                Arc::new(ftm),
            )
            .unwrap(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let ours = listener.accept().unwrap().0;
        let handle = ours.try_clone().unwrap();
        let ws = WebSocket::from_raw_socket(ours, tungstenite::protocol::Role::Server, None);
        let sm = Arc::new(SyncManager::new());
        let (sm2, id) = (Arc::clone(&sm), id.to_string());
        thread::spawn(move || {
            let _dir = dir;
            run_sync_session(
                ws,
                noise_transport(),
                id,
                "Peer".into(),
                sm2,
                ipc_tx,
                store,
                lm,
            )
        });
        assert!(matches!(
            ipc.recv_timeout(Duration::from_secs(5)).unwrap(),
            IpcMessage::PeerConnected { .. }
        ));
        (sm, ipc, peer, handle)
    }

    #[test]
    fn session_that_fails_removes_its_peer() {
        let (sm, ipc, _peer, socket) = session("node1");
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        sm.send_to_peer("node1", SyncMessage::Ping);

        assert!(matches!(
            ipc.recv_timeout(Duration::from_secs(5)).unwrap(),
            IpcMessage::PeerDisconnected { .. }
        ));
        assert!(!sm.is_connected("node1"));
    }

    #[test]
    fn old_session_does_not_remove_a_newer_one() {
        let (sm, ipc, peer, _socket) = session("node1");
        let (tx, _rx) = flume::unbounded();
        sm.add_peer("node1".to_string(), tx, TransportType::Lan);
        drop(peer);

        // Disconnected means the session thread is gone.
        assert_eq!(
            ipc.recv_timeout(Duration::from_secs(5)),
            Err(flume::RecvTimeoutError::Disconnected)
        );
        assert!(sm.is_connected("node1"));
    }

    #[test]
    fn a_disconnect_also_ends_an_older_session() {
        let (sm, ipc, _peer, _socket) = session("node1");
        let (tx, _rx) = flume::unbounded();
        sm.add_peer("node1".to_string(), tx, TransportType::Lan);
        sm.mark_manually_disconnected("node1");
        assert_eq!(
            ipc.recv_timeout(Duration::from_secs(5)),
            Err(flume::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn small_messages_stay_a_single_noise_message() {
        for (len, wire) in [(10, 26), (65519, 65535), (65520, 65552)] {
            assert_eq!(framed_len(len), wire);
        }
    }

    fn framed_len(len: usize) -> usize {
        let mut transport = noise_transport();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let theirs = listener.accept().unwrap().0;
        let role = tungstenite::protocol::Role::Client;
        let mut ws = WebSocket::from_raw_socket(ours, role, None);
        let reader = thread::spawn(move || {
            let role = tungstenite::protocol::Role::Server;
            WebSocket::from_raw_socket(theirs, role, None)
                .read()
                .unwrap()
        });
        write_ws_framed(&mut ws, &mut transport, &vec![0; len]).unwrap();
        reader.join().unwrap().len()
    }

    #[test]
    fn finished_pairing_gives_up_its_slot() {
        let state = |id: &str| ActivePairingState {
            pin: "1234".into(),
            is_initiator: false,
            remote_id: id.into(),
            remote_label: String::new(),
            confirmed: Arc::new(Mutex::new(None)),
            handshake: Arc::new(Mutex::new(None)),
            silent: false,
            is_reconnect: false,
            sas: Vec::new(),
            sas_hash: Vec::new(),
            started: Instant::now(),
        };
        let slot: PairingSlot = Arc::new(Mutex::new(Some(state("a"))));
        assert!(claim_pairing(&slot, state("b")).is_err());

        *slot.lock().as_ref().unwrap().confirmed.lock() = Some(false);
        claim_pairing(&slot, state("b")).unwrap();
        assert!(claim_pairing(&slot, state("c")).is_err());

        slot.lock().as_mut().unwrap().started -= PAIRING_TIMEOUT;
        claim_pairing(&slot, state("c")).unwrap();
    }

    #[test]
    fn qr_secret_works_once_and_expires() {
        let (right, wrong) = ("right".to_string(), "wrong".to_string());
        let secret: QrSecret = Arc::new(Mutex::new(Some((right.clone(), Instant::now()))));
        assert!(!use_qr_secret(&secret, None));
        assert!(!use_qr_secret(&secret, Some(&wrong)));
        assert!(use_qr_secret(&secret, Some(&right)));
        assert!(!use_qr_secret(&secret, Some(&right)));

        *secret.lock() = Some((right.clone(), Instant::now() - QR_LIFETIME));
        assert!(!use_qr_secret(&secret, Some(&right)));
    }

    #[test]
    fn a_peer_that_never_answers_is_greeted_less_and_less_often() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::init(dir.path()).unwrap());
        let sync = SyncManager::new();
        sync.attach_libp2p(store, flume::unbounded().0);
        let peer = PeerId::random();
        // Moves the greeting into the past by `ago` and returns its delay.
        let pass = |ago: u64| {
            let mut link = sync.libp2p.lock();
            let retry = link.as_mut().unwrap().retries.get_mut(&peer).unwrap();
            retry.due = Instant::now() - Duration::from_secs(ago);
            retry.delay.as_secs()
        };
        let mut delays = Vec::new();
        for _ in 0..14 {
            sync.delivery_failed(peer);
            sync.delivery_failed(peer);
            assert!(sync.due_retries().is_empty(), "too early");
            delays.push(pass(0));
            assert_eq!(sync.due_retries(), [peer.to_string()]);
            assert!(sync.due_retries().is_empty(), "twice for one failure");
        }
        assert_eq!(delays[..5], [1, 2, 4, 8, 16]);
        assert_eq!(delays[12..], [3600, 3600]);
        pass(8000);
        sync.delivery_failed(peer);
        assert_eq!(pass(0), 1, "a new problem");
    }

    #[test]
    fn a_locked_out_device_saves_no_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path()).unwrap();
        save_pairing(&store, "me", "friend", "Friend", None).unwrap();
        store.clear_paired_devices().unwrap();
        store.record_revoked_device("me", 1).unwrap();
        assert!(save_pairing(&store, "me", "friend", "Friend", None).is_err());
        assert!(!store.is_device_paired("friend").unwrap());
    }
}
