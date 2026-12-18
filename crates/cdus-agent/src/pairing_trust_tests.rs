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
