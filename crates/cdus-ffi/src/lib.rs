uniffi::setup_scaffolding!();

use cdus_agent::file_transfer::FileTransferManager;
use cdus_common::{IpcMessage, NoteRecord, ProgressEvent, SyncMessage};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, info};

#[uniffi::export]
pub fn init_logging() {
    #[cfg(target_os = "android")]
    {
        use tracing_subscriber::prelude::*;
        use tracing_subscriber::Registry;

        let android_layer = tracing_android::layer("CDUS-Rust").ok();
        // Fails if the service was restarted in the same process.
        let _ = Registry::default().with(android_layer).try_init();
        info!("Rust logging initialized for Android");
    }
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct DiscoveredDevice {
    pub node_id: String,
    pub label: String,
    pub os: String,
    pub ips: Vec<String>,
    pub port: u16,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct FfiNotificationPayload {
    pub key: String,
    pub package_name: String,
    pub app_name: String,
    pub title: String,
    pub text: String,
    pub timestamp: u64,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct ClipboardHistoryItem {
    pub id: i64,
    pub content: String,
    pub source: String,
    pub timestamp: String,
    pub is_sensitive: bool,
    pub local_only: bool,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct AuditLogItem {
    pub id: i64,
    pub event_type: String,
    pub content: String,
    pub timestamp: u64,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct FfiSettingRecord {
    pub key: String,
    pub value: String,
    pub timestamp: u64,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct FfiNote {
    pub doc_id: String,
    pub title: String,
    pub content: String,
    pub created_at: u64,
    pub updated_at: u64,
}

impl From<NoteRecord> for FfiNote {
    fn from(note: NoteRecord) -> Self {
        Self {
            doc_id: note.doc_id,
            title: note.title,
            content: note.content,
            created_at: note.created_at,
            updated_at: note.updated_at,
        }
    }
}

#[uniffi::export(callback_interface)]
pub trait NoteListener: Send + Sync {
    fn on_note_updated(&self, note: FfiNote);
    fn on_note_deleted(&self, doc_id: String);
}

#[uniffi::export(callback_interface)]
pub trait ClipboardListener: Send + Sync {
    fn on_clipboard_update(&self, content: String, source: String);
}

#[uniffi::export(callback_interface)]
pub trait FileTransferListener: Send + Sync {
    fn on_incoming_request(
        &self,
        node_id: String,
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
        sender_label: String,
    );
    fn on_incoming_transfer_started(
        &self,
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
    );
    fn on_outgoing_transfer_started(
        &self,
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
    );
    fn on_transfer_progress(&self, transfer_id: String, progress: f32);
    fn on_transfer_complete(&self, transfer_id: String, dest_path: String);
    /// `paused`: the transfer can be resumed.
    fn on_transfer_error(&self, transfer_id: String, error: String, paused: bool);
    fn on_peer_accepted(&self, node_id: String, transfer_id: String);
    fn on_peer_rejected(&self, node_id: String, transfer_id: String);
    fn on_peer_disconnected(&self, node_id: String);
    fn on_peer_connected(&self, node_id: String);
    fn on_pairing_result(
        &self,
        success: bool,
        node_id: String,
        label: String,
        error: Option<String>,
    );
    fn on_already_paired(&self, node_id: String, label: String);
    fn on_stale_pairing(&self, node_id: String, label: String);
    fn on_transfer_state_changed(&self, transfer_id: String, state: String);
    fn on_relay_status_changed(&self, connected: bool, error: Option<String>);
    fn on_setting_changed(&self, key: String, value: String);
    /// This device was revoked: it has no paired devices any more.
    fn on_local_device_revoked(&self);
}

type Listener<T> = Mutex<Option<Arc<T>>>;

static CLIPBOARD_LISTENER: Listener<dyn ClipboardListener> = Mutex::new(None);
static FILE_TRANSFER_LISTENER: Listener<dyn FileTransferListener> = Mutex::new(None);

#[uniffi::export(callback_interface)]
pub trait NotificationListener: Send + Sync {
    fn on_remote_dismiss_request(&self, key: String);
}

static NOTIFICATION_LISTENER: Listener<dyn NotificationListener> = Mutex::new(None);
static NOTE_LISTENER: Listener<dyn NoteListener> = Mutex::new(None);

/// Calls Kotlin without holding a lock, so that it may call back. An exception there arrives
/// here as a panic, which must not end the thread that forwards the events.
fn notify<T: ?Sized>(listener: &Listener<T>, call: impl FnOnce(&T)) {
    let Some(listener) = listener.lock().unwrap().clone() else {
        return;
    };
    let call = std::panic::AssertUnwindSafe(|| call(&listener));
    if std::panic::catch_unwind(call).is_err() {
        error!("FFI: A listener failed");
    }
}

#[uniffi::export]
pub fn set_note_listener(listener: Box<dyn NoteListener>) {
    *NOTE_LISTENER.lock().unwrap() = Some(Arc::from(listener));
}

#[uniffi::export]
pub fn set_notification_listener(listener: Box<dyn NotificationListener>) {
    *NOTIFICATION_LISTENER.lock().unwrap() = Some(Arc::from(listener));
}

#[uniffi::export]
pub fn set_clipboard_listener(listener: Box<dyn ClipboardListener>) {
    *CLIPBOARD_LISTENER.lock().unwrap() = Some(Arc::from(listener));
}

#[uniffi::export]
pub fn set_file_transfer_listener(listener: Box<dyn FileTransferListener>) {
    *FILE_TRANSFER_LISTENER.lock().unwrap() = Some(Arc::from(listener));
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct PairingStatus {
    pub active: bool,
    pub pin: String,
    pub remote_label: String,
    pub is_initiator: bool,
    pub silent: bool,
    pub node_id: String,
}

// Global instances for mobile use
static MDNS: Lazy<Arc<cdus_agent::mdns::MdnsManager>> =
    Lazy::new(|| Arc::new(cdus_agent::mdns::MdnsManager::new()));

/// Node ID, label, OS, IPs and port: as the daemon loop keeps them.
type Device = (String, String, String, Vec<String>, u16);

static DISCOVERED: Lazy<Arc<parking_lot::Mutex<Vec<Device>>>> = Lazy::new(Default::default);

#[allow(clippy::type_complexity)]
static PEER_MAP: Lazy<
    Arc<parking_lot::Mutex<HashMap<String, (String, String, Vec<String>, u16, Instant)>>>,
> = Lazy::new(Default::default);

/// Empty until the core runs.
static LOCAL_NODE_ID: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());

static ACTIVE_PAIRING: Lazy<
    Arc<parking_lot::Mutex<Option<cdus_agent::pairing::ActivePairingState>>>,
> = Lazy::new(|| Arc::new(parking_lot::Mutex::new(None)));

static PAIRING_MANAGER: Lazy<std::sync::Mutex<Option<Arc<cdus_agent::pairing::PairingManager>>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

static LIBP2P_MANAGER: Lazy<Mutex<Option<Arc<cdus_agent::libp2p_manager::Libp2pManager>>>> =
    Lazy::new(|| Mutex::new(None));

static TRANSFER_MANAGER: Lazy<Mutex<Option<Arc<FileTransferManager>>>> =
    Lazy::new(|| Mutex::new(None));

static STORE: Lazy<Mutex<Option<Arc<cdus_agent::store::Store>>>> = Lazy::new(|| Mutex::new(None));

static RELAY_MANAGER: Lazy<Mutex<Option<Arc<cdus_agent::relay::RelayManager>>>> =
    Lazy::new(|| Mutex::new(None));

static AGENT_TX: Lazy<Mutex<Option<flume::Sender<IpcMessage>>>> = Lazy::new(|| Mutex::new(None));

// Tests must not take the port or the relay of a real agent.
const PORT: u16 = if cfg!(test) { 0 } else { 5200 };
const RELAY_URL: &str = if cfg!(test) {
    "http://127.0.0.1:1"
} else {
    cdus_agent::relay::DEFAULT_RELAY_URL
};

/// Starts the core. It runs until the process ends, so later calls only return its identity:
/// Android may restart the service that calls this.
#[uniffi::export]
pub fn init_core(data_dir: String, device_name: String) -> String {
    let mut node_id = LOCAL_NODE_ID.lock();
    if node_id.is_empty() {
        match start_core(Path::new(&data_dir), &device_name) {
            Ok(id) => *node_id = id,
            Err(e) => return format!("error:{}", e),
        }
    }
    format!("{}:{}", node_id, self::device_name())
}

fn device_name() -> String {
    let store = STORE.lock().unwrap().clone();
    store
        .and_then(|s| s.get_state("device_name").ok().flatten())
        .unwrap_or_else(|| "Android Device".to_string())
}

fn start_core(path: &Path, device_name: &str) -> Result<String, String> {
    std::fs::create_dir_all(path).map_err(|e| format!("Failed to create directory: {}", e))?;
    let store =
        cdus_agent::store::Store::init(path).map_err(|e| format!("Failed to init store: {}", e))?;
    let store = Arc::new(store);
    if !device_name.is_empty() {
        let _ = store.set_state("device_name", device_name);
    }
    if let Err(e) = cdus_agent::file_transfer::cleanup_stale_transfers(&store) {
        error!("FFI: Failed to clean up stale transfers: {}", e);
    }
    let (node_id, private_key) = store
        .get_or_create_identity(path)
        .map_err(|e| format!("Failed to get identity: {}", e))?;

    let (tx, rx) = flume::unbounded();
    let (progress_tx, progress) = flume::unbounded();
    let transfer_manager = Arc::new(FileTransferManager::new(Arc::clone(&store), progress_tx));
    let (relay, relay_rx) =
        cdus_agent::relay::RelayManager::new(node_id.clone(), RELAY_URL.to_string(), tx.clone());
    let relay = Arc::new(relay.with_identity(&private_key, Arc::clone(&store)));
    let turn = cdus_agent::turn_manager::TurnManager::new()
        .map_err(|e| format!("Failed to init TURN: {}", e))?;
    let libp2p_manager = cdus_agent::libp2p_manager::Libp2pManager::new_with_download_dir(
        private_key.clone(),
        tx.clone(),
        Arc::clone(&store),
        Arc::clone(&transfer_manager),
        Some(path.to_path_buf()),
    )
    .map_err(|e| format!("Failed to init libp2p: {}", e))?;
    let libp2p_manager = Arc::new(libp2p_manager);
    let sync_manager = Arc::new(cdus_agent::pairing::SyncManager::new());
    let pm = Arc::new(cdus_agent::pairing::PairingManager::new(
        Arc::clone(&store),
        tx.clone(),
        node_id.clone(),
        private_key,
        PORT,
        Arc::clone(&*ACTIVE_PAIRING),
        Arc::clone(&sync_manager),
        Arc::clone(&relay),
        Arc::new(turn),
        Arc::clone(&libp2p_manager),
    ));

    // Lets paired devices be found again after a restart.
    for record in store.get_paired_devices().unwrap_or_default() {
        if let (Some(ips), Some(port)) = (record.last_known_ips, record.last_known_port) {
            let seen = Instant::now() - Duration::from_secs(3600);
            let known = (record.label, "Unknown".to_string(), ips, port, seen);
            PEER_MAP.lock().insert(record.node_id, known);
        }
    }
    let last_sync = store.get_state("last_sync_timestamp").ok().flatten();
    let last_sync = AtomicU64::new(last_sync.and_then(|ts| ts.parse().ok()).unwrap_or(0));

    *STORE.lock().unwrap() = Some(Arc::clone(&store));
    *AGENT_TX.lock().unwrap() = Some(tx.clone());
    *TRANSFER_MANAGER.lock().unwrap() = Some(transfer_manager);
    *RELAY_MANAGER.lock().unwrap() = Some(Arc::clone(&relay));
    *LIBP2P_MANAGER.lock().unwrap() = Some(Arc::clone(&libp2p_manager));
    *PAIRING_MANAGER.lock().unwrap() = Some(Arc::clone(&pm));

    let (event_tx, events) = flume::unbounded();
    cdus_agent::EVENT_BUS.lock().push(event_tx);
    std::thread::spawn(move || forward_events(events));
    std::thread::spawn(move || forward_progress(progress));

    std::thread::spawn(move || {
        info!("FFI: Auto-connecting to relay...");
        if let Err(e) = relay.register() {
            error!("FFI: Failed to register with relay: {}", e);
        }
        relay.start_signaling_loop(relay_rx);
    });
    libp2p_manager.start(Arc::clone(&sync_manager));
    let listener = Arc::clone(&pm);
    std::thread::spawn(move || listener.start_listener());
    let reconnect = Arc::clone(&pm);
    std::thread::spawn(move || reconnect.start_auto_reconnect_loop());

    MDNS.register_device(&node_id, &self::device_name(), PORT);
    MDNS.start_discovery(tx.clone());

    std::thread::spawn(move || {
        cdus_agent::daemon_loop(
            tx,
            rx,
            None,
            store,
            Arc::default(),
            Arc::clone(&*DISCOVERED),
            Arc::clone(&*ACTIVE_PAIRING),
            sync_manager,
            pm,
            Arc::new(last_sync),
            Arc::clone(&*PEER_MAP),
            Some(libp2p_manager.get_request_tx()),
            libp2p_manager,
        )
    });
    Ok(node_id)
}

/// Hands a request to the daemon loop.
fn send(msg: IpcMessage) {
    if let Some(tx) = AGENT_TX.lock().unwrap().as_ref() {
        let _ = tx.send(msg);
    }
}

/// Tells Kotlin what the daemon loop has done.
fn forward_events(events: flume::Receiver<IpcMessage>) {
    let mut locked_out = false;
    for event in events {
        match event {
            IpcMessage::SetClipboard {
                content, source, ..
            } => notify(&CLIPBOARD_LISTENER, |l| {
                l.on_clipboard_update(content, source)
            }),
            IpcMessage::NoteUpdated(note) => {
                notify(&NOTE_LISTENER, |l| l.on_note_updated(note.into()))
            }
            IpcMessage::NoteDeleted { doc_id } => {
                notify(&NOTE_LISTENER, |l| l.on_note_deleted(doc_id))
            }
            IpcMessage::NotificationDismissed { key } => {
                notify(&NOTIFICATION_LISTENER, |l| l.on_remote_dismiss_request(key))
            }
            IpcMessage::PeerConnected { node_id } => {
                notify(&FILE_TRANSFER_LISTENER, |l| l.on_peer_connected(node_id))
            }
            IpcMessage::PeerDisconnected { node_id } => {
                notify(&FILE_TRANSFER_LISTENER, |l| l.on_peer_disconnected(node_id))
            }
            IpcMessage::PairingResult {
                success,
                node_id,
                label,
                error,
            } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_pairing_result(success, node_id, label, error)
            }),
            IpcMessage::AlreadyPaired { node_id, label } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_already_paired(node_id, label)
            }),
            IpcMessage::StalePairing { node_id, label } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_stale_pairing(node_id, label)
            }),
            IpcMessage::RelayStatus { connected, error } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_relay_status_changed(connected, error)
            }),
            IpcMessage::SettingChanged { key, value, .. } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_setting_changed(key, value)
            }),
            // Repeated each time the relay refuses this device.
            IpcMessage::LocalDeviceRevoked { .. } if !locked_out => {
                locked_out = true;
                notify(&FILE_TRANSFER_LISTENER, |l| l.on_local_device_revoked())
            }
            // The screens poll the discovered and the paired devices.
            _ => {}
        }
    }
}

