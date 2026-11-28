use ulid::{ULID_LEN, Ulid};

use crate::error::Error;
use crate::schema::Id;

/// A ULID carries its timestamp in 48 bits (ULID spec); larger readings would be truncated.
const MAX_TIMESTAMP_MILLIS: u64 = (1 << 48) - 1;
/// The random part is 80 bits (ULID spec).
const ENTROPY_BYTES: usize = 10;

/// Wall-clock source, injected so id order and content are reproducible in tests.
pub trait Clock {
    /// Milliseconds since the Unix epoch.
    fn now_millis(&self) -> u64;
}

/// Randomness source, injected so tests can pin the random part.
pub trait Entropy {
    /// Overwrites every byte of `buf` with uniformly random data. Fails with
    /// `EntropyUnavailable` when the source cannot supply it; `buf` must not be used then.
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), Error>;
}

/// Hands out ULIDs that are strictly increasing within one generator: a repeated millisecond, or a
/// clock that stepped backwards, increments the previous random part instead of drawing a new one.
#[derive(Debug)]
pub struct IdGenerator<C, E> {
    clock: C,
    entropy: E,
    last: Option<Ulid>,
}

impl<C: Clock, E: Entropy> IdGenerator<C, E> {
    pub fn new(clock: C, entropy: E) -> Self {
        Self { clock, entropy, last: None }
    }

    /// Fails with `ClockOutOfRange` when the clock exceeds 48 bits, with `EntropyExhausted` when
    /// the previous random part is all ones and cannot be incremented within its millisecond, and
    /// with the entropy source's error when it cannot draw.
    #[expect(
        clippy::should_implement_trait,
        reason = "fallible and not an iterator: it yields one id per call, never ends"
    )]
    pub fn next(&mut self) -> Result<Id, Error> {
        let now = self.clock.now_millis();
        if now > MAX_TIMESTAMP_MILLIS {
            return Err(Error::ClockOutOfRange(now));
        }
        let next = match self.last {
            Some(previous) if now <= previous.timestamp_ms() => {
                previous.increment().map_err(|_| Error::EntropyExhausted(previous.timestamp_ms()))?
            }
            _ => {
                let mut bytes = [0u8; ENTROPY_BYTES];
                self.entropy.fill(&mut bytes)?;
                let random = bytes.iter().fold(0u128, |acc, byte| (acc << 8) | u128::from(*byte));
                Ulid::from_parts(now, random)
            }
        };
        self.last = Some(next);
        let mut buf = [0u8; ULID_LEN];
        Id::new(next.array_to_str(&mut buf).to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use proptest::prelude::*;

    use super::*;

    #[derive(Clone)]
    struct FakeClock(Rc<Cell<u64>>);

    impl Clock for FakeClock {
        fn now_millis(&self) -> u64 {
            self.0.get()
        }
    }

    /// Writes a counter into the leading byte and zeroes the rest, so each draw differs and the
    /// random part is never all ones.
    struct CountingEntropy(u8);

    impl Entropy for CountingEntropy {
        fn fill(&mut self, buf: &mut [u8]) -> Result<(), Error> {
            buf.fill(0);
            buf[0] = self.0;
            self.0 = self.0.wrapping_add(1);
            Ok(())
        }
    }

    struct FixedEntropy(u8);

    impl Entropy for FixedEntropy {
        fn fill(&mut self, buf: &mut [u8]) -> Result<(), Error> {
            buf.fill(self.0);
            Ok(())
        }
    }

    fn generator<E: Entropy>(start: u64, entropy: E) -> (IdGenerator<FakeClock, E>, Rc<Cell<u64>>) {
        let time = Rc::new(Cell::new(start));
        (IdGenerator::new(FakeClock(time.clone()), entropy), time)
    }

    fn next_str<C: Clock, E: Entropy>(generator: &mut IdGenerator<C, E>) -> String {
        generator.next().expect("id").as_str().to_owned()
    }

    struct BrokenEntropy;

    impl Entropy for BrokenEntropy {
        fn fill(&mut self, _: &mut [u8]) -> Result<(), Error> {
            Err(Error::EntropyUnavailable("gone".into()))
        }
    }

    #[test]
    fn test_next_reports_a_failed_entropy_source() {
        let (mut generator, _) = generator(1_469_918_176_385, BrokenEntropy);
        assert!(matches!(generator.next(), Err(Error::EntropyUnavailable(_))));
    }

    #[test]
    fn test_next_fixed_inputs_give_exact_ids() {
        let (mut generator, _) = generator(1_469_918_176_385, FixedEntropy(0));
        assert_eq!(next_str(&mut generator), "01ARYZ6S410000000000000000");
    }

    #[test]
    fn test_next_same_millisecond_increments_random_part() {
        let (mut generator, _) = generator(1_469_918_176_385, FixedEntropy(0));
        let ids: Vec<String> = (0..3).map(|_| next_str(&mut generator)).collect();
        assert_eq!(ids, ["01ARYZ6S410000000000000000", "01ARYZ6S410000000000000001", "01ARYZ6S410000000000000002"]);
    }

    #[test]
    fn test_next_separate_entropy_at_one_instant_never_collides() {
        let (mut first, _) = generator(1_469_918_176_385, CountingEntropy(0));
        let (mut second, _) = generator(1_469_918_176_385, CountingEntropy(1));
        assert_ne!(next_str(&mut first), next_str(&mut second));
    }

    #[test]
    fn test_next_later_millisecond_draws_fresh_entropy() {
        let (mut generator, time) = generator(1_469_918_176_385, CountingEntropy(0));
        let first = next_str(&mut generator);
        time.set(1_469_918_176_386);
        let second = next_str(&mut generator);
        assert_eq!(first, "01ARYZ6S410000000000000000");
        assert_eq!(second, "01ARYZ6S420400000000000000");
    }

    #[test]
    fn test_next_backwards_clock_stays_monotonic() {
        let (mut generator, time) = generator(1_469_918_176_385, FixedEntropy(0));
        let first = next_str(&mut generator);
        time.set(1_469_918_176_000);
        let second = next_str(&mut generator);
        assert_eq!(second, "01ARYZ6S410000000000000001");
        assert!(second > first);
    }

    #[test]
    fn test_next_exhausted_random_part_is_an_error() {
        let (mut generator, _) = generator(7, FixedEntropy(0xff));
        assert_eq!(next_str(&mut generator), "0000000007ZZZZZZZZZZZZZZZZ");
        assert_eq!(generator.next(), Err(Error::EntropyExhausted(7)));
    }

    #[test]
    fn test_next_clock_beyond_48_bits_is_an_error() {
        let (mut generator, _) = generator(MAX_TIMESTAMP_MILLIS + 1, FixedEntropy(0));
        assert_eq!(generator.next(), Err(Error::ClockOutOfRange(MAX_TIMESTAMP_MILLIS + 1)));
    }

    proptest! {
        #[test]
        fn test_next_generated_ids_are_sorted_and_unique(
            start in 0..MAX_TIMESTAMP_MILLIS / 2,
            steps in proptest::collection::vec(-3i64..=3, 1..64),
            seed in any::<u8>(),
        ) {
            let (mut generator, time) = generator(start, CountingEntropy(seed));
            let mut ids = Vec::new();
            for step in steps {
                time.set(time.get().saturating_add_signed(step));
                ids.push(next_str(&mut generator));
            }
            prop_assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }
}
