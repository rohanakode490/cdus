use crate::store::{Store, TransferRecord};
use anyhow::{anyhow, Result};
use blake3;
use cdus_common::{
    ChunkAck, ChunkFrame, FileMessage, ProgressEvent, TransferAcceptance, TransferComplete,
    TransferError, TransferRequest,
};
use flume::{Receiver, Sender};
use futures::{AsyncReadExt, AsyncWriteExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use sysinfo::Disks;
use tracing::{debug, error, info};

/// Metadata for a single chunk of a file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkMeta {
    pub index: u32,
    pub offset: u64,
    pub length: u32,
}

pub const MAX_TIMEOUT_RETRIES: u32 = 12; // 12 * 5s = 60s total timeout for inactivity
/// Largest frame a peer may send. Fits the missing-chunk list of `MAX_CHUNKS`.
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNK_SIZE: u32 = 4 * 1024 * 1024;
/// 1 TiB at the 256 KB chunks we send.
const MAX_CHUNKS: u64 = 4 * 1024 * 1024;
/// How long a repeated request waits for the first run to end. A receiver that lost its
/// connection without noticing stops by itself after the 60s above.
const PREVIOUS_RUN_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 65 });
/// How long the sender waits for the next Ack.
const ACK_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the sender looks for a cancellation while it waits for the receiver.
const ACK_STEP: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

/// Why a transfer was stopped from outside; `None` if the user did it here.
type CancelReason = Option<&'static str>;
const CANCELLED_BY_PEER: CancelReason = Some("Cancelled by the other device");

pub struct FileTransferManager {
    pub db: Arc<Store>,
    pub progress_tx: Sender<ProgressEvent>,
    pub pending_decisions: Mutex<HashMap<String, Sender<bool>>>,
    pub cancel_tokens: Mutex<HashMap<String, Sender<CancelReason>>>,
    pub crash_tokens: Mutex<HashMap<String, Sender<()>>>,
    pub crash_triggers: Mutex<HashMap<String, u64>>,
    pub active_transfers: Mutex<usize>,
    #[cfg(not(target_os = "android"))]
    pub power_lock: Mutex<Option<keepawake::KeepAwake>>,
}

impl FileTransferManager {
    pub fn new(db: Arc<Store>, progress_tx: Sender<ProgressEvent>) -> Self {
        Self {
            db,
            progress_tx,
            pending_decisions: Mutex::new(HashMap::new()),
            cancel_tokens: Mutex::new(HashMap::new()),
            crash_tokens: Mutex::new(HashMap::new()),
            crash_triggers: Mutex::new(HashMap::new()),
            active_transfers: Mutex::new(0),
            #[cfg(not(target_os = "android"))]
            power_lock: Mutex::new(None),
        }
    }

    pub fn handle_decision(&self, transfer_id: &str, accepted: bool) {
        info!(
            "FileTransferManager: user decision for {}: accepted={}",
            transfer_id, accepted
        );
        let mut decisions = self.pending_decisions.lock();
        let tx_opt: Option<Sender<bool>> = decisions.remove(transfer_id);
        if let Some(tx) = tx_opt {
            info!(
                "FileTransferManager: found pending decision for {}, sending {}",
                transfer_id, accepted
            );
            let _ = tx.send(accepted);
        } else {
            error!(
                "FileTransferManager: no pending decision found for {}",
                transfer_id
            );
        }
    }

    pub fn add_pending_decision(&self, transfer_id: String) -> Receiver<bool> {
        let (tx, rx) = flume::bounded(1);
        let mut decisions = self.pending_decisions.lock();
        decisions.insert(transfer_id, tx);
        rx
    }

    /// `None` if the transfer is already running.
    pub fn register_transfer(
        &self,
        transfer_id: String,
    ) -> Option<(Receiver<CancelReason>, Receiver<()>)> {
        let (cancel_tx, cancel_rx) = flume::bounded(1);
        let (crash_tx, crash_rx) = flume::bounded(1);

        {
            let mut tokens = self.cancel_tokens.lock();
            if tokens.contains_key(&transfer_id) {
                return None;
            }
            tokens.insert(transfer_id.clone(), cancel_tx);
        }
        {
            let mut tokens = self.crash_tokens.lock();
            tokens.insert(transfer_id.clone(), crash_tx);
        }

        // Update power lock
        let mut active = self.active_transfers.lock();
        *active += 1;
        #[cfg(not(target_os = "android"))]
        if *active == 1 {
            let mut lock = self.power_lock.lock();
            match keepawake::Builder::default()
                .display(false)
                .idle(true)
                .sleep(true)
                .reason("CDUS File Transfer Active")
                .app_name("CDUS")
                .create()
            {
                Ok(awake) => *lock = Some(awake),
                Err(e) => error!("Failed to acquire power lock: {}", e),
            }
        }

        Some((cancel_rx, crash_rx))
    }

    pub fn unregister_transfer(&self, transfer_id: &str) {
        {
            let mut tokens = self.cancel_tokens.lock();
            tokens.remove(transfer_id);
        }
        {
            let mut tokens = self.crash_tokens.lock();
            tokens.remove(transfer_id);
        }
        {
            let mut triggers = self.crash_triggers.lock();
            triggers.remove(transfer_id);
        }

        // Update power lock
        let mut active = self.active_transfers.lock();
        if *active > 0 {
            *active -= 1;
            #[cfg(not(target_os = "android"))]
            if *active == 0 {
                let mut lock = self.power_lock.lock();
                *lock = None;
            }
        }
    }

    pub fn cancel_transfer(&self, transfer_id: &str) {
        self.send_cancel(transfer_id, None);
        self.handle_decision(transfer_id, false);
    }

    /// The token stays registered: it also marks the transfer as running.
    fn send_cancel(&self, transfer_id: &str, reason: CancelReason) {
        if let Some(tx) = self.cancel_tokens.lock().get(transfer_id) {
            let _ = tx.try_send(reason);
        }
    }

    pub fn cancel_all_transfers_for_peer(&self, peer_id: &str) {
        if let Ok(transfers) = self.db.get_active_transfers_for_peer(peer_id) {
            for t in transfers {
                info!(
                    "Cancelling active transfer {} for disconnected peer {}",
                    t.transfer_id, peer_id
                );
                self.send_cancel(&t.transfer_id, Some("Peer disconnected"));
                // Ends the question to the user without counting as a decline.
                self.pending_decisions.lock().remove(&t.transfer_id);
            }
        }
    }

    pub fn simulate_crash(&self, transfer_id: &str) {
        info!(
            "FileTransferManager: SIMULATING HARD CRASH for {}",
            transfer_id
        );
        // In a real system we'd just return an error, but for testing auto-resume after process death:
        #[cfg(not(test))]
        std::process::exit(42);
        #[cfg(test)]
        {
            let mut tokens = self.crash_tokens.lock();
            if let Some(tx) = tokens.remove(transfer_id) {
                let _ = tx.send(());
            }
        }
    }

    pub fn set_crash_trigger(&self, transfer_id: String, offset: u64) {
        info!(
            "FileTransferManager: setting crash trigger for {} at {} bytes",
            transfer_id, offset
        );
        let mut triggers = self.crash_triggers.lock();
        triggers.insert(transfer_id, offset);
    }

    pub fn check_crash_trigger(&self, transfer_id: &str, current_offset: u64) {
        let trigger_offset = {
            let triggers = self.crash_triggers.lock();
            triggers.get(transfer_id).copied()
        };

        if let Some(offset) = trigger_offset {
            if current_offset >= offset {
                info!(
                    "FileTransferManager: current offset {} >= trigger {}, firing crash",
                    current_offset, offset
                );
                {
                    let mut triggers = self.crash_triggers.lock();
                    triggers.remove(transfer_id);
                }
                self.simulate_crash(transfer_id);
            }
        }
    }
}

pub trait FileStream {
    fn write_message(&mut self, msg: &FileMessage) -> Result<()>;
    fn read_message(&mut self) -> Result<FileMessage>;
    fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage>;
}

/// Remembers whether the last call failed: a lost connection can be resumed, other errors cannot.
struct TrackedStream<'a> {
    inner: &'a mut dyn FileStream,
    lost: bool,
}

impl TrackedStream<'_> {
    fn track<T>(&mut self, res: Result<T>) -> Result<T> {
        self.lost = res.is_err();
        res
    }
}

impl FileStream for TrackedStream<'_> {
    fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
        let res = self.inner.write_message(msg);
        self.track(res)
    }
    fn read_message(&mut self) -> Result<FileMessage> {
        let res = self.inner.read_message();
        self.track(res)
    }
    fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
        let res = self.inner.read_message_timeout(timeout);
        self.track(res)
    }
}

async fn read_frame(reader: &mut (impl futures::AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame of {} bytes is too large", len),
        ));
    }
    let mut data = vec![0u8; len];
    reader.read_exact(&mut data).await?;
    Ok(data)
}

/// A transfer's messages, passed on by a libp2p stream or a relay session.
pub struct ChannelFileStream {
    pub tx: Sender<FileMessage>,
    pub rx: Receiver<FileMessage>,
}

impl ChannelFileStream {
    pub fn new(stream: libp2p::Stream, runtime: &tokio::runtime::Handle) -> Self {
        let (in_tx, in_rx) = flume::unbounded::<FileMessage>();
        let (out_tx, out_rx) = flume::unbounded::<FileMessage>();

        runtime.spawn(async move {
            let (mut read_half, mut write_half) = futures::AsyncReadExt::split(stream);
            let mut in_rx_stream = in_rx.into_stream();

            info!("Libp2pWorker: started background tasks for stream");

            let write_task = async move {
                while let Some(msg) = futures::StreamExt::next(&mut in_rx_stream).await {
                    match msg.to_vec() {
                        Ok(data) => {
                            let len = data.len() as u32;
                            if let Err(e) = write_half.write_all(&len.to_be_bytes()).await {
                                error!("Libp2pWorker: write length error: {}", e);
                                break;
                            }
                            if let Err(e) = write_half.write_all(&data).await {
                                error!("Libp2pWorker: write body error: {}", e);
                                break;
                            }
                            if let Err(e) = write_half.flush().await {
                                error!("Libp2pWorker: flush error: {}", e);
                                break;
                            }
                        }
                        Err(e) => {
                            error!("Libp2pWorker: serialization error: {}", e);
                        }
                    }
                }
                let _ = write_half.close().await;
                info!("Libp2pWorker: write task finished");
            };

            let read_task = async move {
                loop {
                    let data = match read_frame(&mut read_half).await {
                        Ok(data) => data,
                        Err(e) => {
                            if e.kind() != std::io::ErrorKind::UnexpectedEof {
                                error!("Libp2pWorker: read error: {}", e);
                            }
                            break;
                        }
                    };

                    match FileMessage::from_slice(&data) {
                        Ok(msg) => {
                            if out_tx.send_async(msg).await.is_err() {
                                info!(
                                    "Libp2pWorker: output channel closed, shutting down read task"
                                );
                                break;
                            }
                        }
                        Err(e) => {
                            error!("Libp2pWorker: read/decode error: {}", e);
                            break;
                        }
                    }
                }
                info!("Libp2pWorker: read task finished");
            };

            tokio::join!(write_task, read_task);
            info!("Libp2pWorker: background tasks completed");
        });

        ChannelFileStream {
            tx: in_tx,
            rx: out_rx,
        }
    }
}

