//! Timer and delayed-sequence state, deadline calculation, and due-work dispatch.

use super::*;

#[derive(Debug, Default)]
pub(super) struct PointInput {
    pub available: bool,
    pub adjusting: bool,
    pub tap: Option<Key>,
    pub held: SmallVec<(Key, Arc<Binding>), 4>,
}

/// A pending timer request from a mode.
#[derive(Debug, Clone)]
pub(super) struct Timer {
    pub(super) fires_at: Instant,
    pub(super) last_fired: Instant,
    pub(super) interval: Option<Duration>,
    pub(super) owner: ModeId,
}

#[derive(Debug, Clone)]
pub(super) struct PendingSequence {
    pub(super) fires_at: Instant,
    pub(super) actions: VecDeque<Binding>,
    pub(super) owner: ModeId,
    pub(super) input: crate::api::input::InputEvent,
}

#[derive(Debug, Default)]
pub(super) struct Scheduler {
    pub(super) text_segmentation: Option<(ModeId, u64, u64)>,
    pub(super) text_segmentation_serial: u64,
    pub(super) point_input: PointInput,
    pub(super) point_sample: Option<(ModeId, u64, crate::api::point_sample::Request)>,
    /// Never reset on plan replacement: old native results cannot alias a new mode.
    pub(super) point_sample_serial: u64,
    pub(super) text_prompt: Option<(ModeId, crate::api::window_presets::TextPrompt)>,
    pub(super) text_prompt_serial: u64,
    pub(super) scan_activation: Option<u32>,
    pub(super) text_prompt_returning_focus: bool,
    pub(super) panel_geometry: BTreeMap<u64, (ModeId, u64, u32)>,
    pub(super) panel_geometry_serial: u64,
    pub(super) audio_sessions: BTreeMap<u64, ModeId>,
    pub(super) window_sessions: BTreeMap<u64, ModeId>,
    pub(super) sequences: Vec<PendingSequence>,
    pub(super) timers: HashMap<String, Timer>,
    pub(super) frame_clock_owner: Option<ModeId>,
}

impl Scheduler {
    pub(super) fn reset(&mut self) {
        self.text_segmentation = None;
        self.point_input = PointInput::default();
        self.point_sample = None;
        self.panel_geometry.clear();
        self.text_prompt = None;
        self.text_prompt_returning_focus = false;
        self.scan_activation = None;
        self.window_sessions.clear();
        self.audio_sessions.clear();
        self.sequences.clear();
        self.timers.clear();
        self.frame_clock_owner = None;
    }

    pub(super) fn cancel_owner(&mut self, owner: &ModeId) {
        self.panel_geometry
            .retain(|_, (candidate, _, _)| candidate != owner);
        self.sequences.retain(|sequence| &sequence.owner != owner);
        self.timers.retain(|_, timer| &timer.owner != owner);
    }

    pub(super) fn cancel_timers_for_owner(&mut self, owner: &ModeId) {
        self.timers.retain(|_, timer| &timer.owner != owner);
    }
}

impl Engine {
    pub(super) fn next_timeout(&self) -> Duration {
        // No heartbeat: native input/results wake the backend. Only real work
        // supplies a deadline; backends own any degraded-notification fallback.
        const MAX: Duration = Duration::MAX;
        if self.scheduler.timers.is_empty()
            && self.scheduler.sequences.is_empty()
            && self.input.pending_long_press_toggles.is_empty()
            && self.input.drag_auto_release.fires_at.is_none()
            && self.quick_switch.pending.is_none()
        {
            return MAX;
        }
        let now = Instant::now();
        self.scheduler
            .timers
            .values()
            .map(|t| t.fires_at)
            .chain(
                self.scheduler
                    .sequences
                    .last()
                    .map(|sequence| sequence.fires_at),
            )
            .chain(
                self.input
                    .pending_long_press_toggles
                    .last()
                    .map(|pending| pending.fires_at),
            )
            .chain(self.input.drag_auto_release.fires_at)
            .chain(self.quick_switch.pending.as_ref().map(|p| p.deadline))
            .min()
            .map(|fires_at| fires_at.saturating_duration_since(now))
            .unwrap_or(MAX)
    }

    pub(super) fn fire_due_sequences(&mut self, backend: &mut dyn Backend) -> Result<(), String> {
        if self.scheduler.sequences.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        while let Some(sequence) = self
            .scheduler
            .sequences
            .pop_if(|sequence| sequence.fires_at <= now)
        {
            if let Err(error) =
                self.continue_sequence(sequence.actions, sequence.owner, sequence.input, backend)
            {
                crate::support::logging::report_error(
                    "action",
                    format!("delayed action sequence stopped: {error}"),
                );
            }
        }
        Ok(())
    }

    pub(super) fn fire_due_timers(&mut self, backend: &mut dyn Backend) -> Result<(), String> {
        if self.scheduler.timers.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let mut due: SmallVec<String, 4> = self
            .scheduler
            .timers
            .iter()
            .filter(|(_, t)| t.fires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        due.sort_unstable();

        for id in due {
            let Some(timer) = self.scheduler.timers.get_mut(&id) else {
                continue;
            };
            let owner = timer.owner.clone();
            let elapsed = now.saturating_duration_since(timer.last_fired);
            if let Some(interval) = timer.interval {
                // Re-arm from now to avoid drift storms after a stall.
                timer.last_fired = now;
                timer.fires_at = now + interval;
            } else {
                self.scheduler.timers.remove(&id);
            }
            self.trace_lazy(self.settings.debug.timers, "timer", || {
                format!("fire id={id:?} owner={} elapsed={elapsed:?}", owner)
            });
            self.dispatch_to(&owner, ModeEvent::Timer { id, elapsed }, backend)?;
        }
        Ok(())
    }
}
