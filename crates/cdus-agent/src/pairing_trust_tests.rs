//! Each test plays an attacker who knows a paired device's ID (it is public:
//! mDNS advertises it) but does not hold that device's private key.
use crate::file_transfer::{handle_outgoing_transfer, FileTransferManager, MAX_RELAY_FILE};
use crate::libp2p_manager::Libp2pManager;
use crate::pairing::{
    ActivePairingState, HandshakeIntent, HandshakePayload, PairingManager, RelaySignal, SyncManager,
};
use crate::relay::{RelayManager, SignalMessage};
use crate::store::Store;
use base64::{engine::general_purpose, Engine as _};
use cdus_common::{IpcMessage, ProgressEvent, SyncMessage};
use parking_lot::Mutex;
use snow::{Builder, HandshakeState};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::{tempdir, TempDir};

struct Node {
    pm: Arc<PairingManager>,
    store: Arc<Store>,
    id: String,
    key: Vec<u8>,
    sync: Arc<SyncManager>,
    pairing: Arc<Mutex<Option<ActivePairingState>>>,
    relay_out: flume::Receiver<SignalMessage>,
    ipc: flume::Receiver<IpcMessage>,
    lm: Arc<Libp2pManager>,
    progress: flume::Receiver<ProgressEvent>,
    dir: TempDir,
}

/// `claimed_id` makes the node lie about its ID while using its own key.
fn node(port: u16, claimed_id: Option<&str>) -> Node {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::init(dir.path()).unwrap());
    let (real_id, key) = store.get_or_create_identity(dir.path()).unwrap();
    let id = claimed_id.map(str::to_string).unwrap_or(real_id);
    let (tx, ipc) = flume::unbounded();
    let (relay, relay_out) = RelayManager::new(id.clone(), "http://localhost".into(), tx.clone());
    let (progress_tx, progress) = flume::unbounded();
    let ftm = Arc::new(FileTransferManager::new(Arc::clone(&store), progress_tx));
    let lm = Libp2pManager::new_with_download_dir(
        vec![0u8; 32],
        tx.clone(),
        Arc::clone(&store),
        ftm,
        Some(dir.path().join("received")),
    );
    let lm = Arc::new(lm.unwrap());
    let pairing = Arc::new(Mutex::new(None));
    let sync = Arc::new(SyncManager::new());
    let pm = Arc::new(PairingManager::new(
        Arc::clone(&store),
        tx,
        id.clone(),
        key.clone(),
        port,
        Arc::clone(&pairing),
        Arc::clone(&sync),
        Arc::new(relay),
        Arc::clone(&lm),
    ));
    Node {
        pm,
        store,
        id,
        key,
        sync,
        pairing,
        relay_out,
        ipc,
        lm,
        progress,
        dir,
    }
}

fn pair(a: &Node, b: &Node) {
    let key = b.store.get_local_static_key().unwrap();
    a.store
        .add_paired_device(&b.id, "Friend", Some(&key))
        .unwrap();
}

fn saved_key(a: &Node, id: &str) -> Vec<u8> {
    a.store
        .get_paired_device(id)
        .unwrap()
        .unwrap()
        .static_key
        .unwrap()
}

fn confirmed(n: &Node) -> bool {
    n.pairing
        .lock()
        .as_ref()
        .is_some_and(|s| *s.confirmed.lock() == Some(true))
}

/// Also finds pairings that need no answer and so are not on screen.
fn confirmed_for(n: &Node, peer: &Node) -> bool {
    let slot = n.pm.relay_slot(&peer.id);
    let state = slot.lock();
    state
        .as_ref()
        .is_some_and(|s| *s.confirmed.lock() == Some(true))
}

fn payload(id: &str, intent: HandshakeIntent) -> Vec<u8> {
    serde_json::to_vec(&HandshakePayload {
        label: "Friend".into(),
        node_id: id.into(),
        libp2p_addresses: vec![],
        oob_secret: None,
        intent: Some(intent),
        sas_nonce: None,
    })
    .unwrap()
}

fn builder<'a>(pattern: &str, key: &'a [u8]) -> Builder<'a> {
    Builder::new(pattern.parse().unwrap()).local_private_key(key)
}

fn send(victim: &Node, from: &str, noise: Vec<u8>) {
    let signal = serde_json::to_vec(&RelaySignal::Noise(noise)).unwrap();
    victim.pm.handle_relay_message(from.to_string(), signal);
}

fn write(noise: &mut HandshakeState, payload: &[u8]) -> Vec<u8> {
    let mut buf = [0u8; 2048];
    let n = noise.write_message(payload, &mut buf).unwrap();
    buf[..n].to_vec()
}

fn next_reply(victim: &Node) -> Vec<u8> {
    let msg = victim
        .relay_out
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let bytes = general_purpose::STANDARD.decode(msg.payload).unwrap();
    match serde_json::from_slice(&bytes).unwrap() {
        RelaySignal::Noise(noise) => noise,
        // From an earlier handshake.
        RelaySignal::Ready { .. } => next_reply(victim),
        other => panic!("expected a Noise reply, got {other:?}"),
    }
}

#[test]
fn lan_impostor_with_a_paired_id_is_not_trusted() {
    let victim = node(5911, None);
    let friend = node(5912, None);
    pair(&victim, &friend);
    let attacker = node(5913, Some(&friend.id));
    let real_key = saved_key(&victim, &friend.id);

    let listener = Arc::clone(&victim.pm);
    thread::spawn(move || listener.start_listener());
    thread::sleep(Duration::from_millis(100));
    attacker
        .pm
        .initiate_pairing("127.0.0.1:5911".parse().unwrap(), None);
    thread::sleep(Duration::from_secs(1));

    assert_eq!(saved_key(&victim, &friend.id), real_key, "key overwritten");
    assert!(!victim.sync.is_connected(&friend.id), "session opened");
}

#[test]
fn relay_ik_from_a_stranger_is_not_auto_confirmed() {
    let victim = node(5921, None);
    let stranger = node(5922, None);
    let victim_key = victim.store.get_local_static_key().unwrap();

    let mut noise = builder("Noise_IK_25519_ChaChaPoly_BLAKE2s", &stranger.key)
        .remote_public_key(&victim_key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x01];
    msg.extend(write(
        &mut noise,
        &payload(&stranger.id, HandshakeIntent::Pair),
    ));
    send(&victim, &stranger.id, msg);

    assert!(!confirmed(&victim));
}

