//! Owns the queued-input handoff between a completing turn and the next turn.

use super::*;
use crate::protocol::{TaskLifecycleEvent, TaskLifecyclePhase};

impl Session {
    pub(in crate::codex) async fn report_response_phase(
        &self,
        submission_id: &str,
        phase: TaskLifecyclePhase,
    ) {
        let context = {
            let state = crate::codex::lock_or_panic!(self.state);
            state.current_task.as_ref()
                .filter(|task| task.sub_id == submission_id)
                .map(|task| (task._origin, task._visible_to_user))
        };
        if let Some((origin, true)) = context {
            let event = self.make_event(submission_id, EventMsg::TaskLifecycle(TaskLifecycleEvent {
                phase,
                origin,
                visible_to_user: true,
                last_agent_message: None,
            }));
            self.send_event(event).await;
        }
    }

    pub(in crate::codex) fn accept_operator_input(
        self: &Arc<Self>,
        submission_id: String,
        items: Vec<InputItem>,
    ) {
        if items.is_empty() {
            return;
        }
        let mut response_item = response_input_from_core_items(items.clone());
        self.enforce_user_message_limits(&submission_id, &mut response_item);

        {
            let mut state = crate::codex::lock_or_panic!(self.state);
            // Queue before signaling a live wait. A woken task sees the prompt on
            // its next iteration rather than waiting for another submission.
            state.pending_user_input.push(QueuedUserInput {
                submission_id,
                response_item,
                core_items: items,
            });
            state.wait_interrupt_epoch = state.wait_interrupt_epoch.saturating_add(1);
            state.wait_interrupt_reason = Some(WaitInterruptReason::UserMessage);
        }
        self.start_queued_response_if_idle();
    }

    pub(in crate::codex) fn start_queued_response_if_idle(self: &Arc<Self>) {
        {
            let state = crate::codex::lock_or_panic!(self.state);
            if state.current_task.is_some() || state.pending_user_input.is_empty() {
                return;
            }
        }
        self.cleanup_old_status_items();
        let turn_context = self.make_turn_context();

        // The submission path and the completion path can both get here. Claim
        // the input and the task slot together; neither can replace a live turn.
        let mut state = crate::codex::lock_or_panic!(self.state);
        if state.current_task.is_some() {
            return;
        }
        let Some(queued) = state.pending_user_input.pop() else {
            return;
        };
        let task = AgentTask::spawn(
            Arc::clone(self),
            turn_context,
            queued.submission_id,
            queued.core_items,
            TaskOriginKind::QueuedUser,
            true,
        );
        state.current_task = Some(task);
        if let Some(task) = state.current_task.as_mut() {
            task.start();
        }
    }
}
