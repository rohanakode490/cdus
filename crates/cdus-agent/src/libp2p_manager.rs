// `derive(NetworkBehaviour)` emits a call that can never run. An allow on the struct
// does not reach the generated impls, so it covers the file.
#![allow(unreachable_code)]
use crate::file_transfer::FileTransferManager;
use crate::store::Store;
use anyhow::Result;
use async_trait::async_trait;
use cdus_common::{IpcMessage, SyncMessage};
use flume::{Receiver, Sender};
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, StreamExt};
use libp2p::{
    identity, noise, request_response,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux, PeerId,
};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tokio::runtime::Runtime;
use tracing::{error, info, warn};

#[derive(Default, Clone)]
pub struct MessagePackCodec;

async fn read_msg<T>(io: &mut T) -> io::Result<SyncMessage>
where
    T: AsyncRead + Unpin + Send,
{
    let mut len_bytes = [0u8; 4];
    io.read_exact(&mut len_bytes).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;

    if len > MAX_SYNC_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Message of {} bytes is too large", len),
        ));
    }

    // Grows with what arrives, not with what the peer claims.
    let mut data = Vec::new();
    io.take(len as u64).read_to_end(&mut data).await?;
    if data.len() < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }

    SyncMessage::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

async fn write_msg<T>(io: &mut T, msg: SyncMessage) -> io::Result<()>
where
    T: AsyncWrite + Unpin + Send,
{
    let data = msg
        .to_vec()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if data.len() > MAX_SYNC_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Message of {} bytes is too large", data.len()),
        ));
    }
    let len = data.len() as u32;
    io.write_all(&len.to_be_bytes()).await?;
    io.write_all(&data).await?;
    Ok(())
}

#[async_trait]
impl request_response::Codec for MessagePackCodec {
    type Protocol = libp2p::StreamProtocol;
    type Request = SyncMessage;
    type Response = SyncMessage;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_msg(io).await
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_msg(io).await
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_msg(io, request).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_msg(io, response).await
    }
}

#[derive(NetworkBehaviour)]
pub struct CdusBehaviour {
    pub mdns: libp2p::mdns::tokio::Behaviour,
    pub identify: libp2p::identify::Behaviour,
    pub dcutr: libp2p::dcutr::Behaviour,
    pub relay_client: libp2p::relay::client::Behaviour,
    pub request_response: request_response::Behaviour<MessagePackCodec>,
    pub stream: libp2p_stream::Behaviour,
}

use crate::pairing::{dispatch_sync_message, SyncManager, MAX_SYNC_MESSAGE};

#[derive(Debug, Clone)]
pub enum SwarmCommand {
    AddAddress(PeerId, libp2p::Multiaddr),
    Disconnect(PeerId),
}

pub struct Libp2pManager {
    peer_id: PeerId,
    keypair: identity::Keypair,
    runtime: Arc<Runtime>,
    tx: Sender<IpcMessage>,
    request_tx: Sender<(PeerId, SyncMessage)>,
    request_rx: Receiver<(PeerId, SyncMessage)>,
    command_tx: Sender<SwarmCommand>,
    pub(crate) command_rx: Receiver<SwarmCommand>,
    store: Arc<Store>,
    file_pool: threadpool::ThreadPool,
    stream_control: Mutex<Option<libp2p_stream::Control>>,
    transfer_manager: Arc<FileTransferManager>,
    download_dir: Option<std::path::PathBuf>,
    listen_addresses: Arc<Mutex<Vec<libp2p::Multiaddr>>>,
    pub sync_manager: parking_lot::RwLock<Option<Arc<SyncManager>>>,
}

/// Requests to one peer that may wait for an answer. A connection takes 100, both ways
/// together, and refuses the rest.
const MAX_UNANSWERED: usize = 16;

/// The messages for one peer, so that one that does not answer holds up nobody else.
#[derive(Default)]
struct Outbox {
    waiting: VecDeque<SyncMessage>,
    unanswered: usize,
}