impl FileStream for ChannelFileStream {
    fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
        match msg {
            FileMessage::Chunk(ref c) => debug!(
                "FileStream: queueing Chunk(index={}, offset={})",
                c.chunk_index, c.byte_offset
            ),
            _ => debug!("FileStream: queueing message {:?}", msg),
        }
        self.tx
            .send(msg.clone())
            .map_err(|e| anyhow!("Failed to send to worker: {}", e))
    }

    fn read_message(&mut self) -> Result<FileMessage> {
        debug!("FileStream: waiting to read message from channel...");
        let msg = self
            .rx
            .recv()
            .map_err(|e| anyhow!("Failed to read from worker: {}", e))?;
        match msg {
            FileMessage::Chunk(ref c) => debug!(
                "FileStream: received Chunk(index={}, offset={}) from channel",
                c.chunk_index, c.byte_offset
            ),
            _ => debug!("FileStream: received message: {:?}", msg),
        }
        Ok(msg)
    }

    fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
        debug!(
            "FileStream: waiting to read message from channel (timeout={:?})...",
            timeout
        );
        let msg = self.rx.recv_timeout(timeout).map_err(|e| match e {
            flume::RecvTimeoutError::Timeout => anyhow!("Read timeout"),
            flume::RecvTimeoutError::Disconnected => anyhow!("Worker closed: Disconnected"),
        })?;
        match msg {
            FileMessage::Chunk(ref c) => debug!(
                "FileStream: received Chunk(index={}, offset={}) from channel",
                c.chunk_index, c.byte_offset
            ),
            _ => debug!("FileStream: received message: {:?}", msg),
        }
        Ok(msg)
    }
}

/// Largest file that goes through the relay, a small server that all devices share.
pub const MAX_RELAY_FILE: u64 = 100 << 20;

/// The transfers inside one relay session, told apart by their ID.
pub(crate) struct RelayFiles {
    out: Sender<FileMessage>,
    streams: Mutex<HashMap<String, Sender<FileMessage>>>,
}

impl RelayFiles {
    /// Also returns what the session has to send. It takes the next message only when it
    /// can send it, so a cancelled transfer leaves little behind.
    pub(crate) fn new() -> (Arc<Self>, Receiver<FileMessage>) {
        let (out, waiting) = flume::bounded(2);
        let streams = Mutex::default();
        (Arc::new(Self { out, streams }), waiting)
    }

    /// Replaces an earlier run of the same transfer, which then ends.
    pub(crate) fn open(&self, transfer_id: &str) -> ChannelFileStream {
        let (tx, rx) = flume::unbounded();
        let mut streams = self.streams.lock();
        streams.retain(|_, tx| !tx.is_disconnected());
        streams.insert(transfer_id.to_string(), tx);
        ChannelFileStream {
            tx: self.out.clone(),
            rx,
        }
    }

    /// Hands a message to its transfer. Returns the stream of a transfer that it starts.
    pub(crate) fn deliver(&self, msg: FileMessage) -> Option<ChannelFileStream> {
        let transfer_id = msg.transfer_id().to_string();
        let started = matches!(msg, FileMessage::Request(_)).then(|| self.open(&transfer_id));
        let ending = matches!(msg, FileMessage::Cancel { .. } | FileMessage::Error(_));
        let streams = self.streams.lock();
        let gone = streams
            .get(&transfer_id)
            .is_none_or(|tx| tx.send(msg).is_err());
        if gone && !ending {
            // It ended here without a word. The session must not wait, hence `try_send`.
            let _ = self.out.try_send(FileMessage::Cancel { transfer_id });
        }
        started
    }

    /// Ends all transfers. The session has to drop its receiver first.
    pub(crate) fn close(&self) {
        self.streams.lock().clear();
    }
}

/// How long the receiver may take to flush and hash the whole file before its final Ack.
fn final_ack_timeout(total_bytes: u64) -> Duration {
    ACK_TIMEOUT + Duration::from_secs(total_bytes / 50_000_000)
}

pub fn hash_file(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 1024 * 1024]; // 1MB read buffer
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Whether a file of `total_bytes` can be sent in chunks of `chunk_size`.
fn valid_sizes(total_bytes: u64, chunk_size: u32) -> bool {
    (1..=MAX_CHUNK_SIZE).contains(&chunk_size)
        && total_bytes.div_ceil(chunk_size as u64) <= MAX_CHUNKS
}

pub fn compute_chunk_plan(total_bytes: u64, chunk_size: u32) -> Vec<ChunkMeta> {
    let mut chunks = Vec::new();
    let mut offset = 0u64;
    let mut index = 0u32;
    while offset < total_bytes && chunk_size > 0 {
        let length = std::cmp::min(chunk_size as u64, total_bytes - offset) as u32;
        chunks.push(ChunkMeta {
            index,
            offset,
            length,
        });
        offset += length as u64;
        index += 1;
    }
    chunks
}

pub fn safe_destination_path(download_dir: &Path, file_name: &str) -> Result<PathBuf> {
    let mut safe_name = file_name
        .replace("..", "")
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "")
        .trim_start_matches('.')
        .to_string();

    if safe_name.is_empty() {
        safe_name = "unnamed_file".to_string();
    }

    let mut dest = download_dir.join(&safe_name);
    let mut counter = 1;
    while dest.exists() {
        let path = Path::new(&safe_name);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        dest = download_dir.join(format!("{} ({}){}", stem, counter, ext));
        counter += 1;
    }
    Ok(dest)
}

/// Where a transfer is written until it completes. Named after the transfer, not
/// the file, so two transfers never share one. The ID is hashed because the peer picks it.
pub fn part_path(download_dir: &Path, transfer_id: &str) -> PathBuf {
    download_dir.join(format!(
        "{}.cdus.part",
        blake3::hash(transfer_id.as_bytes()).to_hex()
    ))
}

pub(crate) fn remove_part_file(transfer: &TransferRecord) {
    if let Some(dir) = Path::new(&transfer.file_path).parent() {
        let _ = fs::remove_file(part_path(dir, &transfer.transfer_id));
    }
}

pub fn cleanup_stale_transfers(db: &Store) -> Result<()> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let cutoff = now_ms - (7 * 24 * 60 * 60 * 1000); // 7 days
    let stale = db.get_transfers_older_than(cutoff, &["paused", "pending"])?;
    for transfer in stale {
        info!("Cleaning up stale transfer: {}", transfer.transfer_id);
        remove_part_file(&transfer);
        db.update_transfer_status(&transfer.transfer_id, "failed")?;
    }
    Ok(())
}

pub fn handle_incoming_transfer_with_manager(
    stream: Box<dyn FileStream>,
    db: Arc<Store>,
    download_dir: PathBuf,
    _progress_tx: Sender<ProgressEvent>,
    manager: Arc<FileTransferManager>,
    peer_id: String,
) -> Result<()> {
    info!(
        "handle_incoming_transfer_with_manager started for peer {}",
        peer_id
    );
    let mut stream = stream;
    let mut stream = TrackedStream {
        inner: &mut *stream,
        lost: false,
    };
    let res = read_transfer_request(&mut stream, &db, &download_dir, &peer_id).and_then(|req| {
        let transfer_id = req.transfer_id.clone();
        let start = std::time::Instant::now();
        let tokens = loop {
            if let Some(tokens) = manager.register_transfer(transfer_id.clone()) {
                break tokens;
            }
            if start.elapsed() > PREVIOUS_RUN_TIMEOUT {
                return refuse(&mut stream, &transfer_id, "Transfer is already running");
            }
            thread::sleep(Duration::from_millis(100));
        };
        let res = handle_incoming_transfer_inner(
            &mut stream,
            Arc::clone(&db),
            download_dir,
            Arc::clone(&manager),
            &peer_id,
            req,
            tokens,
        );
        finish_transfer(&db, &manager, &transfer_id, &res, stream.lost);
        res
    });
    if let Err(ref e) = res {
        error!("Incoming transfer failed: {}", e);
    }
    res
}

/// Settles a transfer that stopped without a final status and reports a failure to the UI.
/// `lost` means the connection broke, so it is paused and can be resumed.
fn finish_transfer(
    db: &Store,
    manager: &FileTransferManager,
    transfer_id: &str,
    res: &Result<()>,
    lost: bool,
) {
    let mut failed = None;
    if let Ok(Some(rec)) = db.get_transfer(transfer_id) {
        let unsettled = rec.status == "in_progress"
            || rec.status == "awaiting_acceptance"
            || rec.status == "pending";
        if let Err(e) = res {
            let err_msg = format!("{}", e);
            if unsettled && lost {
                let _ = db.update_transfer_status(transfer_id, "paused");
            } else if rec.status != "paused" {
                if unsettled {
                    let _ = db.update_transfer_status_error(transfer_id, &err_msg);
                }
                remove_part_file(&rec);
            }
            failed = Some(ProgressEvent::Failed {
                transfer_id: transfer_id.to_string(),
                reason: err_msg,
            });
        } else if unsettled {
            let _ = db.update_transfer_status(transfer_id, "paused");
        }
    }
    // Only now may another run of this transfer start.
    manager.unregister_transfer(transfer_id);
    if let Some(event) = failed {
        let _ = manager.progress_tx.send(event);
    }
}

/// Pauses a transfer that was stopped from outside. Everyone but the user who
/// cancelled it needs to be told, so any other reason is an error.
fn stop_transfer(db: &Store, transfer_id: &str, reason: CancelReason) -> Result<()> {
    db.update_transfer_status(transfer_id, "paused")?;
    reason.map_or(Ok(()), |reason| Err(anyhow!(reason)))
}

fn refuse<T>(stream: &mut dyn FileStream, transfer_id: &str, reason: &str) -> Result<T> {
    let _ = stream.write_message(&FileMessage::Error(TransferError {
        transfer_id: transfer_id.to_string(),
        reason: reason.to_string(),
    }));
    Err(anyhow!("{}", reason))
}

pub const BENCHMARK_ID: &str = "ffffffff-ffff-ffff-ffff-ffffffffffff";

fn generate_benchmark_chunk(index: u32, length: u32) -> Vec<u8> {
    let mut data = vec![0u8; length as usize];
    // Seed with index for determinism
    let mut state = index as u64;
    for byte in data.iter_mut() {
        // Simple LCG: state = (a * state + c) % m
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *byte = (state >> 32) as u8;
    }
    data
}

