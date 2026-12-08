use super::*;
use code_core::history::{HistoryRecord, PlainMessageKind};
use code_core::protocol::ReplayHistoryEvent;

impl ChatWidget<'_> {
    pub(super) fn handle_replay_history_event(&mut self, event: ReplayHistoryEvent) {
        self.clear_resume_placeholder();
        self.replay_history_depth = self.replay_history_depth.saturating_add(1);
        let previous_request = self.last_seen_request_index;
        let ReplayHistoryEvent { items, history_snapshot } = event;

        // Treat the UI snapshot as a cache, not as the transcript. Use only one
        // reconstruction path: appending a full journal to a snapshot duplicates
        // entries, and trusting a stale snapshot drops committed messages.
        let snapshot = history_snapshot.and_then(|value| {
            match serde_json::from_value::<HistorySnapshot>(value) {
                Ok(snapshot) if self.snapshot_covers_conversation_tail(&snapshot, &items) => {
                    Some(snapshot)
                }
                Ok(_) => {
                    tracing::info!("Replay snapshot did not cover saved conversation tail");
                    None
                }
                Err(err) => {
                    tracing::warn!("failed to deserialize replay snapshot: {err}");
                    None
                }
            }
        });
        let restored_snapshot = snapshot.is_some();
        let has_items = !items.is_empty();
        if let Some(snapshot) = snapshot {
            self.restore_history_snapshot(&snapshot);
        } else {
            for item in items {
                self.render_replay_item(item);
            }
            if has_items {
                self.last_seen_request_index =
                    self.last_seen_request_index.max(self.current_request_index);
            }
        }

        if previous_request > self.last_seen_request_index {
            self.last_seen_request_index = previous_request;
            self.current_request_index = previous_request;
        }
        if restored_snapshot || has_items {
            self.reset_resume_order_anchor();
        }
        self.replay_history_depth = self.replay_history_depth.saturating_sub(1);
        // Save at most once for this replay, after the reconstructed view is coherent.
        self.flush_history_snapshot_if_needed(true);
        self.request_redraw();
    }

    fn snapshot_covers_conversation_tail(
        &self,
        snapshot: &HistorySnapshot,
        items: &[ResponseItem],
    ) -> bool {
        // Compare completed messages, never an in-progress stream with the same ID.
        // The model can omit IDs, so old journals can fall back to visible text.
        let latest_reply = items.iter().rev().find_map(|item| {
            let ResponseItem::Message { id, role, content, .. } = item else { return None };
            let text = Self::replay_message_text(content);
            (role == "assistant" && !text.is_empty() && !text.starts_with("== System Status =="))
                .then_some((id.as_deref().filter(|id| !id.is_empty()), text))
        });
        if let Some((journal_id, text)) = latest_reply {
            let latest_cache_reply = snapshot.records.iter().rev().find_map(|record| {
                match record {
                    HistoryRecord::AssistantMessage(message) => Some(message),
                    _ => None,
                }
            });
            let (visible, _, _) = self.strip_hidden_assistant_markup(&text);
            if !latest_cache_reply.is_some_and(|message| {
                journal_id.is_none_or(|id| message.stream_id.as_deref() == Some(id))
                    && Self::normalize_text(&message.markdown) == Self::normalize_text(&visible)
            }) {
                return false;
            }
        }

        // A journal can also end with an unanswered user prompt. Such a prompt
        // must not disappear just because the snapshot contains the previous reply.
        if let Some(expected) = items.iter().rev().find_map(|item| {
            let ResponseItem::Message { id, role, content, .. } = item else { return None };
            if role != "user" || code_protocol::items::parse_hook_prompt_message(
                id.as_deref(), content,
            ).is_some() {
                return None;
            }
            let text = Self::replay_message_text(content);
            (!text.is_empty() && !text.starts_with("<user_action>")
                && !text.starts_with("== System Status =="))
                .then(|| history_cell::new_user_prompt(text))
        }) {
            let cached_prompt = snapshot.records.iter().rev().find_map(|record| match record {
                HistoryRecord::PlainMessage(message) if message.kind == PlainMessageKind::User => {
                    Some(message)
                }
                _ => None,
            });
            if !cached_prompt.is_some_and(|message| message.lines == expected.lines) {
                return false;
            }
        }
        true
    }
}