impl Outbox {
    fn send(&mut self, swarm: &mut libp2p::Swarm<CdusBehaviour>, peer: &PeerId, msg: SyncMessage) {
        self.unanswered += 1;
        swarm
            .behaviour_mut()
            .request_response
            .send_request(peer, msg);
    }

    fn send_waiting(
        &mut self,
        swarm: &mut libp2p::Swarm<CdusBehaviour>,
        store: &Store,
        sync_manager: &SyncManager,
        peer: &PeerId,
    ) {
        while self.unanswered < MAX_UNANSWERED {
            let Some(msg) = self.waiting.pop_front() else {
                return;
            };
            if may_sync(store, sync_manager, peer) {
                self.send(swarm, peer, msg);
            } else {
                warn!(
                    "Not sending sync message to unpaired or disconnected peer {}",
                    peer
                );
            }
        }
    }
}

impl Libp2pManager {
    pub fn new(
        priv_bytes: Vec<u8>,
        tx: Sender<IpcMessage>,
        store: Arc<Store>,
        transfer_manager: Arc<FileTransferManager>,
    ) -> Result<Self> {
        Self::new_with_download_dir(priv_bytes, tx, store, transfer_manager, None)
    }

    pub fn new_with_download_dir(
        priv_bytes: Vec<u8>,
        tx: Sender<IpcMessage>,
        store: Arc<Store>,
        transfer_manager: Arc<FileTransferManager>,
        download_dir: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        let mut key_bytes = priv_bytes;
        let keypair = identity::Keypair::ed25519_from_bytes(&mut key_bytes)?;
        let peer_id = PeerId::from(keypair.public());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let (request_tx, request_rx) = flume::unbounded();
        let (command_tx, command_rx) = flume::unbounded();

        Ok(Self {
            peer_id,
            keypair,
            runtime: Arc::new(runtime),
            tx,
            request_tx,
            request_rx,
            command_tx,
            command_rx,
            store,
            file_pool: threadpool::ThreadPool::new(4),
            stream_control: Mutex::new(None),
            transfer_manager,
            download_dir,
            listen_addresses: Arc::new(Mutex::new(Vec::new())),
            sync_manager: parking_lot::RwLock::new(None),
        })
    }

    pub fn inject_address(&self, peer_id: PeerId, addr: libp2p::Multiaddr) {
        let _ = self
            .command_tx
            .send(SwarmCommand::AddAddress(peer_id, addr));
    }

    pub fn get_peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn get_listen_addresses(&self) -> Vec<libp2p::Multiaddr> {
        self.listen_addresses.lock().clone()
    }

    pub fn get_request_tx(&self) -> Sender<(PeerId, SyncMessage)> {
        self.request_tx.clone()
    }

