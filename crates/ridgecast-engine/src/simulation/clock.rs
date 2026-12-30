//! Discrete-event clock. The model owns the radio physics and local policies.
//! A canceled or exhausted batch is terminal. Only the completed prefix survives.
use super::{
    PreparedScenario, SimError,
    limits::{self, Budget, Exhaustion, MAX_AT_TICK, NO_MEMORY},
    random::Draws,
};
use crate::analysis::jobs::CancellationToken;
use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc};

/// Microseconds from the start of warm-up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tick(pub u64);

impl Tick {
    pub fn checked_add(self, us: u64) -> Result<Self, SimError> {
        self.0
            .checked_add(us)
            .map(Self)
            .ok_or(SimError::InvalidInput("Simulation tick overflow"))
    }
}

/// Engine ruleset 1 timer ties for both pinned profiles. MeshCore sees completed
/// receives before queue eligibility. Meshtastic sees a duplicate before a
/// coincident rebroadcast timer, allowing CLIENT policy to cancel. These are
/// explicit simulator conventions, not claims about hardware interrupt order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Initialize,
    EndTx,
    EndRx,
    Decode,
    Create,
    Retry,
    Timer,
    Access,
}

/// Declaration order defines processing order. All IDs come from stable identities,
/// never the heap insertion ordinal. Parent ID breaks otherwise identical ties.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EventKey {
    pub at: Tick,
    pub kind: Kind,
    pub actor: u64,
    pub transmission: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub id: u32,
    pub key: EventKey,
    pub parent: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum RunStatus {
    Reached,
    Canceled,
    Incomplete(Exhaustion),
}

/// Use stable actor order for reductions inside the model. Charge extra fan-out,
/// and reserve any model-owned buffers through Context before growing them.
pub trait RadioModel {
    type Decision: Copy;