#[test]
fn relay_ik_from_the_real_friend_is_still_auto_confirmed() {
    let victim = node(5931, None);
    let friend = node(5932, None);
    pair(&victim, &friend);
    let victim_key = victim.store.get_local_static_key().unwrap();

    let mut noise = builder("Noise_IK_25519_ChaChaPoly_BLAKE2s", &friend.key)
        .remote_public_key(&victim_key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x01];
    msg.extend(write(
        &mut noise,
        &payload(&friend.id, HandshakeIntent::Reconnect),
    ));
    send(&victim, &friend.id, msg);

    assert!(confirmed_for(&victim, &friend));
}

#[test]
fn relay_xx_with_a_paired_id_and_wrong_key_is_never_confirmed() {
    let victim = node(5941, None);
    let friend = node(5942, None);
    pair(&victim, &friend);
    let attacker = node(5943, None);

    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &attacker.key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x00];
    msg.extend(write(&mut noise, &[]));
    send(&victim, &friend.id, msg);
    assert!(!confirmed(&victim), "confirmed before seeing any key");

    let mut buf = [0u8; 2048];
    noise.read_message(&next_reply(&victim), &mut buf).unwrap();
    send(
        &victim,
        &friend.id,
        write(&mut noise, &payload(&friend.id, HandshakeIntent::Reconnect)),
    );
    assert!(!confirmed(&victim), "confirmed with the wrong key");
}

#[test]
fn qr_secret_is_never_sent_to_the_connecting_device() {
    let victim = node(5951, None);
    let stranger = node(5952, None);
    victim.pm.generate_qr_payload().unwrap();

    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &stranger.key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x00];
    msg.extend(write(&mut noise, &[]));
    send(&victim, &stranger.id, msg);

    let mut buf = [0u8; 2048];
    let n = noise.read_message(&next_reply(&victim), &mut buf).unwrap();
    let reply: HandshakePayload = serde_json::from_slice(&buf[..n]).unwrap();
    assert_eq!(reply.oob_secret, None);
}

// A man in the middle must not be able to search for a matching PIN, so the
// initiator commits to a random value before it sees the responder's reply.

fn shown_pin(n: &Node) -> Option<String> {
    n.pairing.lock().as_ref().map(|s| s.pin.clone())
}

/// XX pairing over the relay with the given message 1 and message 3 payloads.
fn relay_xx(victim: &Node, peer: &Node, first: &[u8], last: serde_json::Value) {
    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &peer.key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x00];
    msg.extend(write(&mut noise, first));
    send(victim, &peer.id, msg);
    let mut buf = [0u8; 2048];
    noise.read_message(&next_reply(victim), &mut buf).unwrap();
    let last = serde_json::to_vec(&last).unwrap();
    send(victim, &peer.id, write(&mut noise, &last));
}

fn last_payload(id: &str, sas_nonce: Option<String>) -> serde_json::Value {
    serde_json::json!({ "label": "Peer", "node_id": id, "libp2p_addresses": [],
        "oob_secret": null, "intent": "Pair", "sas_nonce": sas_nonce })
}

#[test]
fn relay_pairing_without_a_commitment_is_refused() {
    let victim = node(5961, None);
    let peer = node(5962, None);
    relay_xx(&victim, &peer, &[], last_payload(&peer.id, None));
    assert_eq!(shown_pin(&victim), None);
}

#[test]
fn relay_pairing_that_reveals_another_value_is_refused() {
    let victim = node(5971, None);
    let peer = node(5972, None);
    let reveal = Some(hex::encode([7u8; 32]));
    relay_xx(&victim, &peer, &[1u8; 32], last_payload(&peer.id, reveal));
    assert_eq!(shown_pin(&victim), None);
}

#[test]
fn lan_pairing_without_a_commitment_is_refused() {
    let victim = node(5981, None);
    let peer = node(5982, None);
    let listener = Arc::clone(&victim.pm);
    thread::spawn(move || listener.start_listener());
    thread::sleep(Duration::from_millis(100));

    let stream = std::net::TcpStream::connect("127.0.0.1:5981").unwrap();
    let (mut ws, _) = tungstenite::client("ws://127.0.0.1:5981/pairing", stream).unwrap();
    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &peer.key)
        .build_initiator()
        .unwrap();
    let mut first = vec![0x00];
    first.extend(write(&mut noise, &[]));
    ws.send(tungstenite::Message::Binary(first)).unwrap();
    let mut buf = [0u8; 2048];
    noise
        .read_message(&ws.read().unwrap().into_data(), &mut buf)
        .unwrap();
    let last = serde_json::to_vec(&last_payload(&peer.id, None)).unwrap();
    ws.send(tungstenite::Message::Binary(write(&mut noise, &last)))
        .unwrap();
    thread::sleep(Duration::from_millis(500));

    assert_eq!(shown_pin(&victim), None);
}

#[test]
fn unknown_device_cannot_start_pairing_with_ik() {
    let victim = node(5991, None);
    let stranger = node(5992, None);
    let victim_key = victim.store.get_local_static_key().unwrap();
    let mut noise = builder("Noise_IK_25519_ChaChaPoly_BLAKE2s", &stranger.key)
        .remote_public_key(&victim_key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x01];
    msg.extend(write(
        &mut noise,
        &payload(&stranger.id, HandshakeIntent::Pair),
    ));
    send(&victim, &stranger.id, msg);
    assert_eq!(shown_pin(&victim), None);
}

#[test]
fn honest_relay_pairing_shows_the_same_pin_on_both_sides() {
    let a = node(6001, None);
    let b = node(6002, None);
    let forward = |from: &Node, to: &Node| {
        let msg = from.relay_out.recv_timeout(Duration::from_secs(2)).unwrap();
        let bytes = general_purpose::STANDARD.decode(msg.payload).unwrap();
        to.pm.handle_relay_message(from.id.clone(), bytes);
    };
    a.pm.initiate_remote_pairing(b.id.clone());
    forward(&a, &b);
    forward(&b, &a);
    forward(&a, &b);

    let pin = shown_pin(&a).unwrap();
    assert_eq!(pin.len(), 4);
    assert_eq!(shown_pin(&b), Some(pin));
}

// Scanning a QR code must pin the device that displayed it: whoever answers
// under its ID (a relay, or a spoofed mDNS entry) must get nothing.

fn forward(from: &Node, to: &Node) {
    let msg = from.relay_out.recv_timeout(Duration::from_secs(2)).unwrap();
    let bytes = general_purpose::STANDARD.decode(msg.payload).unwrap();
    to.pm.handle_relay_message(from.id.clone(), bytes);
}