    pub fn get_transfer_manager(&self) -> Arc<FileTransferManager> {
        Arc::clone(&self.transfer_manager)
    }

    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    pub fn start(&self, sync_manager: Arc<SyncManager>) {
        *self.sync_manager.write() = Some(Arc::clone(&sync_manager));
        sync_manager.attach_libp2p(Arc::clone(&self.store), self.request_tx.clone());
        let runtime = Arc::clone(&self.runtime);
        let runtime_for_pool = Arc::clone(&self.runtime);
        let keypair = self.keypair.clone();
        let tx = self.tx.clone();
        let request_rx = self.request_rx.clone();
        let command_rx = self.command_rx.clone();
        let store = Arc::clone(&self.store);
        let peer_id = self.peer_id;
        let file_pool = self.file_pool.clone();
        let transfer_manager = Arc::clone(&self.transfer_manager);
        let download_dir_custom = self.download_dir.clone();
        let listen_addresses_clone = Arc::clone(&self.listen_addresses);

        let (control_tx, control_rx) = flume::bounded(1);

        thread::spawn(move || {
            runtime.block_on(async {
                let mut swarm = libp2p::SwarmBuilder::with_existing_identity(keypair)
                    .with_tokio()
                    .with_tcp(
                        tcp::Config::default(),
                        noise::Config::new,
                        yamux::Config::default,
                    ).expect("TCP config")
                    .with_quic()
                    .with_relay_client(noise::Config::new, yamux::Config::default).expect("Relay client config")
                    .with_behaviour(|key, relay_client| {
                        let identify = libp2p::identify::Behaviour::new(
                            libp2p::identify::Config::new("/cdus/1.0.0".into(), key.public()),
                        );

                        let request_response = request_response::Behaviour::with_codec(
                            MessagePackCodec,
                            [(
                                libp2p::StreamProtocol::new("/cdus/sync/1.0.0"),
                                request_response::ProtocolSupport::Full,
                            )],
                            request_response::Config::default(),
                        );

                        let mdns = libp2p::mdns::tokio::Behaviour::new(
                            libp2p::mdns::Config::default(),
                            key.public().to_peer_id(),
                        ).expect("Valid mdns behaviour");

                        CdusBehaviour {
                            mdns,
                            identify,
                            dcutr: libp2p::dcutr::Behaviour::new(key.public().to_peer_id()),
                            relay_client,
                            request_response,
                            stream: libp2p_stream::Behaviour::new(),
                        }
                    }).expect("Behaviour config")
                    // Nothing else keeps a connection open between two sync messages.
                    .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(u64::MAX)))
                    .build();

                let mut stream_control = swarm.behaviour_mut().stream.new_control();
                let protocol = libp2p::StreamProtocol::new("/cdus/file/1.0.0");
                let mut incoming_streams = stream_control.accept(protocol).expect("Accept protocol");

                let _ = control_tx.send(stream_control.clone());

                swarm.listen_on("/ip4/0.0.0.0/tcp/0".parse().expect("Valid multiaddr")).expect("Listen on TCP");
                swarm.listen_on("/ip4/0.0.0.0/udp/0/quic-v1".parse().expect("Valid multiaddr")).expect("Listen on QUIC");

                info!("Libp2p swarm started. Peer ID: {}", peer_id);
                let mut outboxes: HashMap<PeerId, Outbox> = HashMap::new();

                loop {
                    tokio::select! {
                        incoming = incoming_streams.next() => {
                            if let Some((peer, stream)) = incoming {
                                info!("Incoming file stream from {}", peer);
                                if !may_sync(&store, &sync_manager, &peer) {
                                    error!("Incoming file stream rejected: Peer {} is not paired or was disconnected", peer);
                                    continue;
                                }
                                let store_clone = Arc::clone(&store);
                                let tx_clone = tx.clone();
                                let tm_clone = Arc::clone(&transfer_manager);
                                let peer_str = peer.to_string();
                                let download_dir_custom_clone = download_dir_custom.clone();
                                let runtime_handle = runtime_for_pool.handle().clone();
                                file_pool.execute(move || {
                                    let wrapped_stream = crate::file_transfer::Libp2pFileStream::new(
                                        stream,
                                        &runtime_handle,
                                    );

                                     let download_dir = if let Some(custom) = download_dir_custom_clone {
                                         custom
                                     } else if let Some(user_dirs) = directories::UserDirs::new() {
                                         user_dirs.download_dir()
                                             .map(|d| d.join("cdus"))
                                             .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().join("cdus"))
                                     } else {
                                         std::env::current_dir().unwrap_or_default().join("cdus")
                                     };
                                     if let Err(e) = std::fs::create_dir_all(&download_dir) {
                                         error!("Failed to create download directory {:?}: {}", download_dir, e);
                                     }
                                    let (p_tx, p_rx) = flume::unbounded();
                                    let tx_for_progress = tx_clone.clone();
                                    thread::spawn(move || {
                                        while let Ok(event) = p_rx.recv() {
                                            let _ = tx_for_progress.send(cdus_common::IpcMessage::FileProgress(event));
                                        }
                                    });

                                    if let Err(e) = crate::file_transfer::handle_incoming_transfer_with_manager(
                                        Box::new(wrapped_stream),
                                        store_clone,
                                        download_dir,
                                        p_tx,
                                        tm_clone,
                                        peer_str,
                                    ) {
                                        error!("Incoming file transfer failed: {}", e);
                                    }
                                });
                            }
                        }
                        event = swarm.select_next_some() => {
                            match event {
                                SwarmEvent::NewListenAddr { address, .. } => {
                                    info!("Libp2p listening on {:?}", address);
                                    listen_addresses_clone.lock().push(address);
                                }
                                SwarmEvent::ExpiredListenAddr { address, .. } => {
                                    info!("Libp2p listen address expired: {:?}", address);
                                    listen_addresses_clone.lock().retain(|a| a != &address);
                                }
                                SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                                    sync_manager.set_libp2p_connected(peer_id, true);
                                    if sync_manager.is_manually_disconnected(&peer_id.to_string()) {
                                        info!("Closing libp2p connection: the user disconnected {}", peer_id);
                                        let _ = swarm.disconnect_peer_id(peer_id);
                                    }
                                }
                                SwarmEvent::ConnectionClosed { peer_id, num_established: 0, .. } => {
                                    sync_manager.set_libp2p_connected(peer_id, false);
                                    // Sending would dial it. It is greeted when it is back.
                                    if let Some(outbox) = outboxes.get_mut(&peer_id) {
                                        outbox.waiting.clear();
                                    }
                                }
                                SwarmEvent::Behaviour(event) => {
                                    match event {
                                        CdusBehaviourEvent::Mdns(libp2p::mdns::Event::Discovered(list)) => {
                                            for (peer_id, multiaddr) in list {
                                                info!("mDNS discovered libp2p peer: {} at {}", peer_id, multiaddr);
                                                if !sync_manager.is_manually_disconnected(&peer_id.to_string()) {
                                                    let _ = swarm.dial(multiaddr.clone());
                                                }
                                            }
                                        }
                                        CdusBehaviourEvent::Mdns(libp2p::mdns::Event::Expired(list)) => {
                                            for (peer_id, multiaddr) in list {
                                                info!("mDNS peer expired: {} at {}", peer_id, multiaddr);
                                            }
                                        }
                                        CdusBehaviourEvent::RequestResponse(request_response::Event::Message { peer, message, .. }) => {
                                            if matches!(message, request_response::Message::Response { .. }) {
                                                let outbox = outboxes.entry(peer).or_default();
                                                outbox.unanswered = outbox.unanswered.saturating_sub(1);
                                                outbox.send_waiting(&mut swarm, &store, &sync_manager, &peer);
                                            }
                                            // Anyone on the network can connect; only paired devices are heard or answered.
                                            if !may_sync(&store, &sync_manager, &peer) {
                                                warn!("Dropping libp2p message from unpaired or disconnected peer {}", peer);
                                                // It has now heard that it was removed.
                                                if matches!(message, request_response::Message::Response { .. }) {
                                                    let _ = swarm.disconnect_peer_id(peer);
                                                }
                                                continue;
                                            }
                                            match message {
                                                request_response::Message::Request { request, channel, .. } => {
                                                    let response = match request {
                                                        SyncMessage::PeerExchange { ref peers } => {
                                                            info!("Processing PEX Request from {} ({} peers)", peer, peers.len());
                                                            apply_pex_records(&mut swarm, peers);
                                                            SyncMessage::PeerExchange { peers: get_local_pex_records(&store) }
                                                        }
                                                        request => {
                                                            dispatch_sync_message(request, &peer.to_string(), format!("libp2p:{}", peer), &tx);
                                                            SyncMessage::Pong
                                                        }
                                                    };
                                                    let _ = swarm.behaviour_mut().request_response.send_response(channel, response);
                                                }
                                                request_response::Message::Response { response, .. } => {
                                                    if let SyncMessage::PeerExchange { ref peers } = response {
                                                        info!("Processing PEX Response from {} ({} peers)", peer, peers.len());
                                                        apply_pex_records(&mut swarm, peers);
                                                    }
                                                }
                                            }
                                        }
                                        CdusBehaviourEvent::RequestResponse(request_response::Event::OutboundFailure { peer, error, .. }) => {
                                            warn!("Sync message to {} failed: {}", peer, error);
                                            let outbox = outboxes.entry(peer).or_default();
                                            outbox.unanswered = outbox.unanswered.saturating_sub(1);
                                            if may_sync(&store, &sync_manager, &peer) {
                                                // Greeting it again brings these.
                                                outbox.waiting.retain(|m| {
                                                    !matches!(m, SyncMessage::NoteSync { .. } | SyncMessage::SettingsUpdate { .. })
                                                });
                                                sync_manager.delivery_failed(peer);
                                            } else {
                                                let _ = swarm.disconnect_peer_id(peer);
                                            }
                                            outbox.send_waiting(&mut swarm, &store, &sync_manager, &peer);
                                        }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                        req = request_rx.recv_async() => {
                            if let Ok((peer, sync_msg)) = req {
                                let outbox = outboxes.entry(peer).or_default();
                                if matches!(sync_msg, SyncMessage::Disconnect | SyncMessage::DeviceRevocation { .. }) {
                                    outbox.send(&mut swarm, &peer, sync_msg);
                                } else {
                                    outbox.waiting.push_back(sync_msg);
                                    outbox.send_waiting(&mut swarm, &store, &sync_manager, &peer);
                                }
                            }
                        }
                        cmd = command_rx.recv_async() => {
                            if let Ok(cmd) = cmd {
                                match cmd {
                                    SwarmCommand::AddAddress(peer_id, addr) => {
                                        info!("Manually adding address for {}: {}", peer_id, addr);
                                        swarm.add_peer_address(peer_id, addr);
                                        if !sync_manager.is_manually_disconnected(&peer_id.to_string()) {
                                            let _ = swarm.dial(peer_id);
                                        }
                                    }
                                    SwarmCommand::Disconnect(peer_id) => {
                                        info!("Manually disconnecting libp2p peer: {}", peer_id);
                                        let _ = swarm.disconnect_peer_id(peer_id);
                                    }
                                }
                            }
                        }
                    }
                }
            });
        });

        if let Ok(control) = control_rx.recv() {
            *self.stream_control.lock() = Some(control);
        }
    }

