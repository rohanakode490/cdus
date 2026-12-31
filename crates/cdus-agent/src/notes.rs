use crate::store::Store;
use anyhow::{ensure, Result};
use automerge::sync::{State, SyncDoc};
use automerge::transaction::Transactable;
use automerge::{AutoCommit, ReadDoc, ScalarValue, Value, ROOT};
use cdus_common::NoteRecord;
use std::collections::HashMap;

pub struct AutomergeNote {
    pub doc: AutoCommit,
}

impl AutomergeNote {
    pub fn new(
        doc_id: &str,
        title: &str,
        content: &str,
        created_at: u64,
        updated_at: u64,
    ) -> Result<Self> {
        let mut doc = AutoCommit::new();
        doc.put(ROOT, "doc_id", doc_id)?;
        doc.put(ROOT, "title", title)?;
        doc.put(ROOT, "content", content)?;
        doc.put(ROOT, "created_at", created_at as i64)?;
        doc.put(ROOT, "updated_at", updated_at as i64)?;
        Ok(Self { doc })
    }

    pub fn load(data: &[u8]) -> Result<Self> {
        let doc = AutoCommit::load(data)?;
        Ok(Self { doc })
    }

    pub fn save(&mut self) -> Vec<u8> {
        self.doc.save()
    }