#[test]
fn qr_scan_over_the_relay_rejects_an_impostor() {
    let scanner = node(6011, None);
    let shown = node(6012, None);
    let impostor = node(6013, Some(&shown.id));
    let qr = shown.pm.generate_qr_payload().unwrap();

    scanner.pm.pair_with_qr(qr).unwrap();
    forward(&scanner, &impostor);
    forward(&impostor, &scanner);

    assert!(!confirmed(&scanner));
    assert!(
        scanner.relay_out.try_recv().is_err(),
        "sent the QR secret on"
    );
}

#[test]
fn qr_scan_over_the_relay_confirms_the_real_device_on_both_sides() {
    let scanner = node(6021, None);
    let shown = node(6022, None);
    let qr = shown.pm.generate_qr_payload().unwrap();

    scanner.pm.pair_with_qr(qr).unwrap();
    forward(&scanner, &shown);
    forward(&shown, &scanner);
    assert!(confirmed(&scanner));
    forward(&scanner, &shown);
    assert!(confirmed_for(&shown, &scanner));
}

#[test]
fn qr_scan_over_wifi_rejects_an_impostor() {
    let scanner = node(6031, None);
    let shown = node(6032, None);
    let impostor = node(6033, Some(&shown.id));
    let listener = Arc::clone(&impostor.pm);
    thread::spawn(move || listener.start_listener());
    thread::sleep(Duration::from_millis(100));

    scanner
        .pm
        .pair_with_qr(shown.pm.generate_qr_payload().unwrap())
        .unwrap();
    *scanner.pairing.lock() = None; // drop the relay attempt
    scanner
        .pm
        .initiate_pairing("127.0.0.1:6033".parse().unwrap(), Some(shown.id.clone()));
    thread::sleep(Duration::from_secs(1));

    assert_eq!(shown_pin(&scanner), None);
}

// Only one unknown device may be on screen: Accept confirms whatever is there.

fn listen(n: &Node) {
    let pm = Arc::clone(&n.pm);
    thread::spawn(move || pm.start_listener());
    thread::sleep(Duration::from_millis(100));
}

fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out: {what}");
}

fn on_screen(n: &Node) -> Option<String> {
    n.pairing.lock().as_ref().map(|s| s.remote_id.clone())
}

fn connect(from: &Node, to: &Node, port: u16) {
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    assert!(from.pm.initiate_pairing(addr, Some(to.id.clone())));
}

/// Fails instead of hanging when the call never returns.
fn returns(what: &str, call: impl FnOnce() + Send + 'static) {
    let (done, wait) = flume::bounded(1);
    thread::spawn(move || {
        call();
        let _ = done.send(());
    });
    wait.recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("deadlock: {what}"));
}

fn deliver(victim: &Node, from: &str, signal: RelaySignal) {
    let pm = Arc::clone(&victim.pm);
    let from = from.to_string();
    returns("relay message", move || {
        pm.handle_relay_message(from, serde_json::to_vec(&signal).unwrap())
    });
}

fn ik_request(victim: &Node, friend: &Node) -> Vec<u8> {
    let mut noise = builder("Noise_IK_25519_ChaChaPoly_BLAKE2s", &friend.key)
        .remote_public_key(&victim.store.get_local_static_key().unwrap())
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x01];
    msg.extend(write(
        &mut noise,
        &payload(&friend.id, HandshakeIntent::Reconnect),
    ));
    msg
}

#[test]
fn pending_pairing_is_not_replaced_by_another_device() {
    let victim = node(6041, None);
    let first = node(6042, None);
    let second = node(6043, None);
    listen(&victim);
    listen(&second);
    connect(&first, &victim, 6041);
    eventually("first request", || on_screen(&victim).is_some());

    connect(&second, &victim, 6041);
    connect(&victim, &second, 6043);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(on_screen(&victim), Some(first.id.clone()), "direct");

    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &second.key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x00];
    msg.extend(write(&mut noise, &[1; 32]));
    deliver(&victim, &second.id, RelaySignal::Noise(msg));
    victim.pm.initiate_remote_pairing(second.id.clone());
    assert_eq!(on_screen(&victim), Some(first.id.clone()), "relay");
}

#[test]
fn trusted_devices_reconnect_while_a_pairing_is_pending() {
    let victim = node(6051, None);
    let stranger = node(6052, None);
    let friend = node(6053, None);
    pair(&victim, &friend);
    pair(&friend, &victim);
    listen(&victim);
    connect(&stranger, &victim, 6051);
    eventually("request", || on_screen(&victim).is_some());

    deliver(
        &victim,
        &friend.id,
        RelaySignal::Noise(ik_request(&victim, &friend)),
    );
    next_reply(&victim);
    connect(&friend, &victim, 6051);
    eventually("reconnect", || victim.sync.is_connected(&friend.id));
    assert_eq!(on_screen(&victim), Some(stranger.id.clone()));
}

#[test]
fn unanswered_pairing_expires() {
    let victim = node(6061, None);
    let stranger = node(6062, None);
    listen(&victim);
    connect(&stranger, &victim, 6061);
    eventually("request", || on_screen(&victim).is_some());
    thread::sleep(crate::pairing::PAIRING_TIMEOUT);
    eventually("expiry", || on_screen(&victim).is_none());

    // Over the relay the peer can also stall after the user accepted.
    victim.pm.initiate_remote_pairing(stranger.id.clone());
    *victim.pairing.lock().as_ref().unwrap().confirmed.lock() = Some(true);
    thread::sleep(crate::pairing::PAIRING_TIMEOUT);
    eventually("relay expiry", || on_screen(&victim).is_none());
}

#[test]
fn relay_signals_do_not_deadlock_pairing() {
    // The one that gives way when it gets something else than an answer.
    let (mut victim, mut peer) = (node(6071, None), node(6072, None));
    if victim.id > peer.id {
        std::mem::swap(&mut victim, &mut peer);
    }
    let ready = || RelaySignal::Ready { session: [0; 8] };
    victim.pm.initiate_remote_pairing(peer.id.clone());

    // The peer accepted first: this side has still to answer.
    deliver(&victim, &peer.id, ready());
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));

    deliver(&victim, &peer.id, RelaySignal::Noise(vec![7; 60]));
    assert_eq!(on_screen(&victim), None);

    victim.pm.initiate_remote_pairing(peer.id.clone());
    *victim.pairing.lock().as_ref().unwrap().confirmed.lock() = Some(true);
    deliver(&victim, &peer.id, ready());
    // It belongs to another handshake: this one is not complete.
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));
}

#[test]
fn reconnect_request_replaces_our_unanswered_one() {
    let victim = node(6081, None);
    let friend = node(6082, None);
    pair(&victim, &friend);
    pair(&friend, &victim);
    // Which of the two gives way depends on the node IDs.
    let (yields, asks) = if victim.id < friend.id {
        (&victim, &friend)
    } else {
        (&friend, &victim)
    };
    yields.pm.reconnect_known_device(asks.id.clone());
    next_reply(yields);

    deliver(
        yields,
        &asks.id,
        RelaySignal::Noise(ik_request(yields, asks)),
    );
    next_reply(yields);
}

