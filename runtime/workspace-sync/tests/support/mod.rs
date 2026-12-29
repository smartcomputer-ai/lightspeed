//! A machine in memory that behaves as the documentation of `folder/*` says, and
//! a workspace that it is connected to.

#![allow(dead_code, reason = "each test uses a part")]

pub mod machine;
pub mod world;

/// Whether a single random run is repeated to look at it.
pub fn trace() -> bool {
    static TRACE: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("SYNC_SEED").is_some());
    *TRACE
}

/// Small numbers from a seed.
#[derive(Clone)]
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % bound as u64) as usize
    }

    pub fn one_in(&mut self, bound: usize) -> bool {
        self.below(bound) == 0
    }

    /// Few names, so that files, folders and what is in them meet.
    pub fn path(&mut self) -> String {
        let depth = 1 + self.below(3);
        let names: Vec<&str> = (0..depth)
            .map(|_| ["a", "a-b", "b", "c"][self.below(4)])
            .collect();
        names.join("/")
    }

    pub fn content(&mut self) -> Vec<u8> {
        match self.below(10) {
            // Often the same, so that contents are found elsewhere.
            0..5 => vec![b'0' + self.below(5) as u8; 3],
            5..9 => format!("content {}", self.below(100_000)).into_bytes(),
            // Larger than a message.
            _ => {
                let byte = self.below(200) as u8;
                vec![byte; 200 + self.below(200)]
            }
        }
    }
}