    /// Integrate the preceding half-open interval [from, cx.at()).
    fn integrate(&mut self, actor: u64, from: Tick, cx: &mut Context<'_>) -> Result<(), SimError>;
    /// End transmissions and receptions, handle completed decodes and due timers.
    fn process(&mut self, event: Event, cx: &mut Context<'_>) -> Result<(), SimError>;
    /// Read the same pre-start state for all access requests at this timestamp.
    /// Keep this bounded. Precompute CAD and queue selection during integration
    /// and timers, where extra work can be charged through Context.
    fn decide(&self, event: Event, draws: Draws) -> Result<Self::Decision, SimError>;
    /// Install a previously made decision. No sensing or lock updates in this phase.
    fn apply(
        &mut self,
        event: Event,
        decision: Self::Decision,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError>;
    /// Recompute receiver locks after every start has been installed.
    fn recompute(&mut self, actor: u64, cx: &mut Context<'_>) -> Result<(), SimError>;
}

type Pending = Reverse<(EventKey, Option<u32>)>;

struct Scheduler {
    input: Arc<PreparedScenario>,
    draws: Draws,
    budget: Budget,
    queue: BinaryHeap<Pending>,
}

impl Scheduler {
    fn enqueue(&mut self, key: EventKey, parent: Option<u32>) -> Result<(), SimError> {
        if self.input.radios().endpoint(key.actor).is_none() {
            return Err(SimError::InvalidEndpoint(key.actor, "Unknown event actor"));
        }
        if self.queue.len() >= self.budget.limits.pending_events as usize {
            return Err(SimError::Exhausted(Exhaustion::PendingEvents));
        }
        if self.queue.len() == self.queue.capacity() {
            self.queue
                .try_reserve_exact(self.budget.growth::<Pending>(self.queue.capacity())?)
                .map_err(|_| NO_MEMORY)?;
        }
        self.queue.push(Reverse((key, parent)));
        Ok(())
    }

    fn next_time(&self) -> Option<Tick> {
        self.queue.peek().map(|Reverse((key, _))| key.at)
    }
}

/// Worker callbacks can schedule causal children without accessing the queue.
pub struct Context<'a> {
    scheduler: &'a mut Scheduler,
    cancel: &'a CancellationToken,
    at: Tick,
    parent: Option<Event>,
    sealed: bool,
}

impl Context<'_> {
    pub(super) fn event(&self) -> Option<Event> {
        self.parent
    }

    pub(super) fn diagnostics(&mut self) -> &mut super::trace::Recorder {
        &mut self.scheduler.budget.diagnostics
    }

    pub fn at(&self) -> Tick {
        self.at
    }
    pub fn draws(&self) -> Draws {
        self.scheduler.draws
    }

    pub fn checkpoint(&mut self, units: u64) -> Result<(), SimError> {
        if self.cancel.is_canceled() {
            return Err(SimError::Canceled);
        }
        self.scheduler.budget.work(units)
    }

    pub fn reserve_bytes(&mut self, bytes: u64) -> Result<(), SimError> {
        self.scheduler.budget.reserve(bytes)
    }

    pub(super) fn push<T>(&mut self, vec: &mut Vec<T>, item: T) -> Result<(), SimError> {
        limits::push(vec, item, &mut self.scheduler.budget)
    }

    pub fn schedule(&mut self, key: EventKey) -> Result<(), SimError> {
        self.checkpoint(1)?;
        if key.at < self.at
            || (key.at == self.at
                && (self.sealed || self.parent.is_some_and(|p| key.kind < p.key.kind)))
        {
            return Err(SimError::InvalidInput("Event targets an elapsed phase"));
        }
        self.scheduler.enqueue(key, self.parent.map(|p| p.id))
    }
}

pub struct RunState<M: RadioModel> {
    scheduler: Scheduler,
    model: M,
    decisions: Vec<(Event, M::Decision)>,
    trace: Vec<Event>,
    processed: u32,
    now: Tick,
    terminal: Option<SimError>,
}

impl<M: RadioModel> RunState<M> {
    pub fn new(input: impl Into<Arc<PreparedScenario>>, trial: u64, model: M) -> Self {
        let input = input.into();
        let budget = Budget::new(input.scenario().limits);
        Self::with_budget(input, trial, model, budget)
    }

    /// Preserve charges made while constructing the worker's model.
    pub(super) fn with_budget(
        input: Arc<PreparedScenario>,
        trial: u64,
        model: M,
        budget: Budget,
    ) -> Self {
        let draws = Draws::new(input.scenario().seed, trial);
        Self {
            scheduler: Scheduler {
                input,
                draws,
                budget,
                queue: BinaryHeap::new(),
            },
            model,
            decisions: vec![],
            trace: vec![],
            processed: 0,
            now: Tick(0),
            terminal: None,
        }
    }

    pub fn schedule(&mut self, key: EventKey) -> Result<(), SimError> {
        if let Some(err) = self.terminal {
            return Err(err);
        }
        if key.at < self.now {
            return Err(SimError::InvalidInput("Event targets elapsed time"));
        }
        let result = self.scheduler.enqueue(key, None);
        if let Err(err @ SimError::Exhausted(_)) = result {
            self.terminal = Some(err);
        }
        result
    }

    pub fn now(&self) -> Tick {
        self.now
    }
    pub fn draws(&self) -> Draws {
        self.scheduler.draws
    }
    pub fn model(&self) -> Option<&M> {
        self.terminal.is_none().then_some(&self.model)
    }
    /// Report runs replace the clock log with one bounded causal trace.
    pub(super) fn reporting_model(&mut self) -> (&mut M, &mut Budget) {
        self.scheduler.budget.limits.trace_rows = 0;
        (&mut self.model, &mut self.scheduler.budget)
    }
    pub fn trace(&self) -> &[Event] {
        &self.trace
    }
    pub fn trace_truncated(&self) -> bool {
        self.trace.len() < self.processed as usize
    }
    pub fn processed(&self) -> u32 {
        self.processed
    }

    fn horizon(&self) -> Tick {
        let obs = self.scheduler.input.scenario().observation;
        // prepare checked this sum and the 600 s cap.
        Tick(obs.end_us + obs.drain_us)
    }
    pub fn progress(&self) -> f64 {
        self.now.0 as f64 / self.horizon().0 as f64
    }

    fn advance(
        &mut self,
        at: Tick,
        boundary: bool,
        cancel: &CancellationToken,
    ) -> Result<(), SimError> {
        let input = Arc::clone(&self.scheduler.input);
        let nodes = input.radios().endpoints();
        let mut cx = Context {
            scheduler: &mut self.scheduler,
            cancel,
            at,
            parent: None,
            sealed: false,
        };
        if self.now < at {
            #[cfg(feature = "test-support")]
            if self.now.0 > 0 {
                super::benchmarks::integrating();
            }
            for node in nodes {
                cx.checkpoint(1)?;
                self.model.integrate(node.id, self.now, &mut cx)?;
            }
        }
        if !boundary {
            return cx.checkpoint(0);
        }

        let mut count = self.processed;
        self.decisions.clear();
        while cx.scheduler.next_time() == Some(at) {
            cx.checkpoint(1)?;
            let budget = &mut cx.scheduler.budget;
            if count >= budget.limits.events {
                return Err(SimError::Exhausted(Exhaustion::Events));
            }
            if count - self.processed >= MAX_AT_TICK {
                return Err(SimError::Exhausted(Exhaustion::SameTick));
            }
            // count < limits.events <= 1_000_000
            count += 1;
            let Some(Reverse((key, parent))) = cx.scheduler.queue.pop() else {
                break;
            };
            let event = Event {
                id: count,
                key,
                parent,
            };
            #[cfg(test)]
            super::oracle_tests::observe(|| super::oracle_tests::Decision::Event(event));
            if self.trace.len() < budget.limits.trace_rows as usize {
                limits::push(&mut self.trace, event, budget)?;
            }
            if key.kind == Kind::Access {
                let decision = self.model.decide(event, cx.scheduler.draws)?;
                limits::push(&mut self.decisions, (event, decision), budget)?;
            } else {
                cx.parent = Some(event);
                self.model.process(event, &mut cx)?;
            }
        }
        cx.sealed = true;
        for &(event, decision) in &self.decisions {
            cx.checkpoint(1)?;
            cx.parent = Some(event);
            self.model.apply(event, decision, &mut cx)?;
        }
        cx.parent = None;
        for node in nodes {
            cx.checkpoint(1)?;
            self.model.recompute(node.id, &mut cx)?;
        }
        cx.checkpoint(0)?;
        self.processed = count;
        Ok(())
    }
}

/// Advance over [now, until). A boundary exactly at until belongs to the next
/// call. On interruption discard the model and restart from the immutable input.
/// Every extra nonempty segment integrates all radios and consumes work budget,
/// even if no events fire. Use the same progress boundaries for paired trials.
pub fn run_until(
    state: &mut RunState<impl RadioModel>,
    until: Tick,
    cancel: &CancellationToken,
) -> Result<RunStatus, SimError> {
    run_until_observed(state, until, cancel, |_| Ok(()))
}

pub(super) fn run_until_observed<M: RadioModel>(
    state: &mut RunState<M>,
    until: Tick,
    cancel: &CancellationToken,
    mut advanced: impl FnMut(&mut RunState<M>) -> Result<(), SimError>,
) -> Result<RunStatus, SimError> {
    if until < state.now || until > state.horizon() {
        return Err(SimError::InvalidInput(
            "Time outside the remaining study window",
        ));
    }
    loop {
        if let Some(err) = state.terminal {
            return match err {
                SimError::Canceled => Ok(RunStatus::Canceled),
                SimError::Exhausted(reason) => Ok(RunStatus::Incomplete(reason)),
                other => Err(other),
            };
        }
        if cancel.is_canceled() {
            state.terminal = Some(SimError::Canceled);
            continue;
        }
        if state.now == until {
            return Ok(RunStatus::Reached);
        }
        let at = state.scheduler.next_time().unwrap_or(until).min(until);
        let retained = state.trace.len();
        match state.advance(at, at < until, cancel) {
            Ok(()) => {
                state.now = at;
                advanced(state)?;
            }
            Err(err) => {
                state.trace.truncate(retained);
                state.terminal = Some(err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::jobs::CancellationToken;
    use crate::simulation::{prepare, profiles::tests::mixed, scenario::Limits};

    // Unit power, zero turnaround. Actor 4 measures energy and sees all transmissions.
    #[derive(Default)]
    struct Air {
        active: u64,
        starts: Vec<u64>,
        energy: u64,
        busy_us: u64,
        overlap_us: u64,
        locks: Vec<u64>,
        retry_us: Option<u64>,
        cancel_in: Option<Kind>,
    }

    impl RadioModel for Air {
        type Decision = bool;

        fn integrate(
            &mut self,
            actor: u64,
            from: Tick,
            cx: &mut Context<'_>,
        ) -> Result<(), SimError> {
            if actor == 4 && self.active > 0 {
                let dt = cx.at().0 - from.0;
                self.energy += dt * self.active;
                self.busy_us += dt;
                if self.active > 1 {
                    self.overlap_us += dt;
                }
            }
            Ok(())
        }

        fn process(&mut self, event: Event, cx: &mut Context<'_>) -> Result<(), SimError> {
            if self.cancel_in == Some(event.key.kind) {
                cx.cancel.cancel();
            }
            match event.key.kind {
                Kind::EndTx => self.active -= 1,
                Kind::EndRx => cx.schedule(EventKey {
                    kind: Kind::Decode,
                    ..event.key
                })?,
                Kind::Timer => {
                    if let Some(delay) = self.retry_us {
                        cx.schedule(EventKey {
                            at: cx.at().checked_add(delay)?,
                            ..event.key
                        })?;
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn decide(&self, _: Event, _: Draws) -> Result<bool, SimError> {
            Ok(self.active == 0)
        }

        fn apply(
            &mut self,
            event: Event,
            clear: bool,
            cx: &mut Context<'_>,
        ) -> Result<(), SimError> {
            if clear {
                self.starts.push(event.key.actor);
                self.active += 1;
                let at = cx.at().checked_add(10)?;
                cx.schedule(EventKey {
                    kind: Kind::EndTx,
                    at,
                    ..event.key
                })?;
                cx.schedule(EventKey {
                    kind: Kind::EndRx,
                    actor: 4,
                    at,
                    ..event.key
                })?;
            }
            Ok(())
        }

        fn recompute(&mut self, actor: u64, cx: &mut Context<'_>) -> Result<(), SimError> {
            if self.cancel_in == Some(Kind::Access) && actor == 2 {
                cx.cancel.cancel();
            }
            if actor == 4 {
                self.locks.push(self.active);
            }
            Ok(())
        }
    }

    fn request(at: u64, actor: u64) -> EventKey {
        EventKey {
            at: Tick(at),
            kind: Kind::Access,
            actor,
            transmission: actor + 10,
        }
    }

    fn example(reverse: bool) -> RunState<Air> {
        let mut input = mixed();
        let mut keys = [request(0, 1), request(0, 2), request(10, 3)];
        if reverse {
            input.endpoints.reverse();
            keys.reverse();
        }
        let mut run = RunState::new(prepare(input).unwrap(), 1, Air::default());
        for key in keys {
            run.schedule(key).unwrap();
        }
        run
    }

    #[test]
    fn simulation_time_batches() {
        let mut normal = example(false);
        let mut permuted = example(true);
        let cancel = CancellationToken::new();
        for run in [&mut normal, &mut permuted] {
            assert_eq!(run_until(run, Tick(21), &cancel), Ok(RunStatus::Reached));
        }
        assert_eq!(normal.trace, permuted.trace);
        let radio = normal.model().unwrap();
        assert_eq!(radio.starts, permuted.model().unwrap().starts);
        assert_eq!(radio.starts, [1, 2, 3]);
        assert_eq!(radio.busy_us, 20);
        assert_eq!(radio.overlap_us, 10);
        assert_eq!(radio.energy, 30);

        let mut prefix = example(true);
        run_until(&mut prefix, Tick(10), &cancel).unwrap();
        cancel.cancel();
        assert_eq!(
            run_until(&mut prefix, Tick(21), &cancel),
            Ok(RunStatus::Canceled)
        );
        assert_eq!(prefix.trace, normal.trace[..2]);
        assert_eq!(radio.locks, [2, 1, 0]);
        let row = normal.trace[2];
        assert_eq!(
            (row.key.kind, row.parent, row.key.transmission),
            (Kind::EndTx, Some(1), 11)
        );
        assert_eq!(normal.trace[6].parent, Some(5));
    }

    #[test]
    fn simulation_time_batches_interrupt_discards_partial_timestamp() {
        let mut replay = example(false);
        run_until(&mut replay, Tick(21), &CancellationToken::new()).unwrap();
        for (phase, completed) in [(Kind::EndTx, 2), (Kind::Access, 0)] {
            let mut run = example(true);
            run.model.cancel_in = Some(phase);
            let token = CancellationToken::new();
            assert_eq!(
                run_until(&mut run, Tick(21), &token),
                Ok(RunStatus::Canceled)
            );
            assert!(run.model().is_none());
            assert_eq!(run.trace(), &replay.trace()[..completed]);
            assert_eq!(run.processed() as usize, completed);
            assert_eq!(
                run_until(&mut run, Tick(21), &CancellationToken::new()),
                Ok(RunStatus::Canceled)
            );
            if completed == 0 {
                // The interrupted fan-out never visited receiver 4.
                assert!(run.model.locks.is_empty());
            }
        }
    }

    #[test]
    fn simulation_time_batches_touching_and_unrelated_relay() {
        use crate::simulation::random::{DrawKey, Purpose};
        let mut input = mixed();
        let ordinary = RunState::new(prepare(input.clone()).unwrap(), 1, Air::default());
        let mut relay = input.endpoints[1].clone();
        relay.id = 6;
        input.endpoints.push(relay);
        let mut run = RunState::new(prepare(input).unwrap(), 1, Air::default());
        let key = DrawKey {
            actor: 3,
            packet: 7,
            attempt: 2,
            purpose: Purpose::Access,
            index: 8,
        };
        assert_eq!(ordinary.draws().draw(key), run.draws().draw(key));
        run.schedule(request(0, 1)).unwrap();
        run.schedule(request(10, 3)).unwrap();
        run_until(&mut run, Tick(21), &CancellationToken::new()).unwrap();
        let radio = run.model().unwrap();
        assert_eq!(radio.overlap_us, 0);
        assert_eq!(radio.busy_us, 20);
    }

    #[test]
    fn simulation_time_batches_timer_ties() {
        let mut run = example(false);
        for actor in [4, 2] {
            run.schedule(EventKey {
                kind: Kind::Timer,
                ..request(10, actor)
            })
            .unwrap();
        }
        run_until(&mut run, Tick(11), &CancellationToken::new()).unwrap();
        let order: Vec<_> = run
            .trace
            .iter()
            .filter(|e| e.key.at == Tick(10))
            .map(|e| (e.key.kind, e.key.actor))
            .collect();
        use Kind::*;
        assert_eq!(
            order,
            [
                (EndTx, 1),
                (EndTx, 2),
                (EndRx, 4),
                (EndRx, 4),
                (Decode, 4),
                (Decode, 4),
                (Timer, 2),
                (Timer, 4),
                (Access, 3)
            ]
        );
    }

    #[test]
    fn simulation_time_batches_limits() {
        use super::super::limits::Exhaustion::*;
        let run_with = |limits, retry_us| {
            let mut s = mixed();
            s.limits = limits;
            let model = Air {
                retry_us: Some(retry_us),
                ..Default::default()
            };
            let mut run = RunState::new(prepare(s).unwrap(), 1, model);
            run.schedule(EventKey {
                kind: Kind::Timer,
                ..request(1, 1)
            })
            .unwrap();
            let status = run_until(&mut run, Tick(100_000), &CancellationToken::new()).unwrap();
            assert!(run.model().is_none());
            status
        };
        let limits = Limits::default();
        assert_eq!(run_with(limits, 0), RunStatus::Incomplete(SameTick));
        assert_eq!(
            run_with(
                Limits {
                    events: 5,
                    ..limits
                },
                1
            ),
            RunStatus::Incomplete(Events)
        );
        assert_eq!(
            run_with(
                Limits {
                    work_units: 1,
                    ..limits
                },
                1
            ),
            RunStatus::Incomplete(Work)
        );
        let mut input = mixed();
        input.limits.pending_events = 1;
        let mut run = RunState::new(prepare(input).unwrap(), 1, Air::default());
        run.schedule(request(0, 1)).unwrap();
        let status = run_until(&mut run, Tick(21), &CancellationToken::new()).unwrap();
        assert_eq!(status, RunStatus::Incomplete(PendingEvents));
        assert!(run.trace.is_empty() && run.model().is_none());
        let mut input = mixed();
        input.limits.memory_bytes = 1;
        let mut run = RunState::new(prepare(input).unwrap(), 1, Air::default());
        assert_eq!(
            run.schedule(request(0, 1)),
            Err(SimError::Exhausted(Memory))
        );
        assert_eq!(
            run_until(&mut run, Tick(1), &CancellationToken::new()),
            Ok(RunStatus::Incomplete(Memory))
        );
    }

    #[test]
    fn simulation_time_batches_bounds_and_progress() {
        let cancel = CancellationToken::new();
        assert!(Tick(u64::MAX).checked_add(1).is_err());
        let mut input = mixed();
        input.limits.trace_rows = 1;
        let mut run = RunState::new(prepare(input).unwrap(), 1, Air::default());
        assert!(run.schedule(request(0, 99)).is_err());
        run.schedule(request(10, 1)).unwrap();
        run_until(&mut run, Tick(15), &cancel).unwrap();
        assert_eq!(run.model().unwrap().busy_us, 5);
        run_until(&mut run, Tick(1_000_000), &cancel).unwrap();
        assert_eq!(run.progress(), 0.5);
        assert_eq!(run.model().unwrap().busy_us, 10);
        assert_eq!(run.trace.len(), 1);
        assert!(run.trace_truncated());
        assert!(run_until(&mut run, Tick(10), &cancel).is_err());
        assert!(run_until(&mut run, Tick(2_000_001), &cancel).is_err());
        assert_eq!(
            run_until(&mut run, Tick(2_000_000), &cancel),
            Ok(RunStatus::Reached)
        );
        assert_eq!(run.progress(), 1.0);
    }
}
