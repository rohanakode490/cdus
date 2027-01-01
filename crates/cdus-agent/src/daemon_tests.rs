//! Behaviour of the daemon loop that desktop and Android share.
use crate::file_transfer::FileTransferManager;
use crate::libp2p_manager::Libp2pManager;
use crate::pairing::{PairingManager, SyncManager};
use crate::relay::RelayManager;
use crate::store::Store;
use crate::{daemon_loop, EVENT_BUS};
use cdus_common::{IpcMessage, ProgressEvent, SyncMessage, TransportType};
use flume::{Receiver, Sender};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{tempdir, TempDir};

struct Engine {
    id: String,
    store: Arc<Store>,
    sync: Arc<SyncManager>,
    lm: Arc<Libp2pManager>,
    pm: Arc<PairingManager>,
    tx: Sender<IpcMessage>,
    rx: Receiver<IpcMessage>,
    progress: Receiver<ProgressEvent>,
    _dir: TempDir,
}

fn engine() -> Engine {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::init(dir.path()).unwrap());
    let (tx, rx) = flume::unbounded();
    let (progress_tx, progress) = flume::unbounded();
    let ftm = Arc::new(FileTransferManager::new(Arc::clone(&store), progress_tx));
    let key: [u8; 32] = rand::random();
    let lm =
        Arc::new(Libp2pManager::new(key.to_vec(), tx.clone(), Arc::clone(&store), ftm).unwrap());
    let id = lm.get_peer_id().to_string();
    let sync = Arc::new(SyncManager::new());
    let (relay, _) = RelayManager::new(id.clone(), "http://127.0.0.1:1".into(), tx.clone());
    let pm = Arc::new(PairingManager::new(
        Arc::clone(&store),
        tx.clone(),
        id.clone(),
        key.to_vec(),
        0,
        Arc::new(Mutex::new(None)),
        Arc::clone(&sync),
        Arc::new(relay),
        Arc::clone(&lm),
    ));
    Engine {
        id,
        store,
        sync,
        lm,
        pm,
        tx,
        rx,
        progress,
        _dir: dir,
    }
}

impl Engine {
    fn daemon(&self, rx: Receiver<IpcMessage>, iterations: Option<usize>) -> impl FnOnce() {
        let tx = self.tx.clone();
        let store = Arc::clone(&self.store);
        let sync = Arc::clone(&self.sync);
        let pm = Arc::clone(&self.pm);
        let lm = Arc::clone(&self.lm);
        move || {
            daemon_loop(
                tx,
                rx,
                iterations,
                store,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(None)),
                sync,
                pm,
                Arc::new(AtomicU64::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                None,
                lm,
            )
        }
    }

    /// Handles these messages and returns.
    fn handle(&self, messages: Vec<IpcMessage>) {
        let (tx, rx) = flume::unbounded();
        for msg in messages {
            tx.send(msg).unwrap();
        }
        self.daemon(rx, Some(1))();
    }

    /// Runs like the real daemon, with libp2p.
    fn start(&self) {
        self.lm.start(Arc::clone(&self.sync));
        thread::spawn(self.daemon(self.rx.clone(), None));
    }

    /// A paired peer with a direct session, seen from its end.
    fn direct_peer(&self, id: &str) -> Receiver<SyncMessage> {
        let (tx, rx) = flume::unbounded();
        self.store.add_paired_device(id, id, None).unwrap();
        self.sync.add_peer(id.into(), tx, TransportType::Lan);
        rx
    }

    fn reaches(&self, other: &Engine) -> bool {
        self.sync.libp2p_connected(&other.lm.get_peer_id())
    }

    fn has_note(&self, doc_id: &str) -> bool {
        self.store.get_note(doc_id).unwrap().is_some()
    }

    fn history(&self) -> Vec<String> {
        let events = self.store.get_recent_events(50).unwrap();
        events.into_iter().map(|e| e.content).collect()
    }

    fn sync_off(&self) {
        self.store.set_setting("sync_enabled", "false", 1).unwrap();
    }
}

fn pair(a: &Engine, b: &Engine) {
    a.store.add_paired_device(&b.id, "Friend", None).unwrap();
    b.store.add_paired_device(&a.id, "Friend", None).unwrap();
}

/// Connects two running engines over libp2p only.
fn connect(a: &Engine, b: &Engine) {
    let is_local = |addr: &libp2p::Multiaddr| addr.to_string().contains("127.0.0.1/tcp");
    eventually("listener", || {
        b.lm.get_listen_addresses().iter().any(is_local)
    });
    let addrs = b.lm.get_listen_addresses();
    let addr = addrs.into_iter().find(is_local).unwrap();
    a.lm.inject_address(b.lm.get_peer_id(), addr);
    eventually("connection", || a.reaches(b) && b.reaches(a));
}

