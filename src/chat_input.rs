use crossterm::{
    cursor::MoveToColumn,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    terminal::{self, Clear, ClearType},
};
use std::{io, io::Write, time::Duration};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use yohaku::chat::MAX_CHAT_TEXT;

pub(crate) enum Input {
    Submit(String),
    Interrupt,
    Eof,
    Redraw,
}

pub(crate) struct Editor {
    draft: String,
    cursor: usize,
    history: Vec<String>,
    browsing: Option<(usize, String)>,
}

impl Editor {
    pub fn new(history: Vec<String>) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let editor = Self {
            draft: String::new(),
            cursor: 0,
            history,
            browsing: None,
        };
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(editor)
    }

    pub fn read(&mut self, timeout: Duration, commands: &str) -> io::Result<Option<Input>> {
        if !event::poll(timeout)? {
            return Ok(None);
        }
        Ok(match event::read()? {
            Event::Resize(..) => Some(Input::Redraw),
            Event::Paste(text) => {
                self.insert(
                    &text
                        .replace("\r\n", "\n")
                        .replace('\r', "\n")
                        .replace('\t', "    "),
                );
                Some(Input::Redraw)
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key, commands),
            _ => None,
        })
    }

    pub fn clear(&mut self) {
        self.draft.clear();
        self.cursor = 0;
        self.browsing = None;
    }

    pub fn reset(&mut self, history: Vec<String>) {
        self.clear();
        self.history = history;
    }

    fn key(&mut self, key: KeyEvent, commands: &str) -> Option<Input> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Input::Interrupt),
            KeyCode::Char('d') if ctrl && self.draft.is_empty() => return Some(Input::Eof),
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert("\n")
            }
            KeyCode::Enter => {
                let line = std::mem::take(&mut self.draft);
                self.clear();
                if !line.trim().is_empty() && self.history.last() != Some(&line) {
                    if self.history.len() == 64 {
                        self.history.remove(0);
                    }
                    self.history.push(line.clone());
                }
                return Some(Input::Submit(line));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.draft.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.draft.len(),
            KeyCode::Char('u') if ctrl => {
                self.draft.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.draft.truncate(self.cursor),
            KeyCode::Backspace => {
                let before = self.previous();
                self.draft.drain(before..self.cursor);
                self.cursor = before;
            }
            KeyCode::Delete => {
                self.draft.drain(self.cursor..self.next());
            }
            KeyCode::Up => self.recall(true),
            KeyCode::Down => self.recall(false),
            KeyCode::Tab if self.draft.starts_with('/') && self.cursor == self.draft.len() => {
                let mut matches = commands
                    .split_ascii_whitespace()
                    .filter(|cmd| cmd.starts_with(&self.draft));
                if let Some(command) = matches.next().filter(|_| matches.next().is_none()) {
                    self.draft = command.into();
                    if matches!(command, "/run" | "/resume" | "/attach") {
                        self.draft.push(' ');
                    }
                    self.cursor = self.draft.len();
                }
            }
            KeyCode::Char(ch) if !ctrl && !alt => self.insert(ch.encode_utf8(&mut [0; 4])),
            _ => return None,
        }
        Some(Input::Redraw)
    }

    fn insert(&mut self, text: &str) {
        let clean: String = text
            .chars()
            .filter(|ch| *ch == '\n' || !ch.is_control())
            .collect();
        let mut added = clean.len().min(MAX_CHAT_TEXT - self.draft.len());
        while !clean.is_char_boundary(added) {
            added -= 1;
        }
        self.draft.insert_str(self.cursor, &clean[..added]);
        self.cursor += added;
    }

    fn previous(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn recall(&mut self, older: bool) {
        if older {
            let (index, _) = self
                .browsing
                .get_or_insert_with(|| (self.history.len(), self.draft.clone()));
            *index = index.saturating_sub(1);
        } else if let Some((index, _)) = &mut self.browsing {
            *index += 1;
        }
        if let Some((index, _)) = &self.browsing {
            if let Some(command) = self.history.get(*index) {
                self.draft.clone_from(command);
            } else if let Some((_, original)) = self.browsing.take() {
                self.draft = original;
            }
            self.cursor = self.draft.len();
        }
    }

    pub fn draw(&self) -> io::Result<()> {
        let columns = terminal::size().map_or(80, |(columns, _)| columns.max(4));
        let limit = usize::from(columns - 3);
        let before = self.draft[..self.cursor].replace('\n', "↵");
        let after = self.draft[self.cursor..].replace('\n', "↵");
        let mut left_edge = before.len();
        let mut left_width = 0;
        for (index, glyph) in before.grapheme_indices(true).rev() {
            let width = glyph.width();
            if left_width + width > limit {
                break;
            }
            left_width += width;
            left_edge = index;
        }
        let mut remaining = limit - left_width;
        let mut right_end = 0;
        for glyph in after.graphemes(true) {
            let width = glyph.width();
            if width > remaining {
                break;
            }
            remaining -= width;
            right_end += glyph.len();
        }
        let mut out = io::stdout().lock();
        queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        write!(out, "› {}{}", &before[left_edge..], &after[..right_end])?;
        queue!(out, MoveToColumn((2 + left_width) as u16))?;
        out.flush()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
    }
}