fn transfer_stopped(transfer_id: String, error: String, paused: bool) {
    notify(&FILE_TRANSFER_LISTENER, |l| {
        l.on_transfer_error(transfer_id.clone(), error, paused)
    });
    notify(&FILE_TRANSFER_LISTENER, |l| {
        l.on_transfer_state_changed(transfer_id, "failed".to_string())
    });
}

fn forward_progress(events: flume::Receiver<ProgressEvent>) {
    for event in events {
        match event {
            ProgressEvent::Started {
                transfer_id,
                file_name,
                total_bytes,
                is_outgoing,
            } => {
                let id = transfer_id.clone();
                notify(&FILE_TRANSFER_LISTENER, |l| {
                    if is_outgoing {
                        l.on_outgoing_transfer_started(id, file_name, total_bytes)
                    } else {
                        l.on_incoming_transfer_started(id, file_name, total_bytes)
                    }
                });
                notify(&FILE_TRANSFER_LISTENER, |l| {
                    l.on_transfer_state_changed(transfer_id, "started".to_string())
                });
            }
            ProgressEvent::Progress {
                transfer_id,
                bytes_confirmed,
                total_bytes,
            } => {
                let progress = if total_bytes > 0 {
                    (bytes_confirmed as f32 / total_bytes as f32) * 100.0
                } else {
                    0.0
                };
                notify(&FILE_TRANSFER_LISTENER, |l| {
                    l.on_transfer_progress(transfer_id, progress)
                });
            }
            ProgressEvent::Complete {
                transfer_id,
                dest_path,
            } => {
                let id = transfer_id.clone();
                notify(&FILE_TRANSFER_LISTENER, |l| {
                    l.on_transfer_complete(id, dest_path.to_string_lossy().to_string())
                });
                notify(&FILE_TRANSFER_LISTENER, |l| {
                    l.on_transfer_state_changed(transfer_id, "completed".to_string())
                });
            }
            ProgressEvent::Failed {
                transfer_id,
                reason,
            } => {
                let store = STORE.lock().unwrap().clone();
                let record = store.and_then(|s| s.get_transfer(&transfer_id).ok().flatten());
                let paused = record.is_some_and(|r| r.status == "paused");
                transfer_stopped(transfer_id, reason, paused);
            }
            ProgressEvent::IncomingRequest {
                transfer_id,
                node_id,
                file_name,
                total_bytes,
                sender_label,
            } => notify(&FILE_TRANSFER_LISTENER, |l| {
                l.on_incoming_request(node_id, transfer_id, file_name, total_bytes, sender_label)
            }),
        }
    }
}

