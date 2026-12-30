//! Shared direct envelope. Only local creation and timer events carry origin settings.
//! Every reply and retry goes back through the ordinary bounded radio queue.
use super::*;
use crate::simulation::scenario::{CompanionRetry, DirectSettings, Message};

pub type MessageId = u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttemptId(pub u8);

/// A half-duplex radio cannot start two frames at the same tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameId {
    pub tx: RadioId,
    pub start: Tick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    Data,
    Ack,
    PathReply(Path),
    Reciprocal(Path),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Core {
        path: Path,
        flood: bool,
    },
    Mt {
        relay: u8,
        next: u8,
        start: u8,
        left: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Direct {
    pub id: MessageId,
    pub attempt: AttemptId,
    pub from: RadioId,
    pub to: RadioId,
    pub body: Body,
    pub route: Route,
}

impl Direct {
    /// The admission check and the timer handler must agree about whether
    /// expiry produces another frame. A final timeout needs no queue slot.
    pub(super) fn will_retry(self, actor: RadioId, retry: CompanionRetry) -> bool {
        match self.route {
            Route::Core { .. } => retry != CompanionRetry::None && self.attempt.0 == 0,
            Route::Mt { .. } => self.from != actor || self.attempt.0 < 2,
        }
    }

    pub(super) fn create(m: &Message) -> Result<Header, SimError> {
        let route = match &m.direct {
            Some(DirectSettings::MeshCore { path, .. }) => {
                let mut hops = Path::default();
                for &byte in path.iter().flatten() {
                    hops.append(byte)
                        .ok_or(SimError::InvalidMessage(m.id, "Direct path too long"))?;
                }
                Route::Core {
                    path: hops,
                    flood: path.is_none(),
                }
            }
            Some(DirectSettings::Meshtastic { next_hop }) => Route::Mt {
                relay: 0,
                next: next_hop.unwrap_or_default(),
                start: 3,
                left: 3,
            },
            None => return Err(SimError::InvalidMessage(m.id, "Missing direct settings")),
        };
        Ok(Header::Direct(Self {
            id: m.id,
            from: m.source,
            to: m.recipients[0],
            attempt: AttemptId(0),
            body: Body::Data,
            route,
        }))
    }

    pub(super) fn frame(self, bytes: u16) -> Result<EncodedFrame, SimError> {
        match self.route {
            Route::Mt { .. } => EncodedFrame::for_packet(PacketClass::Broadcast, bytes, 0),
            Route::Core { path, .. } => {
                let path_bytes = path.count.into();
                let (app_bytes, app_header_bytes) = match self.body {
                    Body::Ack => {
                        return Ok(EncodedFrame {
                            routing_header_bytes: 2,
                            app_bytes: 6,
                            path_bytes,
                            ..Default::default()
                        });
                    }
                    Body::Data if (1..=160).contains(&bytes) => (bytes, 5),
                    Body::Data => return Err(SimError::InvalidInput("Unsupported text length")),
                    Body::PathReply(p) => (u16::from(p.count), 8),
                    Body::Reciprocal(p) => (u16::from(p.count), 6),
                };
                let plain = app_bytes + app_header_bytes;
                Ok(EncodedFrame {
                    app_bytes,
                    app_header_bytes,
                    path_bytes,
                    routing_header_bytes: 4,
                    authentication_bytes: 2,
                    padding_bytes: plain.next_multiple_of(16) - plain,
                })
            }
        }
    }
}

impl Packet {
    /// Preserve ruleset 1's draw stream. Direct replies, retries and
    /// intermediate fallback transmissions have separate CAD draws.
    pub(super) fn access_index(self) -> u64 {
        let Header::Direct(d) = self.header else {
            return 0;
        };
        let body = match d.body {
            Body::Data => 1,
            Body::Ack => 2,
            Body::PathReply(_) => 3,
            Body::Reciprocal(_) => 4,
        };
        let route = match d.route {
            Route::Core { flood, .. } => u64::from(flood),
            Route::Mt { next, .. } => 256 + u64::from(next),
        };
        (route << 16) | (u64::from(d.attempt.0) << 8) | body
    }

    pub(super) fn attempt(self) -> AttemptId {
        match self.header {
            Header::Direct(d) => d.attempt,
            _ => AttemptId(0),
        }
    }

    pub(super) fn received(self, actor: RadioId) -> ProtocolEvent {
        match self.header {
            Header::Direct(d) => match d.body {
                Body::Ack => ProtocolEvent::Acknowledgment(self),
                Body::PathReply(_) | Body::Reciprocal(_) => ProtocolEvent::PathReply(self),
                Body::Data if d.from == actor => ProtocolEvent::OverheardForward(self),
                _ => ProtocolEvent::Decoded(self),
            },
            _ => ProtocolEvent::Decoded(self),
        }
    }
}

impl ProtocolEvent {
    pub(super) fn packet(self) -> Packet {
        match self {
            Self::Create(p)
            | Self::Decoded(p)
            | Self::LocalTimer(p, _)
            | Self::OverheardForward(p)
            | Self::PathReply(p)
            | Self::Acknowledgment(p)
            | Self::DirectCreate(p, _, _) => p,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Alarm {
    pub at: Tick,
    pub interval_us: u64,
    pub packet: Packet,
    pub retry: CompanionRetry,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectOutcome {
    pub message: MessageId,
    pub attempts: u8,
    pub delivered: Option<Tick>,
    pub implicit: Option<Tick>,
    pub confirmed: Option<Tick>,
    pub timed_out: Option<Tick>,
}

impl Trace {
    pub(super) fn outcome(&mut self, id: MessageId) -> Option<&mut DirectOutcome> {
        let i = self
            .outcomes
            .binary_search_by_key(&id, |o| o.message)
            .ok()?;
        self.outcomes.get_mut(i)
    }
}

impl Flood {
    /// Retained independently of the capped diagnostic trace.
    pub fn direct_outcomes(&self) -> &[DirectOutcome] {
        &self.trace.outcomes
    }
}

impl Flight {
    pub(super) fn id(self) -> FrameId {
        FrameId {
            tx: self.emission.tx,
            start: self.emission.start,
        }
    }
}
