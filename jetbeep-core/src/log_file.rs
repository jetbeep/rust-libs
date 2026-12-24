//! The device log file. On desktop the log goes straight to stderr, so there
//! is nothing to write out.

use crate::error::Error;

/// Writes every line logged so far to the log file. Nothing to do on desktop.
pub async fn flush() -> Result<(), Error> {
    Ok(())
}
