//! The wall clock and randomness a store or command may use. They arrive from the entrypoint, so
//! tests run on a fixed clock and seeded entropy.

use std::sync::{Arc, Mutex, PoisonError};

use cel_core::{Clock, Entropy};

use super::types::Lineage;
use crate::error::Error;
use crate::system::{OsEntropy, SystemClock};

const TOKEN_BYTES: usize = 16;

#[derive(Clone)]
pub struct Services {
    clock: Arc<dyn Clock + Send + Sync>,
    entropy: Arc<Mutex<dyn Entropy + Send>>,
}

impl Services {
    pub fn new(clock: impl Clock + Send + Sync + 'static, entropy: impl Entropy + Send + 'static) -> Self {
        Self { clock: Arc::new(clock), entropy: Arc::new(Mutex::new(entropy)) }
    }

    /// The host's clock and the operating system's randomness. Fails like `SystemClock::new` and
    /// `OsEntropy::new`, so a host without either stops at startup.
    pub fn system() -> Result<Self, Error> {
        Ok(Self::new(SystemClock::new()?, OsEntropy::new()?))
    }

    /// Milliseconds since the Unix epoch.
    pub fn now_millis(&self) -> u64 {
        self.clock.now_millis()
    }

    /// A fresh lineage for a model that is being created.
    pub fn lineage(&self) -> Lineage {
        Lineage::from_entropy(&mut *self.entropy.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// A uniformly random word, for jittering retry pauses.
    pub(crate) fn random_u64(&self) -> u64 {
        let mut bytes = [0u8; 8];
        self.entropy.lock().unwrap_or_else(PoisonError::into_inner).fill(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    /// 32 lowercase hex digits nobody else draws: tells one holder of a lock from another.
    pub(crate) fn token(&self) -> String {
        let mut bytes = [0u8; TOKEN_BYTES];
        self.entropy.lock().unwrap_or_else(PoisonError::into_inner).fill(&mut bytes);
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}
