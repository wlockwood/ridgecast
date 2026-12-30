//! Meshtastic v2.7.16.a597230, ordinary ALL rebroadcast over LoRa.
//! See fixtures/profiles/meshtastic.md and fixtures/flood/meshtastic.md.
use super::*;
use crate::simulation::{profiles::Role, scenario::Seen};

#[derive(Clone, Copy, Default)]
struct Record {
    relays: [u8; 6],
    next: u8,
    ack: Option<AttemptId>,
    sender: RadioId,
    id: u32,
    highest: u8,
    ours: u8,
    at_ms: u64,
}

pub struct Policy {
    routes: [(RadioId, u8); 64],
    role: Role,
    actor: RadioId,
    channel: u64,
    history: [Record; 160],
}

fn relay(actor: RadioId) -> u8 {
    match actor as u8 {
        0 => 255,
        byte => byte,
    }
}

fn delay(offset: u32, count: u32, draw: u32) -> Timer {
    let slot = 10_000;
    Timer {
        priority: 0,
        delay_us: u64::from(offset + draw % count) * slot,
        bounds_us: [
            u64::from(offset) * slot,
            u64::from(offset + count - 1) * slot,
        ],
    }
}

impl Policy {
    pub fn new(actor: RadioId, role: Role, channel: u64, initial: &[Seen]) -> Self {
        let mut history = [Record::default(); 160];
        for (slot, &entry) in history.iter_mut().zip(initial) {
            if let Seen::Meshtastic {
                sender,
                packet_id,
                highest_hop_limit,
            } = entry
            {
                *slot = Record {
                    sender,
                    id: packet_id,
                    highest: highest_hop_limit,
                    ..Default::default()
                };
            }
        }
        Self {
            routes: [(0, 0); 64],
            role,
            actor,
            channel,
            history,
        }
    }

    fn record(&mut self, sender: RadioId, id: u32, at: Tick) -> (bool, &mut Record) {
        let mut index = 0;
        let mut seen = false;
        for (i, record) in self.history.iter().enumerate() {
            if record.id == 0 || (record.sender == sender && record.id == id) {
                index = i;
                seen = record.id != 0;
                break;
            }
            if record.at_ms < self.history[index].at_ms {
                index = i;
            }
        }
        let record = &mut self.history[index];
        if !seen {
            *record = Record {
                sender,
                id,
                ..Default::default()
            };
        }
        record.at_ms = (at.0 / 1000).max(1);
        (seen, record)
    }
}

