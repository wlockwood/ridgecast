//! MeshCore 1.18.0. See fixtures/profiles/meshcore.md for the pinned symbols.
//! The hash is supplied, never reconstructed from plaintext or a node key.
use super::*;
use crate::simulation::{
    Modem,
    profiles::{RADIO, Role},
    scenario::Seen,
    time_on_air_us,
};

pub struct Policy {
    actor: RadioId,
    contacts: [(RadioId, Path); 64],
    expected: [(MessageId, AttemptId); 8],
    cursor: usize,
    role: Role,
    channel: u64,
    study_group_listener: bool,
    hash: u8,
    enabled: bool,
    wildcard: bool,
    seen: [(u64, u8); 160],
    next: usize,
}

impl Policy {
    pub fn new(role: Role, channel: u64, actor: RadioId, initial: &[Seen]) -> Self {
        let mut policy = Self {
            actor,
            contacts: [(0, Path::default()); 64],
            expected: [(0, AttemptId(0)); 8],
            cursor: 0,
            role,
            channel,
            study_group_listener: false,
            hash: actor as u8,
            enabled: true,
            wildcard: true,
            seen: [(0, 0); 160],
            next: 0,
        };
        for &entry in initial {
            if let Seen::MeshCore { hash } = entry {
                policy.remember(hash);
            }
        }
        policy
    }

    pub(super) fn with_study_group_listener(mut self, enabled: bool) -> Self {
        self.study_group_listener = enabled;
        self
    }

    fn remember(&mut self, hash: u64) {
        self.insert((hash, 0));
    }

    fn insert(&mut self, key: (u64, u8)) {
        self.seen[self.next] = key;
        self.next = (self.next + 1) % self.seen.len();
    }

    fn forward(&self, packet: &mut Packet, ctx: &NodeContext) -> (&'static str, Op) {
        if !self.enabled {
            return ("mc.disabled", Op::Drop);
        }
        if !self.wildcard {
            return ("mc.scope", Op::Drop);
        }
        let Header::Group { path, .. } = &mut packet.header else {
            return ("mc.invalid", Op::Drop);
        };
        if path.bytes().iter().filter(|&&b| b == self.hash).count() >= 4 {
            return ("mc.loop", Op::Drop);
        }
        // Six count bits bind before either 64-hop maximum or byte capacity.
        if path.append(self.hash).is_none() {
            return ("mc.full", Op::Drop);
        }
        let priority = path.count;
        let Ok(airtime) = packet
            .frame()
            .and_then(|f| time_on_air_us(&f, &Modem::Sx127x(RADIO)))
        else {
            return ("mc.invalid", Op::Drop);
        };
        let t = ctx
            .estimate_ms
            .unwrap_or(airtime / 1_000)
            .min(u32::MAX.into())
            / 2;
        let maximum = 5 * t;
        (
            "mc.forward",
            Op::Queue(Timer {
                priority,
                bounds_us: [0, maximum * 1_000],
                delay_us: (u64::from(ctx.draw) % (maximum + 1)) * 1_000,
            }),
        )
    }
}

impl Protocol for Policy {
    fn admitted(&mut self, packet: Packet) {
        let Header::Direct(d) = packet.header else {
            return;
        };
        if d.from != self.actor {
            return;
        }
        self.insert(identity(d));
        if d.body == Body::Data {
            if let Route::Core { path, flood: false } = d.route {
                self.learn(d.to, path);
            }
            self.expected[self.cursor] = (d.id, d.attempt);
            self.cursor = (self.cursor + 1) % self.expected.len();
        }
    }

