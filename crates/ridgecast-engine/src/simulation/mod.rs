//! Offline traffic simulation, independent of analytical Packet Delivery.

pub mod access;
pub mod airtime;
#[cfg(feature = "test-support")]
pub mod benchmarks;
pub mod clock;
pub mod frame;
pub mod limits;
pub mod medium;
#[cfg(test)]
mod oracle_tests;
pub mod profiles;
pub mod propagation;
pub mod protocol;
pub mod radio;
pub mod random;
pub mod receiver;
pub mod report;
pub mod scenario;
pub mod trace;
pub mod traffic;
pub mod validation;

pub use access::{AccessDecision, AccessPolicy, AccessScheduler, LocalRadioView};
pub use airtime::{Modem, time_on_air_us};
pub use clock::{EventKey, RunState, RunStatus, Tick, run_until};
pub use frame::EncodedFrame;
pub use medium::{EnergySlice, Medium, PowerEvidence, build_medium};
pub use propagation::prepare_run_medium;
pub use radio::{RadioEvent, RadioId, RadioMode, RadioState};
pub use receiver::{Receiver, Reception, ReceptionEvent};
pub use report::{SimulationReport, run, run_with_snapshot, simulate_indexed, simulate_reference};
pub use scenario::{PreparedScenario, RadioSnapshot, ScenarioV1, SimError, prepare};
