use super::*;

use super::super::turn::{ProcessedResponseItem, TurnStop, run_turn};
use super::review::{exit_review_mode, parse_review_output_event};

// Intentionally omit upstream review thread spawning; our fork handles review flows differently.
/// Takes a user message as input and runs a loop where, at each turn, the model
/// replies with either:
///
/// - requested function calls
/// - an assistant message
///
/// While it is possible for the model to return multiple of these items in a
/// single turn, in practice, we generally one item per turn:
///
/// - If the model requests a function call, we execute it and send the output
///   back to the model in the next turn.
/// - If the model sends only an assistant message, we record it in the
///   conversation history and consider the agent complete.
pub(super) async fn run_agent(sess: Arc<Session>, turn_context: Arc<TurnContext>, sub_id: String, input: Vec<InputItem>) {
    if input.is_empty() {
        return;
    }
    let event = sess.make_event(&sub_id, EventMsg::TaskStarted);
    if sess.tx_event.send(event).await.is_err() {
        return;
    }
    // Continue with our fork's history and input handling.

    let is_review_mode = turn_context.is_review_mode;
    let mut review_history: Vec<ResponseItem> = Vec::new();
    let mut review_messages: Vec<String> = Vec::new();
    let mut review_exit_emitted = false;
    let mut notification_input_messages: Vec<String> = Vec::new();

    let pending_only_turn = input.len() == 1
        && matches!(
            &input[0],
            InputItem::Text { text } if text == PENDING_ONLY_SENTINEL
        );

    // Debug logging for ephemeral images
    let ephemeral_count = input
        .iter()
        .filter(|item| matches!(item, InputItem::EphemeralImage { .. }))
        .count();

    if ephemeral_count > 0 {
        tracing::info!(
            "Processing {} ephemeral images in user input",
            ephemeral_count
        );
    }

    let mut blocked_by_user_prompt_hook = false;
    let mut initial_response_item: Option<ResponseItem> = None;

    if !pending_only_turn {
        // Convert input to ResponseInputItem
        let mut response_input = response_input_from_core_items(input.clone());
        sess.enforce_user_message_limits(&sub_id, &mut response_input);
        let mut response_item: ResponseItem = response_input.into();
        assign_user_submission_id(&mut response_item, &sub_id);

        let prompt = compressed_operator_prompt(&response_item, &sess.input_compression_config);

        let hook_request = code_hooks::UserPromptSubmitRequest {
            session_id: crate::codex::hook_runtime::thread_id_from_session_uuid(sess.as_ref()),
            turn_id: sub_id.clone(),
            cwd: turn_context.cwd.clone(),
            transcript_path: sess.hook_transcript_path(),
            model: turn_context.client.config().model.clone(),
            permission_mode: crate::codex::hook_runtime::hook_permission_mode(
                turn_context.approval_policy,
            ),
            prompt: prompt.clone(),
        };

        let hook_outcome =
            crate::codex::hook_runtime::run_user_prompt_submit_hooks(&sess, &sub_id, &hook_request)
                .await;
        let should_stop = hook_outcome.should_stop;
        let additional_context_items =
            crate::codex::hook_runtime::additional_context_messages(hook_outcome.additional_contexts);
        if !additional_context_items.is_empty() {
            if is_review_mode {
                review_history.extend(additional_context_items);
            } else {
                sess.record_conversation_items(additional_context_items.as_slice())
                    .await;
            }
        }

        if should_stop {
            crate::codex::hook_runtime::emit_hook_blocked_warning(&sess, &sub_id).await;
            blocked_by_user_prompt_hook = true;
        } else {
            notification_input_messages.push(prompt);
            if is_review_mode {
                review_history.push(response_item.clone());
            } else {
                // Record to history but we'll handle ephemeral images separately
                sess.record_conversation_items(std::slice::from_ref(&response_item))
                    .await;
            }
            initial_response_item = Some(response_item);
        }
    }

    let mut last_task_message: Option<String> = None;
    let mut stop_hook_active = false;
    // Although from the perspective of codex.rs, TurnDiffTracker has the lifecycle of a Agent which contains
    // many turns, from the perspective of the user, it is a single turn.
    let mut turn_diff_tracker = TurnDiffTracker::new();

    // Track if we've done a proactive compaction in this iteration to prevent
    // infinite loops. As long as compaction works well in getting us way below
    // the token limit, we shouldn't need more than one compaction per iteration.
    let mut did_proactive_compact_this_iteration = false;
    let mut auto_compact_pending = false;

    if !blocked_by_user_prompt_hook {
        loop {
        // Note that pending_input would be something like a message the user
        // submitted through the UI while the model was running. Though the UI
        // may support this, the model might not.
        // IMPORTANT: Do not inject queued user inputs into the review thread.
        // Doing so routes user messages (e.g., auto-resolve fix prompts) to the
        // review model, causing loops. Only include queued user inputs when not in
        // review mode. They will be picked up by the handoff after
        // TaskComplete.
        let pending_input = if is_review_mode {
            sess.drain_pending_input()
                .into_iter()
                .map(ResponseItem::from)
                .collect::<Vec<ResponseItem>>()
        } else {
            let (pending_input, queued_user_inputs) = sess.drain_pending_input_and_user_inputs();
            let mut pending_input = pending_input
                .into_iter()
                .map(ResponseItem::from)
                .collect::<Vec<ResponseItem>>();
            if !queued_user_inputs.is_empty() {
                let mut queued_items = Vec::new();
                for queued in queued_user_inputs {
                    let submission_id = queued.submission_id;
                    let mut response_item: ResponseItem = queued.response_item.into();
                    assign_user_submission_id(&mut response_item, &submission_id);
                    let prompt = compressed_operator_prompt(
                        &response_item,
                        &sess.input_compression_config,
                    );
                    let hook_request = code_hooks::UserPromptSubmitRequest {
                        session_id: crate::codex::hook_runtime::thread_id_from_session_uuid(
                            sess.as_ref(),
                        ),
                        turn_id: submission_id,
                        cwd: turn_context.cwd.clone(),
                        transcript_path: sess.hook_transcript_path(),
                        model: turn_context.client.config().model.clone(),
                        permission_mode: crate::codex::hook_runtime::hook_permission_mode(
                            turn_context.approval_policy,
                        ),
                        prompt: prompt.clone(),
                    };
                    let hook_outcome = crate::codex::hook_runtime::run_user_prompt_submit_hooks(
                        &sess,
                        &sub_id,
                        &hook_request,
                    )
                    .await;
                    let additional_context_items =
                        crate::codex::hook_runtime::additional_context_messages(
                            hook_outcome.additional_contexts,
                        );
                    queued_items.extend(additional_context_items);
                    if hook_outcome.should_stop {
                        crate::codex::hook_runtime::emit_hook_blocked_warning(&sess, &sub_id)
                            .await;
                        continue;
                    }
                    notification_input_messages.push(prompt);
                    queued_items.push(response_item);
                }
                pending_input.extend(queued_items);
            }
            pending_input
        };
        let mut pending_input_tail = pending_input.clone();

        if initial_response_item.is_none() {
            if let Some(first_pending) = pending_input_tail.first().cloned() {
                pending_input_tail.remove(0);
                initial_response_item = Some(first_pending);
            } else {
                tracing::warn!(
                    "pending-only turn had no queued input; skipping model invocation"
                );
                break;
            }
        }

        if is_review_mode {
            if !pending_input.is_empty() {
                review_history.extend(pending_input.clone());
            }
        } else if !pending_input.is_empty() {
            sess.record_conversation_items(&pending_input).await;
        }

        let compact_snapshot = (auto_compact_pending && !is_review_mode)
            .then(|| sess.turn_input_with_history(Vec::new()));

        if auto_compact_pending && !is_review_mode {
            let compacted_history = if compact::should_use_remote_compact_task(&sess) {
                run_inline_remote_auto_compact_task(
                    Arc::clone(&sess),
                    Arc::clone(&turn_context),
                    Vec::new(),
                )
                .await
            } else {
                compact::run_inline_auto_compact_task(
                    Arc::clone(&sess),
                    Arc::clone(&turn_context),
                )
                .await
            };

            if !compacted_history.is_empty() {
                let mut rebuilt = compacted_history;
                if !pending_input_tail.is_empty() {
                    let previous_input_snapshot = compact_snapshot.unwrap_or_default();
                    let reconciled_tail = reconcile_pending_tool_outputs(
                        &pending_input_tail,
                        &rebuilt,
                        &previous_input_snapshot,
                    );
                    rebuilt.extend(reconciled_tail);
                }
                sess.replace_history(rebuilt);
                pending_input_tail.clear();
                did_proactive_compact_this_iteration = true;
            } else {
                // The next tool round requires a smaller context. Do not send
                // another model request with the unchanged history.
                let event = sess.make_event(&sub_id, EventMsg::Error(ErrorEvent {
                    message: compact::COMPACTION_REQUIRED_MESSAGE.to_owned(),
                }));
                sess.send_event(event).await;
                break;
            }
            auto_compact_pending = false;
        }

        // Construct the input that we will send to the model. When using the
        // Chat completions API (or ZDR clients), the model needs the full
        // conversation history on each turn. New pending items were persisted
        // exactly once above, so ordinary requests must not append them again as
        // request-only extras.
        let compression_started = Instant::now();
        let (turn_input, compression_stats): (
            Vec<ResponseItem>,
            crate::operator_input_compression::OperatorInputCompressionStats,
        ) = if is_review_mode {
            crate::operator_input_compression::compress_operator_items_with_stats(
                review_history.clone(),
                &sess.input_compression_config,
            )
        } else {
            let turn_input = sess.turn_input_with_history(Vec::new());
            let mut cache = crate::codex::lock_or_panic!(sess.input_compression_cache);
            crate::operator_input_compression::compress_operator_items_cached_with_stats(
                turn_input,
                &sess.input_compression_config,
                &mut cache,
            )
        };
        sess.emit_context_management(ContextManagementPayload {
            path: ContextManagementPath::OperatorInputCompression,
            outcome: if sess.input_compression_config.enabled {
                ContextManagementOutcome::Completed
            } else {
                ContextManagementOutcome::Skipped
            },
            duration_ms: Some(crate::codex::session::duration_to_millis(
                compression_started.elapsed(),
            )),
            input_item_count: Some(compression_stats.input_item_count as u64),
            output_item_count: Some(turn_input.len() as u64),
            candidate_text_count: Some(compression_stats.candidate_text_count as u64),
            transformed_item_count: Some(compression_stats.transformed_text_count as u64),
            cache_hit_count: Some(compression_stats.cache_hit_count as u64),
            cache_miss_count: Some(compression_stats.cache_miss_count as u64),
            truncated_item_count: None,
            note: Some(format!(
                "aggressive={}; review_mode={is_review_mode}",
                sess.input_compression_config.aggressive,
            )),
        });

        let turn = run_turn(
            &sess,
            &turn_context,
            &mut turn_diff_tracker,
            sub_id.clone(),
            initial_response_item.clone(),
            pending_input_tail,
            turn_input,
        )
        .await;
        {
                let mut items_to_record_in_conversation_history = Vec::<ResponseItem>::new();
                let mut has_tool_responses = false;
                for processed_response_item in turn.output {
                    let ProcessedResponseItem { item, response } = processed_response_item;
                    match (&item, &response) {
                        (ResponseItem::Message { role, .. }, None) if role == "assistant" => {
                            // If the model returned a message, we need to record it.
                            items_to_record_in_conversation_history.push(item.clone());
                            if is_review_mode
                                && let ResponseItem::Message { content, .. } = &item {
                                    for ci in content {
                                        if let ContentItem::OutputText { text } = ci {
                                            review_messages.push(text.clone());
                                        }
                                    }
                                }
                        }
                        (
                            ResponseItem::LocalShellCall { .. },
                            Some(ResponseInputItem::FunctionCallOutput { call_id, output }),
                        ) => {
                            items_to_record_in_conversation_history.push(item.clone());
                            items_to_record_in_conversation_history.push(
                                ResponseItem::FunctionCallOutput {
                                    call_id: call_id.clone(),
                                    output: output.clone(),
                                },
                            );
                        }
                        (
                            ResponseItem::FunctionCall { .. },
                            Some(ResponseInputItem::FunctionCallOutput { call_id, output }),
                        ) => {
                            debug!(
                                "Recording function call and output for call_id: {}",
                                call_id
                            );
                            items_to_record_in_conversation_history.push(item.clone());
                            items_to_record_in_conversation_history.push(
                                ResponseItem::FunctionCallOutput {
                                    call_id: call_id.clone(),
                                    output: output.clone(),
                                },
                            );
                        }
                        (
                            ResponseItem::CustomToolCall { .. },
                            Some(ResponseInputItem::CustomToolCallOutput { call_id, name, output }),
                        ) => {
                            items_to_record_in_conversation_history.push(item.clone());
                            items_to_record_in_conversation_history.push(
                                ResponseItem::CustomToolCallOutput {
                                    call_id: call_id.clone(),
                                    name: name.clone(),
                                    output: output.clone(),
                                },
                            );
                        }
                        (
                            ResponseItem::FunctionCall { .. },
                            Some(ResponseInputItem::McpToolCallOutput { call_id, result }),
                        ) => {
                            items_to_record_in_conversation_history.push(item.clone());
                            let output =
                                convert_call_tool_result_to_function_call_output_payload(result);
                            items_to_record_in_conversation_history.push(
                                ResponseItem::FunctionCallOutput {
                                    call_id: call_id.clone(),
                                    output,
                                },
                            );
                        }
                        (
                            ResponseItem::Reasoning {
                                id,
                                summary,
                                content,
                                encrypted_content,
                            },
                            None,
                        ) => {
                            items_to_record_in_conversation_history.push(ResponseItem::Reasoning {
                                id: id.clone(),
                                summary: summary.clone(),
                                content: content.clone(),
                                encrypted_content: encrypted_content.clone(),
                            });
                        }
                        _ => {
                            warn!("Unexpected response item: {item:?} with response: {response:?}");
                        }
                    }
                    if response.is_some() {
                        has_tool_responses = true;
                    }
                }

                // Only attempt to take the lock if there is something to record.
                if !items_to_record_in_conversation_history.is_empty() {
                    if is_review_mode {
                        review_history.extend(items_to_record_in_conversation_history.clone());
                    } else {
                        // Record items in their original chronological order to maintain
                        // proper sequence of events. This ensures function calls and their
                        // outputs appear in the correct order in conversation history.
                        sess.record_conversation_items(&items_to_record_in_conversation_history)
                            .await;
                    }
                }

                if let Err(e) = turn.stop {
                    info!("Turn error: {e:#}");
                    let event = sess.make_event(
                        &sub_id,
                        EventMsg::Error(ErrorEvent { message: e.to_string() }),
                    );
                    sess.tx_event.send(event).await.ok();
                    if is_review_mode && !review_exit_emitted {
                        exit_review_mode(sess.clone(), sub_id.clone(), None).await;
                        review_exit_emitted = true;
                    }
                    break;
                }
                if matches!(turn.stop, Ok(TurnStop::Superseded))
                    || (!is_review_mode && sess.has_pending_operator_input())
                {
                    continue;
                }

                // Check whether we should proactively compact before queuing follow-up work.
                // Upstream codex-rs compacts as soon as usage hits the configured threshold,
                // which keeps us from hitting hard context-window errors mid-session.
                let limit = turn_context
                    .client
                    .get_auto_compact_token_limit()
                    .unwrap_or(i64::MAX);
                let most_recent_usage_tokens: Option<i64> = {
                    let state = crate::codex::lock_or_panic!(sess.state);
                    state.token_usage_info.as_ref().and_then(|info| {
                        info.last_token_usage.total_tokens.try_into().ok()
                    })
                };
                // auto_compact_token_limit is defined relative to a single turn's
                // token usage (input + output). Using the cumulative total caused
                // the limit check to stay tripped permanently once crossed, even
                // after compacting history, which spammed repeated /compact runs.
                let token_limit_reached = most_recent_usage_tokens
                    .is_some_and(|tokens| tokens >= limit);

                // Tool call/output pairs were already recorded together above.
                // Their presence only signals that the agent loop must issue the
                // next provider request; requeueing the output would persist it a
                // second time on the next iteration.
                if has_tool_responses {
                    // Reset the proactive compact guard for the next iteration since we're
                    // about to process new tool calls and may need to compact again
                    did_proactive_compact_this_iteration = false;
                }

                // As long as compaction works well in getting us way below the token limit,
                // we shouldn't worry about being in an infinite loop. However, guard against
                // repeated compaction attempts within a single iteration.
                if token_limit_reached && !did_proactive_compact_this_iteration && !is_review_mode {
                    let attempt_req = sess.current_request_ordinal();
                    let order = sess.next_background_order(&sub_id, attempt_req, None);
                    sess
                        .notify_background_event_with_order(
                            &sub_id,
                            order,
                            "Token limit reached; running /compact and continuing…".to_owned(),
                        )
                        .await;

                    if !has_tool_responses {
                        did_proactive_compact_this_iteration = true;
                        // Choose between local and remote compact based on auth mode,
                        // matching upstream codex-rs behavior
                        let compacted_history = if compact::should_use_remote_compact_task(&sess) {
                            run_inline_remote_auto_compact_task(
                                Arc::clone(&sess),
                                Arc::clone(&turn_context),
                                Vec::new(),
                            )
                            .await
                        } else {
                            compact::run_inline_auto_compact_task(
                                Arc::clone(&sess),
                                Arc::clone(&turn_context),
                            )
                            .await
                        };
                        // With unchanged history, finish the reply already produced.
                        // Restarting the loop would only resend the same context.
                        if !compacted_history.is_empty() {
                            continue;
                        }
                    } else {
                        auto_compact_pending = true;
                    }
                }

                if !has_tool_responses {
                    debug!("Turn completed");
                    last_task_message = get_last_assistant_message_from_turn(
                        &items_to_record_in_conversation_history,
                    );
                    if let Some(m) = last_task_message.as_ref() {
                        tracing::info!("core.turn completed: last_assistant_message.len={}", m.len());
                    }

                    sess.report_response_phase(&sub_id, crate::protocol::TaskLifecyclePhase::Finalizing).await;
                    let stop_request = code_hooks::StopRequest {
                        session_id: crate::codex::hook_runtime::thread_id_from_session_uuid(
                            sess.as_ref(),
                        ),
                        turn_id: sub_id.clone(),
                        cwd: turn_context.cwd.clone(),
                        transcript_path: sess.hook_transcript_path(),
                        model: turn_context.client.config().model.clone(),
                        permission_mode: crate::codex::hook_runtime::hook_permission_mode(
                            turn_context.approval_policy,
                        ),
                        stop_hook_active,
                        last_assistant_message: last_task_message.clone(),
                    };
                    let stop_outcome = crate::codex::hook_runtime::run_stop_hooks(
                        &sess,
                        &sub_id,
                        &stop_request,
                    )
                    .await;
                    if stop_outcome.should_block {
                        if let Some(hook_prompt_message) =
                            code_protocol::items::build_hook_prompt_message(
                                &stop_outcome.continuation_fragments,
                            )
                        {
                            if is_review_mode {
                                review_history.push(hook_prompt_message);
                            } else {
                                sess.record_conversation_items(std::slice::from_ref(
                                    &hook_prompt_message,
                                ))
                                .await;
                            }
                            stop_hook_active = true;
                            continue;
                        }
                        let event = sess.make_event(
                            &sub_id,
                            EventMsg::Warning(crate::protocol::WarningEvent {
                                message: "Stop hook requested continuation without a prompt; ignoring the block.".to_owned(),
                            }),
                        );
                        let _ = sess.tx_event.send(event).await;
                    }
                    if stop_outcome.should_stop {
                        break;
                    }

                    sess.maybe_notify(UserNotification::AgentTurnComplete {
                        turn_id: sub_id.clone(),
                        input_messages: std::mem::take(&mut notification_input_messages),
                        last_assistant_message: last_task_message.clone(),
                    });
                    break;
                }
        }
    }
    }
    if is_review_mode && !review_exit_emitted {
        let combined = if review_messages.is_empty() {
            last_task_message.clone().unwrap_or_default()
        } else {
            review_messages.join("\n\n")
        };
        let output = if combined.trim().is_empty() {
            None
        } else {
            Some(parse_review_output_event(&combined))
        };
        exit_review_mode(sess.clone(), sub_id.clone(), output).await;
    }

    sess.revoke_deno_turn_permissions().await;
    sess.remove_task(&sub_id);
    let event = sess.make_event(
        &sub_id,
        EventMsg::TaskComplete(TaskCompleteEvent {
            last_agent_message: last_task_message,
        }),
    );
    if let EventMsg::TaskComplete(TaskCompleteEvent { last_agent_message: Some(m) }) = &event.msg {
        tracing::info!("core.emit TaskComplete last_agent_message.len={}", m.len());
    }
    sess.tx_event.send(event).await.ok();

    resume_queued_work(sess);
}

