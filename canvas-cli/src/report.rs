//! The one place diagnostics are written. Results go to stdout through the writer a command is
//! given; everything meant for a human watching the run goes through here, to stderr.

use std::io::Write;

/// Writes diagnostics to a sink, stderr in the binary and a buffer in tests.
pub struct Reporter {
    sink: std::sync::Mutex<Box<dyn Write + Send>>,
}

impl Reporter {
    pub fn new(sink: Box<dyn Write + Send>) -> Self {
        Self { sink: std::sync::Mutex::new(sink) }
    }

    pub fn stderr() -> Self {
        Self::new(Box::new(std::io::stderr()))
    }

    /// A reporter that drops everything, for library callers that do not care.
    pub fn silent() -> Self {
        Self::new(Box::new(std::io::sink()))
    }

    pub fn warn(&self, message: &str) {
        self.line("warning", message);
    }

    pub fn note(&self, message: &str) {
        self.line("note", message);
    }

    pub fn error(&self, message: &str) {
        self.line("error", message);
    }

    fn line(&self, level: &str, message: &str) {
        // A poisoned lock only means another writer panicked mid-line; the sink is still usable.
        let mut sink = self.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Nowhere left to report a failing diagnostic channel (a closed stderr), so the result
        // is dropped on purpose.
        let _ = writeln!(sink, "canvas {level}: {message}");
    }
}
