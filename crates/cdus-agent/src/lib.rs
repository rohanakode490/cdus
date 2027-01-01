pub mod file_transfer;
pub mod libp2p_manager;
pub mod mdns;
pub mod notes;
pub mod pairing;
pub mod relay;
pub mod store;
pub mod utils;

#[cfg(test)]
mod daemon_tests;
#[cfg(test)]
pub mod integration_tests;
#[cfg(test)]
mod pairing_trust_tests;

use cdus_common::{IpcMessage, SyncMessage, TransportType};
use flume::{Receiver, Sender};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::{debug, error, info, warn};

use crate::file_transfer::{FileStream, MAX_RELAY_FILE};
use crate::libp2p_manager::Libp2pManager;
use crate::notes::{AutomergeNote, NoteSync, NoteSyncOutcome};
use crate::pairing::{initial_clipboard, ActivePairingState, PairingManager, SyncManager};
use crate::store::Store;

pub static EVENT_BUS: Mutex<Vec<Sender<IpcMessage>>> = Mutex::new(Vec::new());

use once_cell::sync::Lazy;
pub static ACTIVE_NOTIFICATIONS: Lazy<
    Mutex<std::collections::HashMap<String, cdus_common::NotificationPayload>>,
> = Lazy::new(|| Mutex::new(std::collections::HashMap::new()));
pub static LAST_ALERT_TIMESTAMPS: Lazy<
    Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = Lazy::new(|| Mutex::new(std::collections::HashMap::new()));

pub fn broadcast_event(msg: IpcMessage) {
    let mut bus = EVENT_BUS.lock();
    bus.retain(|tx| tx.send(msg.clone()).is_ok());
}

/// Later than any real clock. A peer's timestamp from here on would keep out all later ones.
pub(crate) const MAX_TIMESTAMP: u64 = 1 << 53;

/// For a change made on this device: it is newer than the last one, even if that came
/// from a peer whose clock is ahead.
pub(crate) fn next_timestamp(last: u64) -> u64 {
    now_ms().max(if last < MAX_TIMESTAMP { last + 1 } else { 0 })
}

