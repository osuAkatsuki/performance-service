/// A set of ids with one bit for each, from the lowest bit of the first byte.
#[derive(Debug, PartialEq)]
pub struct IdSet(pub Vec<u8>);

impl IdSet {
    pub fn new(ids: &[i32]) -> Self {
        let mut set = Self(Vec::new());
        for &id in ids {
            set.toggle(id);
        }
        set
    }

    /// Adds the id, or removes it if it is in the set.
    pub fn toggle(&mut self, id: i32) {
        let id = id as usize;
        let byte = id / 8;
        if byte >= self.0.len() {
            self.0.resize(byte + 1, 0);
        }
        self.0[byte] ^= 1 << (id % 8);
    }

    pub fn ids(&self) -> Vec<i32> {
        self.difference(&Self(Vec::new()))
    }

    /// The ids that are in only one of the two sets.
    pub fn difference(&self, other: &Self) -> Vec<i32> {
        let byte = |set: &Self, i: usize| set.0.get(i).copied().unwrap_or(0);
        (0..self.0.len().max(other.0.len()))
            .flat_map(|i| {
                let changed = byte(self, i) ^ byte(other, i);
                (0..8)
                    .filter(move |bit| changed & (1 << bit) != 0)
                    .map(move |bit| (i * 8 + bit) as i32)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_ids_that_were_added_or_removed() {
        let mut seen = IdSet::new(&[999, 1001, 1008]);
        assert_eq!(seen.ids(), [999, 1001, 1008]);
        assert!(seen.difference(&IdSet::new(&[1008, 999, 1001])).is_empty());

        let now = IdSet::new(&[999, 1007, 1008, 170_000]);
        assert_eq!(seen.difference(&now), [1001, 1007, 170_000]);
        assert_eq!(now.difference(&seen), [1001, 1007, 170_000]);

        seen.toggle(1001);
        seen.toggle(170_000);
        assert_eq!(seen.difference(&now), [1007]);
    }
}
