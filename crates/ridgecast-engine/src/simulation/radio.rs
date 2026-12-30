//! Half-duplex state for a single physical radio. The clock integrates the
//! preceding interval before applying starts. Only Receive allows a lock.
use super::{SimError, Tick};

/// Ruleset 1 assigns one physical radio per stable endpoint ID.
pub type RadioId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum RadioMode {
    Sleep,
    Standby,
    Sensing,
    Receive,
    Transmit,
    Turnaround,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioEvent {
    Sleep,
    Standby,
    Sense,
    Receive,
    Transmit {
        duration_us: u64,
        turnaround_us: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RadioState {
    id: RadioId,
    since: Tick,
    active: Activity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Sleep,
    Standby,
    Sensing,
    Receive,
    Sending { end: Tick, ready: Tick },
}

impl RadioState {
    pub fn new(id: RadioId) -> Result<Self, SimError> {
        if id == 0 {
            return Err(SimError::InvalidEndpoint(id, "Zero radio ID"));
        }
        Ok(Self {
            id,
            since: Tick(0),
            active: Activity::Standby,
        })
    }

    pub fn id(&self) -> RadioId {
        self.id
    }

    /// Inspect the current window. TX occupies [start, end), followed by
    /// [end, ready) turnaround. Reopening a listening window is explicit.
    pub fn mode_at(&self, at: Tick) -> Result<RadioMode, SimError> {
        if at < self.since {
            return Err(SimError::InvalidEndpoint(self.id, "Elapsed radio window"));
        }
        Ok(match self.active {
            Activity::Sleep => RadioMode::Sleep,
            Activity::Standby => RadioMode::Standby,
            Activity::Sensing => RadioMode::Sensing,
            Activity::Receive => RadioMode::Receive,
            Activity::Sending { end, .. } if at < end => RadioMode::Transmit,
            Activity::Sending { ready, .. } if at < ready => RadioMode::Turnaround,
            Activity::Sending { .. } => RadioMode::Standby,
        })
    }

    /// Own TX closes listening. A simultaneous Receive request is superseded
    /// in either insertion order, so both orders complete the clock batch.
    /// The receiver checks for interrupted locks after all starts at the tick.
    /// Sleep must be exited through Standby. Rejected requests leave state intact.
    pub fn transition(&mut self, at: Tick, event: RadioEvent) -> Result<(), SimError> {
        let invalid = |reason| SimError::InvalidEndpoint(self.id, reason);
        match self.mode_at(at)? {
            RadioMode::Transmit if at == self.since && event == RadioEvent::Receive => {
                return Ok(());
            }
            RadioMode::Transmit => return Err(invalid("Radio is transmitting")),
            RadioMode::Turnaround => return Err(invalid("Radio is in turnaround")),
            RadioMode::Sleep if !matches!(event, RadioEvent::Standby | RadioEvent::Sleep) => {
                return Err(invalid("Radio is asleep"));
            }
            _ => {}
        }
        self.active = match event {
            RadioEvent::Sleep => Activity::Sleep,
            RadioEvent::Standby => Activity::Standby,
            RadioEvent::Sense => Activity::Sensing,
            RadioEvent::Receive => Activity::Receive,
            RadioEvent::Transmit {
                duration_us,
                turnaround_us,
            } => {
                if duration_us == 0 {
                    return Err(invalid("Empty transmission"));
                }
                let end = at.checked_add(duration_us)?;
                Activity::Sending {
                    end,
                    ready: end.checked_add(turnaround_us)?,
                }
            }
        };
        self.since = at;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RadioEvent::*;

    const TX: RadioEvent = Transmit {
        duration_us: 56_576,
        turnaround_us: 8,
    };

    #[test]
    fn simulation_radio_own_transmission_interrupts_only_local_listening() {
        let mut a = RadioState::new(1).unwrap();
        let mut b = RadioState::new(2).unwrap();
        a.transition(Tick(0), Receive).unwrap();
        b.transition(Tick(0), Receive).unwrap();
        assert_eq!(a.mode_at(Tick(9)), Ok(RadioMode::Receive));
        a.transition(Tick(10), TX).unwrap();
        assert_eq!(a.mode_at(Tick(10)), Ok(RadioMode::Transmit));
        assert_eq!(b.mode_at(Tick(10)), Ok(RadioMode::Receive));
        assert!(a.transition(Tick(56_585), Receive).is_err());
        assert_eq!(a.mode_at(Tick(56_585)), Ok(RadioMode::Transmit));
        assert_eq!(a.mode_at(Tick(56_586)), Ok(RadioMode::Turnaround));
        for event in [Receive, TX, Sleep, Standby, Sense] {
            assert!(a.transition(Tick(56_593), event).is_err());
        }
        assert_eq!(a.mode_at(Tick(56_594)), Ok(RadioMode::Standby));
        a.transition(Tick(56_594), Receive).unwrap();
        assert_eq!(a.mode_at(Tick(56_594)), Ok(RadioMode::Receive));
    }

    #[test]
    fn simulation_radio_simultaneous_tx_wins_and_zero_turnaround_is_half_open() {
        let tx = Transmit {
            duration_us: 56_576,
            turnaround_us: 0,
        };
        let mut a = RadioState::new(1).unwrap();
        let mut b = a.clone();
        a.transition(Tick(0), Receive).unwrap();
        a.transition(Tick(0), tx).unwrap();
        b.transition(Tick(0), tx).unwrap();
        // Applying either order through the clock must complete successfully.
        b.transition(Tick(0), Receive).unwrap();
        assert_eq!(a, b);
        assert_eq!(b.mode_at(Tick(0)), Ok(RadioMode::Transmit));
        assert!(b.transition(Tick(56_575), tx).is_err());
        b.transition(Tick(56_576), tx).unwrap();
        b.transition(Tick(113_152), Receive).unwrap();
        assert_eq!(b.mode_at(Tick(113_152)), Ok(RadioMode::Receive));
    }

    #[test]
    fn simulation_radio_wake_sense_and_invalid_events() {
        assert!(RadioState::new(0).is_err());
        let mut radio = RadioState::new(8).unwrap();
        assert_eq!(radio.mode_at(Tick(0)), Ok(RadioMode::Standby));
        radio.transition(Tick(1), Sleep).unwrap();
        assert_eq!(radio.mode_at(Tick(1)), Ok(RadioMode::Sleep));
        for event in [Receive, TX, Sense] {
            assert!(radio.transition(Tick(2), event).is_err());
        }
        radio.transition(Tick(3), Standby).unwrap();
        radio.transition(Tick(4), Sense).unwrap();
        assert_eq!(radio.mode_at(Tick(4)), Ok(RadioMode::Sensing));
        assert!(radio.transition(Tick(3), Standby).is_err());
        assert!(radio.mode_at(Tick(3)).is_err());
        let before = radio.clone();
        let empty = Transmit {
            duration_us: 0,
            turnaround_us: 0,
        };
        assert!(radio.transition(Tick(5), empty).is_err());
        assert!(radio.transition(Tick(u64::MAX), TX).is_err());
        assert!(radio.transition(Tick(u64::MAX - 56_576), TX).is_err());
        assert_eq!(radio, before);
        radio.transition(Tick(5), TX).unwrap();
    }
}