    pub fn open_file_stream(
        &self,
        peer_id: PeerId,
    ) -> Result<crate::file_transfer::Libp2pFileStream> {
        let sync_manager = self.sync_manager.read().clone();
        if !sync_manager.is_some_and(|s| may_sync(&self.store, &s, &peer_id)) {
            return Err(anyhow::anyhow!(
                "Cannot open stream: Peer {} is not paired or was disconnected",
                peer_id
            ));
        }

        let control = self
            .stream_control
            .lock()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Stream control not initialized"))?;
        let protocol = libp2p::StreamProtocol::new("/cdus/file/1.0.0");

        let stream = self
            .runtime
            .block_on(async { control.clone().open_stream(peer_id, protocol).await })
            .map_err(|e| match e {
                libp2p_stream::OpenStreamError::Io(e) => {
                    warn!("No direct connection to {}: {}", peer_id, e);
                    anyhow::anyhow!(
                        "Files can only be sent when both devices are on the same Wi-Fi"
                    )
                }
                e => e.into(),
            })?;

        Ok(crate::file_transfer::Libp2pFileStream::new(
            stream,
            self.runtime.handle(),
        ))
    }

    pub fn disconnect_peer(&self, peer_id: PeerId) {
        let _ = self.command_tx.send(SwarmCommand::Disconnect(peer_id));
    }
}