#[test]
fn pairing_error_counts_only_from_the_device_it_concerns() {
    let victim = node(6091, None);
    let friend = node(6092, None);
    let peer = node(6093, None);
    pair(&victim, &friend);
    victim.pm.initiate_remote_pairing(peer.id.clone());
    let stale = |id: &str| RelaySignal::PairingError {
        node_id: id.into(),
        message: "stale".into(),
    };
    let reported = || {
        victim
            .ipc
            .try_iter()
            .any(|m| matches!(m, IpcMessage::StalePairing { node_id, .. } if node_id == friend.id))
    };

    deliver(&victim, "stranger", stale(&friend.id));
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));
    assert!(!reported(), "stranger reported a friend as stale");

    deliver(&victim, &friend.id, stale(&friend.id));
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));
    assert!(reported());

    deliver(&victim, &peer.id, stale(&peer.id));
    assert_eq!(on_screen(&victim), None);
}

#[test]
fn large_clipboard_crosses_a_session_in_both_directions() {
    let a = node(6101, None);
    let b = node(6102, None);
    pair(&a, &b);
    pair(&b, &a);
    listen(&b);
    connect(&a, &b, 6102);
    eventually("session", || {
        a.sync.is_connected(&b.id) && b.sync.is_connected(&a.id)
    });

    // Both at once, and larger than the socket buffers.
    let text = |c: &str| c.repeat(12 << 20);
    let clip = |content| SyncMessage::ClipboardUpdate {
        content,
        timestamp: 1,
    };
    // Too large for the peer to accept: skipped, and the session goes on.
    a.sync.send_to_peer(&b.id, clip("x".repeat(17 << 20)));
    let start = std::time::Instant::now();
    a.sync.send_to_peer(&b.id, clip(text("a")));
    b.sync.send_to_peer(&a.id, clip(text("b")));

    let received = |n: &Node| loop {
        match n.ipc.recv_timeout(Duration::from_secs(60)) {
            Ok(IpcMessage::SetClipboard { content, .. }) => return content,
            Ok(IpcMessage::PeerDisconnected { .. }) | Err(_) => panic!("session died"),
            Ok(_) => {}
        }
    };
    assert!(received(&b) == text("a"));
    assert!(received(&a) == text("b"));
    println!("12 MiB both ways: {:?}", start.elapsed());
    assert!(a.sync.is_connected(&b.id) && b.sync.is_connected(&a.id));
}

#[test]
fn connecting_sends_only_a_clipboard_that_may_be_shared() {
    for (i, (local_only, sync, deleted)) in [
        (false, "true", false),
        (true, "true", false),
        (false, "false", false),
        // Its flag is gone with it.
        (true, "true", true),
    ]
    .into_iter()
    .enumerate()
    {
        let port = 6211 + 2 * i as u16;
        let a = node(port, None);
        let b = node(port + 1, None);
        pair(&a, &b);
        pair(&b, &a);
        let hash = a.store.append_event(b"text", "Local").unwrap();
        a.store
            .mark_event_local_only_by_hash(&hash, local_only)
            .unwrap();
        if deleted {
            a.store.clear_events().unwrap();
        }
        a.store.set_state("last_sync_timestamp", "1").unwrap();
        a.store.set_state("last_clipboard_content", "text").unwrap();
        a.store.set_setting("sync_enabled", sync, 1).unwrap();
        listen(&b);
        connect(&a, &b, port + 1);
        eventually("session", || a.sync.is_connected(&b.id));

        // Whatever is sent on connection arrives before this.
        let key = "last".to_string();
        a.sync
            .send_to_peer(&b.id, SyncMessage::NotificationDismiss { key });
        let mut sent = false;
        loop {
            match b.ipc.recv_timeout(Duration::from_secs(5)).unwrap() {
                IpcMessage::SetClipboard { .. } => sent = true,
                IpcMessage::NotificationDismissed { .. } => break,
                _ => {}
            }
        }
        assert_eq!(sent, i == 0, "case {i}");
    }
}

#[test]
fn an_answer_counts_only_for_the_pairing_it_was_given_to() {
    let victim = node(6221, None);
    let peer = node(6222, None);
    victim.pm.initiate_remote_pairing(peer.id.clone());
    let answer = || {
        let slot = victim.pairing.lock();
        let answer = *slot.as_ref().unwrap().confirmed.lock();
        answer
    };

    assert!(!victim.pm.answer_pairing("other", true));
    assert_eq!(answer(), None);
    // Nobody can have compared a PIN that is not there yet.
    assert!(!victim.pm.answer_pairing(&peer.id, true));
    assert_eq!(answer(), None);
    victim.pairing.lock().as_mut().unwrap().pin = "1234".into();
    assert!(victim.pm.answer_pairing(&peer.id, true));
    assert_eq!(answer(), Some(true));
}

#[test]
fn trickling_device_cannot_hold_the_screen() {
    use std::io::Write;
    let victim = node(6111, None);
    let stranger = node(6112, None);
    listen(&victim);
    let stream = std::net::TcpStream::connect("127.0.0.1:6111").unwrap();
    let (mut ws, _) = tungstenite::client("ws://127.0.0.1:6111/pairing", stream).unwrap();
    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &stranger.key)
        .build_initiator()
        .unwrap();
    let key = stranger.store.get_local_static_key().unwrap();
    let mut commit = blake3::Hasher::new_derive_key("cdus-v1-sas-commit");
    commit.update(&[7; 32]).update(&key);
    let mut first = vec![0x00];
    first.extend(write(&mut noise, commit.finalize().as_bytes()));
    ws.send(tungstenite::Message::Binary(first)).unwrap();
    let reply = ws.read().unwrap().into_data();
    noise.read_message(&reply, &mut [0u8; 2048]).unwrap();
    let last = last_payload(&stranger.id, Some(hex::encode([7u8; 32])));
    let last = write(&mut noise, &serde_json::to_vec(&last).unwrap());
    ws.send(tungstenite::Message::Binary(last)).unwrap();
    eventually("request", || on_screen(&victim).is_some());

    // A frame that never ends, one byte at a time.
    let mut raw = ws.get_ref().try_clone().unwrap();
    raw.write_all(&[0x82, 0xFF, 0, 0, 0, 0, 0, 0x10, 0, 0, 1, 2, 3, 4])
        .unwrap();
    thread::spawn(move || {
        while raw.write_all(&[0]).is_ok() {
            thread::sleep(Duration::from_millis(20));
        }
    });
    thread::sleep(Duration::from_millis(500));
    assert!(victim.pm.answer_pairing(&stranger.id, false));
    eventually("decline", || on_screen(&victim).is_none());
}