impl Protocol for Policy {
    fn step(&mut self, event: ProtocolEvent, ctx: &NodeContext) -> Vec<Action> {
        let packet = event.packet();
        if let Header::Direct(d) = packet.header
            && matches!(d.route, Route::Mt { .. })
        {
            return self.direct(event, d, ctx);
        }
        let drop = |rule| {
            vec![Action {
                packet,
                rule,
                op: Op::Drop,
            }]
        };
        let Header::Broadcast {
            sender,
            id,
            relay: via,
            start,
            left,
        } = packet.header
        else {
            return drop("mt.incompatible");
        };
        let actor = self.actor;
        let role = self.role;
        if id == 0
            || sender == 0
            || left > start
            || start != 3
            || packet.frame().is_err()
            || !matches!(role, Role::Client | Role::Router)
        {
            return drop("mt.invalid");
        }
        if packet.channel != self.channel {
            return drop("mt.channel");
        }
        let local = relay(actor);
        let outgoing = |left| Packet {
            header: Header::Broadcast {
                sender,
                id,
                relay: local,
                start,
                left,
            },
            ..packet
        };
        if matches!(event, ProtocolEvent::Create(_)) {
            if sender != actor {
                return drop("mt.invalid");
            }
            let (_, record) = self.record(sender, id, ctx.at);
            record.highest = start;
            record.ours = start;
            let cw = 3 + ctx.utilization.min(100) / 20;
            return vec![Action {
                packet: outgoing(start),
                rule: "mt.origin",
                op: Op::Queue(delay(0, 1 << cw, ctx.draw)),
            }];
        }
        let (seen, record) = self.record(sender, id, ctx.at);
        // The pin compares the entire packed byte, not just the low three bits.
        let upgraded = seen && (record.highest | (record.ours << 3)) < left;
        record.highest = record.highest.max(left);
        if via == local {
            record.ours = left;
        }
        let pending = match ctx.pending {
            Some(Header::Broadcast {
                sender: s,
                id: i,
                left,
                ..
            }) if (s, i) == (sender, id) => Some(left),
            _ => None,
        };
        let amend = upgraded && pending.is_some_and(|old| old < left);
        // NextHopRouter retries an overheard original only if no copy is
        // waiting. History still suppresses a second application delivery.
        let repeat = seen && left == start && pending.is_none();
        if seen && !amend && !repeat {
            if left == start {
                return drop("mt.repeat");
            }
            if pending.is_none() {
                return drop("mt.seen");
            }
            if role == Role::Router {
                return drop("mt.retain");
            }
            return vec![Action {
                packet,
                rule: "mt.cancel",
                op: Op::Cancel,
            }];
        }
        if sender == actor {
            return drop("mt.self");
        }
        let mut actions = vec![];
        if !seen {
            actions.push(Action {
                packet,
                rule: "mt.receive",
                op: Op::Deliver,
            });
        }
        if left > 0 {
            let cw = 3 + (ctx.snr_db.clamp(-20, 10) + 20) as u32 / 6;
            let (rule, timer) = if role == Role::Router {
                ("mt.router", delay(0, 2 * cw, ctx.draw))
            } else {
                ("mt.client", delay(16, 1 << cw, ctx.draw))
            };
            record.ours = left - 1;
            let (rule, op) = if amend {
                ("mt.upgrade", Op::Amend(timer))
            } else if repeat {
                ("mt.rebroadcast", Op::Queue(timer))
            } else {
                (rule, Op::Queue(timer))
            };
            actions.push(Action {
                packet: outgoing(left - 1),
                rule,
                op,
            });
        }
        actions
    }
}

impl Record {
    fn heard(&mut self, via: u8) {
        if !self.relays.contains(&via) {
            self.relays.rotate_right(1);
            self.relays[0] = via;
        }
    }
}

impl Policy {
    fn set_route(&mut self, to: RadioId, next: u8) {
        if let Some(slot) = self.routes.iter_mut().find(|e| e.0 == to || e.0 == 0) {
            *slot = (to, next);
        }
    }

    fn route(&self, to: RadioId) -> u8 {
        self.routes
            .iter()
            .find(|e| e.0 == to && e.1 != relay(self.actor))
            .map_or(0, |e| e.1)
    }

    fn reliable(&mut self, event: ProtocolEvent, mut d: Direct, ctx: &NodeContext) -> Vec<Action> {
        let input = event.packet();
        let local = relay(self.actor);
        let origin = d.from == self.actor;
        let Route::Mt { start, left, .. } = d.route else {
            return vec![];
        };
        let rule = match event {
            ProtocolEvent::DirectCreate(_, _, preference) => {
                if let Some(next) = preference {
                    self.set_route(d.to, next);
                }
                if self.route(d.to) == 0 {
                    "mt.direct.flood"
                } else {
                    "mt.direct.preferred"
                }
            }
            ProtocolEvent::LocalTimer(_, retry) if !d.will_retry(self.actor, retry) => {
                return vec![Action {
                    packet: input,
                    rule: "mt.direct.timeout",
                    op: Op::Timeout,
                }];
            }
            ProtocolEvent::LocalTimer(..) => {
                if origin {
                    d.attempt.0 += 1;
                }
                if !origin || d.attempt.0 == 2 {
                    self.set_route(d.to, 0);
                    "mt.direct.fallback"
                } else {
                    "mt.direct.retry"
                }
            }
            _ => return vec![],
        };
        let next = self.route(d.to);
        d.route = Route::Mt {
            relay: local,
            next,
            start,
            left,
        };
        let (seen, record) = self.record(d.from, d.id as u32, ctx.at);
        if !seen {
            record.next = next;
        }
        record.heard(local);
        record.ours = left;
        let packet = Packet {
            header: Header::Direct(d),
            ..input
        };
        let mut actions = vec![Action {
            packet,
            rule,
            op: Op::Queue(origin_delay(ctx)),
        }];
        if origin {
            actions.push(wait_for_ack(packet, ctx));
        }
        actions
    }

