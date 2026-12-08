//! Bounded, offline projection of old assistant prose. The rollout retains originals.
use billion_context::{Boundary, CharsAsTokens, CompressRequest, Config, Message};
use billion_context::{RenderStrategy, RequestedRange, Role, Session as Kernel, TurnInput};
use code_protocol::models::{ContentItem, ResponseItem};
use crate::protocol::{ErrorEvent, EventMsg};
use code_protocol::protocol::{CompactedItem, RolloutItem};

const KEEP_RECENT: usize = 12;
const MIN_FOLD_BYTES: usize = 5_000;
const MAX_EXCERPT_CHARS: usize = 350;
const MAX_FOLDS: usize = 64;
const CHECKPOINT: &str = "Older assistant prose compacted locally; original rollout retained.";

fn project(items: &[ResponseItem]) -> Option<Vec<ResponseItem>> {
    let mut replacement = items.to_vec();
    let mut folds = 0;
    for item in replacement.iter_mut().take(items.len().saturating_sub(KEEP_RECENT)) {
        if folds >= MAX_FOLDS {
            break;
        }
        let ResponseItem::Message { role, content, .. } = item else { continue };
        if role != "assistant" {
            continue;
        }
        // Never rewrite mixed content, user/system instructions, reasoning, or
        // a tool call/result. Even identical outputs keep their original IDs.
        let [ContentItem::OutputText { text }] = content.as_mut_slice() else { continue };
        if text.len() < MIN_FOLD_BYTES {
            continue;
        }
        if let Some(summary) = fold_assistant_text(text) {
            *text = summary;
            folds += 1;
        }
    }
    (folds > 0).then_some(replacement)
}

fn fold_assistant_text(text: &str) -> Option<String> {
    let head: String = text.chars().take(MAX_EXCERPT_CHARS).collect();
    let mut tail: Vec<char> = text.chars().rev().take(MAX_EXCERPT_CHARS).collect();
    tail.reverse();
    let tail: String = tail.into_iter().collect();
    let summary = format!("[Locally compacted assistant excerpt]\n{head}\n[…]\n{tail}");
    if summary.len() >= text.len() {
        return None;
    }
    let mut config = Config::new(1_000_000);
    config.preserve_recent_messages = 0;
    config.preserve_recent_tokens = 0;
    let mut kernel = Kernel::new(config).with_estimator(CharsAsTokens).with_reconcile(false);
    let input = [Message::text("assistant", Role::Assistant, text)];
    let initial = kernel.process_turn(TurnInput {
        messages: &input, token_count: 0, render: RenderStrategy::None, now: 1,
    });
    let range = initial.ranges.first()?;
    let applied = kernel.apply_compression(CompressRequest {
        call_id: None,
        ranges: vec![RequestedRange {
            start: Boundary::Message(range.start),
            end: Boundary::Message(range.end),
            topic: Some("Older assistant prose".into()),
            summary,
        }],
        now: 2,
    });
    if !applied.is_ok() {
        return None;
    }
    let block = kernel.block(*applied.blocks.first()?)?;
    Some(block.summary.to_string())
}

pub(super) async fn run(sess: &super::Session, sub_id: &str) -> Vec<ResponseItem> {
    let history = crate::codex::lock_or_panic!(sess.state).history.contents();
    let Some(replacement) = project(&history) else {
        let event = sess.make_event(sub_id, EventMsg::Error(ErrorEvent {
            message: "Offline compaction found no eligible older replies. Preparing a short local handoff.".to_owned(),
        }));
        sess.send_event(event).await;
        return Vec::new();
    };
    let folded = history.iter().zip(&replacement).filter(|(before, after)| {
        match (before, after) {
            (
                ResponseItem::Message { content: before, .. },
                ResponseItem::Message { content: after, .. },
            ) => match (before.as_slice(), after.as_slice()) {
                ([ContentItem::OutputText { text: before }], [ContentItem::OutputText { text: after }]) => before.len() > after.len(),
                _ => false,
            },
            _ => false,
        }
    }).count();
    tracing::debug!(input_items = history.len(), folded, "offline compaction reduced old assistant prose");
    // Append a checkpoint using the existing replay format, never rewrite the original rollout.
    sess.persist_rollout_items(&[RolloutItem::Compacted(CompactedItem {
        message: CHECKPOINT.to_owned(),
        replacement_history: Some(replacement.clone()),
    })]).await;
    sess.replace_history(replacement.clone());
    crate::codex::lock_or_panic!(sess.state).token_usage_info = None;
    replacement
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_compaction_does_not_claim_a_reduction_for_protected_history() {
        let history = vec![ResponseItem::Message {
            id: None,
            role: "user".to_owned(),
            content: vec![ContentItem::InputText { text: "private instructions ".repeat(1_000) }],
            end_turn: None,
            phase: None,
        }; KEEP_RECENT + 1];
        assert!(project(&history).is_none());
    }

    #[test]
    fn offline_fold_reduces_large_utf8_assistant_prose() {
        let original = format!("HEAD {} TAIL", "évidence ".repeat(1_000));
        let reduced = fold_assistant_text(&original).expect("fold accepted by upstream");
        assert!(reduced.len() < original.len());
        assert!(reduced.contains("HEAD") && reduced.contains("TAIL"));
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn projection_and_checkpoint_keep_distinct_tool_pairs_and_recent_prose() {
        let assistant = |text: String| ResponseItem::Message {
            id: None, role: "assistant".to_owned(),
            content: vec![ContentItem::OutputText { text }],
            end_turn: None, phase: None,
        };
        let mut history = vec![assistant("abcdefgh ".repeat(1_000))];
        for call_id in ["first", "second"] {
            history.push(serde_json::from_value(serde_json::json!({
                "type": "function_call", "name": "read", "arguments": "{}", "call_id": call_id,
            })).unwrap());
            history.push(serde_json::from_value(serde_json::json!({
                "type": "function_call_output", "output": "same result", "call_id": call_id,
            })).unwrap());
        }
        history.push(serde_json::from_value(serde_json::json!({
            "type": "custom_tool_call", "name": "custom", "call_id": "custom", "input": "input",
        })).unwrap());
        history.push(serde_json::from_value(serde_json::json!({
            "type": "custom_tool_call_output", "call_id": "custom", "output": "exact output",
        })).unwrap());
        history.extend((0..KEEP_RECENT).map(|_| assistant("recent".to_owned())));
        let bytes = serde_json::to_vec(&history).unwrap();
        let replacement = project(&history).expect("old assistant prose folds");
        assert!(serde_json::to_vec(&replacement).unwrap().len() < bytes.len());
        let event = CompactedItem { message: CHECKPOINT.to_owned(), replacement_history: Some(replacement) };
        let replay: CompactedItem = serde_json::from_slice(&serde_json::to_vec(&event).unwrap()).unwrap();
        assert_eq!(serde_json::to_vec(&replay.replacement_history.unwrap()[1..]).unwrap(),
                   serde_json::to_vec(&history[1..]).unwrap());
        assert_eq!(serde_json::to_vec(&history).unwrap(), bytes);
    }
}