pub(in crate::codex) fn resume_queued_work(sess: Arc<Session>) {
    if let Some(compact_sub_id) = sess.dequeue_manual_compact() {
        let turn_context = sess.make_turn_context();
        let prompt_text = sess.compact_prompt_text();
        compact::spawn_compact_task(
            Arc::clone(&sess),
            turn_context,
            compact_sub_id,
            vec![InputItem::Text {
                text: prompt_text,
            }],
        );
        return;
    }

    sess.start_queued_response_if_idle();
}

fn assign_user_submission_id(item: &mut ResponseItem, submission_id: &str) {
    if let ResponseItem::Message { id, role, .. } = item
        && role == "user"
    {
        *id = Some(submission_id.to_owned());
    }
}

fn compressed_operator_prompt(
    item: &ResponseItem,
    config: &crate::config_types::OperatorInputCompressionConfig,
) -> String {
    let compressed = crate::operator_input_compression::compress_operator_items(
        vec![item.clone()],
        config,
    );
    match compressed.first() {
        Some(ResponseItem::Message { role, content, .. }) if role == "user" => content
            .iter()
            .filter_map(|item| match item {
                ContentItem::InputText { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_hook_prompt_uses_the_compressed_model_bound_copy() {
        let item = ResponseItem::Message {
            id: Some("submission-1".to_owned()),
            role: "user".to_owned(),
            content: vec![ContentItem::InputText {
                text: "Please update the documentation.\n\nPlease update the documentation."
                    .to_owned(),
            }],
            end_turn: None,
            phase: None,
        };
        assert_eq!(
            compressed_operator_prompt(
                &item,
                &crate::config_types::OperatorInputCompressionConfig::default(),
            ),
            "Please update the documentation.\n\n[repeat paragraph 1]",
        );
    }
}
