//! Each test plays an attacker who knows a paired device's ID (it is public:
//! mDNS advertises it) but does not hold that device's private key.
use crate::file_transfer::FileTransferManager;
use crate::libp2p_manager::Libp2pManager;
use crate::pairing::{
    ActivePairingState, HandshakeIntent, HandshakePayload, PairingManager, RelaySignal, SyncManager,
};
use crate::relay::{RelayManager, SignalMessage};
use crate::store::Store;
use crate::turn_manager::TurnManager;
use base64::{engine::general_purpose, Engine as _};
use parking_lot::Mutex;
use snow::{Builder, HandshakeState};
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
    _dir: TempDir,
}

/// `claimed_id` makes the node lie about its ID while using its own key.
fn node(port: u16, claimed_id: Option<&str>) -> Node {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::init(dir.path()).unwrap());
    let (real_id, key) = store.get_or_create_identity(dir.path()).unwrap();
    let id = claimed_id.map(str::to_string).unwrap_or(real_id);
    let (tx, _rx) = flume::unbounded();
    let (relay, relay_out) = RelayManager::new(id.clone(), "http://localhost".into(), tx.clone());
    let ftm = Arc::new(FileTransferManager::new(
        Arc::clone(&store),
        flume::unbounded().0,
    ));
    let lm = Libp2pManager::new(vec![0u8; 32], tx.clone(), Arc::clone(&store), ftm).unwrap();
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
        Arc::new(TurnManager::new().unwrap()),
        Arc::new(lm),
    ));
    Node {
        pm,
        store,
        id,
        key,
        sync,
        pairing,
        relay_out,
        _dir: dir,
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

    assert!(confirmed(&victim));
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
    assert!(confirmed(&shown));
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