fn eventually(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(10), "no {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn copied(content: &str, timestamp: u64) -> IpcMessage {
    IpcMessage::ClipboardChanged {
        content: content.into(),
        timestamp,
    }
}

fn received(content: &str, timestamp: u64, source: &str) -> IpcMessage {
    IpcMessage::SetClipboard {
        content: content.into(),
        timestamp,
        source: source.into(),
    }
}

fn save_note(doc_id: &str, title: &str) -> IpcMessage {
    IpcMessage::SaveNote {
        doc_id: doc_id.into(),
        title: title.into(),
        content: "Content".into(),
    }
}

#[test]
fn emoji_clipboard_is_handled_and_kept_out_of_the_audit_log() {
    let a = engine();
    // Byte 20 is inside an emoji.
    let (out, inc) = ("a😀😀😀😀😀😀", "b🎉🎉🎉🎉🎉🎉");
    a.handle(vec![
        copied(out, 1),
        received(inc, 2, "Remote"),
        save_note("n", "Secret title"),
    ]);

    assert_eq!(a.history(), [inc, out]);
    for log in a.store.get_audit_logs(50).unwrap() {
        for text in ["😀", "🎉", "Secret title"] {
            assert!(!log.content.contains(text), "logged: {}", log.content);
        }
    }
}

#[test]
fn nothing_is_sent_or_applied_while_sync_is_off() {
    let a = engine();
    let peer = a.direct_peer("peer");
    a.sync_off();

    a.handle(vec![copied("mine", 1), received("theirs", 2, "Remote")]);
    assert_eq!(a.history(), ["mine"]);
    let id = a.store.get_recent_events(1).unwrap()[0].id;
    a.handle(vec![IpcMessage::ToggleLocalOnly {
        id,
        local_only: false,
    }]);
    assert!(peer.is_empty(), "sent: {:?}", peer.try_recv());

    // Copying from the history on this device still works.
    a.handle(vec![received("picked", crate::now_ms(), "Local")]);
    assert_eq!(a.history(), ["picked", "mine"]);
}

#[test]
fn local_only_items_are_not_sent() {
    let a = engine();
    let peer = a.direct_peer("peer");
    let hash = a.store.append_event(b"secret", "Local").unwrap();
    a.store.mark_event_local_only_by_hash(&hash, true).unwrap();

    a.handle(vec![copied("secret", 1)]);
    assert!(peer.is_empty(), "sent: {:?}", peer.try_recv());
    a.handle(vec![copied("public", 2)]);
    assert!(matches!(
        peer.try_recv(),
        Ok(SyncMessage::ClipboardUpdate { content, .. }) if content == "public"
    ));
}

#[test]
fn revoking_this_device_disconnects_its_peers_and_clears_them() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    // mDNS dials that are still under way would connect the two again.
    thread::sleep(Duration::from_secs(3));
    let direct = a.direct_peer("direct");
    a.handle(vec![copied("kept", 1), save_note("kept", "Kept")]);
    while direct.try_recv().is_ok() {}

    // Another device's revocation changes nothing here.
    a.handle(vec![IpcMessage::RevokeDevice { uuid: "x".into() }]);
    assert!(!a.store.is_device_revoked(&a.id).unwrap());
    assert_eq!(a.store.get_paired_devices().unwrap().len(), 2);
    while direct.try_recv().is_ok() {}

    a.handle(vec![IpcMessage::RevokeDevice { uuid: a.id.clone() }]);
    assert!(a.store.is_device_revoked(&a.id).unwrap());
    assert!(a.store.get_paired_devices().unwrap().is_empty());
    assert_eq!(direct.try_recv(), Ok(SyncMessage::Disconnect));
    assert!(!a.sync.is_connected("direct"));
    eventually("disconnect", || !a.reaches(&b));
    assert_eq!(a.history(), ["kept"]);
    assert!(a.has_note("kept"));
}

#[test]
fn a_peer_reached_only_over_libp2p_is_told_that_it_was_revoked() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    // mDNS dials that are still under way would connect the two again.
    thread::sleep(Duration::from_secs(3));

    a.handle(vec![IpcMessage::RevokeDevice { uuid: b.id.clone() }]);
    assert!(!a.store.is_device_paired(&b.id).unwrap());
    assert!(a.store.is_device_revoked(&b.id).unwrap());
    assert!(!a.store.is_device_revoked(&a.id).unwrap());
    eventually("lockout", || b.store.is_device_revoked(&b.id).unwrap());
    eventually("cleared peers", || {
        b.store.get_paired_devices().unwrap().is_empty()
    });
    eventually("disconnect", || !a.reaches(&b));
}

