//! A small seeded PRNG for fault injection, the simulator and randomized tests (§16.1). Not for keys: key
//! material and tokens come from `ring::rand::SystemRandom`.

use ring::rand::{SecureRandom, SystemRandom};

#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

#[allow(dead_code)] // The simulator and tests use the whole generator; fault injection a part.
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9e37_79b9_7f4a_7c15,
        }
    }

    /// Seeded from the system random source.
    pub fn from_system() -> Self {
        let mut seed = [0u8; 8];
        let _ = SystemRandom::new().fill(&mut seed);
        Self::new(u64::from_le_bytes(seed))
    }

    /// For tests: `label`'s seed in `RDX_DM_SEEDS`, a comma-separated list of `label=seed`, else `RDX_DM_SEED` (one
    /// seed for every label) when set, else a system seed. The seed is printed in the list's form, so the lines a
    /// failing test printed, joined by commas, replay each of its labels on its own seed.
    pub fn from_env(label: &str) -> Self {
        let listed = std::env::var("RDX_DM_SEEDS")
            .ok()
            .and_then(|list| Self::listed_seed(&list, label));
        let seed = listed
            .or_else(|| {
                std::env::var("RDX_DM_SEED")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .unwrap_or_else(|| Self::from_system().next_u64());
        eprintln!("{label}: RDX_DM_SEEDS={label}={seed}");
        Self::new(seed)
    }

    /// `label`'s seed in a `label=seed,...` list. An entry that cannot be read panics, so a replay never runs on
    /// another seed than the one it asked for.
    fn listed_seed(list: &str, label: &str) -> Option<u64> {
        let mut found = None;
        for entry in list
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            let seed = entry
                .rsplit_once('=')
                .and_then(|(name, seed)| Some((name.trim(), seed.trim().parse::<u64>().ok()?)));
            let Some((name, seed)) = seed else {
                panic!("RDX_DM_SEEDS: `{entry}` is not label=seed");
            };
            if name == label {
                found = Some(seed);
            }
        }
        found
    }

    /// splitmix64.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in 0..bound (bound > 0).
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn chance(&mut self, probability: f64) -> bool {
        self.unit() < probability
    }

    pub fn bytes(&mut self, length: usize) -> Vec<u8> {
        (0..length).map(|_| self.next_u64() as u8).collect()
    }

    /// One to four random edits: flip, set, insert, remove or truncate.
    pub fn mutate(&mut self, bytes: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            match self.below(5) {
                0 if !bytes.is_empty() => {
                    let at = self.below(bytes.len());
                    bytes[at] ^= 1 << self.below(8);
                }
                1 if !bytes.is_empty() => {
                    let at = self.below(bytes.len());
                    bytes[at] = self.next_u64() as u8;
                }
                2 => {
                    let at = self.below(bytes.len() + 1);
                    bytes.insert(at, self.next_u64() as u8);
                }
                3 if !bytes.is_empty() => {
                    let at = self.below(bytes.len());
                    bytes.remove(at);
                }
                _ => {
                    let keep = self.below(bytes.len() + 1);
                    bytes.truncate(keep);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Rng;

    #[test]
    fn same_seed_repeats_and_ranges_hold() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        for _ in 0..1000 {
            assert_eq!(a.next_u64(), b.next_u64());
            let unit = a.unit();
            assert!((0.0..1.0).contains(&unit));
            b.unit();
            assert!(a.below(3) < 3);
            b.below(3);
        }
        let mut bytes = vec![1, 2, 3];
        a.mutate(&mut bytes);
        assert!(bytes.len() <= 7);
    }

    /// A replay list gives each label its own seed, matched whole: a test's labels are often one another's prefixes
    /// (`name` and `name_frames`), and a label it does not list is left to `RDX_DM_SEED`.
    #[test]
    fn a_seed_list_gives_each_label_its_own_seed() {
        let list = "quality_x_frames=2, quality_x=1,";
        assert_eq!(Rng::listed_seed(list, "quality_x"), Some(1));
        assert_eq!(Rng::listed_seed(list, "quality_x_frames"), Some(2));
        assert_eq!(Rng::listed_seed(list, "quality_x_f"), None);
    }

    /// A list that cannot be read is refused rather than run on other seeds than the ones asked for.
    #[test]
    #[should_panic(expected = "RDX_DM_SEEDS")]
    fn a_seed_list_that_cannot_be_read_is_refused() {
        Rng::listed_seed("quality_x=1,quality_y=two", "quality_x");
    }
}