pub fn claim_newer_timestamp(atomic_ts: &AtomicU64, new_ts: u64) -> bool {
    let mut current = atomic_ts.load(Ordering::SeqCst);
    loop {
        if new_ts >= MAX_TIMESTAMP || (new_ts <= current && current < MAX_TIMESTAMP) {
            return false;
        }
        match atomic_ts.compare_exchange_weak(current, new_ts, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn last_sync_timestamp(store: &Store) -> u64 {
    let saved = store.get_state("last_sync_timestamp").ok().flatten();
    saved.and_then(|ts| ts.parse().ok()).unwrap_or(0)
}

/// Like `claim_newer_timestamp`, for the clipboard of this device. Returns the timestamp to use.
fn claim_local_timestamp(store: &Store, clock: &AtomicU64, new_ts: u64) -> Option<u64> {
    clock.fetch_max(last_sync_timestamp(store), Ordering::SeqCst);
    let mut claimed = None;
    let _ = clock.try_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
        claimed = if new_ts > last {
            Some(new_ts)
        } else {
            (last >= now_ms()).then(|| next_timestamp(last))
        };
        claimed
    });
    claimed
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The name of a message, for logs: its fields hold clipboard text, notes and notifications.
pub fn message_kind(msg: &IpcMessage) -> String {
    let debug = format!("{:?}", msg);
    let kind = debug.split([' ', '(', '{']).next();
    kind.unwrap_or_default().to_string()
}

/// Whether peers may get this clipboard content. Not if it has left the history, as
/// nothing says any more whether it was local-only.
pub(crate) fn may_share_clipboard(store: &Store, content: &str) -> bool {
    store.sync_enabled() && matches!(store.local_only_flag(content), Ok(Some(false)))
}

/// How to send a file to this peer: directly if possible, as that is faster and takes any size.
pub(crate) fn open_file_stream(
    libp2p_manager: &Libp2pManager,
    sync_manager: &SyncManager,
    node_id: &str,
    transfer_id: &str,
    total_bytes: u64,
) -> anyhow::Result<Box<dyn FileStream>> {
    let peer = node_id.parse()?;
    let relay = sync_manager.relay_files(node_id);
    // Dialling a peer that only the relay reaches takes long to fail.
    let relay_first = total_bytes <= MAX_RELAY_FILE && !sync_manager.reaches_directly(&peer);
    if let (Some(relay), true) = (&relay, relay_first) {
        return Ok(Box::new(relay.open(transfer_id)));
    }
    match (libp2p_manager.open_file_stream(peer), relay) {
        (Ok(stream), _) => Ok(Box::new(stream)),
        (Err(_), Some(_)) if total_bytes > MAX_RELAY_FILE => Err(anyhow::anyhow!(
            "Files over 100 MB can only be sent when both devices are on the same Wi-Fi"
        )),
        (Err(_), Some(relay)) => Ok(Box::new(relay.open(transfer_id))),
        (Err(e), None) => Err(e),
    }
}

fn share_clipboard(store: &Store, sync_manager: &SyncManager, content: String, timestamp: u64) {
    if may_share_clipboard(store, &content) {
        sync_manager.broadcast(SyncMessage::ClipboardUpdate { content, timestamp });
    } else {
        info!("Not sending clipboard: sync is off or the item is local-only");
    }
}

/// Keeps a clipboard item on this device, or releases it and sends it to the peers.
pub fn set_local_only(
    store: &Store,
    sync_manager: &SyncManager,
    id: i64,
    local_only: bool,
) -> rusqlite::Result<()> {
    store.set_local_only(id, local_only)?;
    if !local_only {
        if let Some(event) = store.get_event_by_id(id)? {
            let timestamp = next_timestamp(last_sync_timestamp(store));
            let _ = store.set_state("last_sync_timestamp", &timestamp.to_string());
            let _ = store.set_state("last_clipboard_content", &event.content);
            share_clipboard(store, sync_manager, event.content, timestamp);
        }
    }
    Ok(())
}

/// Never exchanged with peers. Older versions stored these among the synced settings.
fn is_device_local(key: &str) -> bool {
    matches!(
        key,
        "device_name" | "link_previews" | "onboarding_completed"
    )
}

/// Stores a setting that the user changed on this device and sends it to the peers.
pub fn update_setting(
    store: &Store,
    sync_manager: &SyncManager,
    key: &str,
    value: &str,
) -> rusqlite::Result<()> {
    let timestamp = store.set_local_setting(key, value)?;
    setting_changed(store, key, value, timestamp);
    info!("Updated setting locally: {} = {}", key, value);
    let _ = store.append_audit_log(
        "settings",
        &format!("Locally updated setting '{}' = '{}'", key, value),
    );
    sync_manager.broadcast(SyncMessage::SettingsUpdate {
        settings: vec![cdus_common::SettingRecord {
            key: key.to_string(),
            value: value.to_string(),
            timestamp,
        }],
    });
    Ok(())
}

fn setting_changed(store: &Store, key: &str, value: &str, timestamp: u64) {
    if matches!(key, "clipboard_limit" | "clipboard_expiry_days") {
        let _ = store.prune_events();
    }
    broadcast_event(IpcMessage::SettingChanged {
        key: key.to_string(),
        value: value.to_string(),
        timestamp,
    });
}

fn save_note(
    store: &Store,
    doc_id: &str,
    title: &str,
    content: &str,
) -> anyhow::Result<cdus_common::NoteRecord> {
    let now = now_ms();
    let mut note = match store.get_note(doc_id)? {
        Some((record, data)) => match AutomergeNote::load(&data) {
            Ok(mut note) => {
                note.update(title, content, now)?;
                note
            }
            Err(_) => AutomergeNote::new(doc_id, title, content, record.created_at, now)?,
        },
        None => AutomergeNote::new(doc_id, title, content, now, now)?,
    };
    let record = note.to_record()?;
    store.save_note(
        doc_id,
        &record.title,
        &record.content,
        &note.save(),
        record.created_at,
        record.updated_at,
    )?;
    Ok(record)
}

/// Sends a peer what it still misses of a note.
fn send_note(
    store: &Store,
    sync_manager: &SyncManager,
    note_sync: &mut NoteSync,
    peer: &str,
    doc_id: &str,
) {
    match note_sync.message_for(store, peer, doc_id) {
        Ok(Some(sync_message)) => {
            sync_manager.send_to_peer(
                peer,
                SyncMessage::NoteSync {
                    doc_id: doc_id.to_string(),
                    sync_message,
                },
            );
        }
        Ok(None) => {}
        Err(e) => error!("Failed to sync note {} with {}: {}", doc_id, peer, e),
    }
}

/// Sends a peer that just became reachable, or that missed something, all that is synced.
fn greet_peer(store: &Store, sync_manager: &SyncManager, note_sync: &mut NoteSync, peer: &str) {
    let mut settings = store.get_all_settings().unwrap_or_default();
    settings.retain(|s| !is_device_local(&s.key));
    if !settings.is_empty() {
        sync_manager.send_to_peer(peer, SyncMessage::SettingsUpdate { settings });
    }
    // A LAN session begins with it.
    if sync_manager.get_peer_transport(peer) != Some(TransportType::Lan) {
        if let Some(clipboard) = initial_clipboard(store) {
            sync_manager.send_to_peer(peer, clipboard);
        }
    }
    for doc_id in store.get_deleted_notes().unwrap_or_default() {
        sync_manager.send_to_peer(peer, SyncMessage::NoteDelete { doc_id });
    }
    note_sync.forget(peer);
    for note in store.get_all_notes().unwrap_or_default() {
        send_note(store, sync_manager, note_sync, peer, &note.doc_id);
    }
}

/// This device was revoked: disconnects all peers and forgets them.
/// Clipboard history, notes and files stay.
fn lock_out(store: &Store, pm: &PairingManager) {
    // The relay repeats it. With pairings left, the last lockout was cut off.
    if store.is_device_revoked(pm.node_id()).unwrap_or(false)
        && store.get_paired_devices().is_ok_and(|p| p.is_empty())
    {
        return;
    }
    warn!("LOCAL DEVICE REVOKED! Executing lockout protocol...");
    // Before the pairings are cleared: afterwards nobody knows whom to disconnect.
    let mut peers = std::collections::HashSet::<String>::from_iter(pm.sync_manager.peer_ids());
    let paired = store.get_paired_devices().unwrap_or_default();
    peers.extend(paired.into_iter().map(|p| p.node_id));

    if let Err(e) = store.record_revoked_device(pm.node_id(), now_ms()) {
        error!("Failed to record the revocation of this device: {}", e);
    }
    if let Err(e) = store.clear_paired_devices() {
        error!("Failed to clear paired devices: {}", e);
    }
    let _ = store.append_audit_log("security", "Local device revoked and locked out");

    pm.sync_manager.broadcast(SyncMessage::Disconnect);
    let transfers = pm.libp2p_manager.get_transfer_manager();
    for peer in peers {
        pm.sync_manager.remove_peer(&peer);
        transfers.cancel_all_transfers_for_peer(&peer);
        if let Ok(peer_id) = peer.parse::<libp2p::PeerId>() {
            pm.libp2p_manager.disconnect_peer(peer_id);
        }
    }

    broadcast_event(IpcMessage::LocalDeviceRevoked {
        revoked_by: "Remote Peer / Relay".to_string(),
    });
    broadcast_event(IpcMessage::DeviceRevoked {
        uuid: pm.node_id().to_string(),
    });
}

/// Revokes another device, unpairs it and tells the peers.
fn revoke_peer(store: &Store, pm: &PairingManager, uuid: &str) {
    if store.is_device_revoked(uuid).unwrap_or(false) && !pm.is_device_paired(uuid) {
        // Peers pass revocations on to each other, which has to end somewhere.
        debug!("Device {} is already revoked", uuid);
        return;
    }
    info!("Revoking remote device: {}", uuid);
    let timestamp = now_ms();
    if let Err(e) = store.record_revoked_device(uuid, timestamp) {
        error!("Failed to record the revocation of {}: {}", uuid, e);
    }

    // Told before it is unpaired: only paired devices can be reached over libp2p.
    let revocation = SyncMessage::DeviceRevocation {
        device_id: uuid.to_string(),
        revoked_by: pm.node_id().to_string(),
        timestamp,
    };
    let session = pm.sync_manager.get_peer_transport(uuid);
    let told = pm.sync_manager.send_to_peer(uuid, revocation.clone());
    if session.is_some() {
        pm.sync_manager.send_to_peer(uuid, SyncMessage::Disconnect);
    }
    if let Err(e) = store.remove_paired_device(uuid) {
        error!("Failed to unpair revoked device {}: {}", uuid, e);
    }
    let _ = store.append_audit_log("security", &format!("Device {} revoked and unpaired", uuid));

    pm.sync_manager.remove_peer(uuid);
    pm.sync_manager.broadcast(revocation);
    pm.libp2p_manager
        .get_transfer_manager()
        .cancel_all_transfers_for_peer(uuid);
    // If it was told over libp2p, that connection closes once it has answered.
    if session == Some(TransportType::Lan) || !told {
        if let Ok(peer_id) = uuid.parse::<libp2p::PeerId>() {
            pm.libp2p_manager.disconnect_peer(peer_id);
        }
    }

    if let Err(e) = pm.relay_manager().revoke_device(uuid.to_string()) {
        warn!("Relay did not revoke {}: {}", uuid, e);
    }
    broadcast_event(IpcMessage::DeviceRevoked {
        uuid: uuid.to_string(),
    });
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn daemon_loop(
    tx: Sender<IpcMessage>,
    rx: Receiver<IpcMessage>,
    iterations: Option<usize>,
    store: Arc<Store>,
    #[allow(unused_variables)] last_written: Arc<Mutex<Option<String>>>,
    discovered_devices: Arc<Mutex<Vec<(String, String, String, Vec<String>, u16)>>>,
    _active_pairing: Arc<Mutex<Option<ActivePairingState>>>,
    sync_manager: Arc<SyncManager>,
    pm: Arc<PairingManager>,
    last_processed_timestamp: Arc<AtomicU64>,
    peer_map: Arc<
        Mutex<
            std::collections::HashMap<
                String,
                (String, String, Vec<String>, u16, std::time::Instant),
            >,
        >,
    >,
    libp2p_request_tx: Option<Sender<(libp2p::PeerId, SyncMessage)>>,
    libp2p_manager: Arc<Libp2pManager>,
) {
    info!("Daemon logic thread started");
    #[cfg(not(target_os = "android"))]
    use arboard::Clipboard;
    #[cfg(not(target_os = "android"))]
    let mut clipboard = Clipboard::new().ok();

    let mut note_sync = NoteSync::default();
    let mut greeted = std::collections::HashSet::new();
    let mut last_greeting = std::time::Instant::now();

    let mut count = 0;
    loop {
        if let Some(max) = iterations {
            if count >= max {
                break;
            }
        }

        // Wait for a message, then process all that are available
        let first = rx.recv_timeout(Duration::from_millis(100));
        for msg in first.into_iter().chain(rx.try_iter()) {
            debug!("Daemon processing: {}", message_kind(&msg));
            match msg {
                IpcMessage::Ping => {
                    let _ = tx.send(IpcMessage::Pong);
                }
                IpcMessage::ToggleLocalOnly { id, local_only } => {
                    info!("Toggling local_only to {} for event {}", local_only, id);
                    if let Err(e) = set_local_only(&store, &sync_manager, id, local_only) {
                        error!("Failed to toggle local_only: {}", e);
                    }
                    if let Ok(history) = store.get_recent_events(50) {
                        broadcast_event(IpcMessage::HistoryResponse(history));
                    }
                }
                IpcMessage::ClipboardChanged { content, timestamp } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        debug!("Local device is locked out. Ignoring clipboard change.");
                        continue;
                    }
                    if content.trim().is_empty() {
                        continue;
                    }
                    if let Some(timestamp) =
                        claim_local_timestamp(&store, &last_processed_timestamp, timestamp)
                    {
                        let _ = store.set_state("last_sync_timestamp", &timestamp.to_string());
                        let _ = store.set_state("last_clipboard_content", &content);

                        info!("Syncing clipboard content ({} bytes)", content.len());
                        if let Err(e) = store.append_event(content.as_bytes(), "Local") {
                            error!("Failed to store clipboard event: {}", e);
                        }

                        let _ = store.append_audit_log(
                            "sync",
                            &format!("Outgoing clipboard sync ({} bytes)", content.len()),
                        );

                        share_clipboard(&store, &sync_manager, content.clone(), timestamp);

                        broadcast_event(IpcMessage::ClipboardChanged { content, timestamp });
                    } else {
                        info!("Ignoring outdated clipboard change");
                    }
                }
                IpcMessage::SetClipboard {
                    content,
                    timestamp,
                    source,
                } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        debug!("Local device is locked out. Ignoring remote clipboard update.");
                        continue;
                    }
                    // "Local" is the user picking an item from the history.
                    let picked = source == "Local";
                    if !picked && !store.sync_enabled() {
                        info!("Ignoring remote clipboard update: sync is off");
                        continue;
                    }
                    if content.trim().is_empty() {
                        continue;
                    }

                    if !picked && store.is_content_local_only(&content).unwrap_or(false) {
                        info!("Ignoring remote clipboard update: incoming content is marked local-only");
                        continue;
                    }

                    let claimed = if picked {
                        claim_local_timestamp(&store, &last_processed_timestamp, timestamp)
                    } else {
                        claim_newer_timestamp(&last_processed_timestamp, timestamp)
                            .then_some(timestamp)
                    };
                    if let Some(timestamp) = claimed {
                        let _ = store.set_state("last_sync_timestamp", &timestamp.to_string());
                        let _ = store.set_state("last_clipboard_content", &content);

                        info!(
                            "Writing to clipboard from {} ({} bytes)",
                            source,
                            content.len()
                        );

                        // Append to local history as well
                        if let Err(e) = store.append_event(content.as_bytes(), &source) {
                            error!("Failed to store received clipboard event: {}", e);
                        }

                        let _ = store.append_audit_log(
                            "sync",
                            &format!(
                                "Incoming clipboard sync from {} ({} bytes)",
                                source,
                                content.len()
                            ),
                        );

                        #[cfg(not(target_os = "android"))]
                        {
                            let mut text_to_set = None;
                            let mut image_to_set = None;
                            let mut raw_content_hash = String::new();

                            if let Ok(json_val) =
                                serde_json::from_str::<serde_json::Value>(&content)
                            {
                                if let Some(typ) = json_val.get("type").and_then(|v| v.as_str()) {
                                    match typ {
                                        "image" => {
                                            if let Some(data_url) =
                                                json_val.get("data").and_then(|v| v.as_str())
                                            {
                                                if let Some(b64) =
                                                    data_url.strip_prefix("data:image/png;base64,")
                                                {
                                                    use base64::Engine;
                                                    if let Ok(png_bytes) =
                                                        base64::engine::general_purpose::STANDARD
                                                            .decode(b64)
                                                    {
                                                        if let Ok(img_data) =
                                                            decode_png_to_image(&png_bytes)
                                                        {
                                                            raw_content_hash = format!(
                                                                "CDUS_IMAGE_HASH:{}",
                                                                blake3::hash(&img_data.bytes)
                                                                    .to_hex()
                                                            );
                                                            image_to_set = Some(img_data);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        "url" => {
                                            if let Some(url_val) =
                                                json_val.get("url").and_then(|v| v.as_str())
                                            {
                                                raw_content_hash = url_val.to_string();
                                                text_to_set = Some(url_val.to_string());
                                            }
                                        }
                                        _ => {
                                            raw_content_hash = content.clone();
                                            text_to_set = Some(content.clone());
                                        }
                                    }
                                } else {
                                    raw_content_hash = content.clone();
                                    text_to_set = Some(content.clone());
                                }
                            } else {
                                raw_content_hash = content.clone();
                                text_to_set = Some(content.clone());
                            }

                            {
                                let mut lw = last_written.lock();
                                *lw = Some(raw_content_hash);
                            }

                            if let Some(ref mut cb) = clipboard {
                                let write_res = if let Some(img_data) = image_to_set {
                                    cb.set_image(img_data).map_err(|e| e.to_string())
                                } else if let Some(txt) = text_to_set {
                                    cb.set_text(txt).map_err(|e| e.to_string())
                                } else {
                                    Ok(())
                                };

                                if let Err(e) = write_res {
                                    error!("Failed to write to clipboard: {}", e);
                                    let mut lw = last_written.lock();
                                    *lw = None;
                                }
                            } else {
                                clipboard = Clipboard::new().ok();
                                error!("Clipboard not available in daemon loop");
                            }
                        }
                        if picked {
                            share_clipboard(&store, &sync_manager, content.clone(), timestamp);
                        }

                        broadcast_event(IpcMessage::SetClipboard {
                            content,
                            timestamp,
                            source,
                        });
                    } else {
                        info!("Ignoring outdated SetClipboard request from {}", source);
                    }
                }
                IpcMessage::DeviceDiscovered {
                    node_id,
                    label,
                    os,
                    ips,
                    port,
                } => {
                    if node_id == pm.node_id() {
                        continue;
                    }
                    // Update global peer map for connection fallback
                    {
                        let mut map = peer_map.lock();
                        map.insert(
                            node_id.clone(),
                            (
                                label.clone(),
                                os.clone(),
                                ips.clone(),
                                port,
                                std::time::Instant::now(),
                            ),
                        );
                    }

                    let already_paired = store.is_device_paired(&node_id).unwrap_or(false);

                    if already_paired {
                        // Persist last known network info for reconnection
                        if let Err(e) =
                            store.update_paired_device_network_info(&node_id, &ips, port)
                        {
                            error!(
                                "Failed to update network info for paired device {}: {}",
                                node_id, e
                            );
                        }
                    } else {
                        let mut list = discovered_devices.lock();
                        if !list.iter().any(|(id, _, _, _, _)| id == &node_id) {
                            list.push((
                                node_id.clone(),
                                label.clone(),
                                os.clone(),
                                ips.clone(),
                                port,
                            ));
                        }
                    }

                    if !already_paired {
                        broadcast_event(IpcMessage::DeviceDiscovered {
                            node_id: node_id.clone(),
                            label: label.clone(),
                            os: os.clone(),
                            ips: ips.clone(),
                            port,
                        });
                    }
                }
                IpcMessage::PairingResult {
                    success,
                    node_id,
                    label,
                    error,
                } => {
                    if success {
                        info!(
                            "Pairing successful with {} ({}). Removing from discovery list.",
                            label, node_id
                        );
                        {
                            let mut list = discovered_devices.lock();
                            list.retain(|(id, _, _, _, _)| id != &node_id);
                        }
                        let _ = store.append_audit_log(
                            "pairing",
                            &format!(
                                "Successfully paired with device '{}' (#{})",
                                label,
                                &node_id[..std::cmp::min(8, node_id.len())]
                            ),
                        );
                    } else {
                        let _ = store.append_audit_log(
                            "pairing",
                            &format!(
                                "Pairing failed with device '{}' (#{}): {}",
                                label,
                                &node_id[..std::cmp::min(8, node_id.len())],
                                error.as_deref().unwrap_or("unknown")
                            ),
                        );
                    }
                    broadcast_event(IpcMessage::PairingResult {
                        success,
                        node_id,
                        label,
                        error,
                    });
                }
                IpcMessage::RelayStatus { connected, error } => {
                    broadcast_event(IpcMessage::RelayStatus { connected, error });
                }
                IpcMessage::AlreadyPaired { node_id, label } => {
                    broadcast_event(IpcMessage::AlreadyPaired { node_id, label });
                }
                IpcMessage::StalePairing { node_id, label } => {
                    broadcast_event(IpcMessage::StalePairing { node_id, label });
                }
                IpcMessage::DeviceLost { node_id } => {
                    {
                        let mut list = discovered_devices.lock();
                        list.retain(|(id, _, _, _, _)| !id.starts_with(&node_id));
                    }
                    broadcast_event(IpcMessage::DeviceLost { node_id });
                }
                IpcMessage::PeerDisconnected { node_id } => {
                    // Files travel over libp2p, which may still be connected.
                    if !sync_manager.peer_ids().contains(&node_id) {
                        let tm = libp2p_manager.get_transfer_manager();
                        tm.cancel_all_transfers_for_peer(&node_id);
                    }
                    // libp2p may still reach it: then it is greeted again there.
                    note_sync.forget(&node_id);
                    greeted.remove(&node_id);
                    broadcast_event(IpcMessage::PeerDisconnected { node_id });
                }
                IpcMessage::PeerConnected { node_id } => {
                    {
                        let mut list = discovered_devices.lock();
                        list.retain(|(id, _, _, _, _)| id != &node_id);
                    }
                    greet_peer(&store, &sync_manager, &mut note_sync, &node_id);
                    greeted.insert(node_id.clone());
                    broadcast_event(IpcMessage::PeerConnected { node_id });
                }
                IpcMessage::RelayMessage {
                    source_uuid,
                    payload,
                } => {
                    // Not in a thread of its own: the order matters.
                    pm.handle_relay_message(source_uuid, payload);
                }
                IpcMessage::SendFile { node_id, path } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        error!("Cannot send file: Local device is locked out");
                        let tm = libp2p_manager.get_transfer_manager();
                        let _ = tm.progress_tx.send(cdus_common::ProgressEvent::Failed {
                            transfer_id: "".to_string(),
                            reason: "Local device is locked out".to_string(),
                        });
                        continue;
                    }
                    if !sync_manager.is_connected(&node_id) {
                        error!("Cannot send file: Peer {} is disconnected", node_id);
                        let tm = libp2p_manager.get_transfer_manager();
                        let _ = tm.progress_tx.send(cdus_common::ProgressEvent::Failed {
                            transfer_id: "".to_string(),
                            reason: "Peer is disconnected".to_string(),
                        });
                        continue;
                    }
                    let path_buf = std::path::PathBuf::from(path);
                    let store_clone = Arc::clone(&store);
                    let libp2p_manager_clone = Arc::clone(&libp2p_manager);
                    let sync_manager = Arc::clone(&sync_manager);
                    let transfer_manager = libp2p_manager_clone.get_transfer_manager();

                    thread::spawn(move || {
                        let file_name = match path_buf.file_name() {
                            Some(n) => n.to_string_lossy().to_string(),
                            None => {
                                error!("Invalid file path: {:?}", path_buf);
                                return;
                            }
                        };
                        let total_bytes = match path_buf.metadata() {
                            Ok(m) => m.len(),
                            Err(e) => {
                                error!("Failed to get file metadata: {}", e);
                                return;
                            }
                        };

                        info!("Hashing file: {:?}", path_buf);
                        let file_hash = match crate::file_transfer::hash_file(&path_buf) {
                            Ok(h) => h,
                            Err(e) => {
                                error!("Failed to hash file: {}", e);
                                return;
                            }
                        };

                        let transfer_id = uuid::Uuid::new_v4().to_string();

                        if let Err(e) = store_clone.create_transfer(
                            &transfer_id,
                            "outgoing",
                            &node_id,
                            &path_buf.to_string_lossy(),
                            &file_name,
                            total_bytes,
                            262144, // 256KB
                            &file_hash,
                        ) {
                            error!("Failed to create transfer in DB: {}", e);
                            return;
                        }

                        match open_file_stream(
                            &libp2p_manager_clone,
                            &sync_manager,
                            &node_id,
                            &transfer_id,
                            total_bytes,
                        ) {
                            Ok(stream) => {
                                if let Err(e) = crate::file_transfer::handle_outgoing_transfer(
                                    stream,
                                    store_clone,
                                    transfer_id,
                                    transfer_manager,
                                ) {
                                    error!("File transfer failed: {}", e);
                                }
                            }
                            Err(e) => {
                                error!("Failed to open stream to {}: {}", node_id, e);
                                let _ = transfer_manager.progress_tx.send(
                                    cdus_common::ProgressEvent::Failed {
                                        transfer_id: transfer_id.clone(),
                                        reason: format!("Connection failed: {}", e),
                                    },
                                );
                            }
                        }
                    });
                }
                IpcMessage::StartBenchmark { node_id } => {
                    let total_bytes = 1024 * 1024 * 1024; // 1GB
                    let store_clone = Arc::clone(&store);
                    let libp2p_manager_clone = Arc::clone(&libp2p_manager);
                    let sync_manager = Arc::clone(&sync_manager);
                    let transfer_manager = libp2p_manager_clone.get_transfer_manager();

                    thread::spawn(move || {
                        let transfer_id = "ffffffff-ffff-ffff-ffff-ffffffffffff".to_string();
                        let _ = store_clone.delete_transfer(&transfer_id);

                        if let Err(e) = store_clone.create_transfer(
                            &transfer_id,
                            "outgoing",
                            &node_id,
                            "/dev/null/benchmark",
                            "benchmark.bin",
                            total_bytes,
                            1048576, // 1MB
                            "benchmark-hash",
                        ) {
                            error!("Failed to create benchmark transfer in DB: {}", e);
                            return;
                        }

                        match open_file_stream(
                            &libp2p_manager_clone,
                            &sync_manager,
                            &node_id,
                            &transfer_id,
                            total_bytes,
                        ) {
                            Ok(stream) => {
                                if let Err(e) = crate::file_transfer::handle_outgoing_transfer(
                                    stream,
                                    store_clone,
                                    transfer_id,
                                    transfer_manager,
                                ) {
                                    error!("Benchmark transfer failed: {}", e);
                                }
                            }
                            Err(e) => {
                                error!("Failed to open benchmark stream to {}: {}", node_id, e);
                                let _ = transfer_manager.progress_tx.send(
                                    cdus_common::ProgressEvent::Failed {
                                        transfer_id: transfer_id.clone(),
                                        reason: format!("Connection failed: {}", e),
                                    },
                                );
                            }
                        }
                    });
                }
                IpcMessage::AcceptFileTransfer { transfer_id } => {
                    libp2p_manager
                        .get_transfer_manager()
                        .handle_decision(&transfer_id, true);
                }
                IpcMessage::RejectFileTransfer { transfer_id } => {
                    libp2p_manager
                        .get_transfer_manager()
                        .handle_decision(&transfer_id, false);
                }
                IpcMessage::CancelFileTransfer { transfer_id } => {
                    libp2p_manager
                        .get_transfer_manager()
                        .cancel_transfer(&transfer_id);
                }
                IpcMessage::SimulateCrash { transfer_id } => {
                    libp2p_manager
                        .get_transfer_manager()
                        .simulate_crash(&transfer_id);
                }
                IpcMessage::SetCrashTrigger {
                    transfer_id,
                    offset,
                } => {
                    libp2p_manager
                        .get_transfer_manager()
                        .set_crash_trigger(transfer_id, offset);
                }
                IpcMessage::ResumeFileTransfer { transfer_id } => {
                    let store_clone = Arc::clone(&store);
                    let libp2p_manager_clone = Arc::clone(&libp2p_manager);
                    let sync_manager = Arc::clone(&sync_manager);
                    let transfer_manager = libp2p_manager.get_transfer_manager();
                    let progress_tx = transfer_manager.progress_tx.clone();
                    let failed_id = transfer_id.clone();
                    let fail = move |reason: String| {
                        error!("Cannot resume transfer {}: {}", failed_id, reason);
                        let _ = progress_tx.send(cdus_common::ProgressEvent::Failed {
                            transfer_id: failed_id,
                            reason,
                        });
                    };
                    let record = match store.get_transfer(&transfer_id) {
                        Ok(Some(record)) => record,
                        _ => {
                            fail("Transfer not found".to_string());
                            continue;
                        }
                    };
                    if record.direction != "outgoing" {
                        fail("The sender has to resume this transfer".to_string());
                        continue;
                    }
                    thread::spawn(move || {
                        match open_file_stream(
                            &libp2p_manager_clone,
                            &sync_manager,
                            &record.peer_node_id,
                            &transfer_id,
                            record.total_bytes as u64,
                        ) {
                            Ok(stream) => {
                                if let Err(e) = crate::file_transfer::handle_outgoing_transfer(
                                    stream,
                                    store_clone,
                                    transfer_id,
                                    transfer_manager,
                                ) {
                                    error!("Resumed transfer failed: {}", e);
                                }
                            }
                            Err(e) => fail(format!("Connection failed: {}", e)),
                        }
                    });
                }
                IpcMessage::FileTransferProgress {
                    transfer_id,
                    progress,
                } => {
                    broadcast_event(IpcMessage::FileTransferProgress {
                        transfer_id,
                        progress,
                    });
                }
                IpcMessage::TestLibp2pRequest { peer_id } => {
                    if let Some(tx) = &libp2p_request_tx {
                        if let Ok(pid) = peer_id.parse::<libp2p::PeerId>() {
                            info!("Manual test: sending libp2p request to {}", pid);
                            let _ = tx.send((
                                pid,
                                SyncMessage::ClipboardUpdate {
                                    content: "MANUAL_TEST_MSG".to_string(),
                                    timestamp: std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap()
                                        .as_millis()
                                        as u64,
                                },
                            ));
                        } else {
                            error!("Manual test: invalid PeerId {}", peer_id);
                        }
                    } else {
                        error!("Manual test: libp2p_request_tx not available");
                    }
                }
                IpcMessage::GetActiveNotifications => {
                    let notifications = {
                        let active = ACTIVE_NOTIFICATIONS.lock();
                        active.values().cloned().collect::<Vec<_>>()
                    };
                    let _ = tx.send(IpcMessage::ActiveNotificationsResponse(notifications));
                }
                IpcMessage::DismissNotification { key } => {
                    {
                        ACTIVE_NOTIFICATIONS.lock().remove(&key);
                        LAST_ALERT_TIMESTAMPS.lock().remove(&key);
                    }
                    info!("Dismissing notification");
                    sync_manager.broadcast(SyncMessage::NotificationDismiss { key: key.clone() });
                    broadcast_event(IpcMessage::NotificationDismissed { key });
                }
                IpcMessage::NotificationMirrored(payload) => {
                    let should_alert = {
                        if payload.is_ongoing
                            || (payload.only_alert_once
                                && ACTIVE_NOTIFICATIONS.lock().contains_key(&payload.key))
                        {
                            false
                        } else {
                            let mut alert_times = LAST_ALERT_TIMESTAMPS.lock();
                            let now = std::time::Instant::now();
                            if let Some(&last_time) = alert_times.get(&payload.key) {
                                if now.duration_since(last_time) < Duration::from_secs(5) {
                                    false
                                } else {
                                    alert_times.insert(payload.key.clone(), now);
                                    true
                                }
                            } else {
                                alert_times.insert(payload.key.clone(), now);
                                true
                            }
                        }
                    };

                    info!(
                        "Daemon mirroring notification of {} (alert: {})",
                        payload.package_name, should_alert
                    );

                    {
                        let mut active = ACTIVE_NOTIFICATIONS.lock();
                        active.insert(payload.key.clone(), payload.clone());
                    }

                    #[cfg(not(target_os = "android"))]
                    {
                        if should_alert {
                            let title = format!("{} ({})", payload.title, payload.app_name);
                            let _ = notify_rust::Notification::new()
                                .summary(&title)
                                .body(&payload.text)
                                .show();
                        }
                    }

                    broadcast_event(IpcMessage::NotificationMirrored(payload));
                }
                IpcMessage::NotificationDismissed { key } => {
                    info!("Daemon processing remote dismiss");
                    {
                        ACTIVE_NOTIFICATIONS.lock().remove(&key);
                        LAST_ALERT_TIMESTAMPS.lock().remove(&key);
                    }

                    broadcast_event(IpcMessage::NotificationDismissed { key });
                }
                IpcMessage::UpdateSetting { key, value } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        warn!("Local device is locked out. Rejecting setting update.");
                        continue;
                    }
                    if let Err(e) = update_setting(&store, &sync_manager, &key, &value) {
                        error!("Failed to store local setting {}: {}", key, e);
                    }
                }
                IpcMessage::SettingChanged {
                    key,
                    value,
                    timestamp,
                } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        debug!("Local device is locked out. Ignoring remote setting update.");
                        continue;
                    }
                    if is_device_local(&key) {
                        debug!("Ignoring remote update of local setting {}", key);
                        continue;
                    }
                    match store.set_setting(&key, &value, timestamp) {
                        Ok(true) => {
                            setting_changed(&store, &key, &value, timestamp);
                            info!("Applied remote setting update via LWW: {} = {}", key, value);
                            let _ = store.append_audit_log(
                                "settings",
                                &format!("Updated setting '{}' = '{}' (LWW)", key, value),
                            );
                        }
                        Ok(false) => {
                            debug!(
                                "Ignored outdated setting update for {}: ts {}",
                                key, timestamp
                            );
                        }
                        Err(e) => {
                            error!("Failed to apply remote setting {}: {}", key, e);
                        }
                    }
                }
                IpcMessage::GetSetting { key } => match store.get_setting(&key) {
                    Ok(Some(s)) => {
                        let _ = tx.send(IpcMessage::SettingResponse {
                            key: s.key,
                            value: Some(s.value),
                            timestamp: s.timestamp,
                        });
                    }
                    Ok(None) => {
                        let _ = tx.send(IpcMessage::SettingResponse {
                            key,
                            value: None,
                            timestamp: 0,
                        });
                    }
                    Err(e) => {
                        error!("Failed to get setting {}: {}", key, e);
                    }
                },
                IpcMessage::GetAllSettings => {
                    let settings = store.get_all_settings().unwrap_or_default();
                    let _ = tx.send(IpcMessage::AllSettingsResponse(settings));
                }
                IpcMessage::GetNotes => {
                    let notes = store.get_all_notes().unwrap_or_default();
                    let _ = tx.send(IpcMessage::NotesResponse(notes));
                }
                IpcMessage::GetNote { doc_id } => {
                    let note = store.get_note(&doc_id).ok().flatten().map(|(r, _)| r);
                    let _ = tx.send(IpcMessage::NoteResponse(note));
                }
                IpcMessage::SaveNote {
                    doc_id,
                    title,
                    content,
                } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        warn!("Local device is locked out. Rejecting note save.");
                        continue;
                    }
                    let record = match save_note(&store, &doc_id, &title, &content) {
                        Ok(record) => record,
                        Err(e) => {
                            error!("Failed to save note {}: {}", doc_id, e);
                            continue;
                        }
                    };
                    let _ = store.append_audit_log("notes", &format!("Saved note '{}'", doc_id));
                    for peer in sync_manager.peer_ids() {
                        send_note(&store, &sync_manager, &mut note_sync, &peer, &doc_id);
                    }
                    broadcast_event(IpcMessage::NoteUpdated(record));
                }
                IpcMessage::DeleteNote { doc_id } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        warn!("Local device is locked out. Rejecting note delete.");
                        continue;
                    }
                    if let Err(e) = store.delete_note(&doc_id) {
                        error!("Failed to delete note {}: {}", doc_id, e);
                        continue;
                    }
                    let _ = store.append_audit_log("notes", &format!("Deleted note '{}'", doc_id));
                    sync_manager.broadcast(SyncMessage::NoteDelete {
                        doc_id: doc_id.clone(),
                    });
                    broadcast_event(IpcMessage::NoteDeleted { doc_id });
                }
                IpcMessage::ApplyNoteSync {
                    doc_id,
                    sync_message,
                    source,
                } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        debug!("Local device is locked out. Ignoring remote note sync.");
                        continue;
                    }
                    match note_sync.apply(&store, &source, &doc_id, &sync_message) {
                        Ok(NoteSyncOutcome::Applied { updated, reply }) => {
                            if let Some(record) = updated {
                                info!("Applied note sync from {} for note {}", source, doc_id);
                                broadcast_event(IpcMessage::NoteUpdated(record));
                            }
                            if let Some(sync_message) = reply {
                                sync_manager.send_to_peer(
                                    &source,
                                    SyncMessage::NoteSync {
                                        doc_id,
                                        sync_message,
                                    },
                                );
                            }
                        }
                        Ok(NoteSyncOutcome::Deleted) => {
                            sync_manager.send_to_peer(&source, SyncMessage::NoteDelete { doc_id });
                        }
                        Err(e) => error!(
                            "Failed to apply note sync from {} for note {}: {}",
                            source, doc_id, e
                        ),
                    }
                }
                IpcMessage::ApplyNoteDelete { doc_id, source } => {
                    if store.is_device_revoked(pm.node_id()).unwrap_or(false) {
                        debug!("Local device is locked out. Ignoring remote note delete.");
                        continue;
                    }
                    if store.is_note_deleted(&doc_id).unwrap_or(false) {
                        continue; // Peers repeat it when they connect.
                    }
                    if let Err(e) = store.delete_note(&doc_id) {
                        error!("Failed to delete note {}: {}", doc_id, e);
                        continue;
                    }
                    info!(
                        "Applied remote note delete from {} for note '{}'",
                        source, doc_id
                    );
                    broadcast_event(IpcMessage::NoteDeleted { doc_id });
                }
                IpcMessage::RevokeDevice { uuid } => {
                    if uuid == pm.node_id() {
                        lock_out(&store, &pm);
                    } else {
                        revoke_peer(&store, &pm, &uuid);
                        discovered_devices
                            .lock()
                            .retain(|(id, _, _, _, _)| id != &uuid);
                    }
                }
                _ => {
                    info!("Daemon: Unhandled message: {}", message_kind(&msg));
                }
            }
        }

        // Nothing announces a peer that is reached only over libp2p or the relay.
        if last_greeting.elapsed() >= Duration::from_secs(1) {
            last_greeting = std::time::Instant::now();
            for peer in sync_manager.due_retries() {
                greeted.remove(&peer);
            }
            let reachable = std::collections::HashSet::from_iter(sync_manager.peer_ids());
            for peer in reachable.difference(&greeted) {
                greet_peer(&store, &sync_manager, &mut note_sync, peer);
            }
            greeted = reachable;
        }
        count += 1;
    }
}

#[cfg(not(target_os = "android"))]
fn decode_png_to_image(png_bytes: &[u8]) -> Result<arboard::ImageData<'static>, anyhow::Error> {
    let img = image::load_from_memory(png_bytes)?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let raw_pixels = rgba.into_raw();
    Ok(arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: std::borrow::Cow::Owned(raw_pixels),
    })
}