#[uniffi::export]
pub fn start_benchmark(node_id: String) {
    send(IpcMessage::StartBenchmark { node_id });
}

#[uniffi::export]
pub fn cancel_file_transfer(transfer_id: String) {
    if let Some(tm) = TRANSFER_MANAGER.lock().unwrap().as_ref() {
        tm.cancel_transfer(&transfer_id);
    }
    // The core does not report what the user did.
    transfer_stopped(transfer_id, "Cancelled".to_string(), true);
}

#[uniffi::export]
pub fn simulate_crash(transfer_id: String) {
    if let Some(tm) = TRANSFER_MANAGER.lock().unwrap().as_ref() {
        tm.simulate_crash(&transfer_id);
    }
}

#[uniffi::export]
pub fn resume_file_transfer(transfer_id: String) {
    send(IpcMessage::ResumeFileTransfer { transfer_id });
}

#[uniffi::export]
pub fn send_file(node_id: String, path: String) {
    send(IpcMessage::SendFile { node_id, path });
}

#[uniffi::export]
pub fn accept_file_transfer(transfer_id: String) {
    if let Some(tm) = TRANSFER_MANAGER.lock().unwrap().as_ref() {
        tm.handle_decision(&transfer_id, true);
    }
}

#[uniffi::export]
pub fn reject_file_transfer(transfer_id: String) {
    if let Some(tm) = TRANSFER_MANAGER.lock().unwrap().as_ref() {
        tm.handle_decision(&transfer_id, false);
    }
}