#[test]
fn unfinished_relay_handshake_blocks_nobody() {
    let victim = node(6121, None);
    let stranger = node(6122, None);
    let peer = node(6123, None);
    let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &stranger.key)
        .build_initiator()
        .unwrap();
    let mut msg = vec![0x00];
    msg.extend(write(&mut noise, &[1; 32]));
    deliver(&victim, &stranger.id, RelaySignal::Noise(msg));
    next_reply(&victim);
    assert_eq!(on_screen(&victim), None, "there is no PIN to show yet");

    peer.pm.initiate_remote_pairing(victim.id.clone());
    forward(&peer, &victim);
    forward(&victim, &peer);
    forward(&peer, &victim);
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));
    assert_eq!(shown_pin(&victim), shown_pin(&peer));
}

#[test]
fn unfinished_relay_handshakes_do_not_pile_up() {
    let victim = node(6131, None);
    let peer = node(6132, None);
    for i in 0..200 {
        let mut noise = builder("Noise_XX_25519_ChaChaPoly_BLAKE2s", &peer.key)
            .build_initiator()
            .unwrap();
        let mut msg = vec![0x00];
        msg.extend(write(&mut noise, &[1; 32]));
        send(&victim, &format!("stranger-{i}"), msg);
    }
    assert!(victim.pm.relay_slot_count() <= 64);

    peer.pm.initiate_remote_pairing(victim.id.clone());
    victim.relay_out.drain();
    forward(&peer, &victim);
    forward(&victim, &peer);
    forward(&peer, &victim);
    assert_eq!(on_screen(&victim), Some(peer.id.clone()));
}

/// XX pairing over the relay by a device that offers this QR secret.
fn pair_with_secret(victim: &Node, peer: &Node, secret: Option<&str>) {
    let key = peer.store.get_local_static_key().unwrap();
    let mut commit = blake3::Hasher::new_derive_key("cdus-v1-sas-commit");
    commit.update(&[7; 32]).update(&key);
    let mut last = last_payload(&peer.id, Some(hex::encode([7u8; 32])));
    last["oob_secret"] = secret.into();
    relay_xx(victim, peer, commit.finalize().as_bytes(), last);
}

#[test]
fn stranger_cannot_cancel_a_qr_pairing() {
    let shown = node(6141, None);
    let stranger = node(6142, None);
    let guesser = node(6143, None);
    let scanner = node(6144, None);
    let thief = node(6145, None);
    let qr = shown.pm.generate_qr_payload().unwrap();
    let secret = shown.pm.parse_qr_payload(&qr).unwrap().1;

    pair_with_secret(&shown, &stranger, None);
    assert!(!confirmed_for(&shown, &stranger));
    let on_top = shown.pairing.lock().as_ref().map(|s| s.silent);
    assert_eq!(on_top, Some(false), "the user has to see and answer it");
    pair_with_secret(&shown, &guesser, Some("00"));
    assert!(!confirmed_for(&shown, &guesser));

    // Still works, although the stranger waits for an answer.
    scanner.pm.pair_with_qr(qr).unwrap();
    shown.relay_out.drain();
    forward(&scanner, &shown);
    forward(&shown, &scanner);
    forward(&scanner, &shown);
    assert!(confirmed(&scanner));
    assert!(confirmed_for(&shown, &scanner));

    shown.relay_out.drain();
    pair_with_secret(&shown, &thief, Some(&secret));
    assert!(!confirmed_for(&shown, &thief), "secret used twice");
}

#[test]
fn simultaneous_reconnects_end_in_one_handshake() {
    let a = node(6151, None);
    let b = node(6152, None);
    pair(&a, &b);
    pair(&b, &a);
    a.pm.reconnect_known_device(b.id.clone());
    b.pm.reconnect_known_device(a.id.clone());
    let sent = |n: &Node| RelaySignal::Noise(next_reply(n));
    let (from_a, from_b) = (sent(&a), sent(&b));
    deliver(&b, &a.id, from_a);
    deliver(&a, &b.id, from_b);

    let (one, other) = if a.relay_out.is_empty() {
        (&b, &a)
    } else {
        (&a, &b)
    };
    deliver(other, &one.id, sent(one));
    let finished = |n: &Node, peer: &Node| {
        let slot = n.pm.relay_slot(&peer.id);
        let state = slot.lock();
        state.as_ref().is_some_and(|s| {
            let noise = s.handshake.lock();
            noise.as_ref().is_some_and(|n| n.is_handshake_finished())
        })
    };
    assert!(finished(one, other) && finished(other, one));
    assert!(other.relay_out.is_empty(), "both gave way");
}

#[test]
fn revoked_device_cannot_connect() {
    let victim = node(6161, None);
    let revoked = node(6162, None);
    victim.store.record_revoked_device(&revoked.id, 1).unwrap();
    listen(&victim);
    connect(&revoked, &victim, 6161);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(on_screen(&victim), None);

    let locked = node(6163, None);
    let peer = node(6164, None);
    locked.store.record_revoked_device(&locked.id, 1).unwrap();
    listen(&locked);
    connect(&peer, &locked, 6163);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(on_screen(&locked), None);
}

#[test]
fn two_users_can_ask_each_other_at_once() {
    let (one, other) = (node(6231, None), node(6232, None));
    one.pm.initiate_remote_pairing(other.id.clone());
    other.pm.initiate_remote_pairing(one.id.clone());
    // Both requests cross, then whoever has something to say goes on.
    forward(&one, &other);
    forward(&other, &one);
    for _ in 0..4 {
        for (from, to) in [(&one, &other), (&other, &one)] {
            while let Ok(msg) = from.relay_out.try_recv() {
                let bytes = general_purpose::STANDARD.decode(msg.payload).unwrap();
                to.pm.handle_relay_message(from.id.clone(), bytes);
            }
        }
    }
    let pin = shown_pin(&one).unwrap();
    assert_eq!(pin.len(), 4);
    assert_eq!(shown_pin(&other), Some(pin));
}

#[test]
fn a_scanned_qr_code_survives_a_connection_to_another_device() {
    let scanner = node(6241, None);
    let shown = node(6242, None);
    let other = node(6243, None);
    let impostor = node(6244, Some(&shown.id));
    listen(&other);
    listen(&impostor);
    scanner
        .pm
        .pair_with_qr(shown.pm.generate_qr_payload().unwrap())
        .unwrap();
    *scanner.pairing.lock() = None; // drop the relay attempt
    connect(&scanner, &other, 6243);
    eventually("other", || on_screen(&scanner) == Some(other.id.clone()));
    *scanner.pairing.lock() = None;

    connect(&scanner, &impostor, 6244);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(on_screen(&scanner), None);
}

