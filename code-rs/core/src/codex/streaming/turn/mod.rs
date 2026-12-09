use std::fmt::Write as _;

use super::*;

mod handle_item;
mod latency;
mod stream;

/// Keep the first identity used for an indexed output item, even if later
/// events add a provider ID after earlier deltas arrived without it.
#[derive(Default)]
struct AssistantOutputIds {
    indexed: std::collections::HashMap<u32, String>,
}

impl AssistantOutputIds {
    fn resolve(
        &mut self,
        provider_id: Option<String>,
        submission_id: &str,
        request: u64,
        output_index: Option<u32>,
    ) -> String {
        let make_id = || {
            provider_id.filter(|id| !id.trim().is_empty()).unwrap_or_else(|| {
                let output_index = output_index.unwrap_or(0);
                format!("{submission_id}#answer:{request}:{output_index}")
            })
        };
        match output_index {
            Some(index) => self.indexed.entry(index).or_insert_with(make_id).clone(),
            None => make_id(),
        }
    }
}

#[cfg(test)]
mod response_identity_tests {
    use super::AssistantOutputIds;

    #[test]
    fn response_identity_separates_legacy_followups() {
        assert_ne!(AssistantOutputIds::default().resolve(None, "turn", 1, None),
                   AssistantOutputIds::default().resolve(None, "turn", 2, None));
    }

    #[test]
    fn response_identity_reuses_the_first_indexed_key() {
        let mut ids = AssistantOutputIds::default();
        let first = ids.resolve(None, "turn", 1, Some(0));
        assert_eq!(first, ids.resolve(Some("late-id".into()), "turn", 1, Some(0)));
        assert_ne!(first, ids.resolve(None, "turn", 1, Some(1)));
        assert_eq!(ids.resolve(Some("provider-id".into()), "turn", 1, None),
                   "provider-id");
    }
}

pub(super) async fn run_turn(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_diff_tracker: &mut TurnDiffTracker,
    sub_id: String,
    initial_user_item: Option<ResponseItem>,
    pending_input_tail: Vec<ResponseItem>,
    input: Vec<ResponseItem>,
) -> TurnOutcome {
    let mut output = Vec::new();
    let stop = run_turn_attempts(
        sess, turn_context, turn_diff_tracker, sub_id, initial_user_item,
        pending_input_tail, input, &mut output,
    ).await;
    cancel_unstarted_calls(&mut output);
    sess.clear_scratchpad();
    TurnOutcome { output, stop }
}