/// Reads the peer's request, refuses it if it is invalid, and records a new transfer.
fn read_transfer_request(
    stream: &mut dyn FileStream,
    db: &Store,
    download_dir: &Path,
    peer_id: &str,
) -> Result<TransferRequest> {
    let req = match stream.read_message() {
        Ok(FileMessage::Request(r)) => r,
        Ok(_) => return Err(anyhow!("Expected TransferRequest")),
        Err(e) => {
            error!("Failed to read TransferRequest: {}", e);
            return Err(e);
        }
    };
    let transfer_id = req.transfer_id.clone();
    let is_benchmark = transfer_id == BENCHMARK_ID;

    info!(
        "Received TransferRequest for {} ({} bytes). Processing...",
        transfer_id, req.total_bytes
    );

    if !valid_sizes(req.total_bytes, req.chunk_size) {
        return refuse(stream, &transfer_id, "Invalid file or chunk size");
    }

    let existing = db.get_transfer(&transfer_id)?;
    if !is_benchmark {
        // The peer picks the ID: it must not reach a transfer that is not the same one.
        if existing.as_ref().is_some_and(|t| {
            t.direction != "incoming"
                || t.peer_node_id != peer_id
                || t.total_bytes as u64 != req.total_bytes
                || t.chunk_size as u32 != req.chunk_size
                || t.file_hash != req.file_hash
        }) {
            return refuse(stream, &transfer_id, "Transfer ID is already in use");
        }

        let disks = Disks::new_with_refreshed_list();
        let available_space = disks
            .iter()
            .filter(|d| download_dir.starts_with(d.mount_point()))
            .map(|d| d.available_space())
            .max()
            .unwrap_or(u64::MAX);
        let already_here =
            fs::metadata(part_path(download_dir, &transfer_id)).map_or(0, |m| m.len());

        if req.total_bytes.saturating_sub(already_here) > (available_space as f64 * 0.9) as u64 {
            return refuse(stream, &transfer_id, "Insufficient disk space");
        }
    }

    if existing.is_none() {
        db.create_transfer(
            &transfer_id,
            "incoming",
            peer_id,
            "",
            &req.file_name,
            req.total_bytes,
            req.chunk_size,
            &req.file_hash,
        )?;

        // Populate chunk plan for tracking
        if !is_benchmark {
            let chunk_plan = compute_chunk_plan(req.total_bytes, req.chunk_size);
            let db_chunks: Vec<(u32, String, u64, u32)> = chunk_plan
                .iter()
                .map(|c| (c.index, String::new(), c.offset, c.length))
                .collect();
            db.insert_chunks_batch(&transfer_id, &db_chunks)?;
        }
    }
    Ok(req)
}

fn handle_incoming_transfer_inner(
    stream: &mut dyn FileStream,
    db: Arc<Store>,
    download_dir: PathBuf,
    manager: Arc<FileTransferManager>,
    peer_id: &str,
    req: TransferRequest,
    (cancel_rx, crash_rx): (Receiver<CancelReason>, Receiver<()>),
) -> Result<()> {
    let transfer_id = req.transfer_id.clone();
    let is_benchmark = transfer_id == BENCHMARK_ID;

    let decision_rx = manager.add_pending_decision(transfer_id.clone());
    manager.progress_tx.send(ProgressEvent::IncomingRequest {
        transfer_id: transfer_id.clone(),
        node_id: peer_id.to_string(),
        file_name: req.file_name.clone(),
        total_bytes: req.total_bytes,
        sender_label: req.sender_label.clone(),
    })?;

    info!("Waiting for user decision on transfer {}", transfer_id);
    let accepted = if is_benchmark {
        info!("Auto-accepting benchmark transfer {}", transfer_id);
        true
    } else {
        match decision_rx.recv_timeout(Duration::from_secs(120)) {
            Ok(a) => a,
            Err(_) => {
                if let Ok(Some(reason)) = cancel_rx.try_recv() {
                    return Err(anyhow!(reason));
                }
                error!("User decision timeout for {}", transfer_id);
                return Err(anyhow!("User decision timeout"));
            }
        }
    };
    info!("User decision for {}: accepted={}", transfer_id, accepted);

    let mut resume_from = 0;
    let mut missing_chunks = None;
    let mut resuming = false;
    if accepted && !is_benchmark {
        if let Some(existing) = db.get_transfer(&transfer_id)? {
            if (existing.status == "in_progress" || existing.status == "paused")
                && part_path(&download_dir, &transfer_id).exists()
            {
                resuming = true;
                resume_from = existing.bytes_confirmed as u64;
                // Query missing chunks for selective resume
                let missing = db.get_incomplete_chunks(&transfer_id)?;
                if !missing.is_empty() {
                    info!(
                        "Resuming {} with {} missing chunks",
                        transfer_id,
                        missing.len()
                    );
                    missing_chunks = Some(missing);
                } else {
                    info!("Resuming {} from {} bytes", transfer_id, resume_from);
                }
            }
        }
    }

    if accepted && !resuming {
        db.reset_transfer_progress(&transfer_id)?;
    }

    info!("Sending Acceptance message for {}", transfer_id);
    stream.write_message(&FileMessage::Acceptance(TransferAcceptance {
        transfer_id: transfer_id.clone(),
        accepted,
        resume_from,
        missing_chunks,
    }))?;
    if !accepted {
        db.update_transfer_status(&transfer_id, "declined")?;
        let _ = fs::remove_file(part_path(&download_dir, &transfer_id));
        return Ok(());
    }

    let mut dest_path = if is_benchmark {
        PathBuf::from("/dev/null")
    } else {
        safe_destination_path(&download_dir, &req.file_name)?
    };

    let part_path = part_path(&download_dir, &transfer_id);
    if !is_benchmark {
        let conn = db.state_conn.lock();
        conn.execute(
            "UPDATE file_transfers SET file_path = ?1 WHERE transfer_id = ?2",
            (dest_path.to_string_lossy(), &transfer_id),
        )?;
    }

    let mut file_opt = if !is_benchmark {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(!resuming)
            .open(&part_path)?;
        if resume_from > 0 {
            f.seek(SeekFrom::Start(resume_from))?;
        }
        Some(f)
    } else {
        None
    };

    db.update_transfer_status(&transfer_id, "in_progress")?;
    manager.progress_tx.send(ProgressEvent::Started {
        transfer_id: transfer_id.clone(),
        file_name: req.file_name.clone(),
        total_bytes: req.total_bytes,
        is_outgoing: false,
    })?;

    info!("Starting receive loop for {}", transfer_id);
    let mut timeout_count = 0;
    loop {
        if let Ok(reason) = cancel_rx.try_recv() {
            info!(
                "Incoming transfer {} cancelled by user (receiver loop)",
                transfer_id
            );
            let _ = stream.write_message(&FileMessage::Cancel {
                transfer_id: transfer_id.clone(),
            });
            break stop_transfer(&db, &transfer_id, reason);
        }
        if crash_rx.try_recv().is_ok() {
            error!("Incoming transfer {} SIMULATED CRASH", transfer_id);
            break Err(anyhow!("SIMULATED_CRASH"));
        }

        match stream.read_message_timeout(Duration::from_secs(5)) {
            Ok(FileMessage::Chunk(chunk)) => {
                timeout_count = 0;
                let plaintext = chunk.data;
                let offset = chunk.chunk_index as u64 * req.chunk_size as u64;
                let in_range = chunk.byte_offset == offset
                    && offset < req.total_bytes
                    && plaintext.len() as u64
                        == std::cmp::min(req.chunk_size as u64, req.total_bytes - offset);
                let problem = if !in_range {
                    Some("out of range")
                } else if blake3::hash(&plaintext).to_hex().as_str() != chunk.chunk_hash {
                    Some("hash mismatch")
                } else {
                    None
                };
                if let Some(problem) = problem {
                    let _ = stream.write_message(&FileMessage::Error(TransferError {
                        transfer_id: transfer_id.clone(),
                        reason: format!("chunk {} {}", chunk.chunk_index, problem),
                    }));
                    db.update_transfer_status_error(&transfer_id, &format!("chunk {}", problem))?;
                    break Err(anyhow!("Chunk {}", problem));
                }
                if let Some(ref mut f) = file_opt {
                    f.seek(SeekFrom::Start(chunk.byte_offset))?;
                    f.write_all(&plaintext)?;
                    f.flush()?;
                }
                let new_confirmed = chunk.byte_offset + plaintext.len() as u64;
                db.update_bytes_confirmed(&transfer_id, new_confirmed)?;
                db.mark_chunk_verified(&transfer_id, chunk.chunk_index)?;
                manager.check_crash_trigger(&transfer_id, new_confirmed);
                let _ = manager.progress_tx.send(ProgressEvent::Progress {
                    transfer_id: transfer_id.clone(),
                    bytes_confirmed: new_confirmed,
                    total_bytes: req.total_bytes,
                });
                if let Err(e) = stream.write_message(&FileMessage::Ack(ChunkAck {
                    transfer_id: transfer_id.clone(),
                    chunk_index: chunk.chunk_index,
                    bytes_confirmed: new_confirmed,
                })) {
                    error!("Failed to send ACK for {}: {}", transfer_id, e);
                    break Err(e);
                }
            }
            Ok(FileMessage::Complete(complete)) => {
                if !is_benchmark {
                    if let Some(f) = file_opt.take() {
                        f.sync_all()?;
                    }

                    let actual_hash = hash_file(&part_path)?;
                    if actual_hash != complete.file_hash {
                        let _ = stream.write_message(&FileMessage::Error(TransferError {
                            transfer_id: transfer_id.clone(),
                            reason: "whole file hash mismatch".into(),
                        }));
                        db.update_transfer_status_error(&transfer_id, "file hash mismatch")?;
                        break Err(anyhow!("Whole file hash mismatch"));
                    }
                    // The name may have been taken since the transfer started: reserve a
                    // free one before moving the file there.
                    dest_path = loop {
                        let dest = safe_destination_path(&download_dir, &req.file_name)?;
                        match OpenOptions::new().write(true).create_new(true).open(&dest) {
                            Ok(_) => break dest,
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(e) => return Err(e.into()),
                        }
                    };
                    fs::rename(&part_path, &dest_path)?;
                    db.state_conn.lock().execute(
                        "UPDATE file_transfers SET file_path = ?1 WHERE transfer_id = ?2",
                        (dest_path.to_string_lossy(), &transfer_id),
                    )?;
                }
                db.update_transfer_status(&transfer_id, "complete")?;
                let _ = stream.write_message(&FileMessage::Ack(ChunkAck {
                    transfer_id: transfer_id.clone(),
                    chunk_index: u32::MAX,
                    bytes_confirmed: req.total_bytes,
                }));
                let _ = manager.progress_tx.send(ProgressEvent::Complete {
                    transfer_id: transfer_id.clone(),
                    dest_path,
                });
                break Ok(());
            }
            Ok(FileMessage::Cancel { .. }) => {
                info!("Incoming transfer {} cancelled by remote", transfer_id);
                break stop_transfer(&db, &transfer_id, CANCELLED_BY_PEER);
            }
            Ok(FileMessage::Error(e)) => {
                error!(
                    "Incoming transfer {} remote error: {}",
                    transfer_id, e.reason
                );
                db.update_transfer_status_error(&transfer_id, &e.reason)?;
                break Err(anyhow!("Remote error: {}", e.reason));
            }
            Ok(_) => {
                timeout_count = 0;
                continue;
            }
            Err(e)
                if e.to_string().to_lowercase().contains("timeout")
                    || e.to_string().to_lowercase().contains("timed out")
                    || e.to_string()
                        .to_lowercase()
                        .contains("deadline has elapsed") =>
            {
                timeout_count += 1;
                if timeout_count >= MAX_TIMEOUT_RETRIES {
                    error!(
                        "Incoming transfer {} timed out after {} retries",
                        transfer_id, timeout_count
                    );
                    break Err(anyhow!("Transfer timed out"));
                }
                continue;
            }
            Err(e) => {
                error!("Incoming transfer {} stream error: {}", transfer_id, e);
                break Err(e);
            }
        }
    }
}

pub fn handle_outgoing_transfer(
    mut stream: Box<dyn FileStream>,
    db: Arc<Store>,
    transfer_id: String,
    manager: Arc<FileTransferManager>,
) -> Result<()> {
    info!("handle_outgoing_transfer started for {}", transfer_id);
    let Some((cancel_rx, crash_rx)) = manager.register_transfer(transfer_id.clone()) else {
        return Err(anyhow!("Transfer is already running"));
    };
    let mut stream = TrackedStream {
        inner: &mut *stream,
        lost: false,
    };
    let res = handle_outgoing_transfer_inner(
        &mut stream,
        Arc::clone(&db),
        transfer_id.clone(),
        Arc::clone(&manager),
        cancel_rx,
        crash_rx,
    );
    finish_transfer(&db, &manager, &transfer_id, &res, stream.lost);
    res
}