// "Disconnect" lasts until this user connects again, whatever the other device does.

fn session(a: &Node, b: &Node) -> bool {
    a.sync.is_connected(&b.id) && b.sync.is_connected(&a.id)
}

fn sessions(a: &Node, b: &Node) -> bool {
    a.sync.is_connected(&b.id) || b.sync.is_connected(&a.id)
}

#[test]
fn a_disconnected_device_is_refused_over_wifi_until_our_user_connects() {
    let (a, b) = (node(6251, None), node(6252, None));
    pair(&a, &b);
    pair(&b, &a);
    listen(&a);
    listen(&b);
    connect(&a, &b, 6252);
    eventually("session", || session(&a, &b));

    a.pm.disconnect_device(&b.id);
    eventually("disconnect", || !sessions(&a, &b));
    a.ipc.drain();
    b.ipc.drain();
    // What the auto-reconnect loop of B does.
    connect(&b, &a, 6251);
    thread::sleep(Duration::from_secs(1));
    assert!(!sessions(&a, &b));
    assert!(b.store.is_device_paired(&a.id).unwrap());
    // Each event would be an error dialog or a toast, at every attempt.
    assert_eq!(b.ipc.drain().collect::<Vec<_>>(), []);
    assert_eq!(a.ipc.drain().collect::<Vec<_>>(), []);

    a.sync.clear_manual_disconnect(&b.id);
    connect(&a, &b, 6252);
    eventually("new session", || session(&a, &b));
    let clip = SyncMessage::ClipboardUpdate {
        content: "back".into(),
        timestamp: 1,
    };
    assert!(a.sync.send_to_peer(&b.id, clip));
    eventually(
        "clipboard",
        || matches!(b.ipc.try_recv(), Ok(IpcMessage::SetClipboard { content, .. }) if content == "back"),
    );
}

