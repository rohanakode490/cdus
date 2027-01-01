use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub struct ClipboardEvent {
    pub id: i64,
    pub content: String,
    pub source: String, // "Local" or remote device name
    pub timestamp: String,
    pub is_sensitive: bool,
    pub local_only: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub struct AuditLogRecord {
    pub id: i64,
    pub event_type: String,
    pub content: String,
    pub timestamp: u64, // unix timestamp ms
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub struct NotificationPayload {
    pub key: String,
    pub package_name: String,
    pub app_name: String,
    pub title: String,
    pub text: String,
    pub timestamp: u64,
    pub is_ongoing: bool,
    pub only_alert_once: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub struct SettingRecord {
    pub key: String,
    pub value: String,
    pub timestamp: u64,
}

pub fn is_sensitive_content(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }

    // Heuristic: If it looks like a password (mix of uppercase, lowercase, numbers/symbols, length 8-64)
    if trimmed.len() < 8 || trimmed.len() > 64 {
        return false;
    }

    let has_upper = trimmed.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = trimmed.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
    let has_symbol = trimmed
        .chars()
        .any(|c| c.is_ascii_punctuation() || "@#$%-+=_*^&".contains(c));

    has_upper && has_lower && (has_digit || has_symbol)
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub enum TransportType {
    Lan,
    P2p,
    Relay,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
pub enum IpcMessage {
    Ping,
    Pong,
    Log(String),
    ClipboardChanged {
        content: String,
        timestamp: u64,
    },
    SetClipboard {
        content: String,
        timestamp: u64,
        source: String,
    },
    GetHistory {
        limit: u32,
    },
    HistoryResponse(Vec<ClipboardEvent>),
    DeleteHistoryItem {
        id: i64,
    },
    ToggleLocalOnly {
        id: i64,
        local_only: bool,
    },
    ClearHistory,
    GetState {
        key: String,
    },
    SetState {
        key: String,
        value: String,
    },
    StateResponse(Option<String>),
    StartScan,
    StopScan,
    DeviceDiscovered {
        node_id: String,
        label: String,
        os: String,
        ips: Vec<String>,
        port: u16,
    },
    DeviceLost {
        node_id: String,
    },
    PeerDisconnected {
        node_id: String,
    },
    PeerConnected {
        node_id: String,
    },
    GetDiscovered,
    DiscoveredResponse(Vec<(String, String, String, Vec<String>, u16)>),
    PairWith {
        node_id: String,
    },
    PairWithIp {
        ip: String,
        port: u16,
    },
    PairWithRemote {
        uuid: String,
    },
    PairingPin(String),
    ConfirmPairing {
        node_id: String,
        accepted: bool,
    },
    PairingResult {
        success: bool,
        node_id: String,
        label: String,
        error: Option<String>,
    },
    AlreadyPaired {
        node_id: String,
        label: String,
    },
    StalePairing {
        node_id: String,
        label: String,
    },
    GetPairingStatus,
    PairingStatusResponse {
        pin: Option<String>,
        active: bool,
        is_initiator: bool,
        remote_label: String,
        silent: bool,
        node_id: String,
    },
    GetPairedDevices,
    PairedDevicesResponse(Vec<(String, String, Option<TransportType>)>),
    UnpairDevice {
        node_id: String,
    },
    DisconnectDevice {
        node_id: String,
    },
    RevokeDevice {
        uuid: String,
    },
    DeviceRevoked {
        uuid: String,
    },
    LocalDeviceRevoked {
        revoked_by: String,
    },
    RelayMessage {
        source_uuid: String,
        payload: Vec<u8>,
    },
    ConnectRelay,
    ListenEvents,
    // QR / OOB Pairing
    GetQrPairingPayload,
    QrPairingPayloadResponse {
        payload: String,
    },
    PairWithQr {
        payload: String,
    },
    // File Transfer
    SendFile {
        node_id: String,
        path: String,
    },
    AcceptFileTransfer {
        transfer_id: String,
    },
    RejectFileTransfer {
        transfer_id: String,
    },
    CancelFileTransfer {
        transfer_id: String,
    },
    SimulateCrash {
        transfer_id: String,
    },
    SetCrashTrigger {
        transfer_id: String,
        offset: u64,
    },
    ResumeFileTransfer {
        transfer_id: String,
    },
    FileTransferProgress {
        transfer_id: String,
        progress: f32,
    },
    FileTransferComplete {
        transfer_id: String,
    },
    FileTransferError {
        transfer_id: String,
        error: String,
    },
    StartBenchmark {
        node_id: String,
    },
    GetFileTransferHistory {
        limit: u32,
    },
    FileTransferHistoryResponse(Vec<FileTransferRecord>),
    ClearFinishedTransfers,
    DeleteFileTransfer {
        transfer_id: String,
    },
    DeleteFilePermanently {
        transfer_id: String,
    },
    // New File Transfer IPC
    FileProgress(ProgressEvent),
    // Testing
    TestLibp2pRequest {
        peer_id: String,
    },
    GetAuditLogs {
        limit: u32,
    },
    AuditLogsResponse(Vec<AuditLogRecord>),
    ClearAuditLogs,
    AppendAuditLog {
        event_type: String,
        content: String,
    },
    Search {
        query: String,
    },
    SearchResponse(Vec<SearchResult>),
    SubmitFeedback {
        text: String,
        attach_logs: bool,
    },
    SetTelemetryOptIn {
        opt_in: bool,
    },
    GetTelemetryOptIn,
    TelemetryOptInResponse(bool),
    RelayStatus {
        connected: bool,
        error: Option<String>,
    },
    // Notification Mirroring IPC
    GetActiveNotifications,
    ActiveNotificationsResponse(Vec<NotificationPayload>),
    DismissNotification {
        key: String,
    },
    NotificationMirrored(NotificationPayload),
    NotificationDismissed {
        key: String,
    },
    // Settings Synchronization IPC
    GetSetting {
        key: String,
    },
    SettingResponse {
        key: String,
        value: Option<String>,
        timestamp: u64,
    },
    GetAllSettings,
    AllSettingsResponse(Vec<SettingRecord>),
    UpdateSetting {
        key: String,
        value: String,
    },
    SettingChanged {
        key: String,
        value: String,
        timestamp: u64,
    },
    // Collaborative Notes IPC
    GetNotes,
    NotesResponse(Vec<NoteRecord>),
    GetNote {
        doc_id: String,
    },
    NoteResponse(Option<NoteRecord>),
    SaveNote {
        doc_id: String,
        title: String,
        content: String,
    },
    DeleteNote {
        doc_id: String,
    },
    NoteUpdated(NoteRecord),
    NoteDeleted {
        doc_id: String,
    },
    ApplyNoteSync {
        doc_id: String,
        sync_message: Vec<u8>,
        source: String,
    },
    ApplyNoteDelete {
        doc_id: String,
        source: String,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct NoteRecord {
    pub doc_id: String,
    pub title: String,
    pub content: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct SearchResult {
    pub id: String,
    pub item_type: String, // "clipboard" | "file" | "device"
    pub title: String,
    pub subtitle: String,
    pub timestamp: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct FileTransferRecord {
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

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum ProgressEvent {
    Started {
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
        is_outgoing: bool,
    },
    Progress {
        transfer_id: String,
        bytes_confirmed: u64,
        total_bytes: u64,
    },
    Complete {
        transfer_id: String,
        dest_path: std::path::PathBuf,
    },
    Failed {
        transfer_id: String,
        reason: String,
    },
    IncomingRequest {
        transfer_id: String,
        node_id: String,
        file_name: String,
        total_bytes: u64,
        sender_label: String,
    },
}

// --- New File Transfer Protocol (Phase 2) ---

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TransferRequest {
    pub transfer_id: String, // UUID
    pub file_name: String,   // display name only
    pub total_bytes: u64,
    pub chunk_size: u32,      // sender's preferred chunk size
    pub file_hash: String,    // BLAKE3 hex of whole file
    pub sender_label: String, // "Rahul's Laptop" — shown in accept dialog
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TransferAcceptance {
    pub transfer_id: String,
    pub accepted: bool,
    pub resume_from: u64, // byte offset — 0 for fresh, N for resume
    pub missing_chunks: Option<Vec<u32>>, // Specific chunk indices if sparse resume is needed
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ChunkFrame {
    pub transfer_id: String,
    pub chunk_index: u32,
    pub byte_offset: u64,
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>, // encrypted chunk payload
    pub chunk_hash: String, // BLAKE3 of plaintext (verify after decrypt)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ChunkAck {
    pub transfer_id: String,
    pub chunk_index: u32,
    pub bytes_confirmed: u64, // cumulative confirmed offset
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TransferComplete {
    pub transfer_id: String,
    pub file_hash: String, // BLAKE3 of whole file — receiver verifies
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TransferError {
    pub transfer_id: String,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum FileMessage {
    Request(TransferRequest),
    Acceptance(TransferAcceptance),
    Chunk(ChunkFrame),
    Ack(ChunkAck),
    Complete(TransferComplete),
    Error(TransferError),
    Cancel { transfer_id: String },
}

impl FileMessage {
    pub fn transfer_id(&self) -> &str {
        match self {
            Self::Request(m) => &m.transfer_id,
            Self::Acceptance(m) => &m.transfer_id,
            Self::Chunk(m) => &m.transfer_id,
            Self::Ack(m) => &m.transfer_id,
            Self::Complete(m) => &m.transfer_id,
            Self::Error(m) => &m.transfer_id,
            Self::Cancel { transfer_id } => transfer_id,
        }
    }

    pub fn to_vec(&self) -> Result<Vec<u8>, rmp_serde::encode::Error> {
        rmp_serde::to_vec(self)
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, rmp_serde::decode::Error> {
        rmp_serde::from_slice(slice)
    }
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub node_id: String,
    pub completed_hashes: std::collections::HashSet<String>,
    pub accepted: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PeerExchangeRecord {
    pub node_id: String,
    pub addresses: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SyncMessage {
    ClipboardUpdate {
        content: String,
        timestamp: u64,
    },
    PeerExchange {
        peers: Vec<PeerExchangeRecord>,
    },
    Disconnect,
    NotificationMirror(NotificationPayload),
    NotificationDismiss {
        key: String,
    },
    SettingsUpdate {
        settings: Vec<SettingRecord>,
    },
    DeviceRevocation {
        device_id: String,
        revoked_by: String,
        timestamp: u64,
    },
    NoteSync {
        doc_id: String,
        sync_message: Vec<u8>,
    },
    NoteDelete {
        doc_id: String,
    },
    Ping,
    Pong,
}

impl SyncMessage {
    pub fn to_vec(&self) -> Result<Vec<u8>, rmp_serde::encode::Error> {
        rmp_serde::to_vec(self)
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, rmp_serde::decode::Error> {
        rmp_serde::from_slice(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipc_message_roundtrip_json() {
        let msg = IpcMessage::Log("test message".to_string());
        let serialized = serde_json::to_string(&msg).unwrap();
        let deserialized: IpcMessage = serde_json::from_str(&serialized).unwrap();
        assert_eq!(msg, deserialized);
    }

    #[test]
    fn test_ipc_message_roundtrip_msgpack() {
        let msg = IpcMessage::Ping;
        let mut buf = Vec::new();
        msg.serialize(&mut rmp_serde::Serializer::new(&mut buf))
            .unwrap();

        let mut de = rmp_serde::Deserializer::new(&buf[..]);
        let deserialized: IpcMessage = Deserialize::deserialize(&mut de).unwrap();
        assert_eq!(msg, deserialized);
    }

    #[test]
    fn test_settings_sync_message_roundtrip() {
        let msg = SyncMessage::SettingsUpdate {
            settings: vec![
                SettingRecord {
                    key: "clipboard_sync".to_string(),
                    value: "true".to_string(),
                    timestamp: 1700000000000,
                },
                SettingRecord {
                    key: "clipboard_limit".to_string(),
                    value: "50".to_string(),
                    timestamp: 1700000001000,
                },
            ],
        };
        let bytes = msg.to_vec().unwrap();
        let decoded = SyncMessage::from_slice(&bytes).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn test_note_sync_message_roundtrip() {
        let msg = SyncMessage::NoteSync {
            doc_id: "doc-123".to_string(),
            sync_message: vec![1, 2, 3, 4, 5],
        };
        let bytes = msg.to_vec().unwrap();
        let decoded = SyncMessage::from_slice(&bytes).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn test_ping_pong_sync_message_roundtrip() {
        let ping = SyncMessage::Ping;
        let bytes = ping.to_vec().unwrap();
        let decoded = SyncMessage::from_slice(&bytes).unwrap();
        assert_eq!(ping, decoded);

        let pong = SyncMessage::Pong;
        let bytes = pong.to_vec().unwrap();
        let decoded = SyncMessage::from_slice(&bytes).unwrap();
        assert_eq!(pong, decoded);
    }
}
