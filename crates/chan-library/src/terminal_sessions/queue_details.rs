//! Read-only, bounded previews of the terminal's pending logical messages.

use serde::Serialize;

use super::Session;

/// One logical message still waiting in a terminal's input queue.
#[derive(Debug, Serialize)]
pub struct QueuedMessagePreview {
    /// Original message text, bounded to 4096 UTF-8 bytes, without submit chords.
    pub text: String,
    /// `cs_write` or `rich_prompt`, identifying how the message entered the queue.
    pub source: &'static str,
    /// Rich Prompt identity, absent for control-socket writes.
    pub prompt_id: Option<String>,
}

impl Session {
    pub(super) fn queued_message_previews(&self) -> Vec<QueuedMessagePreview> {
        let queue = self
            .write_queue
            .lock()
            .expect("terminal write queue poisoned");
        queue
            .iter()
            .map(|message| QueuedMessagePreview {
                text: message.data.clone(),
                source: message.source.as_str(),
                prompt_id: message.prompt_id.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::terminal_sessions::tests::{built_in_submit, test_session_with_ring};
    use chan_shell::SubmitAgent;

    #[test]
    fn previews_keep_fifo_order_and_track_cancellation() {
        let session = test_session_with_ring(1024);
        session.enqueue_cs_write("first".into(), None);
        session.enqueue_prompt(
            "second".into(),
            Some(built_in_submit(SubmitAgent::Grok)),
            Some("p".into()),
        );
        let messages = session.queued_message_previews();
        assert_eq!(
            messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(messages.len(), session.queue_depth());
        assert_eq!(messages[0].source, "cs_write");
        assert_eq!(messages[1].source, "rich_prompt");
        assert_eq!(messages[1].prompt_id.as_deref(), Some("p"));
        assert!(session.cancel_prompt("p"));
        assert_eq!(session.queued_message_previews().len(), 1);
    }

    #[test]
    fn previews_preserve_multibyte_text_without_mutating_the_queue() {
        let session = test_session_with_ring(1024);
        let text = "€".repeat(1365);
        assert_eq!(session.enqueue_cs_write(text.clone(), None), Some(1));
        let messages = session.queued_message_previews();
        assert_eq!(messages[0].text, text);
        assert_eq!(messages[0].text.len(), 4095);
        assert_eq!(session.write_queue.lock().unwrap()[0].data, text);
    }
}