#[test]
fn a_running_attempt_does_not_undo_a_disconnect() {
    let (a, b) = (node(6253, None), node(6254, None));
    pair(&a, &b);
    pair(&b, &a);
    listen(&b);
    // Holds up the attempt until the user has disconnected the device.
    let gate = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    connect(&a, &b, gate.local_addr().unwrap().port());
    a.pm.disconnect_device(&b.id);
    let near = gate.accept().unwrap().0;
    let far = std::net::TcpStream::connect("127.0.0.1:6254").unwrap();
    for (from, to) in [(&near, &far), (&far, &near)] {
        let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
        thread::spawn(move || {
            let _ = std::io::copy(&mut from, &mut to);
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
    }
    // The loop goes on with the next address, and then with the relay.
    assert!(!a
        .pm
        .initiate_pairing("127.0.0.1:6254".parse().unwrap(), Some(b.id.clone())));
    a.pm.reconnect_known_device(b.id.clone());

    assert!(a.relay_out.is_empty(), "asked over the relay");
    thread::sleep(Duration::from_secs(1));
    assert!(!sessions(&a, &b));
    assert!(a.ipc.is_empty(), "{:?}", a.ipc.try_recv());
    assert!(a.sync.is_manually_disconnected(&b.id));
}

#[test]
fn a_disconnected_device_is_refused_over_the_relay() {
    let (a, b) = (node(6255, None), node(6256, None));
    pair(&a, &b);
    pair(&b, &a);
    // A handshake that has begun does not go on.
    a.pm.reconnect_known_device(b.id.clone());
    forward(&a, &b);
    a.pm.disconnect_device(&b.id);
    forward(&b, &a);
    deliver(&a, &b.id, RelaySignal::Ready { session: [0; 8] });
    assert!(a.relay_out.is_empty(), "answered");
    // Neither does a new one start. The other device is told, so that it stops waiting.
    let request = ik_request(&a, &b);
    send(&a, &b.id, request);

    let answer = a.relay_out.try_recv().unwrap().payload;
    let answer = general_purpose::STANDARD.decode(answer).unwrap();
    assert!(matches!(
        serde_json::from_slice(&answer),
        Ok(RelaySignal::PairingError { message, .. }) if message == "disconnected"
    ));
    assert!(a.relay_out.is_empty(), "answered twice");
    assert!(!confirmed_for(&a, &b));
    assert!(a.ipc.is_empty(), "{:?}", a.ipc.try_recv());
    assert_eq!(on_screen(&a), None);
}

#[test]
fn a_disconnected_device_can_pair_anew_if_our_user_agrees() {
    let (a, b) = (node(6257, None), node(6258, None));
    pair(&a, &b);
    listen(&a);
    a.pm.disconnect_device(&b.id);
    // B has unpaired A, and its user pairs again.
    connect(&b, &a, 6257);
    eventually("request", || on_screen(&a) == Some(b.id.clone()));
    eventually("PIN", || on_screen(&b) == Some(a.id.clone()));
    assert_eq!(shown_pin(&a), shown_pin(&b));
    assert!(a.sync.is_manually_disconnected(&b.id));
    assert!(a.pm.answer_pairing(&b.id, true));
    assert!(b.pm.answer_pairing(&a.id, true));
    eventually("session", || session(&a, &b));

    a.pm.disconnect_device(&b.id);
    eventually("disconnect", || !sessions(&a, &b));
    b.store.remove_paired_device(&a.id).unwrap();
    a.relay_out.drain();
    b.relay_out.drain();
    b.pm.initiate_remote_pairing(a.id.clone());
    forward(&b, &a);
    forward(&a, &b);
    forward(&b, &a);
    assert_eq!(on_screen(&a), Some(b.id.clone()));
    assert!(!confirmed(&a));
    assert_eq!(shown_pin(&a), shown_pin(&b));
    assert!(a.pm.answer_pairing(&b.id, true));
    assert!(!a.sync.is_manually_disconnected(&b.id));
}

#[test]
fn connecting_to_an_address_ends_a_disconnect() {
    let (a, b) = (node(6259, None), node(6260, None));
    pair(&a, &b);
    pair(&b, &a);
    listen(&b);
    a.pm.disconnect_device(&b.id);
    // The user typed it in: whose it is, only the handshake tells.
    a.pm.initiate_pairing("127.0.0.1:6260".parse().unwrap(), None);
    eventually("session", || session(&a, &b));
}

#[test]
fn a_refused_attempt_over_the_relay_does_not_block_our_users_connect() {
    // Only the device with the higher ID keeps waiting when both have asked.
    let (one, other) = (node(6261, None), node(6262, None));
    let (a, b) = if one.id < other.id {
        (one, other)
    } else {
        (other, one)
    };
    pair(&a, &b);
    pair(&b, &a);
    a.pm.disconnect_device(&b.id);
    b.pm.reconnect_known_device(a.id.clone());
    forward(&b, &a);
    forward(&a, &b);
    assert!(b.ipc.is_empty(), "{:?}", b.ipc.try_recv());

    a.sync.clear_manual_disconnect(&b.id);
    a.pm.reconnect_known_device(b.id.clone());
    forward(&a, &b);
    assert!(b.relay_out.recv_timeout(Duration::from_secs(2)).is_ok());
}

#[test]
fn a_disconnected_device_that_connects_by_address_is_refused_quietly() {
    let (a, b) = (node(6263, None), node(6264, None));
    pair(&a, &b);
    pair(&b, &a);
    listen(&a);
    a.pm.disconnect_device(&b.id);
    b.pm.initiate_pairing("127.0.0.1:6263".parse().unwrap(), None);
    // Without the refusal, both report an error after 2 s.
    let quiet = |n: &Node, wait| n.ipc.recv_timeout(Duration::from_secs(wait)).is_err();
    assert!(quiet(&b, 3) && quiet(&a, 1));
    assert_eq!(on_screen(&a), None);
    assert!(!session(&a, &b));
}

/// Carries what the nodes send each other, as the relay does. Returns the number of
/// session frames so far.
fn relay_between(a: &Node, b: &Node) -> Arc<AtomicUsize> {
    let frames = Arc::new(AtomicUsize::new(0));
    for (from, to) in [(a, b), (b, a)] {
        let (out, id, pm) = (from.relay_out.clone(), from.id.clone(), to.pm.clone());
        let frames = Arc::clone(&frames);
        thread::spawn(move || {
            for msg in out.iter() {
                let bytes = general_purpose::STANDARD.decode(msg.payload).unwrap();
                frames.fetch_add((bytes[0] == 2) as usize, Ordering::SeqCst);
                pm.handle_relay_message(id.clone(), bytes);
            }
        });
    }
    frames
}

fn clip(content: String) -> SyncMessage {
    SyncMessage::ClipboardUpdate {
        content,
        timestamp: 1,
    }
}

/// The clipboard contents that arrive, until there are `count`.
fn clips(n: &Node, count: usize) -> Vec<String> {
    let mut got = Vec::new();
    while got.len() < count {
        match n.ipc.recv_timeout(Duration::from_secs(10)).unwrap() {
            IpcMessage::SetClipboard { content, .. } => got.push(content),
            IpcMessage::PairingResult { .. } => panic!("reported a reconnect as a new pairing"),
            _ => {}
        }
    }
    got
}

#[test]
fn everything_arrives_in_order_over_the_relay() {
    for (port, both) in [(6265, false), (6267, true)] {
        let (a, b) = (node(port, None), node(port + 1, None));
        pair(&a, &b);
        pair(&b, &a);
        relay_between(&a, &b);
        a.pm.reconnect_known_device(b.id.clone());
        if both {
            b.pm.reconnect_known_device(a.id.clone());
        }
        eventually("session", || session(&a, &b));

        // Many small ones, and one that takes more frames than may be under way.
        let mut sent: Vec<String> = (0..40).map(|i| i.to_string()).collect();
        sent.insert(20, "x".repeat(1 << 20));
        for text in &sent {
            assert!(a.sync.send_to_peer(&b.id, clip(text.clone())));
            assert!(b.sync.send_to_peer(&a.id, clip(text.clone())));
        }
        assert!(clips(&b, sent.len()) == sent, "a to b, both: {both}");
        assert!(clips(&a, sent.len()) == sent, "b to a, both: {both}");

        a.pm.disconnect_device(&b.id);
        eventually("disconnect", || !sessions(&a, &b));
        a.sync.clear_manual_disconnect(&b.id);
        a.pm.reconnect_known_device(b.id.clone());
        eventually("second session", || session(&a, &b));
        assert!(a.sync.send_to_peer(&b.id, clip("again".into())));
        assert_eq!(clips(&b, 1), ["again"]);
    }
}

#[test]
fn new_devices_pair_and_sync_over_the_relay() {
    let (a, b) = (node(6269, None), node(6270, None));
    relay_between(&a, &b);
    a.pm.initiate_remote_pairing(b.id.clone());
    eventually("PINs", || {
        shown_pin(&a).is_some_and(|p| p.len() == 4) && shown_pin(&a) == shown_pin(&b)
    });
    assert!(a.pm.answer_pairing(&b.id, true));
    thread::sleep(Duration::from_millis(500));
    assert!(!sessions(&a, &b), "b has not agreed");
    assert!(b.pm.answer_pairing(&a.id, true));
    eventually("session", || session(&a, &b));
    for (n, peer) in [(&a, &b), (&b, &a)] {
        assert_eq!(
            saved_key(n, &peer.id),
            peer.store.get_local_static_key().unwrap()
        );
        assert!(n
            .ipc
            .drain()
            .any(|m| matches!(m, IpcMessage::PairingResult { success: true, .. })));
    }
}

#[test]
fn a_slow_peer_is_not_flooded_and_frames_of_other_sessions_are_ignored() {
    let (a, b) = (node(6271, None), node(6272, None));
    pair(&a, &b);
    pair(&b, &a);
    let frames = relay_between(&a, &b);
    a.pm.reconnect_known_device(b.id.clone());
    eventually("session", || session(&a, &b));
    for frame in [vec![2], vec![2; 9], vec![2; 100]] {
        a.pm.handle_relay_message(b.id.clone(), frame);
    }
    assert!(a.sync.send_to_peer(&b.id, clip("still works".into())));
    assert_eq!(clips(&b, 1), ["still works"]);

    // From now on nobody confirms anything: b no longer exists for the relay.
    b.pm.forget_relay_session(&a.id);
    thread::sleep(Duration::from_millis(500));
    let before = frames.load(Ordering::SeqCst);
    assert!(a.sync.send_to_peer(&b.id, clip("x".repeat(2 << 20))));
    thread::sleep(Duration::from_secs(1));
    let sent = frames.load(Ordering::SeqCst) - before;
    assert!((1..=16).contains(&sent), "{sent} frames");
}

#[test]
fn a_late_reply_is_not_taken_for_a_request() {
    let (a, b) = (node(6277, None), node(6278, None));
    pair(&a, &b);
    for first in [0, 1, 7] {
        let mut late = vec![7; 300];
        late[0] = first;
        deliver(&a, &b.id, RelaySignal::Noise(late));
        assert!(a.relay_out.is_empty(), "answered {first}");
    }
}

#[test]
fn asking_right_after_answering_does_not_stop_the_connection() {
    // Which side gives way depends on the node IDs, so each of them answers once.
    for port in [6273, 6275] {
        let (one, other) = (node(port, None), node(port + 1, None));
        let (a, b) = if (one.id < other.id) == (port == 6273) {
            (one, other)
        } else {
            (other, one)
        };
        pair(&a, &b);
        pair(&b, &a);
        a.pm.reconnect_known_device(b.id.clone());
        forward(&a, &b);
        // As when both auto-reconnect loops run at nearly the same time.
        b.pm.reconnect_known_device(a.id.clone());
        relay_between(&a, &b);
        eventually("session", || session(&a, &b));
    }
}

/// Two devices that only the relay connects.
fn relayed(port: u16) -> (Node, Node) {
    let (a, b) = (node(port, None), node(port + 1, None));
    pair(&a, &b);
    pair(&b, &a);
    relay_between(&a, &b);
    a.pm.reconnect_known_device(b.id.clone());
    eventually("session", || session(&a, &b));
    (a, b)
}

fn some_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i / 7 % 251) as u8).collect()
}