async fn run_turn_attempts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_diff_tracker: &mut TurnDiffTracker,
    sub_id: String,
    initial_user_item: Option<ResponseItem>,
    pending_input_tail: Vec<ResponseItem>,
    mut input: Vec<ResponseItem>,
    output: &mut Vec<ProcessedResponseItem>,
) -> CodexResult<TurnStop> {
    // When browser-automation is compiled in, always expose the full action
    // list so the model can open and interact with the browser in the same
    // turn.  The handlers return clear errors when the browser isn't open.
    #[cfg(feature = "browser-automation")]
    let browser_enabled = true;
    #[cfg(not(feature = "browser-automation"))]
    let browser_enabled = false;

    let tc = &**turn_context;
    let agents_active = {
        let manager = AGENT_MANAGER.read().await;
        manager.has_active_agents()
    };

    let mut retries = 0;
    let mut rate_limit_switch_state = RateLimitSwitchState::default();
    let collaboration_mode_instructions =
        render_collaboration_mode_instructions(tc.collaboration_mode);
    // Ensure we only auto-compact once per turn to avoid loops
    let mut did_auto_compact = false;
    // Keep the MCP allow guard alive for the entire turn so per-turn MCP
    // grants are always cleared when this function exits.
    #[allow(unused_variables)]
    let mcp_turn_allow_guard = mcp_access::McpTurnAllowGuard::new(Arc::clone(sess), sub_id.clone());
    mcp_access::preflight_turn_skill_input(
        sess,
        turn_context,
        sub_id.as_str(),
        initial_user_item.as_ref(),
        pending_input_tail.as_slice(),
        &mut input,
    )
    .await;

    let mut base_prepend_developer_messages: Vec<String> = tc
        .demo_developer_message
        .clone()
        .into_iter()
        .collect();
    let trimmed_mode_instructions = collaboration_mode_instructions.trim();
    if !trimmed_mode_instructions.is_empty() {
        base_prepend_developer_messages.push(trimmed_mode_instructions.to_owned());
    }
    if let Some(shell_style) = sess.user_shell.script_style() {
        base_prepend_developer_messages.push(shell_style.developer_instruction().to_owned());
    }
    base_prepend_developer_messages.extend(
        sess
            .shell_style_profile_messages
            .iter()
            .filter_map(|message| {
                let trimmed = message.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }),
    );
    if sess.memories_config.use_memories {
        let memory_context = {
            let state = crate::codex::lock_or_panic!(sess.state);
            crate::memories::current_context_from_runtime(
                state.last_environment_snapshot.as_ref(),
                sess.user_shell(),
                &tc.cwd,
            )
        };
        if let Some(memory_prompt) = crate::memories::build_memory_tool_developer_instructions(
            sess.client.code_home(),
            &memory_context,
        )
        .await
        {
            match crate::memories::record_memory_prompt_usage(
                sess.client.code_home(),
                &memory_prompt,
            )
            .await
            {
                Ok(false) => {
                tracing::debug!(
                    "memories prompt used canonical summary fallback; skipping epoch usage attribution"
                );
                }
                Ok(true) => {}
                Err(err) => {
                    tracing::warn!("failed to record memories usage: {err}");
                }
            }
            base_prepend_developer_messages.push(memory_prompt.instructions);
        }
    }

    let drain_scratchpad_into_attempt = |attempt_input: &mut Vec<ResponseItem>, output: &mut Vec<ProcessedResponseItem>| {
        cancel_unstarted_calls(output);
        for processed in output.iter() {
            if !attempt_input.contains(&processed.item) {
                attempt_input.push(processed.item.clone());
            }
            if let Some(response) = &processed.response {
                let response = ResponseItem::from(response.clone());
                if !attempt_input.contains(&response) {
                    attempt_input.push(response);
                }
            }
        }
        if let Some(mut sp) = sess.take_scratchpad() {
            // Finalized items belong to the turn journal, not the retry hint.
            sp.items.clear();
            sp.responses.clear();
            inject_scratchpad_into_attempt_input(attempt_input, sp);
        }
    };

    // `input` remains the canonical baseline for this turn. `attempt_input`
    // is the mutable request payload for the current retry and may temporarily
    // include scratchpad recovery from a dropped attempt.
    let mut attempt_input: Vec<ResponseItem> = input.clone();
    loop {
        if !tc.is_review_mode && sess.has_pending_operator_input() {
            return Ok(TurnStop::Superseded);
        }
        // Each loop iteration corresponds to a single provider HTTP request.
        // Increment the attempt ordinal first and capture its value so all
        // OrderMeta emitted during this attempt share the same `req`, even if
        // later attempts start before all events have been delivered.
        sess.begin_http_attempt();
        let attempt_req = sess.current_request_ordinal();
        // Build status items (screenshots, system status) fresh for each attempt
        let status_items = build_turn_status_items(sess).await;

        let mut prepend_developer_messages = base_prepend_developer_messages.clone();
        // HTML sanitizer guardrails depend only on the request payload, not on
        // resolved tool definitions, so this stays before prompt.tools exists.
        if should_inject_html_sanitizer_guardrails(&attempt_input) {
            prepend_developer_messages.push(HTML_SANITIZER_GUARDRAILS_MESSAGE.to_owned());
        }

        let mut prompt = Prompt {
            input: attempt_input.clone(),
            store: !sess.disable_response_storage,
            user_instructions: tc.user_instructions.clone(),
            environment_context: Some(EnvironmentContext::new(
                Some(tc.cwd.clone()),
                Some(tc.approval_policy),
                Some(tc.sandbox_policy.clone()),
                Some(sess.user_shell.clone()),
            )),
            tools: Vec::new(),
            status_items, // Include status items with this request
            base_instructions_override: tc.base_instructions.clone(),
            include_additional_instructions: true,
            prepend_developer_messages,
            text_format: tc.text_format_override.clone(),
            model_override: None,
            model_family_override: None,
            output_schema: tc.final_output_json_schema.clone(),
            log_tag: Some("codex/turn".to_owned()),
            session_id_override: None,
            model_descriptions: sess.model_descriptions.clone(),
        };

        sess.apply_remote_model_overrides(&mut prompt).await;

        let effective_family = prompt
            .model_family_override
            .as_ref()
            .unwrap_or_else(|| tc.client.default_model_family());
        let tools_config = tc.client.build_tools_config_with_sandbox_for_family(
            tc.sandbox_policy.clone(),
            effective_family,
        );
        prompt.model_descriptions = Some(crate::agent_defaults::model_guide_markdown_for_candidates(
            &sess.agents, tools_config.agent_models(),
        ));
        let mcp_access = sess.mcp_access_snapshot();
        let allowed_mcp_tools = crate::mcp::policy::filter_tools_for_turn(
            &sess.mcp_connection_manager,
            &mcp_access,
            sub_id.as_str(),
        );
        let mcp_tools = if tools_config.search_tool {
            let selection = sess.mcp_tool_selection_snapshot().unwrap_or_default();
            if selection.is_empty() {
                None
            } else {
                let selection_lower: std::collections::HashSet<String> = selection
                    .iter()
                    .map(|tool| tool.to_ascii_lowercase())
                    .collect();
                let mut selected = std::collections::HashMap::new();
                for (qualified_name, tool) in allowed_mcp_tools {
                    if !selection_lower.contains(&qualified_name.to_ascii_lowercase()) {
                        continue;
                    }
                    selected.insert(qualified_name, tool);
                }
                (!selected.is_empty()).then_some(selected)
            }
        } else {
            Some(allowed_mcp_tools)
        };
        prompt.tools = get_openai_tools(
            &tools_config,
            mcp_tools,
            browser_enabled,
            agents_active,
            sess.dynamic_tools.as_slice(),
        );
        if should_inject_search_tool_developer_instructions(&prompt.tools) {
            let search_tool_instructions = SEARCH_TOOL_DEVELOPER_INSTRUCTIONS.trim();
            if !search_tool_instructions.is_empty()
                && !prompt
                    .prepend_developer_messages
                    .iter()
                    .any(|message| message.trim() == search_tool_instructions)
            {
                prompt
                    .prepend_developer_messages
                    .push(search_tool_instructions.to_owned());
            }
        }

        // Start a new scratchpad for this HTTP attempt
        sess.begin_attempt_scratchpad();

        match stream::try_run_turn(sess, turn_diff_tracker, &sub_id, &prompt, attempt_req, output, !tc.is_review_mode).await {
            Ok(stop) => {
                // Record status items to conversation history after successful turn
                // This ensures they persist for future requests in the right chronological order
                if !prompt.status_items.is_empty() {
                    sess.record_conversation_items(&prompt.status_items).await;
                }
                // Commit successful attempt – scratchpad is no longer needed.
                sess.clear_scratchpad();
                return Ok(stop);
            }
            Err(CodexErr::Interrupted) => return Err(CodexErr::Interrupted),
            Err(CodexErr::EnvVar(var)) => return Err(CodexErr::EnvVar(var)),
            Err(CodexErr::UsageLimitReached(limit_err)) => {
                if let Some(ctx) = account_usage_context(sess) {
                    let usage_home = ctx.code_home.clone();
                    let usage_account = ctx.account_id.clone();
                    let usage_plan = ctx.plan.clone();
                    let resets = limit_err.resets_in_seconds;
                    spawn_usage_task(move || {
                        if let Err(err) = account_usage::record_usage_limit_hint(
                            &usage_home,
                            &usage_account,
                            usage_plan.as_deref(),
                            resets,
                            Utc::now(),
                        ) {
                            warn!("Failed to persist usage limit hint: {err}");
                        }
                    });
                }

                let mut switched = false;
                if sess.client.auto_switch_accounts_on_rate_limit()
                    && auth::read_code_api_key_from_env_or_secrets(
                        sess.client.code_home(),
                        sess.client.config().cwd.as_path(),
                    )
                    .is_none()
                    && let Some(auth_manager) = sess.client.get_auth_manager() {
                        let auth = auth_manager.auth();
                        let current_account_id = auth
                            .as_ref()
                            .and_then(crate::auth::CodexAuth::get_account_id)
                            .or_else(|| {
                                auth_accounts::get_active_account_id(sess.client.code_home())
                                    .ok()
                                    .flatten()
                            });
                        if let Some(current_account_id) = current_account_id {
                            let now = Utc::now();
                            let blocked_until = limit_err.resets_in_seconds.map(|seconds| {
                                now + chrono::Duration::seconds(seconds as i64)
                            });
                            let current_auth_mode = auth
                                .as_ref()
                                .map_or(AppAuthMode::ApiKey, |current| current.mode);
                            match crate::account_switching::switch_active_account_on_rate_limit(
                                crate::account_switching::SwitchActiveAccountOnRateLimitParams {
                                    code_home: sess.client.code_home(),
                                    auth_credentials_store_mode: sess
                                        .client
                                        .auth_credentials_store_mode(),
                                    state: &mut rate_limit_switch_state,
                                    allow_api_key_fallback: sess
                                        .client
                                        .api_key_fallback_on_all_accounts_limited(),
                                    now,
                                    current_account_id: current_account_id.as_str(),
                                    current_mode: current_auth_mode,
                                    blocked_until,
                                },
                            ) {
                                Ok(Some(next_account_id)) => {
                                    let next_label = auth_accounts::find_account(
                                        sess.client.code_home(),
                                        &next_account_id,
                                    )
                                    .ok()
                                    .flatten()
                                    .and_then(|account| account.label)
                                    .unwrap_or_else(|| next_account_id.clone());
                                    tracing::info!(
                                        from_account_id = %current_account_id,
                                        to_account_id = %next_account_id,
                                        reason = "usage_limit_reached",
                                        "rate limit hit; auto-switching active account"
                                    );
                                    auth_manager.reload();
                                    let order = sess.next_background_order(&sub_id, attempt_req, None);
                                    let notice = format!(
                                        "Auto-switch: now using {next_label} due to usage limit."
                                    );
                                    sess
                                        .notify_background_event_with_order(
                                            &sub_id,
                                            order,
                                            notice,
                                        )
                                        .await;
                                    switched = true;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    tracing::warn!(
                                        from_account_id = %current_account_id,
                                        error = %err,
                                        "failed to activate account after usage limit"
                                    );
                                }
                            }
                        }
                    }

                if switched {
                    drain_scratchpad_into_attempt(&mut attempt_input, output);
                    retries = 0;
                    continue;
                }

                let now = Utc::now();
                let retry_after = limit_err
                    .retry_after(now)
                    .unwrap_or_else(|| RetryAfter::from_duration(RetryAfter::DEFAULT_DELAY, now));
                let eta = format_retry_eta(&retry_after);
                let mut retry_message = format!("{limit_err} Auto-retrying");
                if let Some(eta) = eta {
                    let _ = write!(retry_message, " at {eta}");
                }
                retry_message.push('…');
                sess.notify_stream_error(&sub_id, retry_message).await;
                drain_scratchpad_into_attempt(&mut attempt_input, output);
                if wait_for_retry(sess, tc.is_review_mode, tokio::time::sleep(retry_after.delay)).await {
                    return Ok(TurnStop::Superseded);
                }
                retries = 0;
            }
            Err(CodexErr::UsageNotIncluded) => return Err(CodexErr::UsageNotIncluded),
            Err(CodexErr::QuotaExceeded) => return Err(CodexErr::QuotaExceeded),
            Err(CodexErr::ImageInputRejected) => return Err(CodexErr::ImageInputRejected),
            Err(e) => {
                // Detect context-window overflow and auto-run a compact summarization once
                if let CodexErr::Stream(msg, _maybe_delay, _req_id) = &e {
                        let lower = msg.to_ascii_lowercase();
                        let looks_like_context_overflow =
                            lower.contains("exceeds the context window")
                                || lower.contains("exceed the context window")
                                || lower.contains("context length exceeded")
                                || lower.contains("maximum context length")
                                || (lower.contains("context window")
                                    && (lower.contains("exceed")
                                        || lower.contains("exceeded")
                                        || lower.contains("full")
                                        || lower.contains("too long")));

                        if looks_like_context_overflow {
                            if did_auto_compact {
                                drain_scratchpad_into_attempt(&mut attempt_input, output);
                                return Err(e);
                            }
                            did_auto_compact = true;
                            sess
                                .notify_stream_error(
                                    &sub_id,
                                    "Model hit context-window limit; running /compact and retrying…".to_owned(),
                                )
                                .await;

                            let previous_input_snapshot = input.clone();
                            let compacted_history = if compact::should_use_remote_compact_task(sess) {
                                run_inline_remote_auto_compact_task(
                                    Arc::clone(sess),
                                    Arc::clone(turn_context),
                                    Vec::new(),
                                )
                                .await
                            } else {
                                compact::run_inline_auto_compact_task(
                                    Arc::clone(sess),
                                    Arc::clone(turn_context),
                                )
                                .await
                            };

                            if compacted_history.is_empty() {
                                drain_scratchpad_into_attempt(&mut attempt_input, output);
                                let (delay, request_id) = match e {
                                    CodexErr::Stream(_, delay, request_id) => (delay, request_id),
                                    _ => unreachable!("guarded by the stream error above"),
                                };
                                return Err(CodexErr::Stream(
                                    compact::COMPACTION_REQUIRED_MESSAGE.to_owned(),
                                    delay,
                                    request_id,
                                ));
                            }

                            // Reset any partial attempt state and rebuild the request payload using the
                            // newly compacted history plus the current user turn items.
                            sess.clear_scratchpad();

                            let mut rebuilt = compacted_history;
                            if let Some(initial_item) = initial_user_item.clone() {
                                rebuilt.push(initial_item);
                            }
                            if !pending_input_tail.is_empty() {
                                let reconciled_tail = reconcile_pending_tool_outputs(
                                    &pending_input_tail,
                                    &rebuilt,
                                    &previous_input_snapshot,
                                );
                                rebuilt.extend(reconciled_tail);
                            }
                            input = rebuilt.clone();
                            attempt_input = rebuilt;
                            continue;
                        }
                    }

                // Use the configured provider-specific stream retry budget.
                let max_retries = tc.client.get_provider().stream_max_retries();
                let req_id = match &e {
                    CodexErr::Stream(_, _, req) => req.clone(),
                    _ => None,
                };
                let is_connectivity = is_connectivity_error(&e);

                if is_connectivity && retries >= max_retries {
                    let probe = tc.client.get_provider().base_url_for_probe();
                    let wait_message = format!(
                        "Network unavailable; waiting to reconnect to {probe} ({e})"
                    );
                    sess.notify_stream_error(&sub_id, wait_message).await;
                    drain_scratchpad_into_attempt(&mut attempt_input, output);
                    if wait_for_retry(sess, tc.is_review_mode, wait_for_connectivity(&probe)).await {
                        return Ok(TurnStop::Superseded);
                    }
                    retries = 0;
                    continue;
                }

                if retries < max_retries {
                    retries += 1;
                    let (delay, retry_eta) = match e {
                        CodexErr::Stream(_, Some(ref retry_after), _) => {
                            let eta = format_retry_eta(retry_after);
                            (retry_after.delay, eta)
                        }
                        _ => (backoff(retries), None),
                    };
                    warn!(
                        error = %e,
                        request_id = req_id.as_deref(),
                        "stream disconnected - retrying turn in {delay:?} (attempt {retries}/{max_retries})",
                    );

                    // Surface retry information to any UI/front‑end so the
                    // user understands what is happening instead of staring
                    // at a seemingly frozen screen.
                    let mut retry_message =
                        format!("stream error: {e}; retrying in {delay:?}");
                    if let Some(eta) = retry_eta {
                        let _ = write!(retry_message, " (next attempt at {eta})");
                    }
                    retry_message.push('…');
                    sess.notify_stream_error(&sub_id, retry_message.clone()).await;
                    // Pull any partial progress from this attempt and append to
                    // the next request's input so we do not lose tool progress
                    // or already-finalized items.
                    drain_scratchpad_into_attempt(&mut attempt_input, output);

                    if wait_for_retry(sess, tc.is_review_mode, tokio::time::sleep(delay)).await {
                        return Ok(TurnStop::Superseded);
                    }
                } else {
                    error!(
                        retries,
                        max_retries,
                        auto_compact_attempted = did_auto_compact,
                        request_id = req_id.as_deref(),
                        error = %e,
                        "stream disconnected - retries exhausted"
                    );
                    return Err(e);
                }
            }
        }
    }
}