#[uniffi::export]
pub fn get_clipboard_history(limit: u32) -> Vec<ClipboardHistoryItem> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        match store.get_recent_events(limit) {
            Ok(events) => events
                .into_iter()
                .map(|e| ClipboardHistoryItem {
                    id: e.id,
                    content: e.content,
                    source: e.source,
                    timestamp: e.timestamp,
                    is_sensitive: e.is_sensitive,
                    local_only: e.local_only,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn set_clipboard_item_local_only(id: i64, local_only: bool) {
    if let (Some(store), Some(pm)) = (
        STORE.lock().unwrap().as_ref(),
        PAIRING_MANAGER.lock().unwrap().as_ref(),
    ) {
        let _ = cdus_agent::set_local_only(store, &pm.sync_manager, id, local_only);
    }
}

#[uniffi::export]
pub fn delete_clipboard_item(id: i64) {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let _ = store.delete_event(id);
    }
}

#[uniffi::export]
pub fn clear_clipboard_history() {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let _ = store.clear_events();
    }
}

#[uniffi::export]
pub fn disconnect_device(node_id: String) {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        pm.mark_manually_disconnected(&node_id);
        if !pm
            .sync_manager
            .send_to_peer(&node_id, SyncMessage::Disconnect)
        {
            pm.sync_manager.remove_peer(&node_id);
        }
    }
    if let Some(tm) = TRANSFER_MANAGER.lock().unwrap().as_ref() {
        tm.cancel_all_transfers_for_peer(&node_id);
    }
    if let Some(lm) = LIBP2P_MANAGER.lock().unwrap().as_ref() {
        if let Ok(peer_id) = node_id.parse::<libp2p::PeerId>() {
            lm.disconnect_peer(peer_id);
        }
    }
}

#[uniffi::export]
pub fn broadcast_clipboard(content: String) {
    send(IpcMessage::ClipboardChanged {
        content,
        timestamp: cdus_agent::now_ms(),
    });
}