/// Records a file of `from` that `send` can send.
fn add_file(from: &Node, to: &Node, name: &str, content: &[u8]) -> String {
    let path = from.dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    let hash = blake3::hash(content).to_hex().to_string();
    let (path, size) = (path.to_string_lossy(), content.len() as u64);
    from.store
        .create_transfer(name, "outgoing", &to.id, &path, name, size, 262144, &hash)
        .unwrap();
    name.to_string()
}

fn send_file(from: &Node, to: &Node, id: &str) {
    let size = from.store.get_transfer(id).unwrap().unwrap().total_bytes as u64;
    let stream = || crate::open_file_stream(&from.lm, &from.sync, &to.id, id, size);
    assert!(stream().is_ok());
    let (lm, sync, peer) = (from.lm.clone(), from.sync.clone(), to.id.clone());
    let (store, id) = (from.store.clone(), id.to_string());
    thread::spawn(move || {
        let stream = crate::open_file_stream(&lm, &sync, &peer, &id, size).unwrap();
        handle_outgoing_transfer(stream, store, id, lm.get_transfer_manager())
    });
}

fn accept_file(n: &Node) {
    loop {
        let event = n.progress.recv_timeout(Duration::from_secs(10)).unwrap();
        if let ProgressEvent::IncomingRequest { transfer_id, .. } = event {
            let files = n.lm.get_transfer_manager();
            return files.handle_decision(&transfer_id, true);
        }
    }
}

fn file_status(n: &Node, id: &str) -> String {
    n.store.get_transfer(id).unwrap().unwrap().status
}

#[test]
fn files_cross_the_relay_both_ways_and_let_the_clipboard_pass() {
    let (a, b) = relayed(6301);
    let content = some_bytes(9_000_001);
    let there = add_file(&a, &b, "there.bin", &content);
    let back = add_file(&b, &a, "back.bin", &content[..700_000]);
    send_file(&a, &b, &there);
    send_file(&b, &a, &back);
    accept_file(&a);
    accept_file(&b);
    eventually("start", || {
        b.store
            .get_transfer(&there)
            .unwrap()
            .is_some_and(|t| t.bytes_confirmed > 0)
    });
    assert!(a.sync.send_to_peer(&b.id, clip("quick".into())));
    assert_eq!(clips(&b, 1), ["quick"]);
    assert_eq!(
        file_status(&b, &there),
        "in_progress",
        "came after the file"
    );

    eventually("files", || {
        [&a, &b].iter().all(|n| {
            [&there, &back]
                .iter()
                .all(|id| file_status(n, id) == "complete")
        })
    });
    let received = |n: &Node, name: &str| std::fs::read(n.dir.path().join("received").join(name));
    assert!(received(&b, "there.bin").unwrap() == content);
    assert!(received(&a, "back.bin").unwrap() == content[..700_000]);
}

#[test]
fn a_file_continues_after_the_relay_session_was_lost() {
    let (a, b) = relayed(6303);
    let content = some_bytes(20_000_000);
    let id = add_file(&a, &b, "big.bin", &content);
    send_file(&a, &b, &id);
    accept_file(&b);
    let confirmed = || b.store.get_transfer(&id).unwrap().unwrap().bytes_confirmed;
    eventually("part of the file", || confirmed() > 1_000_000);
    a.pm.disconnect_device(&b.id);
    eventually("pause", || {
        file_status(&a, &id) == "paused" && file_status(&b, &id) == "paused"
    });
    let before = confirmed();
    assert!(before < content.len() as i64, "was already complete");

    a.sync.clear_manual_disconnect(&b.id);
    a.pm.reconnect_known_device(b.id.clone());
    eventually("second session", || session(&a, &b));
    send_file(&a, &b, &id);
    accept_file(&b);
    eventually("rest", || file_status(&a, &id) == "complete");
    let received = b.dir.path().join("received/big.bin");
    assert!(std::fs::read(received).unwrap() == content);
}

#[test]
fn cancelling_a_file_on_the_relay_stops_both_sides() {
    let (a, b) = relayed(6305);
    for canceller in [&a, &b] {
        let name = format!("{}.bin", &canceller.id[..20]);
        let id = add_file(&a, &b, &name, &some_bytes(60_000_000));
        send_file(&a, &b, &id);
        accept_file(&b);
        eventually("start", || file_status(&b, &id) == "in_progress");
        canceller.lm.get_transfer_manager().cancel_transfer(&id);
        eventually("stop", || {
            file_status(&a, &id) == "paused" && file_status(&b, &id) == "paused"
        });
    }
    assert!(session(&a, &b));
}

#[test]
fn a_transfer_that_ended_without_a_word_stops_the_other_side() {
    let (a, b) = relayed(6307);
    let id = add_file(&a, &b, "gone.bin", &some_bytes(60_000_000));
    send_file(&a, &b, &id);
    accept_file(&b);
    eventually("start", || file_status(&b, &id) == "in_progress");
    b.lm.get_transfer_manager().simulate_crash(&id);
    eventually("stop", || file_status(&a, &id) == "paused");
}

#[test]
fn files_over_the_limit_are_not_sent_through_the_relay() {
    let (a, b) = relayed(6309);
    let open = |size| crate::open_file_stream(&a.lm, &a.sync, &b.id, "id", size);
    assert!(open(MAX_RELAY_FILE).is_ok());
    let error = open(MAX_RELAY_FILE + 1).err().unwrap().to_string();
    assert!(error.contains("100 MB"), "{error}");
}