/// When the model is prompted, it returns a stream of events. Some of these
/// events map to a `ResponseItem`. A `ResponseItem` may need to be
/// "handled" such that it produces a `ResponseInputItem` that needs to be
/// sent back to the model on the next turn.
#[derive(Debug)]
pub(super) struct ProcessedResponseItem {
    pub(super) item: ResponseItem,
    pub(super) response: Option<ResponseInputItem>,
    pub(super) journaled: bool,
}

impl ProcessedResponseItem {
    pub(super) fn history_items(&self) -> Vec<ResponseItem> {
        match (&self.item, &self.response) {
            (item @ ResponseItem::Message { role, .. }, None) if role == "assistant" => {
                vec![item.clone()]
            }
            (item @ ResponseItem::Reasoning { .. }, None) => vec![item.clone()],
            (
                item @ (ResponseItem::LocalShellCall { .. } | ResponseItem::FunctionCall { .. }),
                Some(ResponseInputItem::FunctionCallOutput { call_id, output }),
            ) => vec![
                item.clone(),
                ResponseItem::FunctionCallOutput { call_id: call_id.clone(), output: output.clone() },
            ],
            (
                item @ ResponseItem::CustomToolCall { .. },
                Some(ResponseInputItem::CustomToolCallOutput { call_id, name, output }),
            ) => vec![
                item.clone(),
                ResponseItem::CustomToolCallOutput {
                    call_id: call_id.clone(), name: name.clone(), output: output.clone(),
                },
            ],
            (
                item @ ResponseItem::FunctionCall { .. },
                Some(ResponseInputItem::McpToolCallOutput { call_id, result }),
            ) => vec![
                item.clone(),
                ResponseItem::FunctionCallOutput {
                    call_id: call_id.clone(),
                    output: convert_call_tool_result_to_function_call_output_payload(result),
                },
            ],
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TurnStop {
    Completed,
    Superseded,
}

pub(super) struct TurnOutcome {
    pub(super) output: Vec<ProcessedResponseItem>,
    pub(super) stop: CodexResult<TurnStop>,
}

async fn wait_for_retry(
    sess: &Session,
    is_review_mode: bool,
    wait: impl std::future::Future<Output = ()>,
) -> bool {
    tokio::select! {
        biased;
        () = sess.wait_for_operator_input(), if !is_review_mode => true,
        () = wait => false,
    }
}

fn cancel_unstarted_calls(output: &mut [ProcessedResponseItem]) {
    for processed in output {
        if processed.response.is_none() {
            processed.response = crate::tools::scheduler::cancelled_tool_response(&processed.item);
        }
    }
}

fn same_tool_call(left: &ResponseItem, right: &ResponseItem) -> bool {
    match (left, right) {
        (ResponseItem::FunctionCall { call_id: left, .. }, ResponseItem::FunctionCall { call_id: right, .. })
        | (ResponseItem::CustomToolCall { call_id: left, .. }, ResponseItem::CustomToolCall { call_id: right, .. }) => left == right,
        (ResponseItem::LocalShellCall { call_id: left, id: left_id, .. }, ResponseItem::LocalShellCall { call_id: right, id: right_id, .. }) => {
            let left = left.as_ref().or(left_id.as_ref());
            left.is_some() && left == right.as_ref().or(right_id.as_ref())
        }
        _ => false,
    }
}