    fn step(&mut self, event: ProtocolEvent, ctx: &NodeContext) -> Vec<Action> {
        let mut packet = event.packet();
        if let Header::Direct(d) = packet.header
            && let Route::Core { path, flood } = d.route
        {
            return self.direct(event, ctx, d, path, flood);
        }
        let Header::Group { hash, .. } = packet.header else {
            return vec![Action {
                packet,
                rule: "mc.incompatible",
                op: Op::Drop,
            }];
        };
        let (rule, op) = if hash == 0 || packet.frame().is_err() {
            ("mc.invalid", Op::Drop)
        } else if matches!(event, ProtocolEvent::Create(_)) {
            if packet.channel == self.channel {
                self.remember(hash);
                packet.header = Header::Group {
                    hash,
                    path: Path::default(),
                };
                (
                    "mc.origin",
                    Op::Queue(Timer {
                        priority: 1,
                        delay_us: 0,
                        bounds_us: [0, 0],
                    }),
                )
            } else {
                ("mc.invalid", Op::Drop)
            }
        } else if self.seen.contains(&(hash, 0)) {
            ("mc.seen", Op::Drop)
        } else {
            self.remember(hash);
            match self.role {
                Role::Companion if packet.channel == self.channel => ("mc.receive", Op::Deliver),
                Role::Companion => ("mc.channel", Op::Drop),
                Role::SimpleRepeater => {
                    let received = packet;
                    let (rule, op) = self.forward(&mut packet, ctx);
                    if self.study_group_listener && received.channel == self.channel {
                        return vec![
                            Action {
                                rule: "mc.receive",
                                packet: received,
                                op: Op::Deliver,
                            },
                            Action { rule, packet, op },
                        ];
                    }
                    (rule, op)
                }
                _ => ("mc.invalid", Op::Drop),
            }
        };
        vec![Action { rule, packet, op }]
    }
}
// Independent plain-text model. Opaque tags distinguish payload hashes from the
// application identity. A new companion attempt changes the encrypted payload.
fn identity(d: Direct) -> (MessageId, u8) {
    let tag = match d.body {
        Body::Data => 1,
        Body::Ack => 2,
        Body::PathReply(_) => 3,
        Body::Reciprocal(_) => 4,
    };
    (d.id, tag + 4 * d.attempt.0)
}

fn fixed(delay_us: u64, priority: u8) -> Op {
    Op::Queue(Timer {
        delay_us,
        priority,
        bounds_us: [delay_us; 2],
    })
}

impl Policy {
    fn contact(&self, peer: RadioId) -> Option<Path> {
        self.contacts.iter().find(|e| e.0 == peer).map(|e| e.1)
    }

    fn learn(&mut self, peer: RadioId, path: Path) {
        if let Some(entry) = self.contacts.iter_mut().find(|e| e.0 == peer || e.0 == 0) {
            *entry = (peer, path);
        }
    }

