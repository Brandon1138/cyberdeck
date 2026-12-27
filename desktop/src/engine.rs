//! The bundled CLI adapter is a single disposable client, never a broker.
//! No commands are replayed. A lost pipe puts an outstanding send in doubt.
use async_channel::{Receiver, Sender};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub provider: String,
    pub identity: String,
    pub status: String,
    pub generation: u64,
    pub turns: u64,
    pub unread: bool,
    pub presence: String,
    pub controlled: bool,
    pub active: bool,
    pub native: bool,
    pub orc: bool,
    pub pinned: bool,
    pub sandbox: String,
    pub preview: Option<String>,
}

impl Session {
    pub fn hold(&self) -> Option<&'static str> {
        if self.native {
            Some("Observed agent · Read only")
        } else if self.controlled {
            Some("Another client has control. Detach there to reply.")
        } else if !self.active || self.presence != "present" || self.generation == 0 {
            Some("No confirmed runtime · Read only")
        } else if self.status == "Needs you" {
            Some("Resolve the provider prompt in its session to reply.")
        } else {
            None
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    pub id: String,
    pub label: String,
    pub images: bool,
    pub read_only: bool,
    pub read_approval: Option<String>,
    pub approval: String,
}
#[derive(Debug, Deserialize, Clone)]
pub struct Row {
    pub key: String,
    pub depth: usize,
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Event {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub text: String,
    pub time: String,
    pub transport: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Update {
    Hello {
        version: u8,
        providers: Vec<Provider>,
        efforts: Vec<String>,
        socket: String,
    },
    Fleet {
        sessions: Vec<Session>,
        projects: Vec<String>,
        views: [Vec<Row>; 3],
        notice: Option<String>,
    },
    Offline {
        message: String,
    },
    HistoryError {
        id: String,
        epoch: u64,
        message: String,
    },
    Notice {
        message: String,
    },
    Page {
        id: String,
        epoch: u64,
        events: Vec<Event>,
        more: bool,
    },
    Result {
        id: Option<String>,
        message: Option<String>,
        #[serde(default)]
        unknown: bool,
    },
    #[serde(skip_deserializing)]
    Closed {
        message: String,
    },
}

#[derive(Deserialize)]
struct Frame {
    #[serde(default)]
    connection: u64,
    #[serde(flatten)]
    update: Update,
}

pub struct Pipe {
    writer: Sender<Value>,
    connection: Arc<AtomicU64>,
    epoch: AtomicU64,
    #[cfg(all(test, feature = "visual-test"))]
    pub(crate) captured: Option<Receiver<Value>>,
}

impl Pipe {
    pub fn try_send(&self, mut command: Value) -> Result<(), async_channel::TrySendError<Value>> {
        match command["kind"].as_str() {
            Some("select") => {
                // Even a full queue changes what is displayed. A later write
                // must fail against the older selection still in the adapter.
                if let Some(epoch) = command["epoch"].as_u64() {
                    self.epoch.store(epoch, Ordering::Relaxed);
                }
            }
            Some("submit" | "start" | "read") => {
                command["connection"] = self.connection.load(Ordering::Relaxed).into();
                command["epoch"] = self.epoch.load(Ordering::Relaxed).into();
            }
            _ => {}
        }
        self.writer.try_send(command)
    }
}

pub struct Updates {
    reader: Receiver<Frame>,
    connection: Arc<AtomicU64>,
}

impl Updates {
    /// Connection counters can repeat when Node restarts. The shared object
    /// belongs to exactly one adapter, including its terminal notification.
    pub fn belongs_to(&self, pipe: &Pipe) -> bool {
        Arc::ptr_eq(&self.connection, &pipe.connection)
    }

    pub async fn recv(&self) -> Result<Update, async_channel::RecvError> {
        Ok(self.deliver(self.reader.recv().await?))
    }

    fn deliver(&self, frame: Frame) -> Update {
        // Advance on delivery to the view, never when the background reader
        // merely enqueues a newer Fleet behind an offline notification.
        match &frame.update {
            Update::Fleet { .. } => self.connection.store(frame.connection, Ordering::Relaxed),
            Update::Offline { .. } | Update::Closed { .. } => {
                self.connection.store(0, Ordering::Relaxed);
            }
            _ => {}
        }
        frame.update
    }
}

pub fn launch() -> (Pipe, Updates) {
    let (writer, commands) = async_channel::bounded(32);
    let (events, reader) = async_channel::bounded(16);
    // Headless GPUI tests inject frames directly and can inspect the queued
    // commands. No background thread, Node process or real socket, even on reload.
    let (pipe, updates) = endpoints(writer, reader);
    #[cfg(all(test, feature = "visual-test"))]
    let pipe = Pipe {
        captured: Some(commands.clone()),
        ..pipe
    };
    if !cfg!(test) {
        thread::spawn(move || {
            let message = run(commands, &events)
                .err()
                .map(|e| format!("CLI adapter: {e:#}"))
                .unwrap_or_else(|| "CLI adapter exited.".into());
            let _ = events.send_blocking(Frame {
                connection: 0,
                update: Update::Closed { message },
            });
        });
    }
    (pipe, updates)
}

fn endpoints(writer: Sender<Value>, reader: Receiver<Frame>) -> (Pipe, Updates) {
    let connection = Arc::new(AtomicU64::new(0));
    let pipe = Pipe {
        writer,
        connection: connection.clone(),
        epoch: AtomicU64::new(0),
        #[cfg(all(test, feature = "visual-test"))]
        captured: None,
    };
    (pipe, Updates { reader, connection })
}

fn write_commands(mut input: impl Write, commands: &Receiver<Value>) -> std::io::Result<()> {
    while let Ok(command) = commands.recv_blocking() {
        // A closed channel can still yield buffered commands after pipe loss.
        if commands.is_closed() {
            break;
        }
        writeln!(input, "{command}")?;
    }
    Ok(())
}

fn read_updates(mut output: impl BufRead, events: &Sender<Frame>) -> anyhow::Result<()> {
    let mut hello = false;
    let mut line = String::new();
    while output.read_line(&mut line)? != 0 {
        anyhow::ensure!(line.ends_with('\n'), "Incomplete CLI frame");
        let frame: Frame = serde_json::from_str(&line)?;
        line.clear();
        match &frame.update {
            Update::Hello { version: 1, .. } if !hello => hello = true,
            Update::Hello { .. } => anyhow::bail!("Unexpected CLI handshake"),
            _ => anyhow::ensure!(hello, "Missing CLI handshake"),
        }
        if events.send_blocking(frame).is_err() {
            break;
        }
    }
    anyhow::ensure!(hello, "Missing CLI handshake");
    Ok(())
}

fn run(commands: Receiver<Value>, events: &Sender<Frame>) -> anyhow::Result<()> {
    let dir = std::env::current_exe()?
        .parent()
        .unwrap()
        .join("../Resources");
    let (node, adapter) = if dir.join("adapter.mjs").exists() {
        (dir.join("node"), dir.join("adapter.mjs"))
    } else {
        (
            PathBuf::from("node"),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/adapter.mjs"),
        )
    };
    let mut child = Command::new(node)
        .arg(adapter)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let child = Arc::new(Mutex::new(child));
    let writer_child = child.clone();
    let send = commands.clone();
    let writer = thread::spawn(move || {
        let result = write_commands(input, &send);
        if result.is_err() {
            // A broken stdin need not close stdout. Wake the reader so the
            // view receives Closed and can flag the pending draft as uncertain.
            send.close();
            let _ = writer_child.lock().unwrap().kill();
        }
        result
    });
    let outcome = read_updates(BufReader::new(output), events);
    commands.close();
    // Only the disposable adapter belongs to Desktop. Never wait for its
    // input or drain the command queue after losing the return channel.
    let _ = child.lock().unwrap().kill();
    let _ = child.lock().unwrap().wait();
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("CLI writer stopped"))??;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HELLO: &str =
        r#"{"kind":"hello","version":1,"providers":[],"efforts":[],"socket":"/test"}"#;
    const FLEET: &str =
        r#"{"kind":"fleet","connection":7,"sessions":[],"projects":[],"views":[[],[],[]]}"#;

    #[test]
    fn requires_one_handshake_and_complete_adapter_frames() {
        for invalid in [
            String::new(),
            format!("{FLEET}\n"),
            format!("{}\n", HELLO.replace('1', "2")),
            format!("{HELLO}\n{HELLO}\n"),
            format!("{HELLO}\n{{\"kind\":\"closed\",\"message\":\"spoof\"}}\n"),
            format!("{HELLO}\n{{\"kind\":\"result\",\"id\":\"partial\"}}"),
        ] {
            let (events, _reader) = async_channel::bounded(4);
            assert!(read_updates(invalid.as_bytes(), &events).is_err());
        }
    }

    #[test]
    fn writes_follow_displayed_connection_and_selection_even_when_queue_is_full() {
        let (writer, commands) = async_channel::bounded(1);
        let (events, reader) = async_channel::bounded(4);
        let (pipe, updates) = endpoints(writer, reader);
        let frames = format!(
            "{HELLO}\n{FLEET}\n{{\"kind\":\"offline\",\"message\":\"stale\"}}\n{}\n",
            FLEET.replace('7', "8")
        );
        read_updates(frames.as_bytes(), &events).unwrap();
        let receive = || updates.deliver(updates.reader.try_recv().unwrap());
        assert!(matches!(receive(), Update::Hello { .. }));
        assert!(matches!(receive(), Update::Fleet { .. }));
        pipe.try_send(json!({"kind":"select","epoch":2})).unwrap();
        assert!(pipe.try_send(json!({"kind":"select","epoch":3})).is_err());
        assert_eq!(commands.try_recv().unwrap()["epoch"], 2);
        for (kind, connection) in [("submit", 7), ("read", 0), ("start", 8)] {
            pipe.try_send(json!({"kind":kind})).unwrap();
            assert_eq!(
                commands.try_recv().unwrap(),
                json!({"kind":kind,"connection":connection,"epoch":3})
            );
            if connection != 8 {
                receive();
            }
        }
    }

    #[test]
    fn never_drains_buffered_writes_after_pipe_loss() {
        let (writer, commands) = async_channel::bounded(1);
        writer.try_send(json!({"kind":"submit"})).unwrap();
        commands.close();
        let mut bytes = vec![];
        write_commands(&mut bytes, &commands).unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn a_partial_pipe_write_stops_before_the_next_command() {
        let (writer, commands) = async_channel::bounded(2);
        writer.try_send(json!({"kind":"submit"})).unwrap();
        writer.try_send(json!({"kind":"start"})).unwrap();
        let mut bytes = [0; 4];
        assert!(write_commands(&mut bytes[..], &commands).is_err());
        assert_eq!(&bytes, b"{\"ki");
        assert_eq!(commands.try_recv().unwrap()["kind"], "start");
    }

    #[test]
    fn only_confirmed_uncontrolled_sessions_allow_messages() {
        let mut s = Session {
            presence: "present".into(),
            active: true,
            generation: 2,
            ..Default::default()
        };
        assert_eq!(s.hold(), None);
        s.status = "Needs you".into();
        assert!(s.hold().unwrap().contains("provider prompt"));
        s.status = "Idle".into();
        s.native = true;
        assert!(s.hold().is_some());
        s.native = false;
        s.controlled = true;
        assert!(s.hold().is_some());
        s.controlled = false;
        s.presence = "unknown".into();
        assert!(s.hold().is_some());
        s.presence = "absent".into();
        assert!(s.hold().is_some());
        s.presence = "present".into();
        s.active = false;
        assert!(s.hold().is_some());
        s.active = true;
        s.generation = 0;
        assert!(s.hold().is_some());
    }
    #[test]
    fn rejects_unknown_protocol_operations() {
        assert!(serde_json::from_str::<Update>(r#"{"kind":"shell"}"#).is_err());
    }
}
