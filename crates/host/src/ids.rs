//! Production identifier source.

use crosscut_contracts::scope::IdSource;

/// Fresh 128-bit identifiers from the operating system's random number generator.
#[derive(Clone, Copy, Debug, Default)]
pub struct RandomIds;

impl IdSource for RandomIds {
    /// Panics only if the OS generator fails, which Windows documents as impossible for
    /// `ProcessPrng`.
    fn next_id(&self) -> u128 {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the OS random number generator failed");
        u128::from_le_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::RandomIds;
    use crosscut_contracts::scope::IdSource;
    use std::collections::HashSet;

    #[test]
    fn random_ids_do_not_repeat_across_a_thousand_draws() {
        let ids = RandomIds;
        let drawn: HashSet<u128> = (0..1000).map(|_| ids.next_id()).collect();
        assert_eq!(drawn.len(), 1000);
        assert!(!drawn.contains(&0));
    }
}
