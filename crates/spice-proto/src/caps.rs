//! Capability bit numbers and a small bitset helper.

/// A capability set as transmitted on the wire (array of u32 words).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caps(Vec<u32>);

impl Caps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_words(words: Vec<u32>) -> Self {
        Self(words)
    }

    pub fn with(bits: &[u32]) -> Self {
        let mut c = Self::new();
        for &b in bits {
            c.set(b);
        }
        c
    }

    pub fn set(&mut self, bit: u32) {
        let word = (bit / 32) as usize;
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (bit % 32);
    }

    pub fn has(&self, bit: u32) -> bool {
        self.0.get((bit / 32) as usize).is_some_and(|w| w & (1 << (bit % 32)) != 0)
    }

    pub fn words(&self) -> &[u32] {
        &self.0
    }
}

/// `SPICE_COMMON_CAP_*`
pub mod common {
    pub const PROTOCOL_AUTH_SELECTION: u32 = 0;
    pub const AUTH_SPICE: u32 = 1;
    pub const AUTH_SASL: u32 = 2;
    pub const MINI_HEADER: u32 = 3;
}

/// `SPICE_MAIN_CAP_*`
pub mod main {
    pub const SEMI_SEAMLESS_MIGRATE: u32 = 0;
    pub const NAME_AND_UUID: u32 = 1;
    pub const AGENT_CONNECTED_TOKENS: u32 = 2;
    pub const SEAMLESS_MIGRATE: u32 = 3;
}

/// `SPICE_DISPLAY_CAP_*`
pub mod display {
    pub const SIZED_STREAM: u32 = 0;
    pub const MONITORS_CONFIG: u32 = 1;
    pub const COMPOSITE: u32 = 2;
    pub const A8_SURFACE: u32 = 3;
    pub const STREAM_REPORT: u32 = 4;
    pub const LZ4_COMPRESSION: u32 = 5;
    pub const PREF_COMPRESSION: u32 = 6;
    pub const GL_SCANOUT: u32 = 7;
    pub const MULTI_CODEC: u32 = 8;
    pub const CODEC_MJPEG: u32 = 9;
}

/// `SPICE_INPUTS_CAP_*`
pub mod inputs {
    pub const KEY_SCANCODE: u32 = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits() {
        let c = Caps::with(&[0, 3, 33]);
        assert_eq!(c.words(), &[0b1001, 0b10]);
        assert!(c.has(33) && c.has(3) && !c.has(1) && !c.has(64));
    }
}