    fn direct(
        &mut self,
        event: ProtocolEvent,
        ctx: &NodeContext,
        mut d: Direct,
        mut path: Path,
        mut flood: bool,
    ) -> Vec<Action> {
        let input = event.packet();
        let drop = |rule| {
            vec![Action {
                packet: input,
                rule,
                op: Op::Drop,
            }]
        };
        if d.attempt.0 > 1 || d.id == 0 || input.frame().is_err() {
            return drop("mc.invalid");
        }
        match event {
            ProtocolEvent::DirectCreate(_, retry, _) | ProtocolEvent::LocalTimer(_, retry) => {
                if d.from != self.actor {
                    return drop("mc.invalid");
                }
                let rule = if matches!(event, ProtocolEvent::LocalTimer(..)) {
                    if !d.will_retry(self.actor, retry) {
                        return vec![Action {
                            packet: input,
                            rule: "mc.direct.timeout",
                            op: Op::Timeout,
                        }];
                    }
                    d.attempt = AttemptId(1);
                    if retry == CompanionRetry::Rediscover {
                        flood = true;
                        path = Path::default();
                    }
                    "mc.direct.app_retry"
                } else {
                    if flood && let Some(known) = self.contact(d.to) {
                        path = known;
                        flood = false;
                    }
                    if flood {
                        "mc.direct.discover"
                    } else {
                        "mc.direct.known"
                    }
                };
                d.route = Route::Core { path, flood };
                let packet = Packet {
                    header: Header::Direct(d),
                    ..input
                };
                // sendMessage estimates the empty-path datagram before sendDirect.
                let Ok(mut frame) = packet.frame() else {
                    return drop("mc.invalid");
                };
                frame.path_bytes = 0;
                let Ok(t) = time_on_air_us(&frame, &Modem::Sx127x(RADIO)) else {
                    return drop("mc.invalid");
                };
                let ms = t / 1000;
                let wait = 500
                    + if flood {
                        16 * ms
                    } else {
                        (ms * 6 + 250) * (u64::from(path.count) + 1)
                    };
                return vec![
                    Action {
                        packet,
                        rule,
                        op: fixed(0, u8::from(flood)),
                    },
                    Action {
                        packet,
                        rule: "mc.direct.wait",
                        op: Op::Arm(wait * 1000, retry),
                    },
                ];
            }
            _ => {}
        }
        // ACK checks can succeed early, before the remaining relay path is consumed.
        let early = d.body == Body::Ack && d.to == self.actor;
        if !flood
            && path.count > 0
            && !early
            && (self.role != Role::SimpleRepeater || path.hashes[0] != self.hash)
        {
            return drop("mc.direct.mismatch");
        }
        if self.seen.contains(&identity(d)) {
            return drop("mc.direct.seen");
        }
        self.insert(identity(d));
        let addressed_here = d.to == self.actor
            && self.channel == input.channel
            && (flood || path.count == 0 || early);
        if self.role == Role::SimpleRepeater && !addressed_here {
            if !self.enabled || (!flood && path.count == 0) {
                return drop("mc.direct.stop");
            }
            if flood {
                if !self.wildcard
                    || path.bytes().iter().filter(|&&h| h == self.hash).count() >= 4
                    || path.append(self.hash).is_none()
                {
                    return drop("mc.direct.limit");
                }
            } else {
                path.hashes.copy_within(1.., 0);
                path.count -= 1;
                path.hashes[usize::from(path.count)] = 0;
            }
            d.route = Route::Core { path, flood };
            let packet = Packet {
                header: Header::Direct(d),
                ..input
            };
            // Direct jitter is computed before removing the hash. Flood jitter
            // uses the appended packet, as in the group case.
            let estimate = if flood { packet } else { input };
            let Ok(t) = estimate
                .frame()
                .and_then(|f| time_on_air_us(&f, &Modem::Sx127x(RADIO)))
            else {
                return drop("mc.invalid");
            };
            let ms = t / 1000;
            let maximum = 5 * if flood { ms / 2 } else { ms * 3 / 10 };
            return vec![Action {
                packet,
                rule: if flood {
                    "mc.direct.flood"
                } else {
                    "mc.direct.consume"
                },
                op: Op::Queue(Timer {
                    delay_us: (u64::from(ctx.draw) % (maximum + 1)) * 1000,
                    bounds_us: [0, maximum * 1000],
                    priority: if flood { path.count } else { 0 },
                }),
            }];
        }
        if d.to != self.actor || self.channel != input.channel {
            return drop("mc.direct.other");
        }
        let mut actions = vec![];
        let reply = |body, via: Option<Path>, delay, rule| {
            let out = Direct {
                from: d.to,
                to: d.from,
                body,
                route: Route::Core {
                    path: via.unwrap_or_default(),
                    flood: via.is_none(),
                },
                ..d
            };
            let priority = match body {
                Body::PathReply(_) => 2,
                Body::Reciprocal(_) => 1,
                _ => u8::from(via.is_none()),
            };
            Action {
                packet: Packet {
                    header: Header::Direct(out),
                    ..input
                },
                rule,
                op: fixed(delay, priority),
            }
        };
        match d.body {
            Body::Data => {
                actions.push(Action {
                    packet: input,
                    rule: "mc.direct.deliver",
                    op: Op::Deliver,
                });
                actions.push(if flood {
                    reply(Body::PathReply(path), None, 200_000, "mc.direct.path_reply")
                } else {
                    reply(Body::Ack, self.contact(d.from), 200_000, "mc.direct.ack")
                });
            }
            Body::Ack | Body::PathReply(_) | Body::Reciprocal(_) => {
                if let Body::PathReply(learned) | Body::Reciprocal(learned) = d.body {
                    self.learn(d.from, learned);
                    actions.push(Action {
                        packet: input,
                        rule: "mc.direct.learn",
                        op: Op::Learn,
                    });
                }
                if !matches!(d.body, Body::Reciprocal(_)) {
                    let matched = self.expected.iter_mut().find(|e| **e == (d.id, d.attempt));
                    let ok = matched.is_some();
                    if let Some(slot) = matched {
                        slot.0 = 0;
                        actions.push(Action {
                            packet: input,
                            rule: "mc.direct.confirm",
                            op: Op::Confirm,
                        });
                    } else {
                        actions.push(Action {
                            packet: input,
                            rule: "mc.direct.unmatched",
                            op: Op::Drop,
                        });
                    }
                    if flood
                        && (ok || matches!(d.body, Body::PathReply(_)))
                        && let Some(via) = self.contact(d.from)
                    {
                        let delay = if d.body == Body::Ack {
                            3_000_000
                        } else {
                            500_000
                        };
                        actions.push(reply(
                            Body::Reciprocal(path),
                            Some(via),
                            delay,
                            if d.body == Body::Ack {
                                "mc.direct.repair"
                            } else {
                                "mc.direct.reciprocal"
                            },
                        ));
                    }
                }
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(hash: u64, hashes: &[u8]) -> Packet {
        let mut path = Path::default();
        for &byte in hashes {
            path.append(byte).unwrap();
        }
        Packet {
            header: Header::Group { hash, path },
            channel: 1,
            bytes: 8,
        }
    }

    #[test]
    fn simulation_flood_parity_path_and_permissions() {
        for (hashes, enabled, wildcard, expected) in [
            (&[42; 3][..], true, true, "mc.forward"),
            (&[42; 4], true, true, "mc.loop"),
            (&[10; 63], true, true, "mc.full"),
            (&[], false, true, "mc.disabled"),
            (&[], true, false, "mc.scope"),
        ] {
            let mut node = Policy::new(Role::SimpleRepeater, 1, 42, &[]);
            node.enabled = enabled;
            node.wildcard = wildcard;
            let result = node.step(
                ProtocolEvent::Decoded(packet(7, hashes)),
                &NodeContext::default(),
            );
            assert_eq!(result[0].rule, expected);
            assert_eq!(
                matches!(result[0].op, Op::Queue(_)),
                expected == "mc.forward"
            );
            assert_eq!(
                node.step(
                    ProtocolEvent::Decoded(packet(7, &[])),
                    &NodeContext::default()
                )[0]
                .rule,
                "mc.seen"
            );
        }
    }

    #[test]
    fn simulation_flood_parity_capacity_expiry_no_refresh_or_ttl() {
        let seen: Vec<_> = (1..=160).map(|hash| Seen::MeshCore { hash }).collect();
        let mut node = Policy::new(Role::Companion, 1, 0, &seen);
        for (hash, rule) in [
            (1, "mc.seen"),
            (161, "mc.receive"),
            (1, "mc.receive"),
            (2, "mc.receive"),
        ] {
            assert_eq!(
                node.step(
                    ProtocolEvent::Decoded(packet(hash, &[42])),
                    &NodeContext {
                        at: Tick(600_000_000),
                        ..Default::default()
                    }
                )[0]
                .rule,
                rule
            );
        }
        let mut other = packet(166, &[]);
        other.channel = 2;
        for (p, reason) in [(other, "mc.channel"), (packet(166, &[]), "mc.seen")] {
            assert_eq!(
                node.step(ProtocolEvent::Decoded(p), &NodeContext::default())[0].rule,
                reason
            );
        }
    }

    #[test]
    fn simulation_flood_parity_delay_uses_forwarded_airtime() {
        let mut node = Policy::new(Role::SimpleRepeater, 1, 42, &[]);
        // 22 -> 23 bytes crosses an FEC block boundary at SF7 (61,696 us).
        let result = node.step(
            ProtocolEvent::Decoded(packet(7, &[33])),
            &NodeContext {
                draw: 302,
                ..Default::default()
            },
        );
        assert_eq!(result[0].packet, packet(7, &[33, 42]));
        assert_eq!(
            result[0].op,
            Op::Queue(Timer {
                priority: 2,
                delay_us: 0,
                bounds_us: [0, 150_000]
            })
        );
    }
}
