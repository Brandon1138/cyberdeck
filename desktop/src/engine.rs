//! The bundled CLI adapter is a single disposable client, never a broker.
//! No commands are replayed. A lost pipe puts an outstanding send in doubt.
use async_channel::{Receiver, Sender};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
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
    Closed {
        message: String,
    },
}

pub type Pipe = Sender<Value>;
pub fn launch() -> (Pipe, Receiver<Update>) {
    let (writer, commands) = async_channel::bounded(32);
    let (events, reader) = async_channel::bounded(16);
    thread::spawn(move || {
        let message = run(commands, &events)
            .err()
            .map(|e| format!("CLI adapter: {e:#}"))
            .unwrap_or_else(|| "CLI adapter exited. Reopen Desktop to reconnect.".into());
        let _ = events.send_blocking(Update::Closed { message });
    });
    (writer, reader)
}

fn run(commands: Receiver<Value>, events: &Sender<Update>) -> anyhow::Result<()> {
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
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let send = commands.clone();
    thread::spawn(move || {
        while let Ok(command) = send.recv_blocking() {
            if writeln!(input, "{command}").is_err() {
                break;
            }
        }
    });
    let outcome = (|| -> anyhow::Result<()> {
        let mut hello = false;
        for line in BufReader::new(output).lines() {
            let update: Update = serde_json::from_str(&line?)?;
            if !hello {
                anyhow::ensure!(
                    matches!(&update, Update::Hello { version: 1, .. }),
                    "Unsupported protocol"
                );
                hello = true;
            }
            if events.send_blocking(update).is_err() {
                break;
            }
        }
        Ok(())
    })();
    commands.close();
    if outcome.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_confirmed_uncontrolled_sessions_allow_messages() {
        let mut s = Session {
            presence: "present".into(),
            active: true,
            generation: 2,
            ..Default::default()
        };
        assert_eq!(s.hold(), None);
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
    }
    #[test]
    fn rejects_unknown_protocol_operations() {
        assert!(serde_json::from_str::<Update>(r#"{"kind":"shell"}"#).is_err());
    }
}