    fn direct(&mut self, event: ProtocolEvent, d: Direct, ctx: &NodeContext) -> Vec<Action> {
        let packet = event.packet();
        let action = |rule, op| Action { packet, rule, op };
        let Route::Mt {
            relay: via,
            next,
            start,
            left,
        } = d.route
        else {
            return vec![];
        };
        if d.id == 0
            || d.id > u64::from(u32::MAX)
            || d.attempt.0 > 2
            || left > start
            || start > 3
            || packet.frame().is_err()
        {
            return vec![action("mt.invalid", Op::Drop)];
        }
        if packet.channel != self.channel {
            return vec![action("mt.channel", Op::Drop)];
        }
        if matches!(
            event,
            ProtocolEvent::DirectCreate(..) | ProtocolEvent::LocalTimer(..)
        ) {
            return self.reliable(event, d, ctx);
        }
        let actor = self.actor;
        let local = relay(actor);
        let mut actions = vec![];
        let ack = d.body == Body::Ack;
        // Distinct ACK emissions for repeated data carry fresh packet IDs.
        let (mut seen, record) = self.record(d.from, d.id as u32, ctx.at);
        if ack && record.ack != Some(d.attempt) {
            seen = false;
            record.ack = Some(d.attempt);
        }
        if !seen {
            record.next = next;
        }
        let chosen = record.next == local;
        let fallback = seen
            && record.next != 0
            && !chosen
            && next == 0
            && record.relays.contains(&via)
            && !record.relays.contains(&local)
            && !record.relays.contains(&record.next);
        record.heard(via);
        if d.from == actor {
            return if !ack && ctx.awaiting {
                vec![action("mt.direct.implicit", Op::Implicit)]
            } else {
                vec![action("mt.direct.self", Op::Drop)]
            };
        }
        let repeated = seen && start > 0 && start == left;
        if seen && !fallback && !repeated {
            if ctx.awaiting {
                return vec![action("mt.direct.stop", Op::Stop)];
            }
            // Request and ACK share a logical ID. A forwarded duplicate
            // withdraws only the queued copy of this same wire packet.
            let matching = matches!(ctx.pending,Some(Header::Direct(queued))
                if queued.id==d.id && queued.from==d.from && queued.to==d.to
                    && queued.body==d.body && queued.attempt==d.attempt);
            return if matching && self.role == Role::Client && !chosen {
                vec![action("mt.direct.cancel", Op::Cancel)]
            } else {
                vec![action("mt.direct.seen", Op::Drop)]
            };
        }
        if ack {
            if let Some(original) = self
                .history
                .iter()
                .find(|r| r.sender == d.to && u64::from(r.id) == d.id)
                && original.relays.contains(&local)
                && (original.relays.contains(&via)
                    || (start > 0
                        && start == left
                        && original.relays.iter().all(|&v| v == 0 || v == local)))
            {
                self.set_route(d.from, via);
                actions.push(action("mt.direct.learn", Op::Learn));
            }
            if d.to == actor {
                actions.push(action("mt.direct.confirm", Op::Confirm));
                return actions;
            }
            actions.push(action("mt.direct.stop", Op::Stop));
        } else if d.to == actor {
            if !seen {
                actions.push(action("mt.direct.deliver", Op::Deliver));
            }
            if !fallback && ctx.pending.is_none() {
                let hops = if repeated {
                    0
                } else {
                    (start - left + 2).min(3)
                };
                let reply = Direct {
                    from: d.to,
                    to: d.from,
                    body: Body::Ack,
                    route: Route::Mt {
                        relay: local,
                        next: self.route(d.from),
                        start: hops,
                        left: hops,
                    },
                    ..d
                };
                let (_, record) = self.record(reply.from, d.id as u32, ctx.at);
                record.heard(local);
                record.ack = Some(d.attempt);
                actions.push(Action {
                    packet: Packet {
                        header: Header::Direct(reply),
                        bytes: 11,
                        ..packet
                    },
                    rule: "mt.direct.ack",
                    op: Op::Queue(origin_delay(ctx)),
                });
            }
            return actions;
        }
        if left == 0 || (next != 0 && next != local) || (!ack && ctx.pending.is_some()) {
            actions.push(action("mt.direct.skip", Op::Drop));
            return actions;
        }
        let preferred = if next == 0 { 0 } else { self.route(d.to) };
        let forwarded = Direct {
            route: Route::Mt {
                relay: local,
                next: preferred,
                start,
                left: left - 1,
            },
            ..d
        };
        let outgoing = Packet {
            header: Header::Direct(forwarded),
            ..packet
        };
        let role = self.role;
        let (_, record) = self.record(d.from, d.id as u32, ctx.at);
        record.heard(local);
        record.ours = left - 1;
        let cw = 3 + (ctx.snr_db.clamp(-20, 10) + 20) as u32 / 6;
        let timer = if role == Role::Router {
            delay(0, 2 * cw, ctx.draw)
        } else {
            delay(16, 1 << cw, ctx.draw)
        };
        actions.push(Action {
            packet: outgoing,
            rule: if fallback {
                "mt.direct.fallback_relay"
            } else {
                "mt.direct.relay"
            },
            op: Op::Queue(timer),
        });
        if !ack && preferred != 0 {
            actions.push(wait_for_ack(outgoing, ctx));
        }
        actions
    }
}

