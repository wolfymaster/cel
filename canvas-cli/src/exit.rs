//! Process exit codes of the `canvas` binary.

/// The command did what was asked and found nothing wrong.
pub const EXIT_OK: u8 = 0;
/// The command ran, and the repository has findings or fails validation.
pub const EXIT_FINDINGS: u8 = 1;
/// The command could not run: bad usage, a missing repository or a failing environment.
pub const EXIT_USAGE: u8 = 2;
