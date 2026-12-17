//! Deterministic operation choices for the host, frame and native UI fuzz
//! runners. Each round is independent so a failure needs just one seed.

pub struct Choices(u64);

impl Choices {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// `SplitMix64`. Fixed integer operations keep replays portable.
    pub fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((bits ^ (bits >> 31)) % limit as u64).expect("bounded by a usize")
    }
}

pub fn seeds() -> impl Iterator<Item = u64> {
    let setting = |key, default| match std::env::var(key) {
        Ok(text) => text.parse::<u64>().expect("numeric xtask fuzz setting"),
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => panic!("invalid {key}: {error}"),
    };
    let start = setting("DECK_FUZZ_SEED", 1);
    (0..setting("DECK_FUZZ_ROUNDS", 1)).map(move |offset| start.wrapping_add(offset))
}
