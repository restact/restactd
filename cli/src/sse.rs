//! An incremental parser for a `text/event-stream` body (the SSE wire format), used by
//! `restact events tail`.
//!
//! The parser takes bytes in any split. LF, CRLF and bare CR all end a line. Its one size limit
//! bounds a single event, so a server cannot make the client buffer without end.

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `id:` of this event's block, if it had a usable one.
    pub id: Option<String>,
    /// The `event:` name, `message` when the block named none.
    pub event: String,
    /// The `data:` lines joined with `\n`.
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseError {
    /// One event (its lines, buffered but not yet dispatched) is over the cap.
    EventTooLarge,
}

/// True when `content_type` names `text/event-stream` (parameters and case ignored).
pub fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("text/event-stream"))
}

pub struct SseParser {
    max_event_bytes: usize,
    line: Vec<u8>,
    /// Bytes of the lines of the block so far (not counting the line being read).
    block_bytes: usize,
    skip_lf: bool,
    data: String,
    have_data: bool,
    event: String,
    pending_id: Option<String>,
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
}

impl SseParser {
    pub fn new(max_event_bytes: usize) -> SseParser {
        SseParser {
            max_event_bytes,
            line: Vec::new(),
            block_bytes: 0,
            skip_lf: false,
            data: String::new(),
            have_data: false,
            event: String::new(),
            pending_id: None,
            last_event_id: None,
            retry_ms: None,
        }
    }

    /// The id of the last event block that ended with a usable `id:` (never one with a control
    /// character). It is the `Last-Event-ID` to resume from.
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_event_id.as_deref()
    }

    /// The last valid `retry:` value, in milliseconds.
    pub fn retry_ms(&self) -> Option<u64> {
        self.retry_ms
    }

    /// Feed the next bytes; returns the events they completed.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut out = Vec::new();
        for &b in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if b == b'\n' {
                    continue;
                }
            }
            if b == b'\n' || b == b'\r' {
                self.skip_lf = b == b'\r';
                self.end_line(&mut out)?;
            } else {
                if self.block_bytes + self.line.len() >= self.max_event_bytes {
                    return Err(SseError::EventTooLarge);
                }
                self.line.push(b);
            }
        }
        Ok(out)
    }

    fn end_line(&mut self, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() {
            self.dispatch(out);
            return Ok(());
        }
        self.block_bytes += line.len() + 1;
        if self.block_bytes > self.max_event_bytes {
            return Err(SseError::EventTooLarge);
        }
        if line[0] == b':' {
            return Ok(());
        }
        let (field, value) = match line.iter().position(|&c| c == b':') {
            Some(i) => {
                let v = &line[i + 1..];
                (&line[..i], v.strip_prefix(b" ").unwrap_or(v))
            }
            None => (&line[..], &line[line.len()..]),
        };
        let value = String::from_utf8_lossy(value).into_owned();
        match field {
            b"data" => {
                if self.have_data {
                    self.data.push('\n');
                }
                self.data.push_str(&value);
                self.have_data = true;
            }
            b"event" => self.event = value,
            b"id" => {
                if !value.is_empty() && !value.chars().any(char::is_control) {
                    self.pending_id = Some(value);
                }
            }
            b"retry" if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) => {
                if let Ok(n) = value.parse() {
                    self.retry_ms = Some(n);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        self.block_bytes = 0;
        let id = self.pending_id.take();
        if let Some(i) = &id {
            self.last_event_id = Some(i.clone());
        }
        let event = std::mem::take(&mut self.event);
        let data = std::mem::take(&mut self.data);
        if std::mem::take(&mut self.have_data) {
            out.push(SseEvent {
                id,
                event: if event.is_empty() {
                    "message".into()
                } else {
                    event
                },
                data,
            });
        }
    }
}
