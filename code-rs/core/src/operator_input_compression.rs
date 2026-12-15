use crate::config_types::OperatorInputCompressionConfig;
use code_protocol::models::{ContentItem, ResponseItem};
use std::collections::{HashMap, VecDeque};

const MAX_CACHE_SUBMISSIONS: usize = 16_384;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

enum CachedCompression {
    Unchanged,
    Compressed(String),
}

impl CachedCompression {
    fn byte_len(&self) -> usize {
        match self {
            Self::Unchanged => 0,
            Self::Compressed(text) => text.len(),
        }
    }

    fn apply(&self, text: &mut String) {
        if let Self::Compressed(compressed) = self {
            text.clone_from(compressed);
        }
    }

    fn is_compressed(&self) -> bool {
        matches!(self, Self::Compressed(_))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OperatorInputCompressionStats {
    pub(crate) input_item_count: usize,
    pub(crate) candidate_text_count: usize,
    pub(crate) assistant_transformed_text_count: usize,
    pub(crate) historical_tool_duplicates: usize,
    pub(crate) large_tool_previews: usize,
    pub(crate) historical_message_duplicates: usize,
    pub(crate) candidate_input_bytes: usize,
    pub(crate) candidate_output_bytes: usize,
    pub(crate) transformed_text_count: usize,
    pub(crate) cache_hit_count: usize,
    pub(crate) cache_miss_count: usize,
}

#[derive(Default)]
struct CachedSubmission {
    standard: Vec<Option<CachedCompression>>,
    aggressive: Vec<Option<CachedCompression>>,
    cached_bytes: usize,
}

#[derive(Default)]
pub(crate) struct OperatorInputCompressionCache {
    submissions: HashMap<String, CachedSubmission>,
    insertion_order: VecDeque<String>,
    cached_bytes: usize,
    #[cfg(test)]
    hits: usize,
    #[cfg(test)]
    misses: usize,
}

impl OperatorInputCompressionCache {
    fn apply_cached(
        &mut self,
        submission_id: &str,
        content_index: usize,
        aggressive: bool,
        text: &mut String,
    ) -> Option<bool> {
        let found = self.submissions.get(submission_id).and_then(|submission| {
            let entries = if aggressive {
                &submission.aggressive
            } else {
                &submission.standard
            };
            let value = entries.get(content_index).and_then(Option::as_ref)?;
            let compressed = value.is_compressed();
            value.apply(text);
            Some(compressed)
        });
        #[cfg(test)]
        if found.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        found
    }

    fn insert(
        &mut self,
        submission_id: &str,
        content_index: usize,
        aggressive: bool,
        value: CachedCompression,
    ) {
        if !self.submissions.contains_key(submission_id) {
            self.submissions
                .insert(submission_id.to_owned(), CachedSubmission::default());
            self.insertion_order.push_back(submission_id.to_owned());
            self.cached_bytes = self.cached_bytes.saturating_add(submission_id.len());
        }

        let submission = self
            .submissions
            .get_mut(submission_id)
            .expect("compression cache submission was just inserted");
        let entries = if aggressive {
            &mut submission.aggressive
        } else {
            &mut submission.standard
        };
        if entries.len() <= content_index {
            entries.resize_with(content_index + 1, || None);
        }
        let old_bytes = entries[content_index]
            .as_ref()
            .map_or(0, CachedCompression::byte_len);
        let new_bytes = value.byte_len();
        entries[content_index] = Some(value);
        submission.cached_bytes = submission
            .cached_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.cached_bytes = self
            .cached_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);

        while self.submissions.len() > MAX_CACHE_SUBMISSIONS || self.cached_bytes > MAX_CACHE_BYTES
        {
            let Some(oldest_id) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(oldest) = self.submissions.remove(&oldest_id) {
                self.cached_bytes = self
                    .cached_bytes
                    .saturating_sub(oldest_id.len())
                    .saturating_sub(oldest.cached_bytes);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    fn test_counts(&self) -> (usize, usize) {
        (self.hits, self.misses)
    }
}

#[cfg(test)]
pub(crate) fn compress_operator_text(
    input: &str,
    config: &OperatorInputCompressionConfig,
) -> String {
    compress_operator_text_if_changed(input, config).unwrap_or_else(|| input.to_owned())
}

fn compress_operator_text_if_changed(
    input: &str,
    config: &OperatorInputCompressionConfig,
) -> Option<String> {
    if !config.enabled || input.trim().chars().count() < 24 {
        return None;
    }

    // Keep every unique paragraph byte-for-byte. The only compaction permitted
    // here is an explicit back-reference to an earlier identical paragraph;
    // the model can resolve it without any lossy rewriting or user action.
    let mut first_seen = HashMap::new();
    let mut output = Vec::new();
    let mut changed = false;
    for (index, paragraph) in input.split("\n\n").enumerate() {
        let reference = first_seen.entry(paragraph.to_owned()).or_insert(index);
        if *reference != index {
            let marker = format!("[repeat paragraph {}]", *reference + 1);
            if marker.len() < paragraph.len() {
                output.push(marker);
                changed = true;
                continue;
            }
        }
        output.push(paragraph.to_owned());
    }

    changed.then(|| output.join("\n\n"))
}

pub(crate) fn compress_operator_items(
    items: Vec<ResponseItem>,
    config: &OperatorInputCompressionConfig,
) -> Vec<ResponseItem> {
    compress_operator_items_with_stats(items, config).0
}

fn compress_assistant_history(
    item: &mut ResponseItem,
    config: &OperatorInputCompressionConfig,
    stats: &mut OperatorInputCompressionStats,
) {
    let ResponseItem::Message { role, content, .. } = item else {
        return;
    };
    if role != "assistant" {
        return;
    }
    for part in content {
        let ContentItem::OutputText { text } = part else {
            continue;
        };
        stats.candidate_text_count = stats.candidate_text_count.saturating_add(1);
        stats.candidate_input_bytes = stats.candidate_input_bytes.saturating_add(text.len());
        if let Some(compressed) = compress_operator_text_if_changed(text, config) {
            *text = compressed;
            stats.transformed_text_count = stats.transformed_text_count.saturating_add(1);
            stats.assistant_transformed_text_count =
                stats.assistant_transformed_text_count.saturating_add(1);
        }
        stats.candidate_output_bytes = stats.candidate_output_bytes.saturating_add(text.len());
    }
}

// Keep the newest tool result verbatim and retain the first full occurrence of
// each exact historical result. Only request copies are changed; call IDs and
// persisted history remain intact. Never rewrite structured or failed outputs.
fn deduplicate_historical_tool_outputs(
    items: &mut [ResponseItem],
    stats: &mut OperatorInputCompressionStats,
) {
    let latest = items.iter().rposition(|item| {
        matches!(
            item,
            ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
        )
    });
    let mut seen: HashMap<String, String> = HashMap::new();
    for (index, item) in items.iter_mut().enumerate() {
        let ResponseItem::FunctionCallOutput { call_id, output } = item else {
            continue;
        };
        if output.success == Some(false) {
            continue;
        }
        let Some(text) = output.text_content_mut() else {
            continue;
        };
        if text.len() < 1024 || Some(index) == latest {
            continue;
        }
        stats.candidate_text_count += 1;
        stats.candidate_input_bytes += text.len();
        if let Some(first) = seen.get(text) {
            let reference = format!(
                "[Exact duplicate of earlier function output with call_id={first}; original output retained in session history.] "
            );
            if reference.len() < text.len() {
                *text = reference;
                stats.historical_tool_duplicates += 1;
                stats.transformed_text_count += 1;
            }
        } else {
            seen.insert(text.clone(), call_id.clone());
        }
        stats.candidate_output_bytes += text.len();
    }
}

// Only exact, single-text assistant messages are eligible. Keep the latest
// assistant response, all user instructions, and all message metadata intact.
fn deduplicate_historical_messages(
    items: &mut [ResponseItem],
    stats: &mut OperatorInputCompressionStats,
) {
    let latest = items.iter().rposition(
        |item| matches!(item, ResponseItem::Message { role, .. } if role == "assistant"),
    );
    let mut seen = HashMap::new();
    for (index, item) in items.iter_mut().enumerate() {
        let ResponseItem::Message {
            role,
            content,
            phase,
            end_turn,
            ..
        } = item
        else {
            continue;
        };
        if role != "assistant" || Some(index) == latest {
            continue;
        }
        let [ContentItem::OutputText { text }] = content.as_mut_slice() else {
            continue;
        };
        if text.len() < 1024 {
            continue;
        }
        let key = (text.clone(), format!("{phase:?}"), *end_turn);
        if let Some(first) = seen.get(&key) {
            let reference = format!(
                "[Exact duplicate of earlier assistant message at conversation item {}; full text retained in that item and session history.]",
                first
            );
            if reference.len() < text.len() {
                stats.candidate_text_count += 1;
                stats.candidate_input_bytes += text.len();
                *text = reference;
                stats.candidate_output_bytes += text.len();
                stats.historical_message_duplicates += 1;
                stats.transformed_text_count += 1;
            }
        } else {
            seen.insert(key, index + 1);
        }
    }
}

// Only use this on persisted, non-review request copies. Keep the most recent
// eight tool results intact, and preserve both ends of older large text results.
pub(crate) fn preview_large_historical_tool_outputs(
    items: &mut [ResponseItem],
    session_ref: &str,
    stats: &mut OperatorInputCompressionStats,
) {
    let mut recent = 0;
    for item in items.iter_mut().rev() {
        let (call_id, output) = match item {
            ResponseItem::FunctionCallOutput { call_id, output }
            | ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => (call_id, output),
            _ => continue,
        };
        recent += 1;
        if recent <= 8 || output.success == Some(false) {
            continue;
        }
        let Some(text) = output.text_content_mut() else {
            continue;
        };
        if text.len() <= 32768 {
            continue;
        }
        let request = serde_json::json!({"action":"get_tool_result","session_ref":session_ref,"call_id":call_id,"offset":0,"max_chars":16000});
        let head: String = text.chars().take(2048).collect();
        let tail: String = text
            .chars()
            .rev()
            .take(2048)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let preview = format!(
            "{head}\n[Historical tool output abbreviated; original size {} bytes. Retrieve redacted pages using session_history with {request}; follow next_offset until null.]\n{tail}",
            text.len()
        );
        if preview.len() >= text.len() {
            continue;
        }
        stats.candidate_text_count += 1;
        stats.candidate_input_bytes += text.len();
        stats.candidate_output_bytes += preview.len();
        stats.transformed_text_count += 1;
        stats.large_tool_previews += 1;
        *text = preview;
    }
}

pub(crate) fn compress_operator_items_with_stats(
    mut items: Vec<ResponseItem>,
    config: &OperatorInputCompressionConfig,
) -> (Vec<ResponseItem>, OperatorInputCompressionStats) {
    let mut stats = OperatorInputCompressionStats {
        input_item_count: items.len(),
        ..OperatorInputCompressionStats::default()
    };
    if !config.enabled {
        return (items, stats);
    }

    for item in &mut items {
        compress_assistant_history(item, config, &mut stats);
        let ResponseItem::Message {
            id: Some(_),
            role,
            content,
            ..
        } = item
        else {
            continue;
        };
        if role != "user" {
            continue;
        }
        for content_item in content {
            if let ContentItem::InputText { text } = content_item {
                stats.candidate_text_count = stats.candidate_text_count.saturating_add(1);
                stats.candidate_input_bytes =
                    stats.candidate_input_bytes.saturating_add(text.len());
                if let Some(compressed) = compress_operator_text_if_changed(text, config) {
                    *text = compressed;
                    stats.transformed_text_count = stats.transformed_text_count.saturating_add(1);
                }
                stats.candidate_output_bytes =
                    stats.candidate_output_bytes.saturating_add(text.len());
            }
        }
    }

    deduplicate_historical_messages(&mut items, &mut stats);
    deduplicate_historical_tool_outputs(&mut items, &mut stats);
    (items, stats)
}

#[cfg(test)]
pub(crate) fn compress_operator_items_cached(
    items: Vec<ResponseItem>,
    config: &OperatorInputCompressionConfig,
    cache: &mut OperatorInputCompressionCache,
) -> Vec<ResponseItem> {
    compress_operator_items_cached_with_stats(items, config, cache).0
}

pub(crate) fn compress_operator_items_cached_with_stats(
    mut items: Vec<ResponseItem>,
    config: &OperatorInputCompressionConfig,
    cache: &mut OperatorInputCompressionCache,
) -> (Vec<ResponseItem>, OperatorInputCompressionStats) {
    let mut stats = OperatorInputCompressionStats {
        input_item_count: items.len(),
        ..OperatorInputCompressionStats::default()
    };
    if !config.enabled {
        return (items, stats);
    }

    for item in &mut items {
        compress_assistant_history(item, config, &mut stats);
        let ResponseItem::Message {
            id: Some(submission_id),
            role,
            content,
            ..
        } = item
        else {
            continue;
        };
        if role != "user" {
            continue;
        }
        for (content_index, content_item) in content.iter_mut().enumerate() {
            let ContentItem::InputText { text } = content_item else {
                continue;
            };
            stats.candidate_text_count = stats.candidate_text_count.saturating_add(1);
            stats.candidate_input_bytes = stats.candidate_input_bytes.saturating_add(text.len());
            if let Some(was_compressed) =
                cache.apply_cached(submission_id, content_index, config.aggressive, text)
            {
                stats.cache_hit_count = stats.cache_hit_count.saturating_add(1);
                if was_compressed {
                    stats.transformed_text_count = stats.transformed_text_count.saturating_add(1);
                }
                stats.candidate_output_bytes =
                    stats.candidate_output_bytes.saturating_add(text.len());
                continue;
            }
            stats.cache_miss_count = stats.cache_miss_count.saturating_add(1);

            let value = compress_operator_text_if_changed(text, config)
                .map_or(CachedCompression::Unchanged, CachedCompression::Compressed);
            let was_compressed = value.is_compressed();
            value.apply(text);
            stats.candidate_output_bytes = stats.candidate_output_bytes.saturating_add(text.len());
            cache.insert(submission_id, content_index, config.aggressive, value);
            if was_compressed {
                stats.transformed_text_count = stats.transformed_text_count.saturating_add(1);
            }
        }
    }

    deduplicate_historical_messages(&mut items, &mut stats);
    deduplicate_historical_tool_outputs(&mut items, &mut stats);
    (items, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard() -> OperatorInputCompressionConfig {
        OperatorInputCompressionConfig {
            enabled: true,
            aggressive: false,
        }
    }

    #[test]
    fn large_tool_preview_preserves_recent_results_and_recovery_reference() {
        use code_protocol::models::FunctionCallOutputPayload;
        let original: Vec<_> = (0..10)
            .map(|i| ResponseItem::FunctionCallOutput {
                call_id: format!("call-{i}"),
                output: FunctionCallOutputPayload::from_text(format!(
                    "{i}:{}:end",
                    "α".repeat(20000)
                )),
            })
            .collect();
        let mut items = original.clone();
        let mut stats = OperatorInputCompressionStats::default();
        preview_large_historical_tool_outputs(&mut items, "code:session", &mut stats);
        assert_eq!(stats.large_tool_previews, 2);
        assert_eq!(items[2..], original[2..]);
        let ResponseItem::FunctionCallOutput { call_id, output } = &items[0] else {
            panic!("missing output")
        };
        assert_eq!(call_id, "call-0");
        let preview = output.text_content().unwrap();
        assert!(
            preview.contains("get_tool_result")
                && preview.contains("code:session")
                && preview.contains("call-0")
        );
        assert!(preview.ends_with(":end"));
        assert!(stats.candidate_output_bytes < stats.candidate_input_bytes);
    }

    #[test]
    fn historical_assistant_duplicates_preserve_latest_and_user_instructions() {
        let text = "A complete historical explanation with exact details. ".repeat(100);
        let make = |role: &str| ResponseItem::Message {
            id: None,
            role: role.to_owned(),
            content: vec![if role == "assistant" {
                ContentItem::OutputText { text: text.clone() }
            } else {
                ContentItem::InputText { text: text.clone() }
            }],
            end_turn: None,
            phase: None,
        };
        let original = vec![
            make("assistant"),
            make("user"),
            make("assistant"),
            make("user"),
            make("assistant"),
        ];
        let (direct, stats) = compress_operator_items_with_stats(original.clone(), &standard());
        let mut cache = OperatorInputCompressionCache::default();
        let (cached, cached_stats) =
            compress_operator_items_cached_with_stats(original.clone(), &standard(), &mut cache);
        assert_eq!(direct, cached);
        for index in [0, 1, 3, 4] {
            assert_eq!(direct[index], original[index]);
        }
        assert_ne!(direct[2], original[2]);
        assert_eq!(stats.historical_message_duplicates, 1);
        assert_eq!(cached_stats.historical_message_duplicates, 1);
    }

    #[test]
    fn historical_tool_duplicates_keep_call_ids_and_first_full_result() {
        use code_protocol::models::FunctionCallOutputPayload;
        let text = "identical historical tool result ".repeat(100);
        let make = |id: &str| ResponseItem::FunctionCallOutput {
            call_id: id.to_owned(),
            output: FunctionCallOutputPayload::from_text(text.clone()),
        };
        let original = vec![make("first"), make("second"), make("latest")];
        let (optimized, stats) = compress_operator_items_with_stats(original.clone(), &standard());
        assert_eq!(optimized[0], original[0]);
        assert_eq!(optimized[2], original[2]);
        let ResponseItem::FunctionCallOutput { call_id, output } = &optimized[1] else {
            panic!("missing tool result")
        };
        assert_eq!(call_id, "second");
        assert!(output.text_content().unwrap().contains("first"));
        assert_eq!(stats.historical_tool_duplicates, 1);
    }

    #[test]
    fn assistant_history_is_optimized_without_changing_original() {
        let original = "A detailed repeated assistant explanation.\n\nA detailed repeated assistant explanation.";
        let item = ResponseItem::Message {
            id: None,
            role: "assistant".to_owned(),
            content: vec![ContentItem::OutputText {
                text: original.to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        let mut cache = OperatorInputCompressionCache::default();
        let (direct, stats) = compress_operator_items_with_stats(vec![item.clone()], &standard());
        let (cached, cached_stats) =
            compress_operator_items_cached_with_stats(vec![item.clone()], &standard(), &mut cache);
        assert_eq!(direct, cached);
        assert_ne!(direct, vec![item]);
        assert_eq!(stats.assistant_transformed_text_count, 1);
        assert_eq!(cached_stats.assistant_transformed_text_count, 1);
    }

    #[test]
    fn compression_reports_actual_bytes_saved_in_both_paths() {
        let original = "Please update the documentation.\n\nPlease update the documentation.";
        let item = ResponseItem::Message {
            id: Some("submission-byte-accounting".to_owned()),
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: original.to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        let mut cache = OperatorInputCompressionCache::default();
        let (_, direct) = compress_operator_items_with_stats(vec![item.clone()], &standard());
        let (_, cold) =
            compress_operator_items_cached_with_stats(vec![item.clone()], &standard(), &mut cache);
        let (_, warm) =
            compress_operator_items_cached_with_stats(vec![item], &standard(), &mut cache);
        for stats in [direct, cold, warm] {
            assert_eq!(stats.candidate_input_bytes, original.len());
            assert_eq!(
                stats.candidate_output_bytes,
                compress_operator_text(original, &standard()).len()
            );
            assert!(stats.candidate_output_bytes < stats.candidate_input_bytes);
        }
    }

    #[test]
    fn compression_preserves_unique_text_and_references_exact_repeats() {
        let input = "Please update the documentation.\n\nPlease update the documentation.\n\nActually, please run the tests.";
        assert_eq!(
            compress_operator_text(input, &standard()),
            "Please update the documentation.\n\n[repeat paragraph 1]\n\nActually, please run the tests."
        );
    }

    #[test]
    fn aggressive_mode_does_not_change_lossless_compaction() {
        let mut config = standard();
        config.aggressive = true;
        assert_eq!(
            compress_operator_text(
                "I would like you to review the code, and then you should fix the bug.",
                &config,
            ),
            "I would like you to review the code, and then you should fix the bug."
        );
    }

    #[test]
    fn protected_content_and_short_prompts_remain_exact() {
        let config = standard();
        for input in [
            "Fix it",
            "Run `cargo test -p code-core -j1` exactly.",
            "Open https://example.com/a/1 and preserve /tmp/file.json.",
            "Please update src/main.rs and preserve /tmp/file.json.",
            "Keep 'quoted text' unchanged.",
            "Preserve [alpha, beta] exactly.",
            "- must keep ID abc-123\n- never change 42",
            "```json\n{\"enabled\": true}\n```",
        ] {
            assert_eq!(compress_operator_text(input, &config), input);
        }
    }

    #[test]
    fn disabled_compression_returns_original() {
        let config = OperatorInputCompressionConfig {
            enabled: false,
            aggressive: true,
        };
        let input = "Please   update this. Please update this.";
        assert_eq!(compress_operator_text(input, &config), input);
    }

    #[test]
    fn item_compression_only_changes_identified_operator_messages() {
        let original = "Please update the documentation.\n\nPlease update the documentation.";
        let items = vec![
            ResponseItem::Message {
                id: Some("submission-1".to_owned()),
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: original.to_owned(),
                }],
                end_turn: None,
                phase: None,
            },
            ResponseItem::Message {
                id: None,
                role: "user".to_owned(),
                content: vec![ContentItem::InputText {
                    text: original.to_owned(),
                }],
                end_turn: None,
                phase: None,
            },
        ];

        let compressed = compress_operator_items(items, &standard());
        let texts = compressed
            .iter()
            .filter_map(|item| match item {
                ResponseItem::Message { content, .. } => content.first(),
                _ => None,
            })
            .filter_map(|content| match content {
                ContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            vec![
                "Please update the documentation.\n\n[repeat paragraph 1]",
                original,
            ]
        );
    }

    #[test]
    fn compression_is_idempotent() {
        let input = "Please update the documentation.\n\nPlease update the documentation.";
        let once = compress_operator_text(input, &standard());
        assert_eq!(compress_operator_text(&once, &standard()), once);
    }

    #[test]
    fn cached_item_compression_reuses_immutable_submission_content() {
        let original = "Please   update the documentation.\n\nPlease update the documentation.";
        let item = ResponseItem::Message {
            id: Some("submission-cache".to_owned()),
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: original.to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        let mut cache = OperatorInputCompressionCache::default();

        let first = compress_operator_items_cached(vec![item.clone()], &standard(), &mut cache);
        assert_eq!(cache.test_counts(), (0, 1));
        let second = compress_operator_items_cached(vec![item], &standard(), &mut cache);
        assert_eq!(cache.test_counts(), (1, 1));
        assert_eq!(first, second);
    }

    #[test]
    fn cached_item_compression_reports_transform_and_cache_statistics() {
        let original = "Please update the documentation.\n\nPlease update the documentation.";
        let item = ResponseItem::Message {
            id: Some("submission-telemetry".to_owned()),
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: original.to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        let mut cache = OperatorInputCompressionCache::default();

        let (_, first) =
            compress_operator_items_cached_with_stats(vec![item.clone()], &standard(), &mut cache);
        assert_eq!(first.input_item_count, 1);
        assert_eq!(first.candidate_text_count, 1);
        assert_eq!(first.transformed_text_count, 1);
        assert_eq!(first.cache_hit_count, 0);
        assert_eq!(first.cache_miss_count, 1);

        let (_, second) =
            compress_operator_items_cached_with_stats(vec![item], &standard(), &mut cache);
        assert_eq!(second.input_item_count, 1);
        assert_eq!(second.candidate_text_count, 1);
        assert_eq!(second.transformed_text_count, 1);
        assert_eq!(second.cache_hit_count, 1);
        assert_eq!(second.cache_miss_count, 0);
    }

    #[test]
    fn cached_item_compression_keeps_standard_and_aggressive_modes_separate() {
        let item = ResponseItem::Message {
            id: Some("submission-modes".to_owned()),
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: "I would like you to review the code, and then you should fix the bug."
                    .to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        let mut aggressive = standard();
        aggressive.aggressive = true;
        let mut cache = OperatorInputCompressionCache::default();

        let standard_items =
            compress_operator_items_cached(vec![item.clone()], &standard(), &mut cache);
        let aggressive_items = compress_operator_items_cached(vec![item], &aggressive, &mut cache);

        assert_eq!(standard_items, aggressive_items);
        assert_eq!(cache.test_counts(), (0, 2));
    }
}