fn origin_delay(ctx: &NodeContext) -> Timer {
    delay(0, 1 << (3 + ctx.utilization.min(100) / 20), ctx.draw)
}

/// The pin extends other pending waits during locally originated traffic
/// and during reception. A superseded scheduler wakeup is inert.
pub(super) fn defer_alarms(
    actor: RadioId,
    alarms: &mut [Alarm],
    event: ProtocolEvent,
    cx: &mut Context<'_>,
) -> Result<(), SimError> {
    use crate::simulation::{Modem, profiles::RADIO, time_on_air_us};
    let packet = event.packet();
    if alarms.is_empty()
        || matches!(event, ProtocolEvent::LocalTimer(..))
        || !matches!(
            packet.header,
            Header::Broadcast { .. }
                | Header::Direct(Direct {
                    route: Route::Mt { .. },
                    ..
                })
        )
    {
        return Ok(());
    }
    let delay = time_on_air_us(&packet.frame()?, &Modem::Sx127x(RADIO))? / 1000 * 1000;
    for alarm in alarms {
        cx.checkpoint(1)?;
        if let Header::Direct(d) = alarm.packet.header
            && matches!(d.route, Route::Mt { .. })
        {
            alarm.at = alarm.at.checked_add(delay)?;
            cx.schedule(EventKey {
                actor,
                at: alarm.at,
                kind: Kind::Retry,
                transmission: d.id,
            })?;
        }
    }
    Ok(())
}