/// Peers never get this, so it does not count as the last synced clipboard either.
#[uniffi::export]
pub fn save_clipboard_local(content: String) {
    if content.trim().is_empty() {
        return;
    }
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        if let Ok(hash) = store.append_event(content.as_bytes(), "Local") {
            let _ = store.mark_event_local_only_by_hash(&hash, true);
        }
    }
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct FileTransfer {
    pub transfer_id: String,
    pub direction: String,
    pub peer_node_id: String,
    pub file_path: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub bytes_confirmed: u64,
    pub status: String,
    pub error_message: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[uniffi::export]
pub fn get_file_transfer_history(limit: u32) -> Vec<FileTransfer> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        match store.get_transfer_history(limit) {
            Ok(transfers) => transfers
                .into_iter()
                .map(|t| FileTransfer {
                    transfer_id: t.transfer_id,
                    direction: t.direction,
                    peer_node_id: t.peer_node_id,
                    file_path: t.file_path,
                    file_name: t.file_name,
                    total_bytes: t.total_bytes as u64,
                    bytes_confirmed: t.bytes_confirmed as u64,
                    status: t.status,
                    error_message: t.error_message,
                    created_at: t.created_at as u64,
                    updated_at: t.updated_at as u64,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn clear_finished_transfers() {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        if let Err(e) = store.clear_finished_transfers() {
            error!(
                "clear_finished_transfers: failed to clear from database: {:?}",
                e
            );
        } else {
            info!("clear_finished_transfers: successfully cleared finished transfers");
        }
    } else {
        error!("clear_finished_transfers: STORE is None!");
    }
}

#[uniffi::export]
pub fn delete_file_transfer(transfer_id: String) {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        if let Err(e) = store.delete_transfer(&transfer_id) {
            error!(
                "delete_file_transfer: failed to delete {} from database: {:?}",
                transfer_id, e
            );
        } else {
            info!(
                "delete_file_transfer: successfully deleted {} from database",
                transfer_id
            );
        }
    } else {
        error!("delete_file_transfer: STORE is None!");
    }
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct PairedDevice {
    pub node_id: String,
    pub label: String,
    pub is_online: bool,
}

#[uniffi::export]
pub fn get_paired_devices() -> Vec<PairedDevice> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        match store.get_paired_devices() {
            Ok(devices) => {
                let pm_lock = PAIRING_MANAGER.lock().unwrap();
                let sync_manager = pm_lock.as_ref().map(|pm| &pm.sync_manager);

                devices
                    .into_iter()
                    .map(|record| {
                        let is_online = sync_manager
                            .map(|sm| sm.is_connected(&record.node_id))
                            .unwrap_or(false);
                        PairedDevice {
                            node_id: record.node_id,
                            label: record.label,
                            is_online,
                        }
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn unpair_device(node_id: String) {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let _ = store.remove_paired_device(&node_id);
    }
}

#[uniffi::export]
pub fn revoke_device(node_id: String) {
    send(IpcMessage::RevokeDevice { uuid: node_id });
}

#[uniffi::export]
pub fn is_device_revoked(node_id: String) -> bool {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store.is_device_revoked(&node_id).unwrap_or(false)
    } else {
        false
    }
}

#[uniffi::export]
pub fn is_local_device_revoked() -> bool {
    if let (Some(store), Some(pm)) = (
        STORE.lock().unwrap().as_ref(),
        PAIRING_MANAGER.lock().unwrap().as_ref(),
    ) {
        store.is_device_revoked(pm.node_id()).unwrap_or(false)
    } else {
        false
    }
}

#[uniffi::export]
pub fn get_pairing_status() -> Option<PairingStatus> {
    let ap = ACTIVE_PAIRING.lock();
    ap.as_ref().map(|s| PairingStatus {
        active: !s.is_over(),
        pin: s.pin.clone(),
        remote_label: s.remote_label.clone(),
        is_initiator: s.is_initiator,
        silent: s.silent,
        node_id: s.remote_id.clone(),
    })
}

#[uniffi::export]
pub fn initiate_pairing(node_id: String) {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        let device = {
            let discovered = DISCOVERED.lock();
            let found = discovered.iter().find(|d| d.0 == node_id);
            found
                .map(|(_, _, _, ips, port)| (ips.clone(), *port))
                .or_else(|| {
                    let peer_map = PEER_MAP.lock();
                    let known = peer_map.get(&node_id);
                    known.map(|(_, _, ips, port, _)| (ips.clone(), *port))
                })
        };

        let pm_clone = Arc::clone(pm);
        let node_id_clone = node_id.clone();
        std::thread::spawn(move || {
            let mut success = false;
            if let Some((ips, port)) = device {
                for ip in ips {
                    if let Ok(ip_addr) = ip.parse() {
                        let addr = std::net::SocketAddr::new(ip_addr, port);
                        if pm_clone.initiate_pairing(addr, Some(node_id_clone.clone())) {
                            success = true;
                            break;
                        }
                    }
                }
            }

            if !success {
                info!(
                    "FFI: mDNS failed for {}, falling back to relay",
                    node_id_clone
                );
                pm_clone.initiate_remote_pairing(node_id_clone);
            }
        });
    }
}

#[uniffi::export]
pub fn confirm_pairing(node_id: String, accepted: bool) {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        pm.answer_pairing(&node_id, accepted);
    }
}

#[uniffi::export]
pub fn cancel_pairing() {
    let mut ap = ACTIVE_PAIRING.lock();
    *ap = None;
}

#[uniffi::export]
pub fn get_qr_pairing_payload() -> String {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        pm.generate_qr_payload().unwrap_or_default()
    } else {
        String::new()
    }
}

#[uniffi::export]
pub fn pair_with_qr(payload: String) {
    let mut should_initiate = false;
    let mut target_node_id = String::new();

    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        match pm.parse_qr_payload(&payload) {
            Ok((node_id, secret, label, port, ips, key)) => {
                if pm.is_device_paired(&node_id) {
                    send(IpcMessage::AlreadyPaired { node_id, label });
                    return;
                }

                info!("FFI: Scanned QR for {} ({}). IPs: {:?}, Port: {}. Setting OOB secret and attempting direct pairing.", label, node_id, ips, port);
                pm.set_target_oob_secret(node_id.clone(), secret, key);

                // Pre-populate PEER_MAP with data from QR to bypass mDNS discovery delay
                PEER_MAP.lock().insert(
                    node_id.clone(),
                    (label, "Unknown".to_string(), ips, port, Instant::now()),
                );

                should_initiate = true;
                target_node_id = node_id;
            }
            Err(e) => {
                error!("FFI: Failed to parse QR payload: {}", e);
            }
        }
    }

    if should_initiate {
        // Now trigger local-first pairing (called outside the PAIRING_MANAGER lock to avoid deadlock)
        initiate_pairing(target_node_id);
    }
}

#[uniffi::export]
pub fn register_device(node_id: String, label: String, port: u16) {
    MDNS.register_device(&node_id, &label, port);
}

#[uniffi::export]
pub fn connect_relay() {
    if let Some(relay) = RELAY_MANAGER.lock().unwrap().clone() {
        std::thread::spawn(move || {
            if let Err(e) = relay.register() {
                error!("FFI: Failed to register with relay: {}", e);
            }
        });
    }
}

#[uniffi::export]
pub fn start_discovery() {
    if let Some(tx) = AGENT_TX.lock().unwrap().clone() {
        MDNS.register_device(&LOCAL_NODE_ID.lock(), &device_name(), PORT);
        MDNS.start_discovery(tx);
    }
}

#[uniffi::export]
pub fn stop_discovery() {
    MDNS.stop_discovery();
}

#[uniffi::export]
pub fn get_discovered_devices() -> Vec<DiscoveredDevice> {
    let discovered = DISCOVERED.lock().clone();
    discovered
        .into_iter()
        .map(|(node_id, label, os, ips, port)| DiscoveredDevice {
            node_id,
            label,
            os,
            ips,
            port,
        })
        .collect()
}

#[uniffi::export]
pub fn clear_discovered_devices() {
    DISCOVERED.lock().clear();
}

#[uniffi::export]
#[allow(clippy::too_many_arguments)]
pub fn send_notification_mirror(
    key: String,
    package_name: String,
    app_name: String,
    title: String,
    text: String,
    timestamp: u64,
    is_ongoing: bool,
    only_alert_once: bool,
) {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        let payload = cdus_common::NotificationPayload {
            key,
            package_name,
            app_name,
            title,
            text,
            timestamp,
            is_ongoing,
            only_alert_once,
        };
        pm.sync_manager
            .broadcast(SyncMessage::NotificationMirror(payload));
    }
}

