//! The wall clock and randomness a store or command may use. They arrive from the entrypoint, so
//! tests run on a fixed clock and seeded entropy.

use std::ffi::OsString;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cel_core::{Clock, Entropy};

use super::bucket::{Pause, ThreadPause};
use super::types::Lineage;
use crate::error::Error;
use crate::system::{OsEntropy, SystemClock};

const TOKEN_BYTES: usize = 16;

pub(crate) type EnvFn = dyn Fn(&str) -> Option<OsString> + Send + Sync;

#[derive(Clone)]
pub struct Services {
    clock: Arc<dyn Clock + Send + Sync>,
    entropy: Arc<Mutex<dyn Entropy + Send>>,
    env: Arc<EnvFn>,
    pause: Arc<dyn Pause>,
}

impl Services {
    /// The given clock and entropy, an environment with no variables in it and a pause that
    /// sleeps the thread. A caller that wants the process environment uses `system`; a test sets
    /// what it needs with `with_env` and `with_pause`.
    pub fn new(clock: impl Clock + Send + Sync + 'static, entropy: impl Entropy + Send + 'static) -> Self {
        Self {
            clock: Arc::new(clock),
            entropy: Arc::new(Mutex::new(entropy)),
            env: Arc::new(|_| None),
            pause: Arc::new(ThreadPause),
        }
    }

    /// The host's clock, the operating system's randomness and the process environment. Fails
    /// like `SystemClock::new` and `OsEntropy::new`, so a host without either stops at startup.
    pub fn system() -> Result<Self, Error> {
        Ok(Self::new(SystemClock::new()?, OsEntropy::new()?).with_env(|name| std::env::var_os(name)))
    }

    /// Replaces the environment lookup, which is where a store reads its credentials from.
    #[must_use]
    pub fn with_env(mut self, env: impl Fn(&str) -> Option<OsString> + Send + Sync + 'static) -> Self {
        self.env = Arc::new(env);
        self
    }

    /// Replaces how a store waits between two tries of a failed request.
    #[must_use]
    pub fn with_pause(mut self, pause: Arc<dyn Pause>) -> Self {
        self.pause = pause;
        self
    }

    /// The value of the environment variable `name`; `None` when it is unset.
    pub(crate) fn env(&self) -> &EnvFn {
        &*self.env
    }

    pub(crate) fn pause(&self) -> Arc<dyn Pause> {
        Arc::clone(&self.pause)
    }

    /// Milliseconds since the Unix epoch.
    pub fn now_millis(&self) -> u64 {
        self.clock.now_millis()
    }

    /// A fresh lineage for a model that is being created. Fails when the entropy source does.
    pub fn lineage(&self) -> Result<Lineage, Error> {
        Ok(Lineage::from_entropy(&mut *self.entropy.lock().unwrap_or_else(PoisonError::into_inner))?)
    }

    /// A uniformly random word, for jittering retry pauses. Fails when the entropy source does.
    pub(crate) fn random_u64(&self) -> Result<u64, Error> {
        let mut bytes = [0u8; 8];
        self.entropy.lock().unwrap_or_else(PoisonError::into_inner).fill(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// The pause after failed try `attempt` (from 0): `base * 2^attempt` capped at `cap`, then drawn
    /// uniformly from half of it to all of it. Fails when the entropy source does.
    pub(crate) fn backoff(&self, base: Duration, cap: Duration, attempt: u32) -> Result<Duration, Error> {
        let factor = 2u32.checked_pow(attempt).unwrap_or(u32::MAX);
        let ceiling = base.saturating_mul(factor).min(cap);
        let nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
        let floor = nanos / 2;
        let spread = nanos - floor;
        Ok(Duration::from_nanos(floor + self.random_u64()? % spread.saturating_add(1)))
    }

    /// 32 lowercase hex digits nobody else draws: tells one holder of a lock from another. Fails
    /// when the entropy source does.
    pub(crate) fn token(&self) -> Result<String, Error> {
        let mut bytes = [0u8; TOKEN_BYTES];
        self.entropy.lock().unwrap_or_else(PoisonError::into_inner).fill(&mut bytes)?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StoppedClock;

    impl Clock for StoppedClock {
        fn now_millis(&self) -> u64 {
            0
        }
    }

    struct BrokenEntropy;

    impl Entropy for BrokenEntropy {
        fn fill(&mut self, _: &mut [u8]) -> Result<(), cel_core::Error> {
            Err(cel_core::Error::EntropyUnavailable("gone".into()))
        }
    }

    #[test]
    fn test_services_report_a_failed_entropy_source() {
        let services = Services::new(StoppedClock, BrokenEntropy);
        let unavailable = |e: &Error| matches!(e, Error::Core(cel_core::Error::EntropyUnavailable(_)));
        assert!(services.lineage().is_err_and(|e| unavailable(&e)));
        assert!(services.token().is_err_and(|e| unavailable(&e)));
        assert!(services.random_u64().is_err_and(|e| unavailable(&e)));
    }
}
