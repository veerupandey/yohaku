use crate::ledger::{Ledger, Phase, Run, StartRequest};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MAX_CHAT_TEXT: usize = 16 * 1024;
pub const MAX_CHAT_IMAGE_DATA: usize = 200 * 1024;
pub const MAX_CHAT_IMAGES: usize = 3;
const RECENT_TURNS: usize = 12;
const GITHUB_DRAFT_PREFIX: &str = "github-draft:";

pub fn saved_image(reference: &str) -> Option<(&str, &str)> {
    let (extension, checksum) = reference.strip_prefix("saved-image:")?.split_once(':')?;
    (matches!(extension, "jpg" | "png" | "webp")
        && checksum.len() == 64
        && checksum
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some((extension, checksum))
}

pub fn chat_image_previews(images: &[String]) -> &[String] {
    if let Some((last, previews)) = images.split_last() {
        if saved_image(last).is_some() {
            return previews;
        }
    }
    images
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub run_id: Option<String>,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    /// Empty for an assistant message added to the transcript by the worker.
    pub prompt: String,
    pub reply: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_fix: Option<GitHubFix>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partial: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubTarget {
    pub label: String,
    pub scope: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GitHubFix {
    pub scope: String,
    pub task: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TelegramDelivery {
    pub run_id: Option<String>,
    pub state: TelegramDeliveryState,
    #[serde(default)]
    pub quoted_turn: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramDeliveryState {
    Automatic,
    Pending,
    Sent,
    Unconfirmed,
}

impl Turn {
    pub fn pending(&self) -> bool {
        self.reply.is_none() && self.error.is_none()
    }
}

pub fn check_session_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 48
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "Use a session name of 1–48 letters, digits, hyphens, or underscores"
    );
    Ok(())
}

pub(crate) fn session_run(db: &Connection, id: &str) -> Result<Option<String>> {
    check_session_id(id)?;
    db.query_row(
        "SELECT run_id FROM chat_sessions WHERE id=?1",
        [id],
        |row| row.get(0),
    )
    .optional()?
    .context("Chat session not found")
}

fn read_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    Ok(Turn {
        id: row.get(0)?,
        prompt: row.get(1)?,
        reply: row.get(2)?,
        error: row.get(3)?,
        run_id: row.get(4)?,
        github_fix: match row.get(5)? {
            Some(scope) => Some(GitHubFix {
                scope,
                task: row.get(6)?,
            }),
            None => None,
        },
        partial: String::new(),
    })
}

impl Ledger {
    pub fn recent_chat_ids(&self) -> Result<Vec<String>> {
        let db = self.connection()?;
        let mut statement = db.prepare(
            "SELECT s.id FROM chat_sessions s
             ORDER BY (SELECT MAX(t.rowid) FROM chat_turns t WHERE t.session_id=s.id) DESC,
                      s.rowid DESC LIMIT 50",
        )?;
        let ids = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    pub fn fork_chat(&self, source: &str, name: Option<String>) -> Result<Session> {
        let destination = name.unwrap_or_else(|| Uuid::new_v4().to_string());
        check_session_id(&destination)?;
        {
            let mut db = self.connection()?;
            let tx = db.transaction()?;
            session_run(&tx, source)?;
            ensure!(
                tx.execute(
                    "INSERT OR IGNORE INTO chat_sessions (id) VALUES (?1)",
                    [&destination]
                )? == 1,
                "Chat already exists. Pick another name for the fork"
            );
            tx.execute(
                "INSERT INTO chat_turns (session_id,id,prompt,reply,error)
                 SELECT ?2,id,prompt,reply,error FROM chat_turns
                 WHERE session_id=?1 AND reply IS NOT NULL ORDER BY rowid",
                params![source, destination],
            )?;
            tx.execute(
                "INSERT INTO chat_turn_images
                 SELECT ?2,i.turn_id,i.images FROM chat_turn_images i JOIN chat_turns t
                 ON t.session_id=?2 AND t.id=i.turn_id WHERE i.session_id=?1",
                params![source, destination],
            )?;
            tx.commit()?;
        }
        self.chat_session(Some(destination), false)
    }

    pub fn chat_session(&self, id: Option<String>, create: bool) -> Result<Session> {
        let id = id.unwrap_or_else(|| Uuid::new_v4().to_string());
        check_session_id(&id)?;
        let db = self.connection()?;
        if create {
            ensure!(
                db.execute(
                    "INSERT OR IGNORE INTO chat_sessions (id) VALUES (?1)",
                    [&id]
                )? == 1,
                "Chat already exists. Use --resume to open it"
            );
        }
        let run_id = session_run(&db, &id)?;
        let mut statement = db.prepare(
            "SELECT t.id,t.prompt,t.reply,t.error,x.run_id,g.scope,g.task FROM chat_turns t
             LEFT JOIN chat_turn_execution x ON t.session_id=x.session_id AND t.id=x.turn_id
             LEFT JOIN chat_turn_github g ON t.session_id=g.session_id AND t.id=g.turn_id
             WHERE t.session_id=?1 ORDER BY t.rowid DESC LIMIT ?2",
        )?;
        let mut turns = statement
            .query_map(params![id, RECENT_TURNS], read_turn)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        turns.reverse();
        Ok(Session { id, run_id, turns })
    }

    pub fn chat_turn(&self, session: &str, turn: &str) -> Result<Turn> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT t.id,t.prompt,t.reply,t.error,x.run_id,g.scope,g.task FROM chat_turns t
                 LEFT JOIN chat_turn_execution x ON t.session_id=x.session_id AND t.id=x.turn_id
                 LEFT JOIN chat_turn_github g ON t.session_id=g.session_id AND t.id=g.turn_id
                 WHERE t.session_id=?1 AND t.id=?2",
                params![session, turn],
                read_turn,
            )
            .optional()?
            .context("Chat turn not found")?)
    }

    pub fn begin_chat_turn(
        &self,
        session: &str,
        turn: &str,
        prompt: &str,
        images: &[String],
    ) -> Result<bool> {
        self.begin_chat_turn_with_execution(session, turn, prompt, images, None)
    }

    pub fn begin_chat_turn_with_execution(
        &self,
        session: &str,
        turn: &str,
        prompt: &str,
        images: &[String],
        execution: Option<&StartRequest>,
    ) -> Result<bool> {
        self.begin_chat_turn_with_tools(session, turn, prompt, images, execution, None)
    }

    pub fn begin_chat_turn_with_tools(
        &self,
        session: &str,
        turn: &str,
        prompt: &str,
        images: &[String],
        execution: Option<&StartRequest>,
        github: Option<&GitHubTarget>,
    ) -> Result<bool> {
        ensure!(
            !prompt.trim().is_empty() && prompt.len() <= MAX_CHAT_TEXT,
            "Chat prompt must be between 1 byte and 16 KiB"
        );
        ensure!(
            !turn.is_empty() && turn.len() <= 72 && !turn.starts_with(GITHUB_DRAFT_PREFIX),
            "Invalid chat turn ID"
        );
        let previews = chat_image_previews(images);
        ensure!(
            previews.len() <= MAX_CHAT_IMAGES
                && previews.iter().map(String::len).sum::<usize>() <= MAX_CHAT_IMAGE_DATA,
            "Chat images exceed the attachment limit"
        );
        for image in previews {
            let data = image
                .strip_prefix("data:image/jpeg;base64,")
                .or_else(|| image.strip_prefix("data:image/png;base64,"));
            ensure!(
                data.is_some_and(|data| !data.is_empty()
                    && data
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric()
                            || matches!(byte, b'+' | b'/' | b'='))),
                "Invalid chat image"
            );
        }
        let encoded = (!images.is_empty())
            .then(|| serde_json::to_string(images))
            .transpose()?;
        let authorization = match github {
            Some(target) => {
                ensure!(
                    !target.label.is_empty()
                        && target.label.len() <= 512
                        && !target.label.chars().any(char::is_control)
                        && target.scope.len() == 64
                        && target.scope.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Invalid chat GitHub target"
                );
                Some(serde_json::to_vec(&(execution, target))?)
            }
            None => execution.map(serde_json::to_vec).transpose()?,
        }
        .map(|data| format!("{:x}", Sha256::digest(data)));
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        session_run(&tx, session)?;
        let prior: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT t.prompt,i.images,x.authorization_hash FROM chat_turns t LEFT JOIN chat_turn_images i
                 ON t.session_id=i.session_id AND t.id=i.turn_id
                 LEFT JOIN chat_turn_execution x ON t.session_id=x.session_id AND t.id=x.turn_id
                 WHERE t.session_id=?1 AND t.id=?2",
                params![session, turn],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((prior, prior_images, prior_authorization)) = prior {
            ensure!(
                prior == prompt && prior_images == encoded && prior_authorization == authorization,
                "The chat turn ID was already used for different content or execution settings"
            );
            return Ok(false);
        }
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_turns WHERE session_id=?1 AND reply IS NULL AND error IS NULL)",
            [session], |row| row.get(0),
        )?;
        ensure!(!pending, "A reply is already in progress in this chat");
        tx.execute(
            "INSERT INTO chat_turns (session_id,id,prompt) VALUES (?1,?2,?3)",
            params![session, turn, prompt],
        )?;
        if let Some(encoded) = encoded {
            tx.execute(
                "INSERT INTO chat_turn_images VALUES (?1,?2,?3)",
                params![session, turn, encoded],
            )?;
        }
        if let Some(authorization) = authorization {
            tx.execute(
                "INSERT INTO chat_turn_execution (session_id,turn_id,authorization_hash) VALUES (?1,?2,?3)",
                params![session, turn, authorization],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn latest_chat_images(&self, session: &str) -> Result<Option<(String, Vec<String>)>> {
        let saved: Option<(String, String)> = self
            .connection()?
            .query_row(
                "SELECT t.id,i.images FROM (
                    SELECT rowid,id,reply FROM chat_turns
                    WHERE session_id=?1 ORDER BY rowid DESC LIMIT ?2
                 ) t JOIN chat_turn_images i ON i.session_id=?1 AND i.turn_id=t.id
                 WHERE t.reply IS NOT NULL ORDER BY t.rowid DESC LIMIT 1",
                params![session, RECENT_TURNS],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        saved
            .map(|(turn, images)| Ok((turn, serde_json::from_str(&images)?)))
            .transpose()
    }

    pub fn chat_images(&self, session: &str, turn: &str) -> Result<Option<(String, Vec<String>)>> {
        let images: Option<String> = self
            .connection()?
            .query_row(
                "SELECT images FROM chat_turn_images WHERE session_id=?1 AND turn_id=?2",
                params![session, turn],
                |row| row.get(0),
            )
            .optional()?;
        images
            .map(|images| Ok((turn.to_owned(), serde_json::from_str(&images)?)))
            .transpose()
    }

    pub fn latest_chat_result(&self, session: &str) -> Result<Option<String>> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT r.id FROM runs r JOIN (
                SELECT run_id FROM chat_sessions WHERE id=?1
                UNION SELECT run_id FROM chat_turn_execution WHERE session_id=?1
                UNION SELECT run_id FROM events WHERE kind='admitted'
                    AND json_extract(data, '$.chat_session')=?1
             ) chat_runs ON chat_runs.run_id=r.id
             WHERE json_extract(r.record, '$.phase')='succeeded' ORDER BY r.rowid DESC LIMIT 1",
                [session],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn chat_has_run(&self, session: &str, run: &str) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM chat_sessions WHERE id=?1 AND run_id=?2
                UNION ALL SELECT 1 FROM chat_turn_execution WHERE session_id=?1 AND run_id=?2
                UNION ALL SELECT 1 FROM events WHERE run_id=?2 AND kind='admitted'
                    AND json_extract(data, '$.chat_session')=?1
             )",
            params![session, run],
            |row| row.get(0),
        )?)
    }

    pub fn finish_chat_turn(
        &self,
        session: &str,
        turn: &str,
        answer: Result<String>,
    ) -> Result<()> {
        let (reply, error) = match answer {
            Ok(reply) => (Some(reply), None),
            Err(error) => (None, Some(error.to_string())),
        };
        self.connection()?.execute(
            "UPDATE chat_turns SET reply=?3,error=?4 WHERE session_id=?1 AND id=?2 AND reply IS NULL AND error IS NULL",
            params![session, turn, reply, error],
        )?;
        Ok(())
    }

    pub fn finish_chat_github_fix(&self, session: &str, turn: &str, fix: GitHubFix) -> Result<()> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        if tx.execute(
            "UPDATE chat_turns SET reply=?3 WHERE session_id=?1 AND id=?2 AND reply IS NULL AND error IS NULL",
            params![session, turn, "I’ll ask the paired Telegram relay to check the failure and open a tested draft."],
        )? == 1 {
            tx.execute(
                "INSERT INTO chat_turn_github VALUES (?1,?2,?3,?4)",
                params![session, turn, fix.scope, fix.task],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn record_github_draft(
        &self,
        session: &str,
        request_key: &str,
        run: &str,
        url: &str,
    ) -> Result<String> {
        check_session_id(session)?;
        ensure!(
            !request_key.is_empty() && request_key.len() <= 72,
            "Invalid chat run request key"
        );
        let path: Vec<_> = url
            .strip_prefix("https://github.com/")
            .unwrap_or_default()
            .split('/')
            .collect();
        let safe_name = |name: &str| {
            !matches!(name, "" | "." | "..")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        ensure!(
            url.len() <= 512
                && matches!(path.as_slice(), [owner, repo, "pull", id]
            if safe_name(owner) && safe_name(repo) && id.bytes().all(|b| b.is_ascii_digit())
                && id.parse::<u64>().is_ok_and(|number| number != 0)),
            "Invalid GitHub pull request URL"
        );
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let record: String = tx
            .query_row(
                "SELECT record FROM runs WHERE id=?1 AND request_key=?2",
                params![run, format!("chat:{session}:{request_key}")],
                |row| row.get(0),
            )
            .optional()?
            .context("No matching run was admitted for this conversation")?;
        let record: Run = serde_json::from_str(&record)?;
        ensure!(
            record.phase == Phase::Succeeded && record.request.repository_revision.is_some(),
            "The GitHub run must have a verified repository result"
        );
        let id = format!("{GITHUB_DRAFT_PREFIX}{run}");
        let reply =
            format!("The fix passed the check in a clean checkout. Here’s the draft PR.\n{url}");
        if tx.execute(
            "INSERT OR IGNORE INTO chat_turns (session_id,id,prompt,reply) VALUES (?1,?2,'',?3)",
            params![session, id, reply],
        )? == 0
        {
            let saved: String = tx.query_row(
                "SELECT reply FROM chat_turns WHERE session_id=?1 AND id=?2",
                params![session, id],
                |row| row.get(0),
            )?;
            ensure!(
                saved == reply,
                "A different draft PR is already recorded for this run"
            );
        }
        tx.commit()?;
        Ok(reply)
    }

    pub fn interrupt_chat_turns(&self) -> Result<()> {
        self.connection()?.execute(
            "UPDATE chat_turns SET error='Worker restarted before the reply finished. Send the prompt again to retry.'
             WHERE reply IS NULL AND error IS NULL",
            [],
        )?;
        Ok(())
    }
}
