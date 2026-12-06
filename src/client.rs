//! Preview Rust client for the local Yohaku worker.

use crate::{
    chat::{GitHubTarget, Session, Turn},
    ledger::{Event, Phase, Run, StartRequest, MAX_ARTIFACT_BYTES},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

pub const MAX_REQUEST: usize = 256 * 1024;
pub const MAX_REPLY: usize = 5 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    PendingReviews {},
    ChatList {},
    ChatFork {
        source: String,
        name: Option<String>,
    },
    ChatOpen {
        session_id: Option<String>,
        create: bool,
    },
    ChatSay {
        session_id: String,
        turn_id: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution: Option<StartRequest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        github: Option<GitHubTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        telegram_delivery: Option<crate::chat::TelegramDelivery>,
    },
    ChatReply {
        session_id: String,
        turn_id: String,
    },
    ChatCancel {
        session_id: String,
        turn_id: String,
    },
    ChatRun {
        session_id: String,
        request_key: String,
        request: StartRequest,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_parallel: bool,
    },
    ChatGithubDraft {
        session_id: String,
        request_key: String,
        run_id: String,
        url: String,
    },
    Start {
        request_key: String,
        request: StartRequest,
    },
    Status {
        run_id: String,
    },
    RunNote {
        run_id: String,
    },
    Meter {
        run_id: String,
    },
    Events {
        run_id: String,
        after: i64,
    },
    Stop {
        run_id: String,
    },
    Continue {
        run_id: String,
        command_id: String,
    },
    Artifact {
        run_id: String,
    },
    ArtifactRaw {
        run_id: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reply {
    Ok { data: Value },
    Error { message: String },
}

pub struct Client {
    socket: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Meter {
    pub deadline_unix_ms: u64,
    pub remaining_wall_ms: u64,
    pub model_calls_used: u64,
    pub model_calls_limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_specialists: Option<usize>,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn chat(&self, session_id: Option<String>, create: bool) -> Result<Session> {
        self.call(Command::ChatOpen { session_id, create })
    }

    pub fn chats(&self) -> Result<Vec<String>> {
        self.call(Command::ChatList {})
    }

    pub fn fork_chat(&self, source: String, name: Option<String>) -> Result<Session> {
        self.call(Command::ChatFork { source, name })
    }

    pub fn chat_say(&self, session_id: &str, turn_id: &str, prompt: &str) -> Result<Turn> {
        self.chat_say_with_images(session_id, turn_id, prompt, &[])
    }

    pub fn chat_say_with_images(
        &self,
        session_id: &str,
        turn_id: &str,
        prompt: &str,
        images: &[String],
    ) -> Result<Turn> {
        self.chat_say_with_execution(session_id, turn_id, prompt, images, None)
    }

    pub fn chat_say_with_execution(
        &self,
        session_id: &str,
        turn_id: &str,
        prompt: &str,
        images: &[String],
        execution: Option<StartRequest>,
    ) -> Result<Turn> {
        self.call(Command::ChatSay {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            prompt: prompt.to_owned(),
            images: images.to_vec(),
            image_bytes: None,
            execution,
            github: None,
            telegram_delivery: None,
        })
    }

    pub fn chat_reply(&self, session_id: &str, turn_id: &str) -> Result<Turn> {
        self.call(Command::ChatReply {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
        })
    }

    pub fn cancel_chat_reply(&self, session_id: &str, turn_id: &str) -> Result<Turn> {
        self.call(Command::ChatCancel {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
        })
    }

    pub fn chat_run(
        &self,
        session_id: &str,
        request_key: &str,
        request: StartRequest,
    ) -> Result<Run> {
        self.call(Command::ChatRun {
            session_id: session_id.to_owned(),
            request_key: request_key.to_owned(),
            request,
            allow_parallel: false,
        })
    }

    pub fn start(&self, request_key: impl Into<String>, request: StartRequest) -> Result<Run> {
        self.call(Command::Start {
            request_key: request_key.into(),
            request,
        })
    }

    pub fn status(&self, run_id: impl Into<String>) -> Result<Run> {
        self.call(Command::Status {
            run_id: run_id.into(),
        })
    }

    pub fn run_note(&self, run_id: &str) -> Result<Option<String>> {
        self.call(Command::RunNote {
            run_id: run_id.to_owned(),
        })
    }

    /// Waits for a settled run or one that needs review. A wait timeout has no effect on the run.
    pub fn wait(&self, run_id: &str, timeout: Duration) -> Result<Option<Run>> {
        let end = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow::anyhow!("Invalid wait duration"))?;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let status = Command::Status {
                run_id: run_id.to_owned(),
            };
            match self.call_with_timeout::<Run>(status, remaining.min(Duration::from_secs(4))) {
                Ok(run)
                    if matches!(
                        run.phase,
                        Phase::Succeeded | Phase::Failed | Phase::Stopped | Phase::NeedsReview
                    ) =>
                {
                    return Ok(Some(run));
                }
                Ok(_) => {}
                Err(error)
                    if error.downcast_ref::<io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::NotFound
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::BrokenPipe
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::UnexpectedEof
                        )
                    }) => {}
                Err(error) => return Err(error),
            }
            thread::sleep(
                end.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(150)),
            );
        }
    }

    pub fn meter(&self, run_id: impl Into<String>) -> Result<Meter> {
        self.call(Command::Meter {
            run_id: run_id.into(),
        })
    }

    pub fn events(&self, run_id: impl Into<String>, after: i64) -> Result<Vec<Event>> {
        self.call(Command::Events {
            run_id: run_id.into(),
            after,
        })
    }

    pub fn stop(&self, run_id: impl Into<String>) -> Result<Run> {
        self.call(Command::Stop {
            run_id: run_id.into(),
        })
    }

    /// Confirms that an active run should keep going within its original limits.
    pub fn continue_run(
        &self,
        run_id: impl Into<String>,
        command_id: impl Into<String>,
    ) -> Result<Run> {
        self.call(Command::Continue {
            run_id: run_id.into(),
            command_id: command_id.into(),
        })
    }

    pub fn artifact(&self, run_id: impl Into<String>) -> Result<Vec<u8>> {
        let run_id = run_id.into();
        let mut connection = self.connect(Duration::from_secs(8))?;
        write_message(
            &mut connection,
            &Command::ArtifactRaw {
                run_id: run_id.clone(),
            },
            MAX_REQUEST,
        )?;
        let mut reader = BufReader::new(connection);
        match read_buffered_message(&mut reader, MAX_REPLY)? {
            Reply::Ok { data } => {
                let size: usize = serde_json::from_value(data)?;
                ensure!(size <= MAX_ARTIFACT_BYTES, "Oversized artifact reply");
                let mut bytes = vec![0; size];
                reader
                    .read_exact(&mut bytes)
                    .context("Read verified artifact bytes")?;
                Ok(bytes)
            }
            Reply::Error { message } if message.contains("unknown variant `artifact_raw`") => {
                self.call(Command::Artifact { run_id })
            }
            Reply::Error { message } => bail!("{message}"),
        }
    }

    fn call<T: DeserializeOwned>(&self, command: Command) -> Result<T> {
        self.call_with_timeout(command, Duration::from_secs(4))
    }

    fn call_with_timeout<T: DeserializeOwned>(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<T> {
        let mut connection = self.connect(timeout)?;
        write_message(&mut connection, &command, MAX_REQUEST)?;
        match read_message(&connection, MAX_REPLY)? {
            Reply::Ok { data } => Ok(serde_json::from_value(data)?),
            Reply::Error { message } => bail!("{message}"),
        }
    }

    fn connect(&self, timeout: Duration) -> Result<UnixStream> {
        let connection = UnixStream::connect(&self.socket).with_context(|| {
            format!("Connect to the Yohaku worker at {}", self.socket.display())
        })?;
        connection.set_read_timeout(Some(timeout))?;
        connection.set_write_timeout(Some(timeout))?;
        Ok(connection)
    }
}

#[doc(hidden)]
pub fn read_message<T: DeserializeOwned>(reader: impl Read, limit: usize) -> Result<T> {
    read_buffered_message(&mut BufReader::new(reader), limit)
}

#[doc(hidden)]
pub fn read_buffered_message<T: DeserializeOwned>(
    reader: &mut impl BufRead,
    limit: usize,
) -> Result<T> {
    let mut data = Vec::new();
    reader.take(limit as u64).read_until(b'\n', &mut data)?;
    if data.last() != Some(&b'\n') {
        ensure!(data.len() < limit, "Oversized message");
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete message").into());
    }
    Ok(serde_json::from_slice(&data)?)
}

#[doc(hidden)]
pub fn write_message(
    writer: &mut impl Write,
    message: &impl Serialize,
    limit: usize,
) -> Result<()> {
    let mut data = serde_json::to_vec(message)?;
    ensure!(data.len() < limit, "Oversized message");
    data.push(b'\n');
    writer.write_all(&data)?;
    Ok(())
}