#[test]
fn a_revocation_is_passed_on_once() {
    let a = engine();
    let peer = a.direct_peer("peer");
    let revoked = a.direct_peer("revoked");
    let uuid = "revoked".to_string();
    let is_revocation = |m: SyncMessage| matches!(m, SyncMessage::DeviceRevocation { device_id, .. } if device_id == "revoked");

    a.handle(vec![IpcMessage::RevokeDevice { uuid: uuid.clone() }]);
    assert!(is_revocation(peer.try_recv().unwrap()));
    assert!(is_revocation(revoked.try_recv().unwrap()));
    assert_eq!(revoked.try_recv(), Ok(SyncMessage::Disconnect));

    // The peer passes it on in turn.
    a.handle(vec![IpcMessage::RevokeDevice { uuid }]);
    assert!(peer.is_empty(), "sent again: {:?}", peer.try_recv());
}

#[test]
fn two_engines_sync_a_note_and_go_quiet() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    let (event_tx, events) = flume::unbounded();
    EVENT_BUS.lock().push(event_tx);

    a.tx.send(save_note("quiet", "Title")).unwrap();
    eventually("note", || b.has_note("quiet"));
    thread::sleep(Duration::from_secs(2));
    let updates = events
        .try_iter()
        .filter(|e| matches!(e, IpcMessage::NoteUpdated(n) if n.doc_id == "quiet"))
        .count();
    assert_eq!(updates, 2, "one for each device");
    assert_eq!(
        a.store.get_note("quiet").unwrap().unwrap().0,
        b.store.get_note("quiet").unwrap().unwrap().0
    );
}

#[test]
fn a_new_libp2p_peer_gets_notes_and_settings_but_no_deleted_note() {
    let a = engine();
    let b = engine();
    for e in [&a, &b] {
        e.handle(vec![save_note("deleted", "Old")]);
        e.start();
    }
    b.handle(vec![IpcMessage::DeleteNote {
        doc_id: "deleted".into(),
    }]);
    a.handle(vec![save_note("new", "New")]);
    // Older versions stored local settings among the synced ones.
    a.store.set_setting("device_name", "A", 5).unwrap();
    a.store.set_setting("clipboard_limit", "7", 5).unwrap();
    pair(&a, &b);
    connect(&a, &b);

    eventually("new note", || b.has_note("new"));
    eventually("deletion", || !a.has_note("deleted"));
    assert!(!b.has_note("deleted"));
    eventually("setting", || {
        b.store.get_setting("clipboard_limit").unwrap().is_some()
    });
    assert_eq!(b.store.get_setting("device_name").unwrap(), None);
}

#[test]
fn a_note_that_cannot_be_saved_is_not_announced() {
    let a = engine();
    let peer = a.direct_peer("peer");
    a.store.delete_note("gone").unwrap();
    a.handle(vec![save_note("gone", "Title")]);
    assert!(peer.is_empty(), "sent: {:?}", peer.try_recv());
}

#[test]
fn peers_cannot_change_device_local_settings() {
    let a = engine();
    let changed = |key: &str| IpcMessage::SettingChanged {
        key: key.into(),
        value: "true".into(),
        timestamp: 9,
    };
    a.handle(vec![
        changed("device_name"),
        changed("link_previews"),
        changed("sync_enabled"),
    ]);
    let settings = a.store.get_all_settings().unwrap();
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].key, "sync_enabled");
}

#[test]
fn a_new_clipboard_limit_applies_at_once() {
    let a = engine();
    a.handle((1..=4).map(|i| copied(&i.to_string(), i)).collect());
    a.handle(vec![IpcMessage::UpdateSetting {
        key: "clipboard_limit".into(),
        value: "2".into(),
    }]);
    assert_eq!(a.history(), ["4", "3"]);
}