/// The receiver's next message, or `None` if the user cancelled. Everything else that ends
/// the transfer is an error: another cancellation, a lost connection, nothing for `limit`.
fn wait_for_reply(
    stream: &mut dyn FileStream,
    db: &Store,
    transfer_id: &str,
    cancel_rx: &Receiver<CancelReason>,
    crash_rx: &Receiver<()>,
    limit: Duration,
) -> Result<Option<FileMessage>> {
    let start = std::time::Instant::now();
    loop {
        if let Ok(reason) = cancel_rx.try_recv() {
            info!("Outgoing transfer {} cancelled by user", transfer_id);
            let _ = stream.write_message(&FileMessage::Cancel {
                transfer_id: transfer_id.to_string(),
            });
            thread::sleep(Duration::from_millis(50));
            return stop_transfer(db, transfer_id, reason).map(|_| None);
        }
        if crash_rx.try_recv().is_ok() {
            error!("Outgoing transfer {} SIMULATED CRASH", transfer_id);
            return Err(anyhow!("SIMULATED_CRASH"));
        }
        match stream.read_message_timeout(ACK_STEP) {
            Ok(FileMessage::Error(e)) => return Err(anyhow!("Receiver error: {}", e.reason)),
            Ok(FileMessage::Cancel { .. }) => {
                return stop_transfer(db, transfer_id, CANCELLED_BY_PEER).map(|_| None)
            }
            Ok(reply) => return Ok(Some(reply)),
            Err(e)
                if e.to_string().to_lowercase().contains("timeout")
                    || e.to_string().to_lowercase().contains("timed out")
                    || e.to_string()
                        .to_lowercase()
                        .contains("deadline has elapsed") =>
            {
                if start.elapsed() >= limit {
                    error!("Outgoing transfer {} timed out", transfer_id);
                    return Err(anyhow!("Transfer timed out"));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn handle_outgoing_transfer_inner(
    stream: &mut dyn FileStream,
    db: Arc<Store>,
    transfer_id: String,
    manager: Arc<FileTransferManager>,
    cancel_rx: Receiver<CancelReason>,
    crash_rx: Receiver<()>,
) -> Result<()> {
    info!("handle_outgoing_transfer_inner started for {}", transfer_id);
    let record = db
        .get_transfer(&transfer_id)?
        .ok_or_else(|| anyhow!("Transfer not found in DB"))?;
    let is_benchmark = transfer_id == BENCHMARK_ID;

    if !valid_sizes(record.total_bytes as u64, record.chunk_size as u32) {
        return Err(anyhow!("Invalid file or chunk size"));
    }

    let mut file_opt = if !is_benchmark {
        let file_path = PathBuf::from(&record.file_path);
        Some(File::open(&file_path)?)
    } else {
        None
    };

    let chunk_plan = compute_chunk_plan(record.total_bytes as u64, record.chunk_size as u32);
    let db_chunks: Vec<(u32, String, u64, u32)> = chunk_plan
        .iter()
        .map(|c| (c.index, String::new(), c.offset, c.length))
        .collect();
    db.insert_chunks_batch(&transfer_id, &db_chunks)?;

    let sender_label = db
        .get_state("device_name")
        .unwrap_or(None)
        .unwrap_or_else(|| "This Device".to_string());
    info!(
        "Sending TransferRequest for {} with sender_label '{}'",
        transfer_id, sender_label
    );
    stream.write_message(&FileMessage::Request(TransferRequest {
        transfer_id: transfer_id.clone(),
        file_name: record.file_name.clone(),
        total_bytes: record.total_bytes as u64,
        chunk_size: record.chunk_size as u32,
        file_hash: record.file_hash.clone(),
        sender_label,
    }))?;
    db.update_transfer_status(&transfer_id, "awaiting_acceptance")?;

    info!("Waiting for Acceptance message for {}...", transfer_id);
    let acceptance = match stream.read_message_timeout(Duration::from_secs(120))? {
        FileMessage::Acceptance(a) => a,
        FileMessage::Error(e) => return Err(anyhow!("Receiver error: {}", e.reason)),
        _ => return Err(anyhow!("Unexpected message while waiting for acceptance")),
    };

    if !acceptance.accepted {
        db.update_transfer_status(&transfer_id, "declined")?;
        return Ok(());
    }

    let resume_from = acceptance.resume_from;
    let missing_chunks_set: Option<std::collections::HashSet<u32>> = acceptance
        .missing_chunks
        .map(|list| list.into_iter().collect());

    db.update_bytes_confirmed(&transfer_id, resume_from)?;
    db.update_transfer_status(&transfer_id, "in_progress")?;
    let _ = manager.progress_tx.send(ProgressEvent::Started {
        transfer_id: transfer_id.clone(),
        file_name: record.file_name.clone(),
        total_bytes: record.total_bytes as u64,
        is_outgoing: true,
    });

    let max_pending_acks: usize = 50;
    let mut pending_acks: usize = 0;

    for chunk_meta in chunk_plan {
        if let Ok(reason) = cancel_rx.try_recv() {
            info!("Outgoing transfer {} cancelled by user", transfer_id);
            let _ = stream.write_message(&FileMessage::Cancel {
                transfer_id: transfer_id.clone(),
            });
            thread::sleep(Duration::from_millis(50));
            return stop_transfer(&db, &transfer_id, reason);
        }
        if crash_rx.try_recv().is_ok() {
            error!("Outgoing transfer {} SIMULATED CRASH", transfer_id);
            return Err(anyhow!("SIMULATED_CRASH"));
        }

        // Selective Resume Logic
        if let Some(ref missing) = missing_chunks_set {
            if !missing.contains(&chunk_meta.index) {
                continue;
            }
        } else {
            if chunk_meta.offset + chunk_meta.length as u64 <= resume_from {
                continue;
            }
        }

        while pending_acks >= max_pending_acks {
            let Some(reply) = wait_for_reply(
                stream,
                &db,
                &transfer_id,
                &cancel_rx,
                &crash_rx,
                ACK_TIMEOUT,
            )?
            else {
                return Ok(());
            };
            if let FileMessage::Ack(a) = reply {
                pending_acks = pending_acks.saturating_sub(1);
                db.update_bytes_confirmed(&transfer_id, a.bytes_confirmed)?;
                let _ = manager.progress_tx.send(ProgressEvent::Progress {
                    transfer_id: transfer_id.clone(),
                    bytes_confirmed: a.bytes_confirmed,
                    total_bytes: record.total_bytes as u64,
                });
            }
        }

        let chunk_data = if is_benchmark {
            generate_benchmark_chunk(chunk_meta.index, chunk_meta.length)
        } else {
            let mut data = vec![0u8; chunk_meta.length as usize];
            let file = file_opt.as_mut().unwrap();
            file.seek(SeekFrom::Start(chunk_meta.offset))?;
            file.read_exact(&mut data)?;
            data
        };

        let chunk_hash = blake3::hash(&chunk_data).to_hex().to_string();
        stream.write_message(&FileMessage::Chunk(ChunkFrame {
            transfer_id: transfer_id.clone(),
            chunk_index: chunk_meta.index,
            byte_offset: chunk_meta.offset,
            data: chunk_data,
            chunk_hash,
        }))?;
        pending_acks += 1;

        manager.check_crash_trigger(&transfer_id, chunk_meta.offset + chunk_meta.length as u64);
    }

    while pending_acks > 0 {
        let Some(reply) = wait_for_reply(
            stream,
            &db,
            &transfer_id,
            &cancel_rx,
            &crash_rx,
            ACK_TIMEOUT,
        )?
        else {
            return Ok(());
        };
        if let FileMessage::Ack(a) = reply {
            pending_acks = pending_acks.saturating_sub(1);
            db.update_bytes_confirmed(&transfer_id, a.bytes_confirmed)?;
            let _ = manager.progress_tx.send(ProgressEvent::Progress {
                transfer_id: transfer_id.clone(),
                bytes_confirmed: a.bytes_confirmed,
                total_bytes: record.total_bytes as u64,
            });
        }
    }

    stream.write_message(&FileMessage::Complete(TransferComplete {
        transfer_id: transfer_id.clone(),
        file_hash: record.file_hash.clone(),
    }))?;
    let limit = final_ack_timeout(record.total_bytes as u64);
    let Some(reply) = wait_for_reply(stream, &db, &transfer_id, &cancel_rx, &crash_rx, limit)?
    else {
        return Ok(());
    };
    match reply {
        FileMessage::Ack(_) => {
            db.update_transfer_status(&transfer_id, "complete")?;
            let _ = manager.progress_tx.send(ProgressEvent::Complete {
                transfer_id,
                dest_path: if is_benchmark {
                    PathBuf::from("/dev/null")
                } else {
                    PathBuf::from(&record.file_path)
                },
            });
        }
        _ => return Err(anyhow!("Unexpected final message")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::thread;
    use tempfile::tempdir;
    use uuid::Uuid;

    struct MockFileStream {
        tx: Sender<FileMessage>,
        rx: Receiver<FileMessage>,
    }

    fn wait_and_handle_decision(manager: &FileTransferManager, transfer_id: &str, accepted: bool) {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if manager.pending_decisions.lock().contains_key(transfer_id) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        manager.handle_decision(transfer_id, accepted);
    }

    impl FileStream for MockFileStream {
        fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
            match msg {
                FileMessage::Chunk(chunk) => {
                    info!(
                        "MockFileStream: writing message Chunk(transfer_id: {}, chunk_index: {}, byte_offset: {}, data_len: {})",
                        chunk.transfer_id, chunk.chunk_index, chunk.byte_offset, chunk.data.len()
                    );
                }
                other => {
                    info!("MockFileStream: writing message {:?}", other);
                }
            }
            self.tx
                .send(msg.clone())
                .map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message(&mut self) -> Result<FileMessage> {
            self.rx.recv().map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
            self.rx.recv_timeout(timeout).map_err(|e| match e {
                flume::RecvTimeoutError::Timeout => anyhow!("Read timeout"),
                flume::RecvTimeoutError::Disconnected => anyhow!("Worker closed: Disconnected"),
            })
        }
    }

    #[test]
    fn test_file_transfer_small_file_end_to_end() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("test.bin");
        let file_content = b"hello cdus file transfer";
        std::fs::write(&file_path, file_content)?;
        let file_hash = blake3::hash(file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "test.bin",
            file_content.len() as u64,
            1024,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, true);
        sender_thread.join().unwrap()?;
        receiver_thread.join().unwrap()?;
        let dest_path = dir2.path().join("test.bin");
        assert!(dest_path.exists());
        let received_content = std::fs::read(dest_path)?;
        assert_eq!(received_content, file_content);
        assert_eq!(
            store1.get_transfer(&transfer_id)?.unwrap().status,
            "complete"
        );
        assert_eq!(
            store2.get_transfer(&transfer_id)?.unwrap().status,
            "complete"
        );
        Ok(())
    }

    #[test]
    fn test_file_transfer_large_file_end_to_end() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("large_test.bin");
        let mut file_content = vec![0u8; 5 * 1024 * 1024];
        rand::Rng::fill(&mut rand::thread_rng(), &mut file_content[..]);
        std::fs::write(&file_path, &file_content)?;
        let file_hash = blake3::hash(&file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "large_test.bin",
            file_content.len() as u64,
            262144,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, true);
        sender_thread.join().unwrap()?;
        receiver_thread.join().unwrap()?;
        let dest_path = dir2.path().join("large_test.bin");
        assert!(dest_path.exists());
        let received_content = std::fs::read(dest_path)?;
        assert_eq!(received_content, file_content);
        Ok(())
    }

    #[test]
    fn test_file_transfer_resume_from_offset() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("resume_test.bin");
        let file_content = b"first part content AND second part content";
        std::fs::write(&file_path, file_content)?;
        let file_hash = blake3::hash(file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let transfer_id = Uuid::new_v4().to_string();
        let dest_path = dir2.path().join("resume_test.bin");
        let part_path = part_path(dir2.path(), &transfer_id);
        let first_part = b"first part content ";
        std::fs::write(&part_path, first_part)?;
        store2.create_transfer(
            &transfer_id,
            "incoming",
            "peer-1",
            &dest_path.to_string_lossy(),
            "resume_test.bin",
            file_content.len() as u64,
            10,
            &file_hash,
        )?;
        store2.update_bytes_confirmed(&transfer_id, first_part.len() as u64)?;
        store2.update_transfer_status(&transfer_id, "paused")?;
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "resume_test.bin",
            file_content.len() as u64,
            10,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, true);
        sender_thread.join().unwrap()?;
        receiver_thread.join().unwrap()?;
        assert!(dest_path.exists());
        let received_content = std::fs::read(dest_path)?;
        assert_eq!(received_content, file_content);
        Ok(())
    }

    #[test]
    fn test_file_transfer_hard_crash_and_resume() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("crash_test.bin");
        let mut file_content = vec![0u8; 1024 * 1024]; // 1MB
        rand::Rng::fill(&mut rand::thread_rng(), &mut file_content[..]);
        std::fs::write(&file_path, &file_content)?;
        let file_hash = blake3::hash(&file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let transfer_id = Uuid::new_v4().to_string();

        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "crash_test.bin",
            file_content.len() as u64,
            262144,
            &file_hash,
        )?;

        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));

        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();

        // Custom stream that crashes after sending the first chunk
        struct CrashingStream {
            tx: Sender<FileMessage>,
            rx: Receiver<FileMessage>,
            manager: Arc<FileTransferManager>,
            transfer_id: String,
        }
        impl FileStream for CrashingStream {
            fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
                let res = self
                    .tx
                    .send(msg.clone())
                    .map_err(|_| anyhow!("Stream closed"));
                if let FileMessage::Chunk(c) = msg {
                    if c.chunk_index == 1 {
                        // crash after first chunk
                        self.manager.simulate_crash(&self.transfer_id);
                    }
                }
                res
            }
            fn read_message(&mut self) -> Result<FileMessage> {
                self.rx.recv().map_err(|_| anyhow!("Stream closed"))
            }
            fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
                self.rx.recv_timeout(timeout).map_err(|e| match e {
                    flume::RecvTimeoutError::Timeout => anyhow!("Read timeout"),
                    flume::RecvTimeoutError::Disconnected => anyhow!("Worker closed: Disconnected"),
                })
            }
        }

        let stream1 = Box::new(CrashingStream {
            tx: tx1,
            rx: rx2,
            manager: Arc::clone(&manager1),
            transfer_id: transfer_id.clone(),
        });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });

        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });

        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });

        wait_and_handle_decision(&manager2, &transfer_id, true);

        // Sender should error with SIMULATED_CRASH
        let res = sender_thread.join().unwrap();
        assert!(res.is_err());
        assert_eq!(res.unwrap_err().to_string(), "SIMULATED_CRASH");

        // Receiver should error due to timeout or remote drop
        let _ = receiver_thread.join().unwrap();

        // Give time for state to be saved
        thread::sleep(Duration::from_millis(200));

        // Now resume
        let (tx3, rx3) = flume::unbounded();
        let (tx4, rx4) = flume::unbounded();
        let stream3 = Box::new(MockFileStream { tx: tx3, rx: rx4 });
        let stream4 = Box::new(MockFileStream { tx: tx4, rx: rx3 });

        let t_id_clone2 = transfer_id.clone();
        let store1_c2 = Arc::clone(&store1);
        let manager1_c2 = Arc::clone(&manager1);
        let sender_thread2 = thread::spawn(move || {
            handle_outgoing_transfer(stream3, store1_c2, t_id_clone2, manager1_c2)
        });

        let store2_c2 = Arc::clone(&store2);
        let manager2_c2 = Arc::clone(&manager2);
        let download_dir2 = dir2.path().to_path_buf();
        let receiver_thread2 = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream4,
                store2_c2,
                download_dir2,
                flume::unbounded().0,
                manager2_c2,
                "peer-1".to_string(),
            )
        });

        wait_and_handle_decision(&manager2, &transfer_id, true);

        sender_thread2.join().unwrap()?;
        receiver_thread2.join().unwrap()?;

        let dest_path = dir2.path().join("crash_test.bin");
        assert!(dest_path.exists());
        let received_content = std::fs::read(dest_path)?;
        assert_eq!(received_content, file_content);

        Ok(())
    }

    struct CorruptFileStream {
        tx: Sender<FileMessage>,
        rx: Receiver<FileMessage>,
        corrupt_index: u32,
    }
    impl FileStream for CorruptFileStream {
        fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
            let mut final_msg = msg.clone();
            if let FileMessage::Chunk(ref mut chunk) = final_msg {
                if chunk.chunk_index == self.corrupt_index && !chunk.chunk_hash.is_empty() {
                    chunk.chunk_hash = "corrupted-hash".to_string();
                }
            }
            self.tx
                .send(final_msg)
                .map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message(&mut self) -> Result<FileMessage> {
            self.rx.recv().map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
            self.rx.recv_timeout(timeout).map_err(|e| match e {
                flume::RecvTimeoutError::Timeout => anyhow!("Read timeout"),
                flume::RecvTimeoutError::Disconnected => anyhow!("Worker closed: Disconnected"),
            })
        }
    }

    #[test]
    fn test_file_transfer_chunk_hash_mismatch_aborts() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("corrupt_test.bin");
        let file_content = b"content to be corrupted";
        std::fs::write(&file_path, file_content)?;
        let file_hash = blake3::hash(file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(CorruptFileStream {
            tx: tx1,
            rx: rx2,
            corrupt_index: 0,
        });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "corrupt_test.bin",
            file_content.len() as u64,
            1024,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, true);
        let s_res = sender_thread.join().unwrap();
        assert!(s_res.is_err());
        let r_res = receiver_thread.join().unwrap();
        assert!(r_res.is_err());
        assert!(r_res
            .unwrap_err()
            .to_string()
            .contains("Chunk hash mismatch"));
        assert_eq!(store2.get_transfer(&transfer_id)?.unwrap().status, "failed");
        Ok(())
    }

    struct FinalHashCorruptStream {
        tx: Sender<FileMessage>,
        rx: Receiver<FileMessage>,
    }
    impl FileStream for FinalHashCorruptStream {
        fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
            let mut final_msg = msg.clone();
            if let FileMessage::Complete(ref mut complete) = final_msg {
                complete.file_hash = "wrong-final-hash".to_string();
            }
            self.tx
                .send(final_msg)
                .map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message(&mut self) -> Result<FileMessage> {
            self.rx.recv().map_err(|_| anyhow!("Stream closed"))
        }
        fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
            self.rx.recv_timeout(timeout).map_err(|e| match e {
                flume::RecvTimeoutError::Timeout => anyhow!("Read timeout"),
                flume::RecvTimeoutError::Disconnected => anyhow!("Worker closed: Disconnected"),
            })
        }
    }

    #[test]
    fn test_file_transfer_whole_file_hash_mismatch_deletes_part() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("final_corrupt.bin");
        let file_content = b"content for final hash mismatch";
        std::fs::write(&file_path, file_content)?;
        let file_hash = blake3::hash(file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(FinalHashCorruptStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "final_corrupt.bin",
            file_content.len() as u64,
            1024,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, true);
        let _ = sender_thread.join().unwrap();
        let r_res = receiver_thread.join().unwrap();
        assert!(r_res.is_err());
        assert!(r_res
            .unwrap_err()
            .to_string()
            .contains("Whole file hash mismatch"));
        assert_eq!(store2.get_transfer(&transfer_id)?.unwrap().status, "failed");
        let dest_path = dir2.path().join("final_corrupt.bin");
        let part_path = part_path(dir2.path(), &transfer_id);
        assert!(!part_path.exists());
        assert!(!dest_path.exists());
        Ok(())
    }

    /// Runs `before_complete` just before the receiver sees the final message.
    struct HookStream<F: FnMut()> {
        inner: MockFileStream,
        before_complete: F,
    }

    impl<F: FnMut()> FileStream for HookStream<F> {
        fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
            self.inner.write_message(msg)
        }
        fn read_message(&mut self) -> Result<FileMessage> {
            self.inner.read_message()
        }
        fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
            let msg = self.inner.read_message_timeout(timeout)?;
            if matches!(msg, FileMessage::Complete(_)) {
                (self.before_complete)();
            }
            Ok(msg)
        }
    }

    fn receive(
        name: &str,
        dir2: &Path,
        before_complete: impl FnMut() + Send + 'static,
    ) -> Result<()> {
        let dir1 = tempdir()?;
        let db = tempdir()?;
        let source = dir1.path().join(name);
        let content = b"new content";
        std::fs::write(&source, content)?;
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(db.path())?);
        let id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &id,
            "outgoing",
            "peer-2",
            &source.to_string_lossy(),
            name,
            content.len() as u64,
            1024,
            &blake3::hash(content).to_hex(),
        )?;
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(HookStream {
            inner: MockFileStream { tx: tx2, rx: rx1 },
            before_complete,
        });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let (incoming_tx, _incoming_rx) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(store1.clone(), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(store2.clone(), prog_tx2));
        let (id1, m1) = (id.clone(), manager1.clone());
        let sender = thread::spawn(move || handle_outgoing_transfer(stream1, store1, id1, m1));
        let (m2, dir) = (manager2.clone(), dir2.to_path_buf());
        let receiver = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2,
                dir,
                incoming_tx,
                m2,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &id, true);
        receiver.join().unwrap()?;
        sender.join().unwrap()
    }

    #[test]
    fn test_another_transfers_partial_file_is_left_alone() -> Result<()> {
        let dir = tempdir()?;
        // What an unfinished "a.pdf" used to leave behind.
        let other = dir.path().join("a.cdus.part");
        std::fs::write(&other, b"a different file, still arriving")?;

        receive("a.txt", dir.path(), || {})?;

        assert_eq!(std::fs::read(dir.path().join("a.txt"))?, b"new content");
        assert_eq!(std::fs::read(other)?, b"a different file, still arriving");
        Ok(())
    }

    #[test]
    fn test_file_that_appears_during_transfer_is_not_overwritten() -> Result<()> {
        let dir = tempdir()?;
        let taken = dir.path().join("a.txt");
        let taken2 = taken.clone();

        receive("a.txt", dir.path(), move || {
            std::fs::write(&taken2, b"finished first").unwrap()
        })?;

        assert_eq!(std::fs::read(taken)?, b"finished first");
        assert_eq!(std::fs::read(dir.path().join("a (1).txt"))?, b"new content");
        Ok(())
    }

    #[test]
    fn test_file_transfer_decline_writes_nothing() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("decline_test.bin");
        std::fs::write(&file_path, b"some content")?;
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, _prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "decline_test.bin",
            12,
            1024,
            "fake-hash",
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_c = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_c)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_c = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_c,
                "peer-1".to_string(),
            )
        });
        wait_and_handle_decision(&manager2, &transfer_id, false);
        let s_res = sender_thread.join().unwrap();
        assert!(s_res.is_ok());
        let r_res = receiver_thread.join().unwrap();
        assert!(r_res.is_ok());
        assert_eq!(
            store1.get_transfer(&transfer_id)?.unwrap().status,
            "declined"
        );
        assert_eq!(
            store2.get_transfer(&transfer_id)?.unwrap().status,
            "declined"
        );
        let dest_path = dir2.path().join("decline_test.bin");
        let part_path = part_path(dir2.path(), &transfer_id);
        assert!(!part_path.exists());
        assert!(!dest_path.exists());
        Ok(())
    }

    #[test]
    fn test_file_transfer_cancel_mid_send() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        info!("Starting test_file_transfer_cancel_mid_send");
        let dir1 = tempdir()?;
        let dir2 = tempdir()?;
        let file_path = dir1.path().join("cancel_test.bin");
        let file_content = vec![0u8; 5 * 1024 * 1024];
        std::fs::write(&file_path, &file_content)?;
        let file_hash = blake3::hash(&file_content).to_hex().to_string();
        let store1 = Arc::new(Store::init(dir1.path())?);
        let store2 = Arc::new(Store::init(dir2.path())?);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
        let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (prog_tx1, _prog_rx1) = flume::unbounded();
        let (prog_tx2, prog_rx2) = flume::unbounded();
        let manager1 = Arc::new(FileTransferManager::new(Arc::clone(&store1), prog_tx1));
        let manager2 = Arc::new(FileTransferManager::new(Arc::clone(&store2), prog_tx2));
        let transfer_id = Uuid::new_v4().to_string();
        store1.create_transfer(
            &transfer_id,
            "outgoing",
            "peer-2",
            &file_path.to_string_lossy(),
            "cancel_test.bin",
            file_content.len() as u64,
            262144,
            &file_hash,
        )?;
        let t_id_clone = transfer_id.clone();
        let store1_c = Arc::clone(&store1);
        let manager1_clone = Arc::clone(&manager1);
        let sender_thread = thread::spawn(move || {
            handle_outgoing_transfer(stream1, store1_c, t_id_clone, manager1_clone)
        });
        let store2_c = Arc::clone(&store2);
        let manager2_clone = Arc::clone(&manager2);
        let download_dir = dir2.path().to_path_buf();
        let receiver_thread = thread::spawn(move || {
            handle_incoming_transfer_with_manager(
                stream2,
                store2_c,
                download_dir,
                flume::unbounded().0,
                manager2_clone,
                "peer-1".to_string(),
            )
        });
        let mut ready = false;
        while let Ok(event) = prog_rx2.recv_timeout(Duration::from_secs(5)) {
            if let ProgressEvent::IncomingRequest { .. } = event {
                ready = true;
                break;
            }
        }
        assert!(ready, "Receiver never notified IncomingRequest");
        manager2.handle_decision(&transfer_id, true);
        let mut progress_seen = false;
        while let Ok(event) = prog_rx2.recv_timeout(Duration::from_secs(5)) {
            if let ProgressEvent::Progress { .. } = event {
                progress_seen = true;
                break;
            }
        }
        assert!(progress_seen, "Never saw any progress before cancel");
        manager1.cancel_transfer(&transfer_id);
        let s_res = sender_thread.join().unwrap();
        let r_res = receiver_thread.join().unwrap();
        println!("Sender result: {:?}", s_res);
        println!("Receiver result: {:?}", r_res);
        assert_eq!(store1.get_transfer(&transfer_id)?.unwrap().status, "paused");
        let r_status = store2.get_transfer(&transfer_id)?.unwrap().status;
        println!("Actual receiver status: {}", r_status);
        assert!(r_status == "paused" || r_status == "failed");
        Ok(())
    }

    #[test]
    fn test_file_transfer_filename_collision() -> Result<()> {
        let dir = tempdir()?;
        let download_dir = dir.path().to_path_buf();
        let file_name = "test.txt";

        // Create existing file
        std::fs::write(download_dir.join(file_name), "existing")?;

        let path = safe_destination_path(&download_dir, file_name)?;
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "test (1).txt");

        // Create another existing file
        std::fs::write(download_dir.join("test (1).txt"), "existing 2")?;
        let path2 = safe_destination_path(&download_dir, file_name)?;
        assert_eq!(path2.file_name().unwrap().to_str().unwrap(), "test (2).txt");

        Ok(())
    }

    #[test]
    fn test_stale_transfer_cleanup() -> Result<()> {
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);

        let transfer_id = "stale-id".to_string();
        // Create a record that is 8 days old
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let eight_days_ago = now - (8 * 24 * 60 * 60 * 1000);

        {
            let conn = store.state_conn.lock();
            conn.execute(
                "INSERT INTO file_transfers (transfer_id, direction, peer_node_id, file_path, file_name, total_bytes, chunk_size, file_hash, status, created_at, updated_at)
                 VALUES (?1, 'incoming', 'peer', '/some/path/file.txt', 'file.txt', 100, 1024, 'hash', 'paused', ?2, ?2)",
                (&transfer_id, eight_days_ago),
            )?;
        }

        // Create dummy .part file in temp dir
        let real_path = dir.path().join("stale.txt");
        let real_part_path = part_path(dir.path(), &transfer_id);
        std::fs::write(&real_part_path, "partial data")?;

        {
            let conn = store.state_conn.lock();
            conn.execute(
                "UPDATE file_transfers SET file_path = ?1 WHERE transfer_id = ?2",
                (real_path.to_string_lossy(), &transfer_id),
            )?;
        }

        cleanup_stale_transfers(&store)?;

        assert_eq!(store.get_transfer(&transfer_id)?.unwrap().status, "failed");
        assert!(!real_part_path.exists());

        Ok(())
    }

    #[test]
    fn test_file_transfer_concurrent_four_transfers() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        let receiver_dir = tempdir()?;
        let receiver_store = Arc::new(Store::init(receiver_dir.path())?);
        let (receiver_manager, _seen) = self::manager(&receiver_store);
        let (prog_tx, _prog_rx) = flume::unbounded();
        let manager = Arc::new(FileTransferManager::new(Arc::clone(&store), prog_tx));

        let mut handles = Vec::new();

        for i in 0..4 {
            let store_c = Arc::clone(&store);
            let r_store = Arc::clone(&receiver_store);
            let r_manager = Arc::clone(&receiver_manager);
            let manager_c = Arc::clone(&manager);
            let h = thread::spawn(move || {
                let dir_c = tempdir().unwrap();
                let transfer_id = format!("transfer-{}", i);
                let file_content = format!("content {}", i);
                let file_path = dir_c.path().join("test.bin");
                std::fs::write(&file_path, &file_content).unwrap();
                let file_hash = blake3::hash(file_content.as_bytes()).to_hex().to_string();

                store_c
                    .create_transfer(
                        &transfer_id,
                        "outgoing",
                        "peer",
                        &file_path.to_string_lossy(),
                        "test.bin",
                        file_content.len() as u64,
                        1024,
                        &file_hash,
                    )
                    .unwrap();

                let (tx1, rx1) = flume::unbounded();
                let (tx2, rx2) = flume::unbounded();
                let stream1 = Box::new(MockFileStream { tx: tx1, rx: rx2 });
                let stream2 = Box::new(MockFileStream { tx: tx2, rx: rx1 });

                let s_id = transfer_id.clone();
                let s_store = Arc::clone(&store_c);
                let s_manager = Arc::clone(&manager_c);
                let sender = thread::spawn(move || {
                    handle_outgoing_transfer(stream1, s_store, s_id, s_manager)
                });

                let accepting = Arc::clone(&r_manager);
                let r_dir = dir_c.path().to_path_buf();
                let receiver = thread::spawn(move || {
                    handle_incoming_transfer_with_manager(
                        stream2,
                        r_store,
                        r_dir,
                        flume::unbounded().0,
                        r_manager,
                        "peer".to_string(),
                    )
                });

                wait_and_handle_decision(&accepting, &transfer_id, true);

                sender.join().unwrap().unwrap();
                receiver.join().unwrap().unwrap();
            });
            handles.push(h);
        }

        for h in handles {
            h.join().unwrap();
        }

        Ok(())
    }

    #[test]
    fn test_file_transfer_fifth_transfer_queued() -> Result<()> {
        let _ = tracing_subscriber::fmt::try_init();
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        let (prog_tx, _prog_rx) = flume::unbounded();
        let _manager = Arc::new(FileTransferManager::new(Arc::clone(&store), prog_tx));

        let pool = threadpool::ThreadPool::new(4);
        let (start_tx, start_rx) = flume::unbounded();
        let started_count = Arc::new(Mutex::new(0));

        for i in 0..5 {
            let start_tx_c = start_tx.clone();
            let started_count_c = Arc::clone(&started_count);

            pool.execute(move || {
                {
                    let mut count = started_count_c.lock();
                    *count += 1;
                    info!("Transfer {} started (total active: {})", i, *count);
                }
                let _ = start_tx_c.send(i);

                // Simulate a very slow transfer start
                thread::sleep(Duration::from_millis(500));

                {
                    let mut count = started_count_c.lock();
                    *count -= 1;
                }
            });
        }

        // Wait for first 4 to signal start
        for _ in 0..4 {
            start_rx.recv_timeout(Duration::from_secs(1))?;
        }

        // 5th should NOT have started yet
        assert!(
            start_rx.try_recv().is_err(),
            "5th transfer should be queued"
        );
        assert_eq!(*started_count.lock(), 4);

        // Wait for one to finish
        thread::sleep(Duration::from_millis(600));

        // 5th should now start
        let _ = start_rx.recv_timeout(Duration::from_secs(1))?;

        pool.join();
        Ok(())
    }

    #[test]
    fn test_hash_file() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("test.bin");
        let mut file = File::create(&path)?;
        file.write_all(b"hello world")?;
        let hash = hash_file(&path)?;
        let expected = blake3::hash(b"hello world").to_hex().to_string();
        assert_eq!(hash, expected);
        Ok(())
    }

    #[test]
    fn test_compute_chunk_plan() {
        let chunks = compute_chunk_plan(1000, 256);
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0].offset, 0);
        assert_eq!(chunks[0].length, 256);
        assert_eq!(chunks[3].offset, 256 * 3);
        assert_eq!(chunks[3].length, 1000 - 256 * 3);
    }

    #[test]
    fn test_safe_destination_path() -> Result<()> {
        let dir = tempdir()?;
        let path = safe_destination_path(dir.path(), "../../../etc/passwd")?;
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "etcpasswd");
        File::create(dir.path().join("test.txt"))?;
        let path2 = safe_destination_path(dir.path(), "test.txt")?;
        assert_eq!(path2.file_name().unwrap().to_str().unwrap(), "test (1).txt");
        Ok(())
    }

    /// Loses the connection after `left` chunks and records every chunk sent.
    struct DroppingStream {
        inner: Option<MockFileStream>,
        left: usize,
        sent: Arc<Mutex<Vec<u32>>>,
    }

    impl DroppingStream {
        fn inner(&mut self) -> Result<&mut MockFileStream> {
            self.inner.as_mut().ok_or_else(|| anyhow!("Stream reset"))
        }
    }

    impl FileStream for DroppingStream {
        fn write_message(&mut self, msg: &FileMessage) -> Result<()> {
            if let FileMessage::Chunk(c) = msg {
                if self.left == 0 {
                    self.inner = None;
                } else {
                    self.left -= 1;
                    self.sent.lock().push(c.chunk_index);
                }
            }
            self.inner()?.write_message(msg)
        }
        fn read_message(&mut self) -> Result<FileMessage> {
            self.inner()?.read_message()
        }
        fn read_message_timeout(&mut self, timeout: Duration) -> Result<FileMessage> {
            self.inner()?.read_message_timeout(timeout)
        }
    }

    /// Two devices and one 10-chunk file on its way from the first to the second.
    struct Pair {
        dirs: [tempfile::TempDir; 2],
        stores: [Arc<Store>; 2],
        id: String,
        content: Vec<u8>,
    }

    impl Pair {
        fn new() -> Result<Self> {
            let dirs = [tempdir()?, tempdir()?];
            let stores = [
                Arc::new(Store::init(dirs[0].path())?),
                Arc::new(Store::init(dirs[1].path())?),
            ];
            let content: Vec<u8> = (0..1000u32).map(|i| (i / 7) as u8).collect();
            let source = dirs[0].path().join("f.bin");
            std::fs::write(&source, &content)?;
            let id = Uuid::new_v4().to_string();
            stores[0].create_transfer(
                &id,
                "outgoing",
                "peer-2",
                &source.to_string_lossy(),
                "f.bin",
                content.len() as u64,
                100,
                &blake3::hash(&content).to_hex(),
            )?;
            Ok(Self {
                dirs,
                stores,
                id,
                content,
            })
        }

        fn statuses(&self) -> [String; 2] {
            [0, 1].map(|i| {
                let record = self.stores[i].get_transfer(&self.id).unwrap();
                record.map(|t| t.status).unwrap_or_default()
            })
        }

        /// Runs the transfer, losing the connection after `chunks`. Returns the chunks
        /// sent and whether each side reported a failure to its UI.
        fn run(&self, chunks: usize, from: &str) -> (Vec<u32>, [bool; 2]) {
            let (tx1, rx1) = flume::unbounded();
            let (tx2, rx2) = flume::unbounded();
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sender_stream = Box::new(DroppingStream {
                inner: Some(MockFileStream { tx: tx1, rx: rx2 }),
                left: chunks,
                sent: sent.clone(),
            });
            let receiver_stream = Box::new(MockFileStream { tx: tx2, rx: rx1 });
            let (events1, seen1) = flume::unbounded();
            let (events2, seen2) = flume::unbounded();
            let manager1 = Arc::new(FileTransferManager::new(self.stores[0].clone(), events1));
            let manager2 = Arc::new(FileTransferManager::new(self.stores[1].clone(), events2));
            let (store, id) = (self.stores[0].clone(), self.id.clone());
            let sender =
                thread::spawn(move || handle_outgoing_transfer(sender_stream, store, id, manager1));
            let (store, dir, manager, from) = (
                self.stores[1].clone(),
                self.dirs[1].path().to_path_buf(),
                manager2.clone(),
                from.to_string(),
            );
            let receiver = thread::spawn(move || {
                handle_incoming_transfer_with_manager(
                    receiver_stream,
                    store,
                    dir,
                    flume::unbounded().0,
                    manager,
                    from,
                )
            });
            while !receiver.is_finished() {
                if manager2.pending_decisions.lock().contains_key(&self.id) {
                    manager2.handle_decision(&self.id, true);
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _ = (sender.join().unwrap(), receiver.join().unwrap());
            let failed = [seen1, seen2].map(|seen| {
                seen.drain()
                    .any(|e| matches!(e, ProgressEvent::Failed { .. }))
            });
            let sent = sent.lock().clone();
            (sent, failed)
        }
    }

    #[test]
    fn test_dropped_transfer_resumes_with_only_missing_chunks() -> Result<()> {
        let pair = Pair::new()?;
        let (_, failed) = pair.run(5, "peer-1");
        assert_eq!(pair.statuses(), ["paused", "paused"]);
        assert_eq!(failed, [true, true]);

        let missing = pair.stores[1].get_incomplete_chunks(&pair.id)?;
        assert!(!missing.is_empty() && missing.len() < 10);
        let (sent, failed) = pair.run(usize::MAX, "peer-1");
        assert_eq!(sent, missing);
        assert_eq!(failed, [false, false]);
        assert_eq!(pair.statuses(), ["complete", "complete"]);
        assert_eq!(
            std::fs::read(pair.dirs[1].path().join("f.bin"))?,
            pair.content
        );
        Ok(())
    }

    #[test]
    fn test_another_peer_cannot_resume_a_transfer() -> Result<()> {
        let pair = Pair::new()?;
        pair.run(5, "peer-1");
        let part = part_path(pair.dirs[1].path(), &pair.id);
        let before = std::fs::read(&part)?;

        let (sent, _) = pair.run(usize::MAX, "someone-else");
        assert!(sent.is_empty());
        assert_eq!(std::fs::read(&part)?, before);
        assert_eq!(pair.statuses(), ["failed", "paused"]);
        Ok(())
    }

    #[test]
    fn test_restarted_transfer_forgets_chunks_of_the_deleted_part() -> Result<()> {
        let pair = Pair::new()?;
        pair.run(5, "peer-1");
        pair.stores[1].mark_chunk_verified(&pair.id, 7)?;
        std::fs::remove_file(part_path(pair.dirs[1].path(), &pair.id))?;
        pair.run(1, "peer-1");
        pair.run(usize::MAX, "peer-1");
        assert_eq!(pair.statuses(), ["complete", "complete"]);
        Ok(())
    }

    #[test]
    fn test_oversized_frame_is_refused() {
        let read = |mut frame: &[u8]| futures::executor::block_on(read_frame(&mut frame));
        assert_eq!(read(&[0, 0, 0, 2, 7, 8]).unwrap(), [7, 8]);
        let err = read(&[0xff, 0xff, 0xff, 0xff, 1]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    /// The receiving side of a connection to peer "p", and the peer's end of it.
    fn serve(
        manager: &Arc<FileTransferManager>,
        dir: &Path,
    ) -> (MockFileStream, thread::JoinHandle<Result<()>>) {
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let stream = Box::new(MockFileStream { tx: tx2, rx: rx1 });
        let (store, dir, m) = (manager.db.clone(), dir.to_path_buf(), manager.clone());
        let receiver = thread::spawn(move || {
            let progress = flume::unbounded().0;
            handle_incoming_transfer_with_manager(stream, store, dir, progress, m, "p".to_string())
        });
        (MockFileStream { tx: tx1, rx: rx2 }, receiver)
    }

    fn manager(store: &Arc<Store>) -> (Arc<FileTransferManager>, Receiver<ProgressEvent>) {
        let (events, seen) = flume::unbounded();
        (
            Arc::new(FileTransferManager::new(store.clone(), events)),
            seen,
        )
    }

    fn failures(seen: &Receiver<ProgressEvent>) -> Vec<String> {
        seen.drain()
            .filter_map(|e| match e {
                ProgressEvent::Failed { reason, .. } => Some(reason),
                _ => None,
            })
            .collect()
    }

    /// Plays a peer that sends `req`, then `chunk` once accepted. Returns the reply to the
    /// last one and the failures reported to the UI.
    fn send_raw(
        store: &Arc<Store>,
        dir: &Path,
        req: TransferRequest,
        chunk: Option<ChunkFrame>,
    ) -> (FileMessage, Vec<String>) {
        let (manager, seen) = manager(store);
        let (mut peer, receiver) = serve(&manager, dir);
        let id = req.transfer_id.clone();
        peer.write_message(&FileMessage::Request(req)).unwrap();
        if let Some(chunk) = chunk {
            wait_and_handle_decision(&manager, &id, true);
            let accepted = peer.read_message().unwrap();
            assert!(matches!(accepted, FileMessage::Acceptance(_)));
            peer.write_message(&FileMessage::Chunk(chunk)).unwrap();
        }
        let reply = peer.read_message().unwrap();
        assert!(receiver.join().unwrap().is_err());
        (reply, failures(&seen))
    }

    fn chunk(id: &str, chunk_index: u32, byte_offset: u64, len: usize) -> ChunkFrame {
        let data = vec![1u8; len];
        ChunkFrame {
            transfer_id: id.to_string(),
            chunk_index,
            byte_offset,
            chunk_hash: blake3::hash(&data).to_hex().to_string(),
            data,
        }
    }

    fn request(total_bytes: u64, chunk_size: u32) -> TransferRequest {
        TransferRequest {
            transfer_id: Uuid::new_v4().to_string(),
            file_name: "f".to_string(),
            total_bytes,
            chunk_size,
            file_hash: "hash".to_string(),
            sender_label: "peer".to_string(),
        }
    }

    #[test]
    fn test_bad_sizes_are_refused() -> Result<()> {
        assert!(compute_chunk_plan(1000, 0).is_empty());
        assert!(valid_sizes(0, 262144));
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        for (total, chunk_size) in [
            (1000, 0),
            (1000, u32::MAX),
            (1 << 40, 1),
            (u64::MAX, 262144),
        ] {
            let req = request(total, chunk_size);
            let id = req.transfer_id.clone();
            let (reply, _) = send_raw(&store, dir.path(), req, None);
            assert!(matches!(reply, FileMessage::Error(_)));
            assert!(store.get_transfer(&id)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn test_out_of_range_chunks_are_refused() -> Result<()> {
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        // A 250-byte file in chunks of 100: (index, offset, length)
        for (chunk_index, byte_offset, len) in [
            (0, 1 << 40, 100),
            (3, 300, 100),
            (u32::MAX, 0, 100),
            (0, 0, 101),
            (2, 200, 100),
            (1, 0, 100),
        ] {
            let req = request(250, 100);
            let id = req.transfer_id.clone();
            let bad = chunk(&id, chunk_index, byte_offset, len);
            let (reply, failures) = send_raw(&store, dir.path(), req, Some(bad));
            assert_eq!(failures, ["Chunk out of range"]);
            assert!(matches!(reply, FileMessage::Error(_)));
            assert_eq!(store.get_transfer(&id)?.unwrap().status, "failed");
            assert!(!part_path(dir.path(), &id).exists());
        }
        Ok(())
    }

    #[test]
    fn test_deleting_a_paused_transfer_removes_its_part_file() -> Result<()> {
        let pair = Pair::new()?;
        pair.run(5, "peer-1");
        let part = part_path(pair.dirs[1].path(), &pair.id);
        assert!(part.exists());
        pair.stores[1].delete_transfer(&pair.id)?;
        assert!(!part.exists());
        Ok(())
    }

    /// Starts receiving a 250-byte file and gets the first chunk of 100 bytes.
    fn half_received(
        manager: &Arc<FileTransferManager>,
        dir: &Path,
    ) -> (MockFileStream, thread::JoinHandle<Result<()>>, String) {
        let (mut peer, receiver) = serve(manager, dir);
        let req = request(250, 100);
        let id = req.transfer_id.clone();
        peer.write_message(&FileMessage::Request(req)).unwrap();
        wait_and_handle_decision(manager, &id, true);
        peer.read_message().unwrap();
        peer.write_message(&FileMessage::Chunk(chunk(&id, 0, 0, 100)))
            .unwrap();
        assert!(matches!(peer.read_message(), Ok(FileMessage::Ack(_))));
        (peer, receiver, id)
    }

    #[test]
    fn test_failed_transfer_leaves_no_part_file() -> Result<()> {
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        let (manager, seen) = manager(&store);

        // A local error, here in the database, in the middle of the transfer.
        let (mut peer, receiver, id) = half_received(&manager, dir.path());
        assert!(part_path(dir.path(), &id).exists());
        store
            .state_conn
            .lock()
            .execute("ALTER TABLE file_chunks RENAME TO broken", [])?;
        peer.write_message(&FileMessage::Chunk(chunk(&id, 1, 100, 100)))?;
        assert!(receiver.join().unwrap().is_err());
        assert_eq!(store.get_transfer(&id)?.unwrap().status, "failed");
        assert!(!part_path(dir.path(), &id).exists());
        assert_eq!(failures(&seen).len(), 1);
        store
            .state_conn
            .lock()
            .execute("ALTER TABLE broken RENAME TO file_chunks", [])?;

        // An error reported by the sender.
        let (mut peer, receiver, id) = half_received(&manager, dir.path());
        peer.write_message(&FileMessage::Error(TransferError {
            transfer_id: id.clone(),
            reason: "gone".to_string(),
        }))?;
        assert!(receiver.join().unwrap().is_err());
        assert!(!part_path(dir.path(), &id).exists());
        assert_eq!(failures(&seen), ["Remote error: gone"]);

        // What older versions left behind.
        std::fs::write(part_path(dir.path(), &id), "old data")?;
        store.clear_finished_transfers()?;
        assert!(!part_path(dir.path(), &id).exists());
        Ok(())
    }

    #[test]
    fn test_stopped_transfer_is_reported_once_and_stays_resumable() -> Result<()> {
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        let (manager, seen) = manager(&store);
        let stop = |stop: &dyn Fn(&mut MockFileStream, &str)| {
            let (mut peer, receiver, id) = half_received(&manager, dir.path());
            stop(&mut peer, &id);
            // The receiver looks for a cancellation between two messages.
            let _ = peer.write_message(&FileMessage::Chunk(chunk(&id, 1, 100, 100)));
            let _ = receiver.join().unwrap();
            assert_eq!(store.get_transfer(&id).unwrap().unwrap().status, "paused");
            assert!(part_path(dir.path(), &id).exists());
            failures(&seen)
        };
        assert_eq!(
            stop(&|_, _| manager.cancel_all_transfers_for_peer("p")),
            ["Peer disconnected"]
        );
        assert_eq!(
            stop(&|peer, id| {
                let transfer_id = id.to_string();
                peer.write_message(&FileMessage::Cancel { transfer_id })
                    .unwrap();
            }),
            ["Cancelled by the other device"]
        );
        // The user who cancels already knows.
        assert!(stop(&|_, id| manager.cancel_transfer(id)).is_empty());

        // A disconnect while the user is being asked.
        let (mut peer, receiver) = serve(&manager, dir.path());
        let req = request(250, 100);
        let id = req.transfer_id.clone();
        peer.write_message(&FileMessage::Request(req))?;
        while !manager.pending_decisions.lock().contains_key(&id) {
            thread::sleep(Duration::from_millis(5));
        }
        manager.cancel_all_transfers_for_peer("p");
        assert!(receiver.join().unwrap().is_err());
        assert_eq!(failures(&seen), ["Peer disconnected"]);
        Ok(())
    }

    #[test]
    fn test_second_run_does_not_disturb_the_first() -> Result<()> {
        let pair = Pair::new()?;
        let (sender_manager, sender_seen) = manager(&pair.stores[0]);
        let (tx1, rx1) = flume::unbounded();
        let (tx2, rx2) = flume::unbounded();
        let run = |stream| {
            let (store, id) = (pair.stores[0].clone(), pair.id.clone());
            let manager = sender_manager.clone();
            thread::spawn(move || handle_outgoing_transfer(Box::new(stream), store, id, manager))
        };
        let first = run(MockFileStream { tx: tx1, rx: rx2 });
        let request = rx1.recv()?;
        // A double click on "Resume".
        let (tx, _rx) = flume::unbounded();
        let second = run(MockFileStream {
            tx,
            rx: flume::unbounded().1,
        });
        assert!(second.join().unwrap().is_err());
        assert_eq!(pair.statuses()[0], "awaiting_acceptance");
        assert!(failures(&sender_seen).is_empty());

        // The receiver is asked twice too: the first question stays open.
        let dir = pair.dirs[1].path();
        let (manager, seen) = manager(&pair.stores[1]);
        let (mut peer, receiver) = serve(&manager, dir);
        peer.write_message(&request)?;
        while !manager.pending_decisions.lock().contains_key(&pair.id) {
            thread::sleep(Duration::from_millis(5));
        }
        let (mut peer2, receiver2) = serve(&manager, dir);
        peer2.write_message(&request)?;
        assert!(matches!(peer2.read_message()?, FileMessage::Error(_)));
        assert!(receiver2.join().unwrap().is_err());
        assert_eq!(pair.statuses()[1], "pending");
        assert!(failures(&seen).is_empty());

        // The first run goes on to the end.
        manager.handle_decision(&pair.id, true);
        while !receiver.is_finished() {
            while let Ok(message) = peer.rx.try_recv() {
                let _ = tx2.send(message);
            }
            while let Ok(message) = rx1.try_recv() {
                let _ = peer.write_message(&message);
            }
            thread::sleep(Duration::from_millis(1));
        }
        receiver.join().unwrap()?;
        for message in peer.rx.drain() {
            let _ = tx2.send(message);
        }
        first.join().unwrap()?;
        assert_eq!(pair.statuses(), ["complete", "complete"]);
        Ok(())
    }

    #[test]
    fn test_resume_waits_for_the_lost_run_to_end() -> Result<()> {
        let dir = tempdir()?;
        let store = Arc::new(Store::init(dir.path())?);
        let (manager, _seen) = manager(&store);
        let (peer, receiver, id) = half_received(&manager, dir.path());
        let mut req = request(250, 100);
        req.transfer_id = id.clone();
        let (mut peer2, receiver2) = serve(&manager, dir.path());
        peer2.write_message(&FileMessage::Request(req))?;
        thread::sleep(Duration::from_millis(200));
        assert!(!manager.pending_decisions.lock().contains_key(&id));

        // The first receiver notices that its connection is gone.
        drop(peer);
        assert!(receiver.join().unwrap().is_err());
        wait_and_handle_decision(&manager, &id, true);
        match peer2.read_message()? {
            FileMessage::Acceptance(a) => assert_eq!(a.missing_chunks, Some(vec![1, 2])),
            other => panic!("expected an acceptance, got {:?}", other),
        }
        assert_eq!(
            manager.cancel_tokens.lock().keys().collect::<Vec<_>>(),
            [&id]
        );
        drop(peer2);
        assert!(receiver2.join().unwrap().is_err());
        assert_eq!(*manager.active_transfers.lock(), 0);
        Ok(())
    }

    #[test]
    fn test_final_ack_timeout_grows_with_the_file() {
        let secs = |bytes| final_ack_timeout(bytes).as_secs();
        assert_eq!(secs(0), 60);
        assert_eq!(secs(10_000_000_000), 260);
        assert_eq!(secs(u64::MAX), 60 + u64::MAX / 50_000_000);
    }

    #[test]
    fn test_final_wait_can_be_stopped() -> Result<()> {
        // Stops a sender that waits for the final Ack. Returns its result, its status and
        // the failures reported to the UI.
        let stop = |stop: &dyn Fn(&FileTransferManager, &str, MockFileStream)| {
            let pair = Pair::new().unwrap();
            let (manager, seen) = manager(&pair.stores[0]);
            let (tx1, rx1) = flume::unbounded();
            let (tx2, rx2) = flume::unbounded();
            let stream = Box::new(MockFileStream { tx: tx1, rx: rx2 });
            let (store, id, m) = (pair.stores[0].clone(), pair.id.clone(), manager.clone());
            let sender = thread::spawn(move || handle_outgoing_transfer(stream, store, id, m));
            let mut peer = MockFileStream { tx: tx2, rx: rx1 };
            loop {
                let reply = match peer.read_message().unwrap() {
                    FileMessage::Request(_) => FileMessage::Acceptance(TransferAcceptance {
                        transfer_id: pair.id.clone(),
                        accepted: true,
                        resume_from: 0,
                        missing_chunks: None,
                    }),
                    FileMessage::Chunk(chunk) => ack(&pair.id, chunk.chunk_index),
                    _ => break,
                };
                peer.write_message(&reply).unwrap();
            }
            // Let it start waiting.
            thread::sleep(Duration::from_millis(20));
            stop(&manager, &pair.id, peer);
            let start = std::time::Instant::now();
            while !sender.is_finished() {
                assert!(start.elapsed() < Duration::from_secs(3), "still waiting");
                thread::sleep(Duration::from_millis(5));
            }
            let ok = sender.join().unwrap().is_ok();
            (ok, pair.statuses()[0].clone(), failures(&seen))
        };
        let paused = |reason: &str| (false, "paused".to_string(), vec![reason.to_string()]);

        // The user who cancels already knows.
        let by_user = (true, "paused".to_string(), vec![]);
        let result = stop(&|manager, id, mut peer| {
            manager.cancel_transfer(id);
            let told = peer.read_message_timeout(Duration::from_secs(3));
            assert!(matches!(told, Ok(FileMessage::Cancel { .. })), "{told:?}");
        });
        assert_eq!(result, by_user);
        // The same if the peer can no longer be told.
        let result = stop(&|manager, id, peer| {
            drop(peer.rx);
            manager.cancel_transfer(id);
            thread::sleep(ACK_STEP * 2);
        });
        assert_eq!(result, by_user);
        let result = stop(&|manager, _, _peer| {
            manager.cancel_all_transfers_for_peer("peer-2");
            thread::sleep(ACK_STEP * 2);
        });
        assert_eq!(result, paused("Peer disconnected"));
        let result = stop(&|_, id, mut peer| {
            let transfer_id = id.to_string();
            peer.write_message(&FileMessage::Cancel { transfer_id })
                .unwrap();
        });
        assert_eq!(result, paused("Cancelled by the other device"));
        // A lost connection.
        let result = stop(&|_, _, peer| drop(peer));
        assert_eq!(result, paused("Worker closed: Disconnected"));

        // Not stopped at all: a slow receiver still completes.
        let result = stop(&|_, id, mut peer| {
            thread::sleep(ACK_STEP * 3);
            peer.write_message(&ack(id, u32::MAX)).unwrap();
        });
        assert_eq!(result, (true, "complete".to_string(), vec![]));
        Ok(())
    }

    #[test]
    fn test_silent_receiver_counts_as_lost_after_the_limit() -> Result<()> {
        let dir = tempdir()?;
        let store = Store::init(dir.path())?;
        let (tx, rx) = flume::unbounded();
        let mut stream = TrackedStream {
            inner: &mut MockFileStream { tx, rx },
            lost: false,
        };
        let (cancel_rx, crash_rx) = (flume::unbounded().1, flume::unbounded().1);
        let start = std::time::Instant::now();
        let limit = ACK_STEP * 2;
        let res = wait_for_reply(&mut stream, &store, "id", &cancel_rx, &crash_rx, limit);
        assert_eq!(res.unwrap_err().to_string(), "Transfer timed out");
        assert!(stream.lost && start.elapsed() >= limit);
        Ok(())
    }

    fn ack(transfer_id: &str, chunk_index: u32) -> FileMessage {
        FileMessage::Ack(ChunkAck {
            transfer_id: transfer_id.to_string(),
            chunk_index,
            bytes_confirmed: 0,
        })
    }
}
