//! The logical run and its release fence outlive individual Kageha attempts.

use anyhow::{anyhow, ensure, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const MAX_INPUT_BYTES: usize = 48 * 1024;
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

pub struct Ledger {
    db: Mutex<Connection>,
    _worker_lock: File,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    pub task: String,
    pub input_sha256: String,
    pub deadline_unix_ms: u64,
    pub max_model_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_grant: Option<String>,
    #[serde(default)]
    pub away_controls: bool,
    #[serde(default)]
    pub network: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_run: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    /// The worker expanded its shared MCP registrations at admission.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_defaults: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub attempt_id: String,
    pub request: StartRequest,
    pub phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Running,
    NeedsReview,
    StopRequested,
    Stopped,
    Succeeded,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub cursor: i64,
    pub kind: String,
    pub data: Value,
}

impl Ledger {
    pub fn open(state_dir: &Path) -> Result<Self> {
        if !state_dir.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(state_dir)?;
        }
        let state = std::fs::symlink_metadata(state_dir)?;
        ensure!(
            state.is_dir() && state.permissions().mode() & 0o077 == 0,
            "The worker state directory must be a private directory"
        );
        let worker_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(state_dir.join("worker.lock"))?;
        FileExt::try_lock_exclusive(&worker_lock).context("Acquire the Yohaku worker lock")?;
        let db = Connection::open(state_dir.join("runs.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS runs (
                id TEXT PRIMARY KEY, request_key TEXT UNIQUE NOT NULL, record TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS events (
                cursor INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id TEXT NOT NULL REFERENCES runs(id), kind TEXT NOT NULL, data TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS events_run_cursor ON events(run_id, cursor);
             CREATE TABLE IF NOT EXISTS effects (
                run_id TEXT NOT NULL REFERENCES runs(id), effect_id TEXT NOT NULL,
                intent TEXT NOT NULL, receipt TEXT, PRIMARY KEY (run_id, effect_id)
             );
             CREATE TABLE IF NOT EXISTS continue_acknowledgements (
                run_id TEXT NOT NULL REFERENCES runs(id), command_id TEXT NOT NULL,
                PRIMARY KEY (run_id, command_id)
             );
             CREATE TABLE IF NOT EXISTS attempt_cursors (
                run_id TEXT NOT NULL REFERENCES runs(id), attempt_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                PRIMARY KEY (run_id, attempt_id)
             );
             CREATE TABLE IF NOT EXISTS chat_sessions (
                id TEXT PRIMARY KEY, run_id TEXT REFERENCES runs(id)
             );
             CREATE TABLE IF NOT EXISTS chat_turns (
                session_id TEXT NOT NULL REFERENCES chat_sessions(id), id TEXT NOT NULL,
                prompt TEXT NOT NULL, reply TEXT, error TEXT, UNIQUE (session_id, id)
             );
             CREATE TABLE IF NOT EXISTS chat_turn_images (
                session_id TEXT NOT NULL, turn_id TEXT NOT NULL, images TEXT NOT NULL,
                PRIMARY KEY (session_id, turn_id),
                FOREIGN KEY (session_id, turn_id) REFERENCES chat_turns(session_id, id)
             );
             CREATE TABLE IF NOT EXISTS chat_turn_execution (
                session_id TEXT NOT NULL, turn_id TEXT NOT NULL, authorization_hash TEXT NOT NULL,
                run_id TEXT REFERENCES runs(id), PRIMARY KEY (session_id, turn_id),
                FOREIGN KEY (session_id, turn_id) REFERENCES chat_turns(session_id, id)
             );
             CREATE TABLE IF NOT EXISTS chat_turn_github (
                session_id TEXT NOT NULL, turn_id TEXT NOT NULL, scope TEXT NOT NULL, task TEXT NOT NULL,
                PRIMARY KEY (session_id, turn_id),
                FOREIGN KEY (session_id, turn_id) REFERENCES chat_turns(session_id, id)
             );",
        )?;
        Ok(Self {
            db: Mutex::new(db),
            _worker_lock: worker_lock,
        })
    }

    pub fn admit(&self, request_key: &str, request: &StartRequest) -> Result<Run> {
        self.admit_for_chat(request_key, request, None)
    }

    pub fn admit_for_chat(
        &self,
        request_key: &str,
        request: &StartRequest,
        session: Option<&str>,
    ) -> Result<Run> {
        self.admit_run(request_key, request, session, None, false)
    }

    pub fn admit_for_turn(
        &self,
        request_key: &str,
        request: &StartRequest,
        session: &str,
        turn: &str,
    ) -> Result<Run> {
        self.admit_run(request_key, request, Some(session), Some(turn), false)
    }

    pub fn admit_run(
        &self,
        request_key: &str,
        request: &StartRequest,
        session: Option<&str>,
        turn: Option<&str>,
        allow_parallel: bool,
    ) -> Result<Run> {
        ensure!(
            !request_key.is_empty() && request_key.len() <= 128,
            "Invalid request key"
        );
        ensure!(
            !request.task.trim().is_empty() && request.task.len() <= 65_536,
            "Invalid task"
        );
        ensure!(
            request.input_sha256.len() == 64
                && request.input_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "An input SHA-256 digest is required"
        );
        let verifier = request
            .artifact_sha256
            .as_deref()
            .or(request.verifier_sha256.as_deref());
        ensure!(
            verifier.is_some_and(
                |digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
            ),
            "An artifact SHA-256 or pinned verifier is required"
        );
        ensure!(
            (1..=1000).contains(&request.max_model_calls),
            "Model-call budget must be between 1 and 1000"
        );
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let prior: Option<String> = tx
            .query_row(
                "SELECT record FROM runs WHERE request_key=?1",
                [request_key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(prior) = prior {
            let run: Run = serde_json::from_str(&prior)?;
            ensure!(
                &run.request == request,
                "The request key was already used for different input"
            );
            return Ok(run);
        }
        if let Some(session) = session {
            let previous = crate::chat::session_run(&tx, session)?;
            if let Some(previous) = previous {
                ensure!(
                    allow_parallel
                        || !matches!(
                            read_run(&tx, &previous)?.phase,
                            Phase::Queued
                                | Phase::Running
                                | Phase::StopRequested
                                | Phase::NeedsReview
                        ),
                    "This chat already has an active run"
                );
            }
        }
        ensure!(
            request
                .input
                .as_ref()
                .is_none_or(|input| input.len() <= MAX_INPUT_BYTES),
            "Imported input exceeds 48 KiB"
        );
        ensure!(
            request.input_run.as_ref().is_none_or(|source| {
                request.input.is_none()
                    && Uuid::parse_str(source).is_ok_and(|id| id.to_string() == *source)
            }),
            "Invalid previous result reference"
        );
        ensure!(
            request.reference_images.len() <= crate::chat::MAX_CHAT_IMAGES
                && request
                    .reference_images
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    <= crate::chat::MAX_CHAT_IMAGE_DATA,
            "Reference images exceed the chat attachment limit"
        );
        ensure!(
            now_ms()? < request.deadline_unix_ms,
            "The run deadline has elapsed"
        );
        let id = Uuid::new_v4().to_string();
        let run = Run {
            attempt_id: id.clone(),
            id,
            request: request.clone(),
            phase: Phase::Queued,
        };
        tx.execute(
            "INSERT INTO runs VALUES (?1,?2,?3)",
            params![run.id, request_key, serde_json::to_string(&run)?],
        )?;
        event(
            &tx,
            &run.id,
            "admitted",
            json!({"phase": run.phase, "chat_session": session}),
        )?;
        if let Some(session) = session {
            tx.execute(
                "UPDATE chat_sessions SET run_id=?2 WHERE id=?1",
                params![session, run.id],
            )?;
            if let Some(turn) = turn {
                ensure!(
                    tx.execute(
                        "UPDATE chat_turns SET reply=?3 WHERE session_id=?1 AND id=?2
                         AND reply IS NULL AND error IS NULL",
                        params![session, turn, format!("I started run {}.", run.id)],
                    )? == 1
                        && tx.execute(
                            "UPDATE chat_turn_execution SET run_id=?3
                             WHERE session_id=?1 AND turn_id=?2 AND run_id IS NULL",
                            params![session, turn, run.id],
                        )? == 1,
                    "The chat turn no longer authorizes a run"
                );
            }
        }
        tx.commit()?;
        Ok(run)
    }

    pub fn status(&self, id: &str) -> Result<Run> {
        read_run(&*self.connection()?, id)
    }

    pub fn run_note(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT COALESCE(json_extract(data, '$.evidence.input_needed'),
                             json_extract(data, '$.evidence.agent_message'),
                             json_extract(data, '$.evidence.reason'))
             FROM events WHERE run_id=?1 AND kind='completion' ORDER BY cursor DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn admitted(&self, request_key: &str) -> Result<Option<Run>> {
        let db = self.connection()?;
        let record: Option<String> = db
            .query_row(
                "SELECT record FROM runs WHERE request_key=?1",
                [request_key],
                |row| row.get(0),
            )
            .optional()?;
        record
            .map(|record| Ok(serde_json::from_str(&record)?))
            .transpose()
    }

    pub fn fail_preparation(&self, id: &str, reason: &str) -> Result<()> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let mut run = read_run(&tx, id)?;
        ensure!(
            run.phase == Phase::Queued,
            "Only a queued run can fail preparation"
        );
        run.phase = Phase::Failed;
        tx.execute(
            "UPDATE runs SET record=?2 WHERE id=?1",
            params![id, serde_json::to_string(&run)?],
        )?;
        event(
            &tx,
            id,
            "completion",
            json!({"phase": Phase::Failed, "evidence": {"reason": reason}}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn artifact_sha256(&self, id: &str) -> Result<String> {
        let db = self.connection()?;
        ensure!(
            read_run(&db, id)?.phase == Phase::Succeeded,
            "The run has no verified artifact"
        );
        let digest = db.query_row(
            "SELECT json_extract(data, '$.evidence.artifact_sha256') FROM events WHERE run_id=?1 AND kind='completion' ORDER BY cursor DESC LIMIT 1",
            [id], |row| row.get(0),
        )?;
        Ok(digest)
    }

    pub fn active_runs(&self) -> Result<Vec<Run>> {
        let db = self.connection()?;
        let mut query = db.prepare("SELECT record FROM runs WHERE json_extract(record, '$.phase') IN ('queued', 'running', 'needs_review', 'stop_requested')")?;
        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Serialize Kageha continuation activation with command release. A worker
    /// started by the activation must observe the new attempt before dispatch.
    pub fn adopt_attempt<E>(
        &self,
        id: &str,
        source: &str,
        activate: impl FnOnce() -> std::result::Result<String, E>,
    ) -> Result<std::result::Result<Run, E>> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let mut run = read_run(&tx, id)?;
        ensure!(
            run.phase == Phase::Running && run.attempt_id == source,
            "Continuation source changed"
        );
        let next = match activate() {
            Ok(next) => next,
            Err(error) => return Ok(Err(error)),
        };
        ensure!(
            !next.is_empty() && next != source,
            "Invalid replacement attempt"
        );
        run.attempt_id = next;
        tx.execute(
            "UPDATE runs SET record=?2 WHERE id=?1",
            params![id, serde_json::to_string(&run)?],
        )?;
        event(&tx, id, "resumed", json!({"attempt_id": run.attempt_id}))?;
        tx.commit()?;
        Ok(Ok(run))
    }

    /// Call only after the host has verified and saved the artifact or failure evidence.
    pub fn finish_attempt(
        &self,
        id: &str,
        attempt: &str,
        phase: Phase,
        evidence: Value,
    ) -> Result<Run> {
        ensure!(
            matches!(phase, Phase::Succeeded | Phase::Failed | Phase::NeedsReview),
            "Invalid completion phase"
        );
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let mut run = read_run(&tx, id)?;
        ensure!(
            run.phase == Phase::Running && run.attempt_id == attempt,
            "Attempt changed before completion"
        );
        if phase == Phase::Succeeded {
            let pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM effects WHERE run_id=?1 AND receipt IS NULL)",
                [id],
                |row| row.get(0),
            )?;
            ensure!(!pending, "The run still has unresolved effects");
        }
        run.phase = phase;
        tx.execute(
            "UPDATE runs SET record=?2 WHERE id=?1",
            params![id, serde_json::to_string(&run)?],
        )?;
        event(
            &tx,
            id,
            "completion",
            json!({"attempt_id": attempt, "phase": phase, "evidence": evidence}),
        )?;
        tx.commit()?;
        Ok(run)
    }

    pub fn events_after(&self, id: &str, cursor: i64) -> Result<Vec<Event>> {
        let db = self.connection()?;
        read_run(&db, id)?;
        let mut stmt = db.prepare(
            "SELECT cursor,kind,data FROM events WHERE run_id=?1 AND cursor>?2 ORDER BY cursor LIMIT 250",
        )?;
        let records = stmt.query_map(params![id, cursor], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        records
            .map(|row| {
                let (cursor, kind, data) = row?;
                Ok(Event {
                    cursor,
                    kind,
                    data: serde_json::from_str(&data)?,
                })
            })
            .collect()
    }

    pub fn attempt_cursor(&self, id: &str, attempt: &str) -> Result<u64> {
        attempt_cursor(&*self.connection()?, id, attempt)
    }

    pub fn import_attempt_events(
        &self,
        id: &str,
        attempt: &str,
        events: impl IntoIterator<Item = (u64, Value)>,
    ) -> Result<()> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        ensure!(
            read_run(&tx, id)?.attempt_id == attempt,
            "The event source no longer owns this run"
        );
        let mut cursor = attempt_cursor(&tx, id, attempt)?;
        for (sequence, data) in events {
            if sequence <= cursor {
                continue;
            }
            event(
                &tx,
                id,
                "attempt_state",
                json!({"attempt_id": attempt, "source_sequence": sequence, "record": data}),
            )?;
            cursor = sequence;
        }
        tx.execute(
            "INSERT INTO attempt_cursors VALUES (?1,?2,?3) ON CONFLICT(run_id,attempt_id) DO UPDATE SET sequence=excluded.sequence",
            params![id, attempt, cursor],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn activate(&self, id: &str) -> Result<Run> {
        self.change_phase(id, |run| {
            if run.phase == Phase::Running {
                return Ok(run.phase);
            }
            ensure!(run.phase == Phase::Queued, "Only a queued run can start");
            ensure!(
                now_ms()? < run.request.deadline_unix_ms,
                "The run deadline has elapsed"
            );
            Ok(Phase::Running)
        })
    }

    pub fn request_stop(&self, id: &str) -> Result<Run> {
        self.change_phase(id, |run| {
            Ok(match run.phase {
                Phase::Stopped | Phase::Succeeded | Phase::Failed => run.phase,
                _ => Phase::StopRequested,
            })
        })
    }

    pub fn acknowledge_continue(&self, id: &str, command_id: &str) -> Result<Run> {
        ensure!(
            !command_id.is_empty() && command_id.len() <= 128,
            "Invalid Continue command ID"
        );
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let run = read_run(&tx, id)?;
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM continue_acknowledgements WHERE run_id=?1 AND command_id=?2)",
            params![id, command_id], |row| row.get::<_, bool>(0),
        )?;
        if exists {
            return Ok(run);
        }
        ensure!(
            matches!(run.phase, Phase::Queued | Phase::Running)
                && now_ms()? < run.request.deadline_unix_ms,
            "This run cannot Continue"
        );
        tx.execute(
            "INSERT INTO continue_acknowledgements VALUES (?1,?2)",
            params![id, command_id],
        )?;
        event(&tx, id, "continue_acknowledged", json!({}))?;
        tx.commit()?;
        Ok(run)
    }

    /// The worker must supply a check that verifies process and browser quiescence.
    /// Receipts for uncertain external effects remain available after Stop.
    pub fn confirm_stop(
        &self,
        id: &str,
        verify_quiescence: impl FnOnce() -> Result<()>,
    ) -> Result<Run> {
        let run = self.status(id)?;
        if run.phase == Phase::Stopped {
            return Ok(run);
        }
        ensure!(
            run.phase == Phase::StopRequested,
            "Stop has not been requested"
        );
        verify_quiescence()?;
        self.change_phase(id, |_| Ok(Phase::Stopped))
    }

    /// Persists dispatch intent before crossing the effect boundary. The callback
    /// releases work synchronously and returns promptly, without waiting for its outcome.
    pub fn release<T>(
        &self,
        id: &str,
        attempt_id: &str,
        effect_id: &str,
        intent: &Value,
        dispatch: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        ensure!(
            !effect_id.is_empty() && effect_id.len() <= 128,
            "Invalid effect ID"
        );
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let run = read_run(&tx, id)?;
        ensure!(
            run.phase == Phase::Running && run.attempt_id == attempt_id,
            "The attempt is no longer allowed to dispatch effects"
        );
        ensure!(
            now_ms()? < run.request.deadline_unix_ms,
            "The run deadline has elapsed"
        );
        let inserted = tx.execute(
            "INSERT INTO effects (run_id,effect_id,intent) VALUES (?1,?2,?3) ON CONFLICT DO NOTHING",
            params![id, effect_id, serde_json::to_string(intent)?],
        )?;
        ensure!(
            inserted == 1,
            "The effect was already recorded. Reconcile the existing receipt"
        );
        event(&tx, id, "effect_intent", json!({"effect_id": effect_id}))?;
        tx.commit()?;
        // Keep the Stop fence locked through the callback's release boundary.
        ensure!(
            now_ms()? < run.request.deadline_unix_ms,
            "The run deadline has elapsed"
        );
        let result = dispatch();
        drop(db);
        result
    }

    pub fn record_receipt(&self, id: &str, effect_id: &str, receipt: &Value) -> Result<()> {
        ensure!(!receipt.is_null(), "A durable effect receipt is required");
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT receipt FROM effects WHERE run_id=?1 AND effect_id=?2",
                params![id, effect_id],
                |row| row.get(0),
            )
            .context("Find the recorded effect")?;
        if let Some(existing) = existing {
            ensure!(
                serde_json::from_str::<Value>(&existing)? == *receipt,
                "The effect already has a different receipt"
            );
            return Ok(());
        }
        tx.execute(
            "UPDATE effects SET receipt=?3 WHERE run_id=?1 AND effect_id=?2",
            params![id, effect_id, serde_json::to_string(receipt)?],
        )?;
        event(&tx, id, "effect_receipt", json!({"effect_id": effect_id}))?;
        tx.commit()?;
        Ok(())
    }

    pub fn unresolved_effects(&self, id: &str) -> Result<Vec<(String, Value)>> {
        let db = self.connection()?;
        read_run(&db, id)?;
        let mut stmt = db.prepare("SELECT effect_id,intent FROM effects WHERE run_id=?1 AND receipt IS NULL ORDER BY rowid")?;
        let rows = stmt.query_map([id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (key, intent) = row?;
            Ok((key, serde_json::from_str(&intent)?))
        })
        .collect()
    }

    pub fn require_review(&self, id: &str) -> Result<Run> {
        self.change_phase(id, |run| {
            ensure!(
                matches!(run.phase, Phase::Running | Phase::NeedsReview),
                "Only an active run can require review"
            );
            Ok(Phase::NeedsReview)
        })
    }

    fn change_phase(&self, id: &str, choose: impl FnOnce(&Run) -> Result<Phase>) -> Result<Run> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let mut run = read_run(&tx, id)?;
        let phase = choose(&run)?;
        if phase != run.phase {
            run.phase = phase;
            tx.execute(
                "UPDATE runs SET record=?2 WHERE id=?1",
                params![id, serde_json::to_string(&run)?],
            )?;
            event(&tx, id, "phase", json!({"phase": phase}))?;
        }
        tx.commit()?;
        Ok(run)
    }

    pub(crate) fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| anyhow!("The worker ledger lock is poisoned"))
    }
}

fn read_run(db: &Connection, id: &str) -> Result<Run> {
    let record: String = db.query_row("SELECT record FROM runs WHERE id=?1", [id], |row| {
        row.get(0)
    })?;
    Ok(serde_json::from_str(&record)?)
}

fn attempt_cursor(db: &Connection, id: &str, attempt: &str) -> Result<u64> {
    Ok(db
        .query_row(
            "SELECT sequence FROM attempt_cursors WHERE run_id=?1 AND attempt_id=?2",
            params![id, attempt],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn event(tx: &Transaction<'_>, id: &str, kind: &str, data: Value) -> Result<()> {
    tx.execute(
        "INSERT INTO events (run_id,kind,data) VALUES (?1,?2,?3)",
        params![id, kind, serde_json::to_string(&data)?],
    )?;
    Ok(())
}

pub fn now_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}
