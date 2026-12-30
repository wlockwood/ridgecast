//! Addressed draws are independent of event order, dense indexes and scenario digest.
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Purpose {
    Access = 0,
    Fading = 1,
    Traffic = 2,
    Decoding = 3,
    Protocol = 4,
}

#[derive(Clone, Copy, Debug)]
pub struct DrawKey {
    pub actor: u64,
    pub packet: u64,
    pub attempt: u64,
    pub purpose: Purpose,
    pub index: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Draws {
    pub seed: u64,
    pub trial: u64,
    pub algorithm: &'static str,
}

impl Draws {
    pub fn new(seed: u64, trial: u64) -> Self {
        Self {
            seed,
            trial,
            algorithm: "ridgecast/draw/v1",
        }
    }

    /// SHA-256 over domain then seven big-endian u64s. Preserve v1 when adding streams.
    pub fn draw(self, key: DrawKey) -> u64 {
        let mut h = Sha256::new().chain_update(self.algorithm.as_bytes());
        for value in [
            self.seed,
            self.trial,
            key.actor,
            key.packet,
            key.attempt,
            key.purpose as u64,
            key.index,
        ] {
            h.update(value.to_be_bytes());
        }
        let bytes = h.finalize();
        let mut word = [0; 8];
        word.copy_from_slice(&bytes[..8]);
        u64::from_be_bytes(word)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulation_time_batches_draw_identity() {
        let streams = Draws::new(12, 1);
        let key = DrawKey {
            actor: 3,
            packet: 7,
            attempt: 2,
            purpose: Purpose::Access,
            index: 8,
        };
        let draw = streams.draw(key);
        // Independent SHA-256 vector, high 64 bits in network byte order.
        assert_eq!(draw, 0x15b0_f344_4125_3484);
        for other in [
            DrawKey { actor: 6, ..key },
            DrawKey { packet: 8, ..key },
            DrawKey { attempt: 3, ..key },
            DrawKey {
                purpose: Purpose::Fading,
                ..key
            },
            DrawKey {
                purpose: Purpose::Traffic,
                ..key
            },
            DrawKey {
                purpose: Purpose::Decoding,
                ..key
            },
            DrawKey { index: 9, ..key },
        ] {
            assert_ne!(draw, streams.draw(other));
        }
        assert_eq!(draw, streams.draw(key));
        assert_ne!(draw, Draws::new(13, 1).draw(key));
        assert_ne!(draw, Draws::new(12, 2).draw(key));
    }
}
