//! Lengths only. The modem adds preamble, physical header, FEC and CRC separately.
use super::{SimError, profiles::PacketClass};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodedFrame {
    pub app_bytes: u16,
    pub app_header_bytes: u16,
    pub routing_header_bytes: u16,
    pub path_bytes: u16,
    pub authentication_bytes: u16,
    pub padding_bytes: u16,
}

impl EncodedFrame {
    /// Encode each attempt from Message::payload_bytes and the current path.
    /// Layouts and byte budgets are pinned in fixtures/profiles/*.md.
    pub fn for_packet(
        packet: PacketClass,
        app_bytes: u16,
        path_bytes: u16,
    ) -> Result<Self, SimError> {
        match packet {
            PacketClass::GroupFlood if (1..=160).contains(&app_bytes) && path_bytes <= 63 => {
                let app_header_bytes = 5;
                let plaintext = app_bytes + app_header_bytes;
                Ok(Self {
                    app_bytes,
                    app_header_bytes,
                    routing_header_bytes: 3, // type, path count and opaque channel
                    path_bytes,
                    authentication_bytes: 2,
                    padding_bytes: plaintext.next_multiple_of(16) - plaintext,
                })
            }
            PacketClass::Broadcast if (1..=239).contains(&app_bytes) && path_bytes == 0 => {
                // The manifest supplies the already encoded Meshtastic application bytes.
                Ok(Self {
                    app_bytes,
                    routing_header_bytes: 16,
                    ..Default::default()
                })
            }
            _ => Err(SimError::InvalidInput(
                "Unsupported packet layout or length",
            )),
        }
    }

    pub fn payload_bytes(&self) -> Result<u8, SimError> {
        let bytes: u32 = [
            self.app_bytes,
            self.app_header_bytes,
            self.routing_header_bytes,
            self.path_bytes,
            self.authentication_bytes,
            self.padding_bytes,
        ]
        .into_iter()
        .map(u32::from)
        .sum();
        match bytes {
            1..=255 => Ok(bytes as u8),
            _ => Err(SimError::InvalidInput(
                "Expected 1–255 on-air payload bytes",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::{Modem, profiles::RADIO, time_on_air_us};
    use PacketClass::*;

    #[test]
    fn simulation_frame_recounts_each_forward() {
        let modem = Modem::Sx127x(RADIO);
        let origin = EncodedFrame::for_packet(GroupFlood, 8, 0).unwrap();
        assert_eq!(
            origin,
            EncodedFrame {
                app_bytes: 8,
                app_header_bytes: 5,
                routing_header_bytes: 3,
                path_bytes: 0,
                authentication_bytes: 2,
                padding_bytes: 3,
            }
        );
        for (path, bytes, us) in [(0, 21, 56_576), (1, 22, 56_576), (2, 23, 61_696)] {
            let frame = EncodedFrame::for_packet(GroupFlood, 8, path).unwrap();
            assert_eq!(frame.payload_bytes(), Ok(bytes));
            assert_eq!(time_on_air_us(&frame, &modem), Ok(us));
        }
        for (app, bytes) in [(11, 21), (12, 37), (160, 181)] {
            let frame = EncodedFrame::for_packet(GroupFlood, app, 0).unwrap();
            assert_eq!(frame.payload_bytes(), Ok(bytes));
        }
        let broadcast = EncodedFrame::for_packet(Broadcast, 4, 0).unwrap();
        assert_eq!(broadcast.routing_header_bytes, 16);
        assert_eq!(broadcast.payload_bytes(), Ok(20));
        assert_eq!(
            EncodedFrame::for_packet(Broadcast, 239, 0)
                .unwrap()
                .payload_bytes(),
            Ok(255)
        );
    }

    #[test]
    fn simulation_frame_rejects_invalid_lengths_and_unsupported_layouts() {
        assert!(EncodedFrame::for_packet(GroupFlood, 160, 63).is_ok());
        for (packet, app, path) in [
            (Direct, 1, 0),
            (Broadcast, 4, 1),
            (Broadcast, 240, 0),
            (GroupFlood, 0, 0),
            (GroupFlood, 161, 0),
            (GroupFlood, 8, 64),
            (GroupFlood, u16::MAX, 0),
        ] {
            assert!(EncodedFrame::for_packet(packet, app, path).is_err());
        }
        let overflow = EncodedFrame {
            app_bytes: u16::MAX,
            path_bytes: 2,
            ..Default::default()
        };
        assert!(overflow.payload_bytes().is_err());
    }
}