fn wait_for_ack(packet: Packet, ctx: &NodeContext) -> Action {
    use crate::simulation::{Modem, profiles::RADIO, time_on_air_us};
    let Ok(t) = packet
        .frame()
        .and_then(|f| time_on_air_us(&f, &Modem::Sx127x(RADIO)))
    else {
        return Action {
            packet,
            rule: "mt.invalid",
            op: Op::Drop,
        };
    };
    let cw = 3 + ctx.utilization.min(100) / 20;
    let ms = 2 * (t / 1000) + ((1u64 << cw) + 16 + 32) * 10 + 4500;
    Action {
        packet,
        rule: "mt.direct.wait",
        op: Op::Arm(ms * 1000, CompanionRetry::None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(left: u8) -> Packet {
        Packet {
            header: Header::Broadcast {
                sender: 4,
                id: 8,
                relay: 9,
                start: 3,
                left,
            },
            bytes: 4,
            channel: 1,
        }
    }

    #[test]
    fn simulation_flood_parity_role_is_the_only_change() {
        let mut remains = vec![];
        for role in [Role::Client, Role::Router] {
            let mut node = Policy::new(5, role, 1, &[]);
            let first = node.step(ProtocolEvent::Decoded(copy(3)), &NodeContext::default());
            assert_eq!(first[0].op, Op::Deliver);
            assert!(matches!(first[1].op, Op::Queue(_)));
            let duplicate = node.step(
                ProtocolEvent::Decoded(copy(2)),
                &NodeContext {
                    pending: Some(first[1].packet.header),
                    ..Default::default()
                },
            );
            assert_eq!(duplicate.len(), 1);
            remains.push(duplicate[0].op != Op::Cancel);
        }
        let [client_pending, router_pending] = remains[..] else {
            panic!()
        };
        assert!(!client_pending && router_pending);
    }

    #[test]
    fn simulation_flood_parity_packed_upgrade_and_exhaustion() {
        for (first, second, rule) in [
            (1, 2, "mt.upgrade"),
            (2, 3, "mt.repeat"),
            (1, 1, "mt.cancel"),
        ] {
            let mut node = Policy::new(5, Role::Client, 1, &[]);
            let original = node.step(ProtocolEvent::Decoded(copy(first)), &NodeContext::default());
            let duplicate = node.step(
                ProtocolEvent::Decoded(copy(second)),
                &NodeContext {
                    pending: Some(original[1].packet.header),
                    ..Default::default()
                },
            );
            assert_eq!(duplicate.len(), 1);
            assert_eq!(duplicate[0].rule, rule);
            if first == 1 && second == 2 {
                assert!(matches!(duplicate[0].op, Op::Amend(_)));
                assert!(matches!(
                    duplicate[0].packet.header,
                    Header::Broadcast {
                        left: 1,
                        start: 3,
                        relay: 5,
                        ..
                    }
                ));
            }
        }
        let mut node = Policy::new(5, Role::Router, 1, &[]);
        let exhausted = node.step(ProtocolEvent::Decoded(copy(0)), &NodeContext::default());
        assert_eq!(exhausted.len(), 1);
        assert_eq!(exhausted[0].op, Op::Deliver);
    }

    #[test]
    fn simulation_flood_parity_seeded_repeat() {
        for role in [Role::Client, Role::Router] {
            let mut policy = Policy::new(
                5,
                role,
                1,
                &[Seen::Meshtastic {
                    sender: 4,
                    packet_id: 8,
                    highest_hop_limit: 3,
                }],
            );
            let ctx = NodeContext {
                snr_db: 10,
                draw: 3,
                ..Default::default()
            };
            let repeated = ProtocolEvent::Decoded(copy(3));
            let actions = policy.step(repeated, &ctx);
            assert_eq!(actions.len(), 1);
            assert!(matches!(actions[0].op, Op::Queue(_)));
            assert!(matches!(
                actions[0].packet.header,
                Header::Broadcast {
                    sender: 4,
                    id: 8,
                    left: 2,
                    start: 3,
                    relay: 5
                }
            ));
            let queued = policy.step(
                repeated,
                &NodeContext {
                    pending: Some(actions[0].packet.header),
                    ..ctx
                },
            );
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].op, Op::Drop);
            assert_eq!(queued[0].rule, "mt.repeat");
        }
    }

    #[test]
    fn simulation_flood_parity_history_and_delay() {
        let mut node = Policy::new(
            5,
            Role::Client,
            1,
            &[Seen::Meshtastic {
                sender: 4,
                packet_id: 8,
                highest_hop_limit: 2,
            }],
        );
        assert_eq!(
            node.step(ProtocolEvent::Decoded(copy(2)), &NodeContext::default())[0].rule,
            "mt.seen"
        );
        let mut other = copy(2);
        if let Header::Broadcast { sender, .. } = &mut other.header {
            *sender = 6;
        }
        let result = node.step(
            ProtocolEvent::Decoded(other),
            &NodeContext {
                snr_db: -20,
                draw: 7,
                ..Default::default()
            },
        );
        assert_eq!(result[0].op, Op::Deliver);
        assert_eq!(
            result[1].op,
            Op::Queue(Timer {
                delay_us: 230_000,
                bounds_us: [160_000, 230_000],
                priority: 0
            })
        );
        let mut other = copy(3);
        other.channel = 2;
        assert_eq!(
            node.step(ProtocolEvent::Decoded(other), &NodeContext::default())[0].rule,
            "mt.channel"
        );
    }
}
