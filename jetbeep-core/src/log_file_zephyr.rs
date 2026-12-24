//! The device log file (`fs_log`, zephyr-libs).

use alloc::string::String;
use core::time::Duration;
use futures::channel::oneshot;

use crate::c_bindings::jb_error_t;
use crate::error::{self, Error};
use crate::workq::{submit, submit_bg};

/// How long `fs_log` may wait for queued log messages and for a flush already
/// in progress; the default of `CONFIG_JETBEEP_FS_LOG_FLUSH_TIMEOUT_MS`. The
/// file write itself is not bounded: callers that must not wait for long put
/// their own deadline on [`flush`].
const FLUSH_WAIT_MS: u32 = 2000;

unsafe extern "C" {
    fn fs_log_flush_pending(timeout_ms: u32) -> *const jb_error_t;
}

/// Writes every line logged so far from RAM to the log file.
///
/// Log lines sit in a RAM buffer until it fills; whatever is still there
/// when the screen loses power is lost. Call this before an action after
/// which the screen may be powered off, such as `bus::sleep()`.
///
/// The write runs on the background workqueue and the result is delivered
/// back on the main workqueue, so the caller is never blocked.
pub async fn flush() -> Result<(), Error> {
    let (sender, receiver) = oneshot::channel::<Result<(), Error>>();

    // SAFETY: the closure owns everything it touches; `fs_log_flush_pending`
    // is thread-safe and is not called from the logging thread.
    unsafe {
        submit_bg(Duration::from_millis(0), move |_| {
            let error = error::from_jb_error(fs_log_flush_pending(FLUSH_WAIT_MS));

            submit(Duration::from_millis(0), move |_| {
                let result = if error.code == 0 { Ok(()) } else { Err(error) };
                sender.send(result).ok();
            });
        });
    }

    // The sender is dropped without a result when the app is torn down while
    // the flush runs.
    receiver.await.unwrap_or_else(|_| {
        Err(Error {
            code: -1,
            message: String::from("log flush abandoned"),
        })
    })
}
