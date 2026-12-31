//! Talks to a real agent process over its socket, as the desktop UI does.
use cdus_agent::store::Store;
use cdus_common::IpcMessage;
use interprocess::local_socket::LocalSocketStream;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Agent {
    process: Child,
    socket: String,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Agent {
    fn start(dir: &Path) -> Self {
        let socket = dir.join("agent.sock").to_string_lossy().to_string();
        let process = Command::new(env!("CARGO_BIN_EXE_cdus-agent"))
            // Keeps it off the user's clipboard, keyring and notifications.
            .env_clear()
            .env("HOME", dir)
            .args(["--port", "0", "--relay-url", "http://127.0.0.1:1"])
            .args(["--socket", &socket])
            .arg("--data-dir")
            .arg(dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let agent = Self { process, socket };
        let start = Instant::now();
        while LocalSocketStream::connect(agent.socket.as_str()).is_err() {
            assert!(start.elapsed() < Duration::from_secs(20), "no agent");
            std::thread::sleep(Duration::from_millis(50));
        }
        agent
    }

    fn send(&self, msg: &IpcMessage) -> LocalSocketStream {
        let mut stream = LocalSocketStream::connect(self.socket.as_str()).unwrap();
        stream.write_all(&serde_json::to_vec(msg).unwrap()).unwrap();
        stream
    }

    fn ask(&self, msg: IpcMessage) -> IpcMessage {
        serde_json::from_reader(self.send(&msg)).unwrap()
    }
}

#[test]
fn set_state_stays_on_this_device() {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::start(dir.path());
    let events = BufReader::new(agent.send(&IpcMessage::ListenEvents));
    std::thread::sleep(Duration::from_millis(200));

    agent.ask(IpcMessage::SetState {
        key: "link_previews".into(),
        value: "true".into(),
    });
    agent.ask(IpcMessage::UpdateSetting {
        key: "sync_enabled".into(),
        value: "false".into(),
    });

    let key = "link_previews".to_string();
    assert_eq!(
        agent.ask(IpcMessage::GetState { key }),
        IpcMessage::StateResponse(Some("true".into()))
    );
    match agent.ask(IpcMessage::GetAllSettings) {
        IpcMessage::AllSettingsResponse(settings) => {
            let keys: Vec<_> = settings.iter().map(|s| s.key.as_str()).collect();
            assert_eq!(keys, ["sync_enabled"]);
        }
        other => panic!("unexpected {other:?}"),
    }
    let changed =
        events
            .lines()
            .find_map(|line| match serde_json::from_str(&line.unwrap()).unwrap() {
                IpcMessage::SettingChanged { key, .. } => Some(key),
                _ => None,
            });
    assert_eq!(changed.as_deref(), Some("sync_enabled"));
}

#[test]
fn only_received_files_are_deleted_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::init(dir.path()).unwrap();
    let file = |id: &str, direction: &str, status: &str| {
        let path = dir.path().join(id);
        std::fs::write(&path, "content").unwrap();
        let name = path.to_string_lossy();
        store
            .create_transfer(id, direction, "peer", &name, id, 7, 7, "h")
            .unwrap();
        store.update_transfer_status(id, status).unwrap();
        path
    };
    let own = file("own", "outgoing", "complete");
    let planned = file("planned", "incoming", "paused");
    let got = file("got", "incoming", "complete");

    let agent = Agent::start(dir.path());
    for id in ["own", "planned", "got"] {
        agent.ask(IpcMessage::DeleteFilePermanently {
            transfer_id: id.into(),
        });
        assert!(store.get_transfer(id).unwrap().is_none());
    }
    assert!(own.exists(), "deleted the user's own file");
    assert!(planned.exists(), "deleted a file that was never received");
    assert!(!got.exists());
}