#[test]
fn the_end_of_a_direct_session_keeps_the_libp2p_connection() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    a.handle(vec![IpcMessage::PeerDisconnected {
        node_id: b.id.clone(),
    }]);
    // Checked all along: mDNS may connect the two again.
    for _ in 0..200 {
        assert!(a.reaches(&b));
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_resume_that_cannot_start_is_reported() {
    let a = engine();
    let b = engine();
    a.store
        .create_transfer("t", "outgoing", &b.id, "/x", "x", 1, 1, "h")
        .unwrap();
    a.handle(vec![IpcMessage::ResumeFileTransfer {
        transfer_id: "t".into(),
    }]);
    match a.progress.recv_timeout(Duration::from_secs(5)) {
        Ok(ProgressEvent::Failed { transfer_id, .. }) => assert_eq!(transfer_id, "t"),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn a_peer_that_saves_the_pairing_late_still_gets_everything() {
    let a = engine();
    let b = engine();
    a.handle(vec![
        save_note("late", "Late"),
        IpcMessage::UpdateSetting {
            key: "clipboard_limit".into(),
            value: "7".into(),
        },
        copied("copied", 1),
    ]);
    a.store.delete_note("deleted").unwrap();
    b.handle(vec![save_note("deleted", "Old")]);
    a.start();
    b.start();
    a.store.add_paired_device(&b.id, "Friend", None).unwrap();
    connect(&a, &b);
    thread::sleep(Duration::from_millis(2500));
    assert!(
        !b.has_note("late"),
        "nothing is accepted before the pairing"
    );

    b.store.add_paired_device(&a.id, "Friend", None).unwrap();
    eventually("note", || b.has_note("late"));
    eventually("setting", || {
        b.store.get_setting("clipboard_limit").unwrap().is_some()
    });
    eventually("clipboard", || b.history() == ["copied"]);
    eventually("deletion", || !b.has_note("deleted"));
}

#[test]
fn a_revoked_peer_with_a_relay_session_is_told_over_libp2p() {
    let a = engine();
    let b = engine();
    a.store.add_paired_device(&b.id, "Friend", None).unwrap();
    let (libp2p, requests) = flume::unbounded();
    a.sync.attach_libp2p(Arc::clone(&a.store), libp2p);
    a.sync.set_libp2p_connected(b.lm.get_peer_id(), true);
    let (relay, session) = flume::unbounded();
    a.sync.add_peer(b.id.clone(), relay, TransportType::Relay);

    a.handle(vec![IpcMessage::RevokeDevice { uuid: b.id.clone() }]);
    assert!(matches!(
        requests.try_recv(),
        Ok((_, SyncMessage::DeviceRevocation { .. }))
    ));
    assert_eq!(session.try_recv(), Ok(SyncMessage::Disconnect));
    // It would overtake the message. The connection closes when that is answered.
    assert!(a.lm.command_rx.is_empty());
}

#[test]
fn a_fast_clock_of_a_peer_does_not_stop_local_changes() {
    for ahead in [crate::now_ms() + 3_600_000, u64::MAX] {
        let a = engine();
        let peer = a.direct_peer("peer");
        // Written directly, as an older version would have.
        a.store.set_setting("sync_enabled", "true", ahead).unwrap();
        a.store
            .set_state("last_sync_timestamp", &ahead.to_string())
            .unwrap();
        a.handle(vec![copied("mine", crate::now_ms())]);
        assert_eq!(a.history(), ["mine"], "after {ahead}");
        match peer.try_recv() {
            Ok(SyncMessage::ClipboardUpdate { timestamp, .. }) => {
                assert!(timestamp > ahead || ahead == u64::MAX, "peers ignore it")
            }
            other => panic!("not sent: {other:?}"),
        }

        a.handle(vec![IpcMessage::UpdateSetting {
            key: "sync_enabled".into(),
            value: "false".into(),
        }]);
        assert!(!a.store.sync_enabled(), "after {ahead}");
    }
}

#[test]
fn an_absurd_timestamp_of_a_peer_is_ignored() {
    let a = engine();
    a.handle(vec![
        received("theirs", u64::MAX, "Remote"),
        IpcMessage::SettingChanged {
            key: "sync_enabled".into(),
            value: "false".into(),
            timestamp: u64::MAX,
        },
    ]);
    assert!(a.history().is_empty());
    assert!(a.store.sync_enabled());
    // It would keep every later one out.
    a.handle(vec![received("later", 5, "Remote")]);
    assert_eq!(a.history(), ["later"]);
}

#[test]
fn files_go_on_over_libp2p_when_a_direct_session_ends() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    let transfers = a.lm.get_transfer_manager();
    let cancelled = |peer: &str| {
        let (cancel, asked) = flume::bounded(1);
        a.store
            .create_transfer(peer, "outgoing", peer, "/x", "x", 1, 1, "h")
            .unwrap();
        transfers.cancel_tokens.lock().insert(peer.into(), cancel);
        a.handle(vec![IpcMessage::PeerDisconnected {
            node_id: peer.into(),
        }]);
        !asked.is_empty()
    };
    assert!(!cancelled(&b.id));
    assert!(cancelled("unreachable"));
}

#[test]
fn local_only_items_can_be_picked_and_stay_here() {
    let a = engine();
    let peer = a.direct_peer("peer");
    a.handle(vec![copied("public", 1)]);
    let hash = a.store.append_event(b"secret", "Local").unwrap();
    a.store.mark_event_local_only_by_hash(&hash, true).unwrap();
    peer.drain();

    // Picking an item from the history is a copy like any other.
    a.handle(vec![received("public", 2, "Local")]);
    assert_eq!(a.history(), ["public", "secret"]);
    assert!(matches!(
        peer.try_recv(),
        Ok(SyncMessage::ClipboardUpdate { content, .. }) if content == "public"
    ));
    a.handle(vec![received("secret", 3, "Local")]);
    assert_eq!(a.history(), ["secret", "public"]);

    // A later copy on a peer arrives, and the item stays private.
    a.handle(vec![received("theirs", crate::now_ms() + 1, "Remote")]);
    assert_eq!(a.history(), ["theirs", "secret", "public"]);
    assert!(a.store.is_content_local_only("secret").unwrap());
    assert!(peer.is_empty(), "sent: {:?}", peer.try_recv());
}

#[test]
fn a_repeated_lockout_changes_nothing_but_an_unfinished_one_goes_on() {
    let a = engine();
    let lock_out = || a.handle(vec![IpcMessage::RevokeDevice { uuid: a.id.clone() }]);
    let logged = || a.store.get_audit_logs(50).unwrap().len();
    a.store.add_paired_device("peer", "Peer", None).unwrap();
    // As after a crash in the middle.
    a.store.record_revoked_device(&a.id, 1).unwrap();
    lock_out();
    assert!(a.store.get_paired_devices().unwrap().is_empty());
    assert_eq!(logged(), 1);
    lock_out();
    assert_eq!(logged(), 1);
}

#[test]
fn a_disconnected_device_does_not_sync_over_libp2p_until_our_user_connects() {
    let a = engine();
    let b = engine();
    a.start();
    b.start();
    pair(&a, &b);
    connect(&a, &b);
    a.pm.disconnect_device(&b.id);
    eventually("disconnect", || !a.reaches(&b) && !b.reaches(&a));

    // B's side connects by itself.
    let addrs = a.lm.get_listen_addresses();
    for addr in addrs {
        b.lm.inject_address(a.lm.get_peer_id(), addr);
    }
    a.tx.send(copied("from a", 1)).unwrap();
    b.tx.send(copied("from b", 2)).unwrap();
    assert!(a.lm.open_file_stream(b.lm.get_peer_id()).is_err());
    thread::sleep(Duration::from_secs(3));
    assert_eq!(a.history(), ["from a"]);
    assert_eq!(b.history(), ["from b"]);
    assert!(!a.sync.peer_ids().contains(&b.id));
    assert!(!a.reaches(&b) && !b.reaches(&a));

    a.sync.clear_manual_disconnect(&b.id);
    connect(&a, &b);
    a.tx.send(copied("again", crate::now_ms())).unwrap();
    eventually("clipboard", || b.history()[0] == "again");
}

#[test]
fn a_disconnected_device_can_be_revoked() {
    let a = engine();
    let peer = a.direct_peer("peer");
    a.store.add_paired_device("gone", "Gone", None).unwrap();
    a.pm.disconnect_device("gone");
    a.handle(vec![IpcMessage::RevokeDevice {
        uuid: "gone".into(),
    }]);
    assert!(a.store.is_device_revoked("gone").unwrap());
    assert!(!a.store.is_device_paired("gone").unwrap());
    assert!(matches!(
        peer.try_recv(),
        Ok(SyncMessage::DeviceRevocation { .. })
    ));

    a.pm.disconnect_device("peer");
    assert_eq!(peer.try_recv(), Ok(SyncMessage::Disconnect));
    a.handle(vec![IpcMessage::RevokeDevice { uuid: a.id.clone() }]);
    assert!(a.store.get_paired_devices().unwrap().is_empty());
}

#[test]
fn a_file_for_a_device_out_of_reach_says_what_to_do() {
    let a = engine();
    let away = engine().lm.get_peer_id();
    a.start();
    a.store
        .add_paired_device(&away.to_string(), "Phone", None)
        .unwrap();
    let error = || a.lm.open_file_stream(away).err().unwrap().to_string();
    eventually("stream control", || !error().contains("not initialized"));
    assert!(error().contains("cannot be reached"), "{}", error());
}