    pub fn to_record(&self) -> Result<NoteRecord> {
        let doc_id = match self.doc.get(ROOT, "doc_id")? {
            Some((Value::Scalar(s), _)) => match s.as_ref() {
                ScalarValue::Str(str_val) => str_val.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        };
        let title = match self.doc.get(ROOT, "title")? {
            Some((Value::Scalar(s), _)) => match s.as_ref() {
                ScalarValue::Str(str_val) => str_val.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        };
        let content = match self.doc.get(ROOT, "content")? {
            Some((Value::Scalar(s), _)) => match s.as_ref() {
                ScalarValue::Str(str_val) => str_val.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        };
        let created_at = match self.doc.get(ROOT, "created_at")? {
            Some((Value::Scalar(s), _)) => match s.as_ref() {
                ScalarValue::Int(i) => *i as u64,
                ScalarValue::Uint(u) => *u,
                _ => 0,
            },
            _ => 0,
        };
        let updated_at = match self.doc.get(ROOT, "updated_at")? {
            Some((Value::Scalar(s), _)) => match s.as_ref() {
                ScalarValue::Int(i) => *i as u64,
                ScalarValue::Uint(u) => *u,
                _ => 0,
            },
            _ => 0,
        };

        Ok(NoteRecord {
            doc_id,
            title,
            content,
            created_at,
            updated_at,
        })
    }

    pub fn update(&mut self, title: &str, content: &str, updated_at: u64) -> Result<()> {
        self.doc.put(ROOT, "title", title)?;
        self.doc.put(ROOT, "content", content)?;
        self.doc.put(ROOT, "updated_at", updated_at as i64)?;
        Ok(())
    }

    pub fn generate_sync_message(
        &mut self,
        sync_state: &mut automerge::sync::State,
    ) -> Option<Vec<u8>> {
        self.doc
            .sync()
            .generate_sync_message(sync_state)
            .map(|m| m.encode())
    }

    pub fn receive_sync_message(
        &mut self,
        sync_state: &mut automerge::sync::State,
        msg_bytes: &[u8],
    ) -> Result<()> {
        let msg = automerge::sync::Message::decode(msg_bytes)?;
        self.doc.sync().receive_sync_message(sync_state, msg)?;
        Ok(())
    }
}

/// What a peer's sync message did.
#[derive(Debug, PartialEq)]
pub enum NoteSyncOutcome {
    Applied {
        /// The saved note, if the message changed it.
        updated: Option<NoteRecord>,
        /// The message to send back, if the peer still needs one.
        reply: Option<Vec<u8>>,
    },
    /// The note was deleted here: answer the peer with a `NoteDelete`.
    Deleted,
}

/// The progress of every note sync, per peer and note. Automerge always answers a peer it
/// has no state for, so a new state for every message would keep two devices talking forever.
#[derive(Default)]
pub struct NoteSync {
    states: HashMap<(String, String), State>,
}

impl NoteSync {
    /// The next message that brings `peer` up to date with a note, if it needs one.
    pub fn message_for(
        &mut self,
        store: &Store,
        peer: &str,
        doc_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        let Some((_, data)) = store.get_note(doc_id)? else {
            return Ok(None);
        };
        let state = self
            .states
            .entry((peer.to_string(), doc_id.to_string()))
            .or_default();
        Ok(AutomergeNote::load(&data)?.generate_sync_message(state))
    }

    /// Applies a sync message from `peer` and saves the note if it changed.
    pub fn apply(
        &mut self,
        store: &Store,
        peer: &str,
        doc_id: &str,
        message: &[u8],
    ) -> Result<NoteSyncOutcome> {
        let key = (peer.to_string(), doc_id.to_string());
        // Put back only on success: after an error the state no longer matches the stored note.
        let mut state = self.states.remove(&key).unwrap_or_default();
        if store.is_note_deleted(doc_id)? {
            return Ok(NoteSyncOutcome::Deleted);
        }

        let stored = store.get_note(doc_id)?.map(|(_, data)| data);
        let mut note = match &stored {
            Some(data) => AutomergeNote::load(data)?,
            // Empty, not a blank note: blank values would compete with the real ones.
            None => AutomergeNote {
                doc: AutoCommit::new(),
            },
        };
        let heads = note.doc.get_heads();
        note.receive_sync_message(&mut state, message)?;

        let changed = note.doc.get_heads() != heads;
        let record = note.to_record()?;
        if changed {
            ensure!(
                record.doc_id == doc_id && note.doc.get(ROOT, "content")?.is_some(),
                "sync message for note {} does not contain that note",
                doc_id
            );
        }
        let data = note.save();
        // Changes that still miss an earlier one leave the note as it is, but the peer will
        // not send them again.
        if changed || stored.as_ref().is_some_and(|old| *old != data) {
            store.save_note(
                doc_id,
                &record.title,
                &record.content,
                &data,
                record.created_at,
                record.updated_at,
            )?;
        }
        let reply = note.generate_sync_message(&mut state);
        // Without a stored note, start over so that the peer sends everything again.
        if changed || stored.is_some() {
            self.states.insert(key, state);
        }
        Ok(NoteSyncOutcome::Applied {
            updated: changed.then_some(record),
            reply,
        })
    }

    /// Starts over with a peer. Call when it connects or disconnects: messages may be lost.
    pub fn forget(&mut self, peer: &str) {
        self.states.retain(|(p, _), _| p != peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tempfile::{tempdir, TempDir};

    struct Device {
        store: Store,
        sync: NoteSync,
        _dir: TempDir,
    }

    impl Device {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            Self {
                store: Store::init(dir.path()).unwrap(),
                sync: NoteSync::default(),
                _dir: dir,
            }
        }

        /// Creates or edits the note "n".
        fn write(&self, title: &str, content: &str, now: u64) {
            let mut note = match self.store.get_note("n").unwrap() {
                Some((_, data)) => AutomergeNote::load(&data).unwrap(),
                None => AutomergeNote::new("n", title, content, now, now).unwrap(),
            };
            note.update(title, content, now).unwrap();
            self.store
                .save_note("n", title, content, &note.save(), now, now)
                .unwrap();
        }

        fn note(&self) -> NoteRecord {
            self.store.get_note("n").unwrap().unwrap().0
        }
    }

    /// Lets both devices start and delivers all messages.
    /// Returns how many were sent and every record the devices reported.
    fn talk(devices: &mut [Device; 2], id: &str) -> (usize, Vec<NoteRecord>) {
        let mut queue = VecDeque::new();
        for (i, d) in devices.iter_mut().enumerate() {
            let message = d.sync.message_for(&d.store, "peer", id).unwrap();
            queue.extend(message.map(|m| (1 - i, m)));
        }
        deliver(devices, id, queue)
    }

    /// Delivers `(receiver, message)` pairs and every reply until none are left.
    fn deliver(
        devices: &mut [Device; 2],
        id: &str,
        mut queue: VecDeque<(usize, Vec<u8>)>,
    ) -> (usize, Vec<NoteRecord>) {
        let mut records = Vec::new();
        let mut sent = queue.len();
        while let Some((to, message)) = queue.pop_front() {
            let d = &mut devices[to];
            match d.sync.apply(&d.store, "peer", id, &message).unwrap() {
                NoteSyncOutcome::Applied { updated, reply } => {
                    records.extend(updated);
                    sent += reply.is_some() as usize;
                    queue.extend(reply.map(|m| (1 - to, m)));
                }
                NoteSyncOutcome::Deleted => panic!("the note was not deleted"),
            }
            assert!(sent < 12, "the devices never go quiet");
        }
        (sent, records)
    }

    #[test]
    fn test_sync_converges_and_goes_quiet() {
        let mut devices = [Device::new(), Device::new()];

        // New on one side: never reported or saved blank on the other.
        devices[0].write("Title", "Content", 1000);
        let (_, records) = talk(&mut devices, "n");
        assert_eq!(records, [devices[0].note()]);
        assert_eq!(devices[1].note(), devices[0].note());
        assert_eq!(devices[1].note().content, "Content");

        // No changes: nothing to say.
        assert_eq!(talk(&mut devices, "n"), (0, vec![]));

        // One edit, then concurrent edits.
        devices[1].write("Title", "Edited", 1005);
        talk(&mut devices, "n");
        assert_eq!(devices[0].note().content, "Edited");
        devices[0].write("From A", "A", 1010);
        devices[1].write("From B", "B", 1020);
        let (_, records) = talk(&mut devices, "n");
        assert!(!records.is_empty());
        assert_eq!(devices[0].note(), devices[1].note());
        assert_eq!(talk(&mut devices, "n").0, 0);

        // Reconnecting without changes ends too, also if only one side noticed.
        devices[0].sync.forget("peer");
        assert_eq!(talk(&mut devices, "n").1, []);
        devices[0].sync.forget("peer");
        devices[1].sync.forget("peer");
        assert_eq!(talk(&mut devices, "n").1, []);
        assert_eq!(talk(&mut devices, "n").0, 0);

        // Edited while apart.
        devices[0].write("Offline", "Offline", 1030);
        devices[0].sync.forget("peer");
        devices[1].sync.forget("peer");
        talk(&mut devices, "n");
        assert_eq!(devices[1].note().content, "Offline");
    }

    /// Automerge skips a change it wrongly believes the peer has, so later changes arrive
    /// without the one they build on. Fixed actor IDs make that happen in the same notes always.
    #[test]
    fn test_sync_survives_skipped_changes() {
        let mut devices = [Device::new(), Device::new()];
        for i in 0..50u32 {
            let id = format!("note-{}", i);
            let edit = |note: &mut AutomergeNote, device: u8, times: u32| {
                let mut actor = i.to_be_bytes().to_vec();
                actor.push(device);
                note.doc.set_actor(actor.into());
                for n in 0..times {
                    note.update("t", &format!("{} {}", device, n), 2).unwrap();
                    note.save();
                }
            };
            // A long shared history: Automerge sends short notes whole.
            let mut base = AutomergeNote {
                doc: AutoCommit::new().with_actor(i.to_be_bytes().to_vec().into()),
            };
            base.doc.put(ROOT, "doc_id", id.as_str()).unwrap();
            edit(&mut base, 9, 40);
            let base = base.save();
            for (d, device) in devices.iter().enumerate() {
                let mut note = AutomergeNote::load(&base).unwrap();
                edit(&mut note, d as u8, 5);
                let rec = note.to_record().unwrap();
                let data = note.save();
                device
                    .store
                    .save_note(&id, &rec.title, &rec.content, &data, 1, 2)
                    .unwrap();
            }
            talk(&mut devices, &id);
            let [a, b] = [0, 1].map(|d| devices[d].store.get_note(&id).unwrap().unwrap().0);
            assert_eq!(a, b);
        }
    }

    #[test]
    fn test_new_note_arrives_after_a_lost_message() {
        let mut devices = [Device::new(), Device::new()];
        devices[0].write("Title", "Content", 1000);
        let [a, b] = &mut devices;
        let hello = a.sync.message_for(&a.store, "peer", "n").unwrap().unwrap();
        let NoteSyncOutcome::Applied { reply, .. } =
            b.sync.apply(&b.store, "peer", "n", &hello).unwrap()
        else {
            panic!("the note was not deleted");
        };
        // The reply with the note itself never arrives.
        a.sync
            .apply(&a.store, "peer", "n", &reply.unwrap())
            .unwrap();
        a.write("Title", "Edited", 1005);
        let edit = a.sync.message_for(&a.store, "peer", "n").unwrap().unwrap();
        deliver(&mut devices, "n", [(1, edit)].into());
        assert_eq!(devices[1].note(), devices[0].note());
    }

    #[test]
    fn test_deleted_note_is_not_brought_back() {
        let mut devices = [Device::new(), Device::new()];
        devices[0].write("Title", "Content", 1000);
        talk(&mut devices, "n");
        devices[1].store.delete_note("n").unwrap();

        let [a, b] = &mut devices;
        a.sync.forget("peer");
        let message = a.sync.message_for(&a.store, "peer", "n").unwrap().unwrap();
        assert_eq!(
            b.sync.apply(&b.store, "peer", "n", &message).unwrap(),
            NoteSyncOutcome::Deleted
        );
        assert!(b.store.get_note("n").unwrap().is_none());
        assert_eq!(b.sync.message_for(&b.store, "peer", "n").unwrap(), None);
    }

    #[test]
    fn test_unreadable_or_foreign_notes_are_not_overwritten() {
        let mut devices = [Device::new(), Device::new()];
        devices[0].write("Title", "Content", 1000);
        devices[1]
            .store
            .save_note("n", "Mine", "Keep me", &[1, 2, 3], 1, 1)
            .unwrap();
        let [a, b] = &mut devices;
        let message = a.sync.message_for(&a.store, "peer", "n").unwrap().unwrap();
        assert!(b.sync.apply(&b.store, "peer", "n", &message).is_err());
        assert_eq!(b.note().content, "Keep me");

        // The peer sends note "n" under another ID.
        let mut state = State::new();
        let mut empty = AutomergeNote {
            doc: AutoCommit::new(),
        };
        let hello = empty.generate_sync_message(&mut state).unwrap();
        a.sync.forget("peer");
        let NoteSyncOutcome::Applied {
            reply: Some(changes),
            ..
        } = a.sync.apply(&a.store, "peer", "n", &hello).unwrap()
        else {
            panic!("expected the note");
        };
        assert!(b.sync.apply(&b.store, "peer", "other", &changes).is_err());
        assert!(b.store.get_note("other").unwrap().is_none());
    }

    #[test]
    fn test_automerge_note_create_and_sync() {
        let mut note1 = AutomergeNote::new("doc-1", "My Note", "Hello World", 1000, 1000).unwrap();
        let bytes = note1.save();
        let note2 = AutomergeNote::load(&bytes).unwrap();
        let record = note2.to_record().unwrap();
        assert_eq!(record.doc_id, "doc-1");
        assert_eq!(record.title, "My Note");
        assert_eq!(record.content, "Hello World");
    }

    #[test]
    fn test_automerge_two_way_sync() {
        let mut peer_a =
            AutomergeNote::new("doc-sync", "Title A", "Initial Text", 1000, 1000).unwrap();
        let bytes_a = peer_a.save();
        let mut peer_b = AutomergeNote::load(&bytes_a).unwrap();

        // Concurrent modifications
        peer_a
            .update("Title Updated A", "Initial Text + A changes", 1010)
            .unwrap();
        peer_b
            .update("Title Updated B", "Initial Text + B changes", 1020)
            .unwrap();

        let mut sync_state_a = automerge::sync::State::new();
        let mut sync_state_b = automerge::sync::State::new();

        // A change can take an extra round to arrive, so exchange until both are quiet.
        loop {
            let msg_a = peer_a.generate_sync_message(&mut sync_state_a);
            if let Some(msg) = &msg_a {
                peer_b.receive_sync_message(&mut sync_state_b, msg).unwrap();
            }
            let msg_b = peer_b.generate_sync_message(&mut sync_state_b);
            if let Some(msg) = &msg_b {
                peer_a.receive_sync_message(&mut sync_state_a, msg).unwrap();
            }
            if msg_a.is_none() && msg_b.is_none() {
                break;
            }
        }

        // Both documents have converged and are valid Automerge records
        let rec_a = peer_a.to_record().unwrap();
        let rec_b = peer_b.to_record().unwrap();

        assert_eq!(rec_a.doc_id, rec_b.doc_id);
        assert_eq!(rec_a.title, rec_b.title);
        assert_eq!(rec_a.content, rec_b.content);
    }
}