#[uniffi::export]
pub fn send_notification_dismiss(key: String) {
    if let Some(pm) = PAIRING_MANAGER.lock().unwrap().as_ref() {
        pm.sync_manager
            .broadcast(SyncMessage::NotificationDismiss { key });
    }
}

#[uniffi::export]
pub fn get_audit_logs(limit: u32) -> Vec<AuditLogItem> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        match store.get_audit_logs(limit) {
            Ok(logs) => logs
                .into_iter()
                .map(|e| AuditLogItem {
                    id: e.id,
                    event_type: e.event_type,
                    content: e.content,
                    timestamp: e.timestamp,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn clear_audit_logs() {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let _ = store.clear_audit_logs();
    }
}

#[uniffi::export]
pub fn append_audit_log(event_type: String, content: String) {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let _ = store.append_audit_log(&event_type, &content);
    }
}

#[derive(uniffi::Record)]
pub struct FfiSearchResult {
    pub id: String,
    pub item_type: String, // "clipboard" | "file" | "device"
    pub title: String,
    pub subtitle: String,
    pub timestamp: u64,
}

#[uniffi::export]
pub fn search(query: String) -> Vec<FfiSearchResult> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        match store.search(&query) {
            Ok(results) => results
                .into_iter()
                .map(|r| FfiSearchResult {
                    id: r.id,
                    item_type: r.item_type,
                    title: r.title,
                    subtitle: r.subtitle,
                    timestamp: r.timestamp,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn submit_feedback(text: String, attach_logs: bool) {
    let Some(relay) = RELAY_MANAGER.lock().unwrap().clone() else {
        return;
    };

    let logs_str = if attach_logs {
        let store = STORE.lock().unwrap();
        let logs = store.as_ref().and_then(|s| s.feedback_logs().ok());
        logs.unwrap_or_default()
    } else {
        "".to_string()
    };

    let store_cb = STORE.lock().unwrap().is_some();

    if !store_cb {
        return;
    }

    std::thread::spawn(move || {
        info!("FFI: Uploading user feedback...");
        match relay.send_feedback(&text, &logs_str) {
            Ok(()) => {
                info!("FFI: Feedback uploaded successfully.");
                if let Some(store) = STORE.lock().unwrap().as_ref() {
                    let _ = store
                        .append_audit_log("system", "User feedback uploaded successfully to relay");
                }
            }
            Err(e) => {
                error!("FFI: Error uploading feedback: {}", e);
                if let Some(store) = STORE.lock().unwrap().as_ref() {
                    let _ = store
                        .append_audit_log("system", &format!("Error uploading feedback: {}", e));
                }
            }
        }
    });
}

#[uniffi::export]
pub fn set_telemetry_opt_in(opt_in: bool) {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        let val = if opt_in { "true" } else { "false" };
        let _ = store.set_state("telemetry_opt_in", val);
    }
}

#[uniffi::export]
pub fn get_telemetry_opt_in() -> bool {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store
            .get_state("telemetry_opt_in")
            .unwrap_or(None)
            .map(|val| val == "true")
            .unwrap_or(false)
    } else {
        false
    }
}

#[uniffi::export]
pub fn update_setting(key: String, value: String) {
    send(IpcMessage::UpdateSetting { key, value });
}

#[uniffi::export]
pub fn get_setting(key: String) -> Option<String> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store.get_setting(&key).unwrap_or(None).map(|s| s.value)
    } else {
        None
    }
}

