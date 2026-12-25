//! Incremental Server-Sent Events parser.

use std::{collections::VecDeque, pin::Pin};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::error::{LlmApiError, StreamError};

pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// Whether a response to a streaming request is a complete JSON document,
/// which an error status or a compatible endpoint that ignores `stream` sends.
pub(crate) fn is_complete_json(response: &reqwest::Response) -> bool {
    !response.status().is_success()
        || response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
}

/// SSE events read from a provider response body.
///
/// A body that breaks off, including inside a UTF-8 character, is a retryable
/// [`StreamError`], the same disposition as a failed non-streamed request.
/// Invalid UTF-8 is not retryable. Whether a cleanly ended body is complete is
/// for the provider stream to decide from its own terminal event.
pub(crate) struct SseByteStream {
    inner: ByteStream,
    label: &'static str,
    utf8_tail: Vec<u8>,
    parser: SseParser,
    pending: VecDeque<SseEvent>,
    done: bool,
}

impl SseByteStream {
    pub(crate) fn new(inner: ByteStream, label: &'static str) -> Self {
        Self {
            inner,
            label,
            utf8_tail: Vec::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            done: false,
        }
    }

    pub(crate) async fn next(&mut self) -> Result<Option<SseEvent>, LlmApiError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            if self.done {
                return Ok(None);
            }
            match self.inner.next().await {
                Some(Ok(bytes)) => {
                    let text = self.decode(&bytes)?;
                    self.pending.extend(self.parser.push(&text));
                }
                Some(Err(err)) => {
                    return Err(StreamError::new(
                        format!("{} stream read failed: {err}", self.label),
                        true,
                    )
                    .into());
                }
                None => {
                    if !self.utf8_tail.is_empty() {
                        return Err(StreamError::new(
                            format!("{} stream ended inside a UTF-8 character", self.label),
                            true,
                        )
                        .into());
                    }
                    self.done = true;
                    self.pending
                        .extend(std::mem::take(&mut self.parser).finish());
                }
            }
        }
    }

    /// The complete characters received so far. A character split across
    /// transport chunks waits for the rest of its bytes.
    fn decode(&mut self, bytes: &[u8]) -> Result<String, LlmApiError> {
        self.utf8_tail.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.utf8_tail) {
            Ok(text) => text.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => {
                return Err(StreamError::new(
                    format!("{} stream emitted invalid UTF-8: {error}", self.label),
                    false,
                )
                .into());
            }
        };
        let text = self.utf8_tail.drain(..valid).collect();
        Ok(String::from_utf8(text).expect("validated UTF-8 prefix"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

impl SseEvent {
    pub fn is_empty(&self) -> bool {
        self.event.is_none() && self.data.is_empty() && self.id.is_none() && self.retry.is_none()
    }
}

#[derive(Debug, Default)]
pub struct SseParser {
    buffer: String,
    current: SseEvent,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &str) -> Vec<SseEvent> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();

        while let Some(pos) = self.buffer.find('\n') {
            let mut line = self.buffer[..pos].to_string();
            let consumed = pos + 1;
            self.buffer.drain(..consumed);
            if line.ends_with('\r') {
                line.pop();
            }
            self.process_line(&line, &mut events);
        }

        events
    }

    pub fn finish(mut self) -> Option<SseEvent> {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            let line = line.trim_end_matches(['\r', '\n']);
            let mut ignored = Vec::new();
            self.process_line(line, &mut ignored);
        }

        if self.current.is_empty() {
            None
        } else {
            Some(self.current)
        }
    }

    fn process_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if !self.current.is_empty() {
                events.push(std::mem::take(&mut self.current));
            }
            return;
        }

        if line.starts_with(':') {
            return;
        }

        let mut parts = line.splitn(2, ':');
        let field = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        let value = value.strip_prefix(' ').unwrap_or(value);

        match field {
            "event" => self.current.event = Some(value.to_string()),
            "data" => {
                if !self.current.data.is_empty() {
                    self.current.data.push('\n');
                }
                self.current.data.push_str(value);
            }
            "id" => self.current.id = Some(value.to_string()),
            "retry" => {
                if let Ok(retry) = value.parse::<u64>() {
                    self.current.retry = Some(retry);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_data_event() {
        let mut parser = SseParser::new();
        let events = parser.push("event: message\ndata: hello\ndata: world\n\n");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "hello\nworld");
    }

    #[test]
    fn ignores_comments_and_unknown_fields() {
        let mut parser = SseParser::new();
        let events = parser.push(": ping\nunknown: x\ndata: ok\n\n");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    #[test]
    fn handles_id_retry_and_split_chunks() {
        let mut parser = SseParser::new();
        assert!(parser.push("id: 1\nret").is_empty());
        let events = parser.push("ry: 1500\ndata: ok\n\n");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("1"));
        assert_eq!(events[0].retry, Some(1500));
        assert_eq!(events[0].data, "ok");
    }

    fn byte_chunks(chunks: Vec<Result<Bytes, reqwest::Error>>) -> SseByteStream {
        SseByteStream::new(Box::pin(futures_util::stream::iter(chunks)), "test")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn byte_stream_joins_utf8_split_across_chunks() {
        let frame = "data: 字🌱\n\n";
        let chunks = frame
            .as_bytes()
            .iter()
            .map(|byte| Ok(Bytes::from(vec![*byte])))
            .collect();
        let mut stream = byte_chunks(chunks);
        assert_eq!(stream.next().await.unwrap().unwrap().data, "字🌱");
        assert!(stream.next().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn byte_stream_ending_inside_a_character_is_retryable() {
        let bytes = "data: 字".as_bytes();
        let mut stream = byte_chunks(vec![Ok(Bytes::copy_from_slice(&bytes[..bytes.len() - 1]))]);
        let error = stream.next().await.unwrap_err();
        assert!(error.retryable());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn byte_stream_rejects_invalid_utf8_without_retry() {
        let mut stream = byte_chunks(vec![Ok(Bytes::from_static(b"data: \xff\n\n"))]);
        let error = stream.next().await.unwrap_err();
        assert!(!error.retryable());
    }

    #[test]
    fn finish_flushes_trailing_event_without_blank_line() {
        let mut parser = SseParser::new();
        assert!(parser.push("event: done\ndata: {\"ok\":true}").is_empty());

        let event = parser.finish().expect("trailing event");
        assert_eq!(event.event.as_deref(), Some("done"));
        assert_eq!(event.data, "{\"ok\":true}");
    }
}