/// Whether to exchange anything with this peer: it is paired, and the user has not disconnected it.
fn may_sync(store: &Store, sync_manager: &SyncManager, peer: &PeerId) -> bool {
    let id = peer.to_string();
    !sync_manager.is_manually_disconnected(&id) && matches!(store.is_device_paired(&id), Ok(true))
}

fn apply_pex_records(
    swarm: &mut libp2p::Swarm<CdusBehaviour>,
    peers: &[cdus_common::PeerExchangeRecord],
) {
    for peer_rec in peers {
        if let Ok(peer_id) = peer_rec.node_id.parse::<libp2p::PeerId>() {
            for addr_str in &peer_rec.addresses {
                if let Ok(addr) = addr_str.parse::<libp2p::Multiaddr>() {
                    swarm.add_peer_address(peer_id, addr);
                }
            }
        }
    }
}

fn get_local_pex_records(store: &crate::store::Store) -> Vec<cdus_common::PeerExchangeRecord> {
    let mut records = Vec::new();
    if let Ok(devices) = store.get_paired_devices() {
        for dev in devices {
            let mut addresses = Vec::new();
            if let (Some(ips), Some(port)) = (dev.last_known_ips, dev.last_known_port) {
                for ip in ips {
                    addresses.push(format!("/ip4/{}/tcp/{}", ip, port));
                }
            }
            records.push(cdus_common::PeerExchangeRecord {
                node_id: dev.node_id,
                addresses,
            });
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::Cursor;

    #[tokio::test]
    async fn test_message_pack_codec_roundtrip() {
        let mut codec = MessagePackCodec;
        let protocol = libp2p::StreamProtocol::new("/test");
        let msg = SyncMessage::ClipboardUpdate {
            content: "hello manual test".to_string(),
            timestamp: 1337,
        };

        let mut buf = Vec::new();
        // Test Write
        {
            let mut writer = Cursor::new(&mut buf);
            <MessagePackCodec as libp2p::request_response::Codec>::write_request(
                &mut codec,
                &protocol,
                &mut writer,
                msg.clone(),
            )
            .await
            .unwrap();
        }

        // Verify length prefix (4 bytes)
        assert!(buf.len() > 4);
        let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        assert_eq!(len, buf.len() - 4);

        // Test Read
        {
            let mut reader = Cursor::new(&mut buf);
            let decoded: SyncMessage =
                <MessagePackCodec as libp2p::request_response::Codec>::read_request(
                    &mut codec,
                    &protocol,
                    &mut reader,
                )
                .await
                .unwrap();
            assert_eq!(msg, decoded);
        }
    }

    #[tokio::test]
    async fn oversized_length_prefix_is_rejected() {
        // The claimed bytes never come: a reader that trusts the claim fails
        // with UnexpectedEof, after allocating them.
        for len in [u32::MAX, MAX_SYNC_MESSAGE as u32 + 1] {
            let err = read_msg(&mut Cursor::new(len.to_be_bytes()))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        let mut cut_off = 100u32.to_be_bytes().to_vec();
        cut_off.push(0);
        let err = read_msg(&mut Cursor::new(cut_off)).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// A running manager, and a bare peer connected to it.
    struct Net {
        store: Arc<Store>,
        sync: Arc<SyncManager>,
        ipc: Receiver<IpcMessage>,
        peer: PeerId,
        ask: Sender<SyncMessage>,
        /// What the bare peer sees: requests as Ok, replies to its own as Err.
        seen: Receiver<std::result::Result<SyncMessage, Option<SyncMessage>>>,
        _dir: tempfile::TempDir,
    }

    fn net() -> Net {
        net_with_delay(Duration::ZERO)
    }

    /// The bare peer answers each request after `delay`.
    fn net_with_delay(delay: Duration) -> Net {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::init(dir.path()).unwrap());
        let (tx, ipc) = flume::unbounded();
        let ftm = Arc::new(FileTransferManager::new(
            Arc::clone(&store),
            flume::unbounded().0,
        ));
        let key: [u8; 32] = rand::random();
        let manager = Libp2pManager::new(key.to_vec(), tx, Arc::clone(&store), ftm).unwrap();
        let sync = Arc::new(SyncManager::new());
        manager.start(Arc::clone(&sync));
        let addr = loop {
            let addrs = manager.get_listen_addresses();
            if let Some(a) = addrs
                .iter()
                .find(|a| a.to_string().contains("127.0.0.1/tcp"))
            {
                break a.clone();
            }
            thread::sleep(Duration::from_millis(50));
        };

        let key = identity::Keypair::generate_ed25519();
        let peer = PeerId::from(key.public());
        let target = manager.get_peer_id();
        let (ask, asked) = flume::unbounded::<SyncMessage>();
        let (seen_tx, seen) = flume::unbounded();
        manager.runtime_handle().spawn(async move {
            let mut swarm = libp2p::SwarmBuilder::with_existing_identity(key)
                .with_tokio()
                .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)
                .unwrap()
                .with_behaviour(|_| {
                    request_response::Behaviour::with_codec(
                        MessagePackCodec,
                        [(
                            libp2p::StreamProtocol::new("/cdus/sync/1.0.0"),
                            request_response::ProtocolSupport::Full,
                        )],
                        request_response::Config::default(),
                    )
                })
                .unwrap()
                .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
                .build();
            swarm.dial(addr).unwrap();
            let (answer, answers) = flume::unbounded();
            loop {
                tokio::select! {
                    Ok(channel) = answers.recv_async() => {
                        let _ = swarm.behaviour_mut().send_response(channel, SyncMessage::Pong);
                    }
                    msg = asked.recv_async() => match msg {
                        Ok(msg) => { swarm.behaviour_mut().send_request(&target, msg); }
                        Err(_) => return,
                    },
                    event = swarm.select_next_some() => {
                        let _ = match event {
                            SwarmEvent::Behaviour(request_response::Event::Message { message, .. }) => match message {
                                request_response::Message::Request { request, channel, .. } => {
                                    let answer = answer.clone();
                                    tokio::spawn(async move {
                                        tokio::time::sleep(delay).await;
                                        let _ = answer.send(channel);
                                    });
                                    seen_tx.send(Ok(request))
                                }
                                request_response::Message::Response { response, .. } => seen_tx.send(Err(Some(response))),
                            },
                            SwarmEvent::Behaviour(request_response::Event::OutboundFailure { .. }) => seen_tx.send(Err(None)),
                            _ => Ok(()),
                        };
                    }
                }
            }
        });
        let start = std::time::Instant::now();
        while !sync.libp2p_connected(&peer) {
            assert!(start.elapsed() < Duration::from_secs(10), "no connection");
            thread::sleep(Duration::from_millis(50));
        }
        Net {
            store,
            sync,
            ipc,
            peer,
            ask,
            seen,
            _dir: dir,
        }
    }

    fn clip(content: &str) -> SyncMessage {
        SyncMessage::ClipboardUpdate {
            content: content.into(),
            timestamp: 1,
        }
    }

    #[test]
    fn unpaired_peer_gets_nothing_and_is_ignored() {
        let net = net();
        net.store
            .add_paired_device("friend", "Friend", None)
            .unwrap();
        let wait = Duration::from_secs(5);

        net.ask
            .send(SyncMessage::PeerExchange { peers: vec![] })
            .unwrap();
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Err(None), "PEX list");
        net.ask.send(clip("evil")).unwrap();
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Err(None));
        assert!(net.ipc.is_empty(), "message was accepted");

        assert!(net.sync.peer_ids().is_empty());
        assert!(!net.sync.send_to_peer(&net.peer.to_string(), clip("secret")));
        net.sync.broadcast(clip("secret"));
        assert!(net.seen.recv_timeout(Duration::from_secs(2)).is_err());
    }

    #[test]
    fn paired_peer_syncs_over_libp2p() {
        let net = net();
        let id = net.peer.to_string();
        net.store.add_paired_device(&id, "Friend", None).unwrap();
        let wait = Duration::from_secs(5);

        net.ask
            .send(SyncMessage::PeerExchange { peers: vec![] })
            .unwrap();
        match net.seen.recv_timeout(wait).unwrap() {
            Err(Some(SyncMessage::PeerExchange { peers })) => assert_eq!(peers[0].node_id, id),
            other => panic!("expected the PEX list, got {other:?}"),
        }
        net.ask.send(clip("hello")).unwrap();
        assert_eq!(
            net.seen.recv_timeout(wait).unwrap(),
            Err(Some(SyncMessage::Pong))
        );
        match net.ipc.recv_timeout(wait).unwrap() {
            IpcMessage::SetClipboard { content, .. } => assert_eq!(content, "hello"),
            other => panic!("expected a clipboard update, got {other:?}"),
        }

        assert_eq!(net.sync.peer_ids(), vec![id.clone()]);
        assert!(!net.sync.is_connected(&id), "auto-reconnect relies on this");
        net.sync.broadcast(clip("to all"));
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Ok(clip("to all")));
        assert!(net.sync.send_to_peer(&id, clip("to one")));
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Ok(clip("to one")));

        // With a direct session the message goes there, and only there.
        let (direct, rx) = flume::unbounded();
        net.sync
            .add_peer(id, direct, cdus_common::TransportType::Lan);
        net.sync.broadcast(clip("direct"));
        assert_eq!(rx.recv_timeout(wait).unwrap(), clip("direct"));
        assert!(net.seen.recv_timeout(Duration::from_secs(2)).is_err());
    }

    #[test]
    fn a_disconnected_device_is_neither_heard_nor_told_anything() {
        let net = net();
        let id = net.peer.to_string();
        net.store.add_paired_device(&id, "Friend", None).unwrap();
        // The connection is still open, as in the moment after the user's click.
        net.sync.mark_manually_disconnected(&id);
        net.ask.send(clip("in")).unwrap();
        let answer = net.seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(answer, Err(None));
        assert!(net.ipc.is_empty(), "message was accepted");
        assert!(net.sync.peer_ids().is_empty());
        assert!(!net.sync.send_to_peer(&id, clip("out")));
        net.sync.broadcast(clip("out"));
        assert!(net.seen.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn many_messages_at_once_all_arrive() {
        let net = net_with_delay(Duration::from_millis(50));
        let id = net.peer.to_string();
        net.store.add_paired_device(&id, "Friend", None).unwrap();
        for i in 0..300 {
            assert!(net.sync.send_to_peer(&id, clip(&i.to_string())));
        }
        let mut missing: std::collections::HashSet<_> = (0..300).map(|i| i.to_string()).collect();
        while let Ok(msg) = net.seen.recv_timeout(Duration::from_secs(2)) {
            if let Ok(SyncMessage::ClipboardUpdate { content, .. }) = msg {
                missing.remove(&content);
            }
        }
        assert!(missing.is_empty(), "{} of 300 are missing", missing.len());
    }

    #[test]
    fn relay_session_does_not_replace_libp2p() {
        let net = net();
        let id = net.peer.to_string();
        net.store.add_paired_device(&id, "Friend", None).unwrap();
        let (wait, quiet) = (Duration::from_secs(5), Duration::from_secs(1));
        let (relay, rx) = flume::unbounded();
        net.sync
            .add_peer(id.clone(), relay, cdus_common::TransportType::Relay);

        // Once, and over libp2p, which is direct.
        net.sync.broadcast(clip("to all"));
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Ok(clip("to all")));
        assert!(net.sync.send_to_peer(&id, clip("to one")));
        assert_eq!(net.seen.recv_timeout(wait).unwrap(), Ok(clip("to one")));
        assert!(net.seen.recv_timeout(quiet).is_err() && rx.is_empty());

        // This one is for the session itself.
        assert!(net.sync.send_to_peer(&id, SyncMessage::Disconnect));
        net.sync.broadcast(SyncMessage::Disconnect);
        assert_eq!(rx.drain().count(), 2);

        // The relay is what is left without libp2p.
        net.sync.set_libp2p_connected(net.peer, false);
        net.sync.broadcast(clip("to all"));
        assert!(net.sync.send_to_peer(&id, clip("to one")));
        assert_eq!(rx.drain().count(), 2);
        assert!(net.seen.recv_timeout(quiet).is_err());
    }
}