#[uniffi::export]
pub fn get_all_settings() -> Vec<FfiSettingRecord> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store
            .get_all_settings()
            .unwrap_or_default()
            .into_iter()
            .map(|s| FfiSettingRecord {
                key: s.key,
                value: s.value,
                timestamp: s.timestamp,
            })
            .collect()
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn get_notes() -> Vec<FfiNote> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store
            .get_all_notes()
            .unwrap_or_default()
            .into_iter()
            .map(FfiNote::from)
            .collect()
    } else {
        Vec::new()
    }
}

#[uniffi::export]
pub fn get_note(doc_id: String) -> Option<FfiNote> {
    if let Some(store) = STORE.lock().unwrap().as_ref() {
        store
            .get_note(&doc_id)
            .unwrap_or(None)
            .map(|(note, _)| note.into())
    } else {
        None
    }
}

#[uniffi::export]
pub fn save_note(doc_id: String, title: String, content: String) {
    send(IpcMessage::SaveNote {
        doc_id,
        title,
        content,
    });
}

#[uniffi::export]
pub fn delete_note(doc_id: String) {
    send(IpcMessage::DeleteNote { doc_id });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes down what Kotlin is told.
    #[derive(Clone)]
    struct Kotlin(flume::Sender<String>);

    impl Kotlin {
        fn told(&self, what: String) {
            let _ = self.0.send(what);
        }
    }

    impl ClipboardListener for Kotlin {
        fn on_clipboard_update(&self, content: String, source: String) {
            // It may call back, and a panic is an exception in Kotlin.
            set_clipboard_listener(Box::new(self.clone()));
            assert_ne!(content, "fail");
            self.told(format!("clipboard {content} from {source}"));
        }
    }

    impl NoteListener for Kotlin {
        fn on_note_updated(&self, note: FfiNote) {
            self.told(format!("note {}", note.title));
        }
        fn on_note_deleted(&self, doc_id: String) {
            self.told(format!("deleted {doc_id}"));
        }
    }

    impl NotificationListener for Kotlin {
        fn on_remote_dismiss_request(&self, key: String) {
            self.told(format!("dismiss {key}"));
        }
    }

    impl FileTransferListener for Kotlin {
        fn on_incoming_request(&self, _: String, id: String, _: String, _: u64, _: String) {
            self.told(format!("request {id}"));
        }
        fn on_incoming_transfer_started(&self, id: String, _: String, _: u64) {
            self.told(format!("incoming {id}"));
        }
        fn on_outgoing_transfer_started(&self, id: String, _: String, _: u64) {
            self.told(format!("outgoing {id}"));
        }
        fn on_transfer_progress(&self, id: String, progress: f32) {
            self.told(format!("progress {id} {progress}"));
        }
        fn on_transfer_complete(&self, id: String, _: String) {
            self.told(format!("complete {id}"));
        }
        fn on_transfer_error(&self, id: String, error: String, paused: bool) {
            self.told(format!("error {id} {error} paused={paused}"));
        }
        fn on_peer_accepted(&self, id: String, _: String) {
            self.told(format!("accepted {id}"));
        }
        fn on_peer_rejected(&self, id: String, _: String) {
            self.told(format!("rejected {id}"));
        }
        fn on_peer_disconnected(&self, id: String) {
            self.told(format!("offline {id}"));
        }
        fn on_peer_connected(&self, id: String) {
            self.told(format!("online {id}"));
        }
        fn on_pairing_result(&self, ok: bool, id: String, _: String, _: Option<String>) {
            self.told(format!("paired {id} {ok}"));
        }
        fn on_already_paired(&self, id: String, _: String) {
            self.told(format!("already paired {id}"));
        }
        fn on_stale_pairing(&self, id: String, _: String) {
            self.told(format!("stale {id}"));
        }
        fn on_transfer_state_changed(&self, id: String, state: String) {
            self.told(format!("state {id} {state}"));
        }
        // Comes whenever the relay connection is retried.
        fn on_relay_status_changed(&self, _: bool, _: Option<String>) {}
        fn on_setting_changed(&self, key: String, value: String) {
            self.told(format!("setting {key}={value}"));
        }
        fn on_local_device_revoked(&self) {
            self.told("locked out".to_string());
        }
    }

    /// Everything that comes before a quiet second, so that nothing is counted once too few.
    fn drain(told: &flume::Receiver<String>) -> Vec<String> {
        std::iter::from_fn(|| told.recv_timeout(Duration::from_secs(1)).ok()).collect()
    }

    fn from_peer(content: &str, timestamp: u64) {
        send(IpcMessage::SetClipboard {
            content: content.into(),
            timestamp,
            source: "Laptop".into(),
        });
    }

    /// One test, as a process has one core, and the lockout at its end is final.
    #[test]
    fn the_core_starts_once_and_reports_everything_once() {
        // Keeps the core off the user's clipboard and keyring.
        for var in ["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"] {
            std::env::remove_var(var);
        }
        let dir = std::env::temp_dir().join(format!("cdus-ffi-{}", std::process::id()));
        let start = || init_core(dir.to_string_lossy().into(), "Phone".into());
        let (tx, told) = flume::unbounded();
        set_clipboard_listener(Box::new(Kotlin(tx.clone())));
        set_note_listener(Box::new(Kotlin(tx.clone())));
        set_notification_listener(Box::new(Kotlin(tx.clone())));
        set_file_transfer_listener(Box::new(Kotlin(tx)));
        let nothing: [&str; 0] = [];

        // A restart of the service neither starts a second loop nor subscribes again.
        let identity = start();
        let loop_tx = AGENT_TX.lock().unwrap().clone().unwrap();
        assert_eq!(start(), identity);
        assert!(loop_tx.same_channel(AGENT_TX.lock().unwrap().as_ref().unwrap()));
        assert_eq!(cdus_agent::EVENT_BUS.lock().len(), 1);
        let (node_id, label) = identity.split_once(':').unwrap();
        assert_eq!(label, "Phone");
        let store = STORE.lock().unwrap().clone().unwrap();
        store.add_paired_device("friend", "Friend", None).unwrap();

        // Clipboard, with a listener that fails in between.
        from_peer("hello", 1);
        from_peer("fail", 2);
        from_peer("again", 3);
        assert_eq!(
            drain(&told),
            ["clipboard hello from Laptop", "clipboard again from Laptop"]
        );
        broadcast_clipboard("mine".into());
        assert_eq!(drain(&told), nothing);
        let history = get_clipboard_history(9).into_iter().map(|i| i.content);
        assert_eq!(
            history.collect::<Vec<_>>(),
            ["mine", "again", "fail", "hello"]
        );

        // Notes, a dismissed notification and a peer.
        save_note("n".into(), "Title".into(), "Text".into());
        delete_note("n".into());
        send(IpcMessage::NotificationDismissed { key: "k".into() });
        let node = || "friend".to_string();
        send(IpcMessage::PeerConnected { node_id: node() });
        send(IpcMessage::PeerDisconnected { node_id: node() });
        assert_eq!(
            drain(&told),
            [
                "note Title",
                "deleted n",
                "dismiss k",
                "online friend",
                "offline friend"
            ]
        );

        // A peer turns sync off and on.
        let later = cdus_agent::now_ms() + 1000;
        let sync = |value: &str, timestamp| {
            send(IpcMessage::SettingChanged {
                key: "sync_enabled".into(),
                value: value.into(),
                timestamp,
            })
        };
        sync("false", 5);
        from_peer("off", later);
        sync("true", 6);
        assert_eq!(
            drain(&told),
            ["setting sync_enabled=false", "setting sync_enabled=true"]
        );

        // A transfer that failed for good, and one that can be resumed.
        for id in ["bad", "cut"] {
            let peer = node();
            store
                .create_transfer(id, "outgoing", &peer, "/x", "x", 1, 1, "h")
                .unwrap();
        }
        store.update_transfer_status("bad", "failed").unwrap();
        store.update_transfer_status("cut", "paused").unwrap();
        let progress = TRANSFER_MANAGER.lock().unwrap().clone().unwrap();
        for id in ["bad", "cut"] {
            let _ = progress.progress_tx.send(ProgressEvent::Failed {
                transfer_id: id.into(),
                reason: "gone".into(),
            });
        }
        assert_eq!(
            drain(&told),
            [
                "error bad gone paused=false",
                "state bad failed",
                "error cut gone paused=true",
                "state cut failed"
            ]
        );
        // "friend" is not a libp2p ID, so this fails as it does for an offline peer.
        resume_file_transfer("cut".into());
        let resumed = drain(&told);
        assert_eq!(resumed.len(), 2, "{resumed:?}");
        assert!(resumed[0].ends_with("paused=true"), "{resumed:?}");

        // A pairing that was declined is not shown any more.
        for (confirmed, active) in [(None, true), (Some(false), false)] {
            *ACTIVE_PAIRING.lock() = Some(cdus_agent::pairing::ActivePairingState {
                pin: "1234".into(),
                is_initiator: false,
                remote_id: node(),
                remote_label: "Friend".into(),
                confirmed: Arc::new(parking_lot::Mutex::new(confirmed)),
                handshake: Arc::default(),
                silent: false,
                is_reconnect: false,
                sas: Vec::new(),
                sas_hash: Vec::new(),
                started: Instant::now(),
            });
            assert_eq!(get_pairing_status().unwrap().active, active);
        }

        // This device is revoked. The relay repeats that.
        for _ in 0..2 {
            let uuid = node_id.to_string();
            send(IpcMessage::RevokeDevice { uuid });
        }
        from_peer("late", later + 1);
        broadcast_clipboard("late".into());
        assert_eq!(drain(&told), ["locked out"]);
        assert!(is_local_device_revoked());
        assert!(get_paired_devices().is_empty());
        assert_eq!(get_clipboard_history(1)[0].content, "mine");

        let _ = std::fs::remove_dir_all(dir);
    }
}
