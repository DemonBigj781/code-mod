//! Content-free accounting of logical model input changes. This is not a cache simulator.
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};

use code_protocol::models::ResponseItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ItemStamp {
    digest: u64,
    bytes: u64,
    kind: usize,
}

const USER: usize = 0;
const ASSISTANT: usize = 1;
const TOOL_RESULT: usize = 2;
const TOOL_CALL: usize = 3;
const OTHER: usize = 4;
const CATEGORIES: usize = 5;

#[derive(Debug, Default)]
pub(crate) struct ContextDelta {
    pub(crate) baseline: bool,
    pub(crate) added_items: u64,
    pub(crate) removed_items: u64,
    added_bytes: [u64; CATEGORIES],
}

impl ContextDelta {
    pub(crate) fn log(
        &self,
        submission_id: &str,
        request_ordinal: u64,
        usage: Option<&crate::protocol::TokenUsage>,
    ) {
        let local_bytes: u64 = self.added_bytes.iter().sum();
        tracing::debug!(
            target: "code_core::context_metrics",
            submission_id,
            request_ordinal,
            baseline = self.baseline,
            new_input_items = self.added_items,
            removed_input_items = self.removed_items,
            new_input_json_bytes = local_bytes,
            new_user_role_json_bytes = self.added_bytes[USER],
            new_assistant_json_bytes = self.added_bytes[ASSISTANT],
            new_tool_result_json_bytes = self.added_bytes[TOOL_RESULT],
            new_tool_call_json_bytes = self.added_bytes[TOOL_CALL],
            new_other_json_bytes = self.added_bytes[OTHER],
            provider_input_tokens = ?usage.map(|u| u.input_tokens),
            provider_cached_input_tokens = ?usage.map(|u| u.cached_input()),
            provider_input_minus_cached_tokens = ?usage.map(|u| u.non_cached_input()),
            scope = "logical request items before provider formatting; not token or wire attribution",
            "model input/context delta",
        );
    }
}

#[derive(Debug, Default)]
pub(crate) struct ContextTracker {
    // A per-client random key and stamps stay in RAM; log neither hashes nor input data.
    key: RandomState,
    previous: Option<HashMap<ItemStamp, u64>>,
}

struct DigestWriter<H> {
    hasher: H,
    bytes: u64,
}

impl<H: Hasher> Write for DigestWriter<H> {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        self.hasher.write(chunk);
        self.bytes = self.bytes.saturating_add(chunk.len() as u64);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ContextTracker {
    pub(crate) fn observe<'a>(
        &mut self,
        items: impl Iterator<Item = &'a ResponseItem>,
    ) -> Option<ContextDelta> {
        let mut current = HashMap::new();
        for item in items {
            let kind = match item {
                ResponseItem::Message { role, .. } if role == "user" => USER,
                ResponseItem::Message { role, .. } if role == "assistant" => ASSISTANT,
                ResponseItem::FunctionCallOutput { .. }
                | ResponseItem::CustomToolCallOutput { .. }
                | ResponseItem::ToolSearchOutput { .. } => TOOL_RESULT,
                ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::ToolSearchCall { .. }
                | ResponseItem::LocalShellCall { .. }
                | ResponseItem::WebSearchCall { .. } => TOOL_CALL,
                _ => OTHER,
            };
            let mut writer = DigestWriter {
                hasher: self.key.build_hasher(),
                bytes: 0,
            };
            // Abort this sample rather than silently counting an unserializable item as missing.
            serde_json::to_writer(&mut writer, item).ok()?;
            let stamp = ItemStamp {
                digest: writer.hasher.finish(),
                bytes: writer.bytes,
                kind,
            };
            *current.entry(stamp).or_insert(0u64) += 1;
        }

        let delta = match self.previous.as_ref() {
            Some(previous) => compare(previous, &current),
            // A resumed session's full existing history must not be labeled as new.
            None => ContextDelta {
                baseline: true,
                ..ContextDelta::default()
            },
        };
        self.previous = Some(current);
        Some(delta)
    }
}

// Multiset comparison: old items retain identity through a reorder, and an additional
// identical message counts as a new occurrence. An actual cache prefix is order-sensitive,
// which is why this accounting must never be interpreted as a cache hit rate.
fn compare(previous: &HashMap<ItemStamp, u64>, current: &HashMap<ItemStamp, u64>) -> ContextDelta {
    let mut delta = ContextDelta::default();
    for (stamp, copies) in current {
        let added = copies.saturating_sub(previous.get(stamp).copied().unwrap_or_default());
        delta.added_items += added;
        delta.added_bytes[stamp.kind] += stamp.bytes.saturating_mul(added);
    }
    delta.removed_items = previous
        .iter()
        .map(|(stamp, copies)| {
            copies.saturating_sub(current.get(stamp).copied().unwrap_or_default())
        })
        .sum();
    delta
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(digest: u64, bytes: u64, kind: usize) -> ItemStamp {
        ItemStamp {
            digest,
            bytes,
            kind,
        }
    }

    #[test]
    fn compares_item_multiplicities_and_detects_replacements() {
        let user = stamp(1, 80, USER);
        let old = stamp(2, 120, TOOL_RESULT);
        let new = stamp(3, 50, TOOL_RESULT);
        let previous = HashMap::from([(user, 1), (old, 1)]);
        let current = HashMap::from([(new, 1), (user, 2)]);
        let delta = compare(&previous, &current);
        assert_eq!(delta.added_items, 2);
        assert_eq!(delta.removed_items, 1);
        assert_eq!(delta.added_bytes, [80, 0, 50, 0, 0]);
        assert_eq!(compare(&current, &current).added_items, 0);
    }

    #[test]
    fn first_observation_is_only_a_baseline() {
        let item = ResponseItem::Message {
            id: None,
            role: "user".into(),
            content: Vec::new(),
            end_turn: None,
            phase: None,
        };
        let mut tracker = ContextTracker::default();
        let one = [&item];
        let two = [&item, &item];
        let baseline = tracker.observe(one.into_iter()).unwrap();
        assert!(baseline.baseline);
        assert_eq!(baseline.added_items, 0);
        let delta = tracker.observe(two.into_iter()).unwrap();
        assert!(!delta.baseline);
        assert_eq!(delta.added_items, 1);
        assert!(delta.added_bytes[USER] > 0);
    }
}
