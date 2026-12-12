use std::collections::VecDeque;
use std::time::{Duration, Instant};

const PHASE_HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Model,
    AfterTool,
    Tool,
    Wait,
    Reasoning,
    Reply,
    Approval,
    Reconnect,
    Compact,
    Finalizing,
}

impl Phase {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Model => "Waiting for model",
            Self::AfterTool => "After tool",
            Self::Tool => "Using tools",
            Self::Wait => "Waiting for command",
            Self::Reasoning => "Reasoning",
            Self::Reply => "Responding",
            Self::Approval => "Waiting for input",
            Self::Reconnect => "Reconnecting",
            Self::Compact => "Compacting",
            Self::Finalizing => "Finishing turn",
        }
    }

    pub(super) fn from_status(message: &str, display: &str) -> Option<Self> {
        match message {
            "waiting for model" => Some(Self::Model),
            "after tool" => Some(Self::AfterTool),
            "waiting for command" => Some(Self::Wait),
            "waiting for user input" => Some(Self::Approval),
            "finishing turn" => Some(Self::Finalizing),
            "compacting context" => Some(Self::Compact),
            "thinking" | "reasoning" => Some(Self::Reasoning),
            _ => match display {
                "Using tools" | "Browsing" | "Searching" | "Coding" | "Reading" => Some(Self::Tool),
                "Responding" => Some(Self::Reply),
                "Connecting" | "Reconnecting" => Some(Self::Reconnect),
                _ => None,
            },
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PhaseEnd {
    Transition,
    Completed,
    Interrupted,
    Ended,
}

impl PhaseEnd {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Transition => "next phase",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Ended => "ended",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PhaseRecord {
    pub(super) phase: Phase,
    pub(super) elapsed: Duration,
    pub(super) end: PhaseEnd,
}

#[derive(Default)]
pub(super) struct PhaseTiming {
    current: Option<(Phase, Instant)>,
    recent: VecDeque<PhaseRecord>,
}

impl PhaseTiming {
    pub(super) fn enter(&mut self, phase: Phase, now: Instant) -> Option<PhaseRecord> {
        if self.current.is_some_and(|(current, _)| current == phase) {
            return None;
        }
        let record = self.finish(PhaseEnd::Transition, now);
        self.current = Some((phase, now));
        record
    }

    pub(super) fn finish(&mut self, end: PhaseEnd, now: Instant) -> Option<PhaseRecord> {
        let (phase, started) = self.current.take()?;
        let elapsed = now.saturating_duration_since(started);
        if self.recent.len() == PHASE_HISTORY_LIMIT {
            self.recent.pop_front();
        }
        let record = PhaseRecord { phase, elapsed, end };
        self.recent.push_back(record);
        Some(record)
    }

    pub(super) fn live_label(&self, now: Instant) -> Option<String> {
        self.current.map(|(phase, started)| {
            let seconds = now.saturating_duration_since(started).as_secs();
            format!("{} {}s", phase.label(), seconds)
        })
    }

    pub(super) fn lines(&self, limit: usize, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(live) = self.live_label(now) {
            lines.push(format!("Now: {live}"));
        }
        lines.extend(self.recent.iter().rev().take(limit.min(PHASE_HISTORY_LIMIT)).map(|record| {
            let phase = record.phase.label();
            let elapsed_ms = record.elapsed.as_millis();
            let outcome = record.end.label();
            format!("{phase}: {elapsed_ms} ms ({outcome})")
        }));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_status_text_is_not_retained_as_a_phase_label() {
        assert_eq!(
            Phase::from_status("waiting for model", "Thinking").map(Phase::label),
            Some("Waiting for model")
        );
        assert_eq!(
            Phase::from_status("using tool: private arguments", "Using tools").map(Phase::label),
            Some("Using tools")
        );
        assert_eq!(
            Phase::from_status("waiting for command", "Using tools").map(Phase::label),
            Some("Waiting for command")
        );
        assert_eq!(
            Phase::from_status("arbitrary status text", "Working").map(Phase::label),
            None
        );
    }

    #[test]
    fn same_phase_updates_do_not_reset_clock_and_cancellation_is_kept() {
        let t = Instant::now();
        let mut phases = PhaseTiming::default();
        phases.enter(Phase::Tool, t);
        phases.enter(Phase::Tool, t + Duration::from_millis(90));
        phases.enter(Phase::AfterTool, t + Duration::from_millis(350));
        phases.enter(Phase::Model, t + Duration::from_millis(380));
        let stop = t + Duration::from_secs(420);
        assert!(phases.lines(3, stop)[0].starts_with("Now: Waiting for model"));
        phases.finish(PhaseEnd::Interrupted, stop);
        phases.finish(PhaseEnd::Ended, stop);
        let lines = phases.lines(3, stop);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("interrupted"));
        assert!(lines[1].contains("After tool: 30 ms"));
        assert!(lines[2].contains("350 ms"));
    }

    #[test]
    fn completion_clears_current_phase_and_keeps_only_last_hundred() {
        let t = Instant::now();
        let mut phases = PhaseTiming::default();
        for second in 0..105 {
            phases.enter(Phase::Tool, t + Duration::from_secs(second * 2));
            phases.finish(PhaseEnd::Completed, t + Duration::from_secs(second * 2 + 1));
        }
        assert!(phases.live_label(t).is_none());
        assert_eq!(phases.lines(100, t).len(), 100);
        let lines = phases.lines(3, t);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.contains("completed")));
    }
}
