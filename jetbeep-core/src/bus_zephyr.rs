//! Async wrappers for poll_api FFI commands from zephyr-libs/bus_common/poll_api.

use core::time::Duration;
use alloc::boxed::Box;
use alloc::ffi::CString;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use core::ffi::{c_char, c_int, CStr};
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use futures::channel::oneshot;
use futures::stream::Stream;
use jkv;
pub use jkv::JkvValue;
use prost::Message;

use crate::error::Error;
use crate::{error, workq::submit};
use crate::c_bindings::*;
use crate::proto::DeviceSettings;
use crate::proto::bus::{
	LockStatus,
	PollBatteryGetInfoResponse,
	PollLockStatusesGetResponse,
	PollModemGetInfoResponse,
	PollServerRequestResponse,
	PollVersionInfoResponse,
};

pub type LockStatuses = alloc::vec::Vec<LockStatus>;
pub type ModemInfo = PollModemGetInfoResponse;
pub type BatteryInfo = PollBatteryGetInfoResponse;
pub type VersionInfo = PollVersionInfoResponse;

#[derive(Clone, PartialEq, Message)]
struct PollGetDeviceSettingsResponse {
	#[prost(message, optional, tag = "1")]
	pub settings: Option<DeviceSettings>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeypadKey {
	Digit(u8),
	Star,
	Hash,
	A,
	B,
	C,
	D,
}

impl KeypadKey {
	pub fn label(&self) -> &'static str {
		match self {
			Self::Digit(0) => "0",
			Self::Digit(1) => "1",
			Self::Digit(2) => "2",
			Self::Digit(3) => "3",
			Self::Digit(4) => "4",
			Self::Digit(5) => "5",
			Self::Digit(6) => "6",
			Self::Digit(7) => "7",
			Self::Digit(8) => "8",
			Self::Digit(9) => "9",
			Self::Digit(_) => "?",
			Self::Star => "*",
			Self::Hash => "#",
			Self::A => "A",
			Self::B => "B",
			Self::C => "C",
			Self::D => "D",
		}
	}
}

pub const SERVER_REQUEST_DEFAULT_REQUEST_TYPE: i32 = 0;
pub const SERVER_REQUEST_DEFAULT_TIMEOUT_MS: i32 = 30_000;
pub const SERVER_REQUEST_DEFAULT_SUCCESS_CODES: &[i32] = &[200, 201];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerRequestParams {
	pub request_type: i32,
	pub timeout_ms: i32,
	/// HTTP status codes treated as success; any other status code is
	/// returned as `Err` with the status code in `Error::code`.
	pub success_codes: &'static [i32],
}

impl Default for ServerRequestParams {
	fn default() -> Self {
		Self {
			request_type: SERVER_REQUEST_DEFAULT_REQUEST_TYPE,
			timeout_ms: SERVER_REQUEST_DEFAULT_TIMEOUT_MS,
			success_codes: SERVER_REQUEST_DEFAULT_SUCCESS_CODES,
		}
	}
}

/// Server response: HTTP `status_code` plus the `data` payload, matching the
/// backend envelope `{ "status_code": <int>, "data": {...} }`.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerResponse {
	pub status_code: i32,
	pub data: JkvValue,
}

/// Split the `{ status_code, data }` envelope into a [`ServerResponse`].
/// A payload without `status_code` is treated as a bare 200 response.
fn into_server_response(value: JkvValue, success_codes: &[i32]) -> Result<ServerResponse, Error> {
	let status_code = match value.get_key("status_code") {
		Some(JkvValue::Int(v)) => *v,
		_ => {
			return Ok(ServerResponse { status_code: 200, data: value });
		}
	};

	if !success_codes.contains(&status_code) {
		return Err(Error {
			code: status_code,
			message: format!("server request failed with status {}", status_code),
		});
	}

	let data = match value {
		JkvValue::Collection(entries) => entries
			.into_iter()
			.rev()
			.find_map(|(k, v)| matches!(&k, jkv::JkvKey::String(s) if s == "data").then_some(v))
			.unwrap_or(JkvValue::Collection(alloc::vec::Vec::new())),
		_ => JkvValue::Collection(alloc::vec::Vec::new()),
	};

	Ok(ServerResponse { status_code, data })
}

/* Accessed on Rust workq context (subscribe/unsubscribe from app task, send from scheduled workq task). */
static mut BARCODE_QUEUE: Option<VecDeque<String>> = None;
static mut BARCODE_WAKER: Option<Waker> = None;
static mut BARCODE_GEN: u64 = 0;
static mut BARCODE_ACTIVE_GEN: u64 = 0;
static mut KEYPAD_WAKER: Option<Waker> = None;
static mut KEYPAD_PENDING: Option<KeypadKey> = None;
static mut KEYPAD_GEN: u64 = 0;
static mut KEYPAD_ACTIVE_GEN: u64 = 0;

unsafe fn barcode_queue_pop_front() -> Option<String> {
	let queue_ptr = core::ptr::addr_of_mut!(BARCODE_QUEUE);
	if (*queue_ptr).is_none() {
		*queue_ptr = Some(VecDeque::new());
	}
	(*queue_ptr).as_mut().and_then(|q| q.pop_front())
}

unsafe fn barcode_queue_push_back(item: String) {
	let queue_ptr = core::ptr::addr_of_mut!(BARCODE_QUEUE);
	if (*queue_ptr).is_none() {
		*queue_ptr = Some(VecDeque::new());
	}
	if let Some(queue) = (*queue_ptr).as_mut() {
		queue.push_back(item);
	}
}

unsafe fn barcode_queue_reset() {
	let queue_ptr = core::ptr::addr_of_mut!(BARCODE_QUEUE);
	*queue_ptr = Some(VecDeque::new());
}

unsafe fn barcode_queue_clear() {
	let queue_ptr = core::ptr::addr_of_mut!(BARCODE_QUEUE);
	*queue_ptr = None;
}

unsafe fn barcode_waker_replace(waker: Waker) {
	let waker_ptr = core::ptr::addr_of_mut!(BARCODE_WAKER);
	*waker_ptr = Some(waker);
}

unsafe fn barcode_waker_wake_and_clear() {
	let waker_ptr = core::ptr::addr_of_mut!(BARCODE_WAKER);
	if let Some(waker) = (*waker_ptr).take() {
		waker.wake();
	}
}

unsafe fn keypad_waker_replace(waker: Waker) {
	let waker_ptr = core::ptr::addr_of_mut!(KEYPAD_WAKER);
	*waker_ptr = Some(waker);
}

unsafe fn keypad_waker_wake_and_clear() {
	let waker_ptr = core::ptr::addr_of_mut!(KEYPAD_WAKER);
	if let Some(waker) = (*waker_ptr).take() {
		waker.wake();
	}
}

fn keypad_key_from_button_type(button_type: i32) -> Option<KeypadKey> {
	match button_type {
		1 => Some(KeypadKey::Digit(1)),
		2 => Some(KeypadKey::Digit(2)),
		3 => Some(KeypadKey::Digit(3)),
		4 => Some(KeypadKey::Digit(4)),
		5 => Some(KeypadKey::Digit(5)),
		6 => Some(KeypadKey::Digit(6)),
		7 => Some(KeypadKey::Digit(7)),
		8 => Some(KeypadKey::Digit(8)),
		9 => Some(KeypadKey::Digit(9)),
		10 => Some(KeypadKey::Digit(0)),
		11 => Some(KeypadKey::Star),
		12 => Some(KeypadKey::Hash),
		101 => Some(KeypadKey::A),
		102 => Some(KeypadKey::B),
		103 => Some(KeypadKey::C),
		104 => Some(KeypadKey::D),
		_ => None,
	}
}

fn payload_from_parts(data: *const u8, size: usize) -> Option<alloc::vec::Vec<u8>> {
	if data.is_null() {
		if size == 0 {
			Some(alloc::vec::Vec::new())
		} else {
			None
		}
	} else {
		Some(unsafe { core::slice::from_raw_parts(data, size).to_vec() })
	}
}

pub struct BarcodeReceiver {
	generation: u64,
}

impl Stream for BarcodeReceiver {
	type Item = String;

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		unsafe {
			if self.generation != BARCODE_ACTIVE_GEN {
				return Poll::Ready(None);
			}

			if let Some(item) = barcode_queue_pop_front() {
				return Poll::Ready(Some(item));
			}

			barcode_waker_replace(cx.waker().clone());
			Poll::Pending
		}
	}
}

pub struct KeypadReceiver {
	generation: u64,
}

impl Stream for KeypadReceiver {
	type Item = KeypadKey;

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		unsafe {
			if self.generation != KEYPAD_ACTIVE_GEN {
				return Poll::Ready(None);
			}

			let pending_ptr = core::ptr::addr_of_mut!(KEYPAD_PENDING);
			if let Some(item) = (*pending_ptr).take() {
				return Poll::Ready(Some(item));
			}

			keypad_waker_replace(cx.waker().clone());
			Poll::Pending
		}
	}
}

/// A `poll_cmd_*` call that cannot enqueue its request (allocation failure,
/// oversized body) returns the error and never runs its completion callback.
/// Ignoring it leaks the sender handed over as `user_data` and leaves the
/// awaiting future pending forever: the request silently vanishes and the
/// caller notices only at its own timeout, if it has one. Report the enqueue
/// error through the sender instead.
///
/// # Safety
/// `user_data` must come from `Box::into_raw` of the sender passed to that
/// same call. On an enqueue error the callback was never registered (every
/// poll_api command fails before `jb_bus_poll_request_async` queues the
/// request), so the box is still owned here.
///
/// Returns whether the request was rejected.
unsafe fn reclaim_on_enqueue_error<T>(enqueued: *const jb_error_t, user_data: *mut oneshot::Sender<Result<T, Error>>) -> bool {
	// Errors are negative errno values; `SET_SUCCESS_CODE` may return any
	// non-negative code. The C layer never returns NULL, and without an error
	// to read the request has to be treated as queued.
	if enqueued.is_null() || unsafe { (*enqueued).code } >= 0 {
		return false;
	}
	let error = error::from_jb_error(enqueued);
	log::error!("poll command not enqueued: {}", error);
	let sender = unsafe { Box::from_raw(user_data) };
	sender.send(Err(error)).ok();
	true
}

/// Opens a lock asynchronously.
pub async fn lock_open(board_id: u32, lock_id: u32) -> Result<(), Error> {
	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_lock_open(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			board_id,
			lock_id,
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_simple(error: *const jb_error_t, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<(), Error>>) };
    let error = error::from_jb_error(error);

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			sender.send(Ok(())).ok();
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Gets lock statuses asynchronously.
pub async fn lock_statuses_get(board_id: u32) -> Result<LockStatuses, Error> {
	let (sender, receiver): (oneshot::Sender<Result<LockStatuses, Error>>, oneshot::Receiver<Result<LockStatuses, Error>>) = oneshot::channel();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_lock_statuses_get(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			board_id,
			Some(cb_lock_statuses),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_lock_statuses(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<LockStatuses, Error>>) };
    let error = error::from_jb_error(error);
	let payload = if error.code == 0 {
		payload_from_parts(data, size)
	} else {
		None
	};

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "lock_statuses_get response payload is invalid".to_string(),
					}))
					.ok();
				return;
			};

			match PollLockStatusesGetResponse::decode(payload.as_slice()) {
				Ok(response) => {
					let mut statuses = alloc::vec::Vec::with_capacity(response.statuses.len());
					for raw_status in response.statuses {
						match LockStatus::try_from(raw_status) {
							Ok(status) => statuses.push(status),
							Err(_) => {
								sender
									.send(Err(Error {
										code: -22,
										message: format!("invalid LockStatus value in response: {}", raw_status),
									}))
									.ok();
								return;
							}
						}
					}

					sender.send(Ok(statuses)).ok();
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollLockStatusesGetResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Sends a server request asynchronously.
pub async fn server_request(body: JkvValue) -> Result<ServerResponse, Error> {
	server_request_ex(body, ServerRequestParams::default()).await
}

/// Sends a server request asynchronously with explicit parameters.
///
/// Any failure (encode error, bus/transport error, bad payload, non-success
/// HTTP status) is also published to the journal as a server error event.
pub async fn server_request_ex(body: JkvValue, params: ServerRequestParams) -> Result<ServerResponse, Error> {
	let result = server_request_impl(body, params).await;
	if let Err(err) = &result {
		journal_publish_server_error(err);
	}
	result
}

/// Publishes a failed server request to the journal (EVENT_SERVER, level ERROR).
fn journal_publish_server_error(err: &Error) {
	let message = err.message.as_bytes();
	unsafe {
		rust_journal_publish_server_error(err.code, message.as_ptr(), message.len());
	}
}

async fn server_request_impl(body: JkvValue, params: ServerRequestParams) -> Result<ServerResponse, Error> {
	let encoded_body = jkv::encode_with_header(&body).map_err(|encode_err| Error {
		code: -22,
		message: format!("failed to encode server_request body as JKV: {}", encode_err),
	})?;

	let (sender, receiver) = oneshot::channel::<Result<JkvValue, Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_server_request(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			params.request_type,
			params.timeout_ms,
			encoded_body.as_ptr(),
			encoded_body.len(),
			Some(cb_server_request),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	let value = receiver.await.unwrap()?;
	into_server_response(value, params.success_codes)
}

unsafe extern "C" fn cb_server_request(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	/// Max accepted decompressed body size; must match SERVER_REQUEST_MAX_RAW_SIZE
	/// in nrf-locker's screen_bus server_request poll handler.
	const SERVER_REQUEST_MAX_RAW_SIZE: usize = 16384;

	unsafe extern "C" {
		/// LZ4 block decompression (linked in via LVGL's bundled lz4).
		fn LZ4_decompress_safe(source: *const c_char, dest: *mut c_char, compressed_size: c_int, max_decompressed_size: c_int) -> c_int;
	}

	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<JkvValue, Error>>) };
    let error = error::from_jb_error(error);
	let payload = if error.code == 0 {
		payload_from_parts(data, size)
	} else {
		None
	};

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "server_request response payload is invalid".to_string(),
					}))
					.ok();
				return;
			};

			match PollServerRequestResponse::decode(payload.as_slice()) {
				Ok(response) => {
					if response.error_code != 0 {
						sender
							.send(Err(Error {
								code: response.error_code,
								message: response.error_text,
							}))
							.ok();
						return;
					}

					let decompressed;
					let body: &[u8] = if response.compressed {
						let raw_size = response.uncompressed_size;
						if raw_size <= 0 || raw_size as usize > SERVER_REQUEST_MAX_RAW_SIZE {
							sender
								.send(Err(Error {
									code: -22,
									message: format!("invalid server_request uncompressed_size: {}", raw_size),
								}))
								.ok();
							return;
						}
						let mut buf = alloc::vec![0u8; raw_size as usize];
						let ret = unsafe {
							LZ4_decompress_safe(
								response.body.as_ptr() as *const c_char,
								buf.as_mut_ptr() as *mut c_char,
								response.body.len() as c_int,
								raw_size as c_int,
							)
						};
						if ret != raw_size as c_int {
							sender
								.send(Err(Error {
									code: -22,
									message: format!("failed to lz4-decompress server_request body: ret={} expected={}", ret, raw_size),
								}))
								.ok();
							return;
						}
						decompressed = buf;
						decompressed.as_slice()
					} else {
						response.body.as_slice()
					};

					match jkv::decode_with_header(body) {
						Ok(value) => {
							sender.send(Ok(value)).ok();
						}
						Err(decode_err) => {
							sender
								.send(Err(Error {
									code: -22,
									message: format!("failed to decode server_request response body as JKV: {}", decode_err),
								}))
								.ok();
						}
					}
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollServerRequestResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Starts barcode scanner asynchronously.
pub async fn barcode_scanner_start() -> Result<(), Error> {
	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_barcode_scanner_start(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

/// Stops barcode scanner asynchronously.
pub async fn barcode_scanner_stop() -> Result<(), Error> {
	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_barcode_scanner_stop(
			i2c_jb_bus_get_bus(i2c_jb_bus_get())    ,
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

/// Plays an audio file through the main board amplifier.
///
/// `path` is relative to the main board audio directory: `audio_play("test.wav", 0)` plays
/// `/lfs1/audio/test.wav`. Supported files are WAV, mono, 16 bit, IMA-ADPCM or PCM, 8..32 kHz.
/// `volume` is `1..=100`; `0` selects the default volume.
///
/// Resolves once playback has started; it does not wait for the file to finish. A new call
/// replaces the file that is playing. Errors: `-2` file not found, `-22` unsupported file or
/// invalid path, `-134` the board has no audio output.
pub async fn audio_play(path: &str, volume: u8) -> Result<(), Error> {
	let c_path = CString::new(path).map_err(|_| Error {
		code: -22,
		message: "bus::audio_play: path contains a NUL byte".to_string(),
	})?;
	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call; the C side copies the path
	// into the request before returning.
	unsafe {
		let enqueued = poll_cmd_audio_play(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			c_path.as_ptr(),
			volume as u32,
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

/// Stops the audio file that is playing, if any.
pub async fn audio_stop() -> Result<(), Error> {
	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_audio_stop(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" {
	/// Implemented in screen.git `app/src/backlight.c` (declared in `backlight.h`); clamps values
	/// above 100 itself.
	fn screen_backlight_set(percent: u8);
}

/// Sets the display backlight to `percent` (clamped to `0..=100`).
///
/// Synchronous with no error path, so it can be called straight from an LVGL callback. The
/// clamped value is stored for [`backlight_get`] before the C layer is called.
pub fn backlight_set(percent: u8) {
	let applied = crate::backlight_state::BACKLIGHT.set(percent);
	log::info!("bus::backlight_set({percent}) -> {applied}%");
	// SAFETY: `screen_backlight_set` is a plain C function taking a value argument and no
	// pointers (screen.git `app/src/backlight.c`). It is called on the workq/LVGL thread, like
	// `sleep()` does, and clamps to 100 itself.
	unsafe { screen_backlight_set(applied) };
}

/// Last value passed to [`backlight_set`] (already clamped), or `None` until the first call.
///
/// Firmware owns the backlight at boot, so core does not know the initial value.
pub fn backlight_get() -> Option<u8> {
	crate::backlight_state::BACKLIGHT.get()
}

/// Sends POLL_CMD_SLEEP to mainboard asynchronously.
///
/// Once the C bus layer has queued the request, turns the backlight off and
/// soft-kills the running app immediately. The shutdown
/// must NOT wait for the ack: the mainboard's sleep handler releases the
/// screen power reference and may stop polling (or cut power) before the
/// response is delivered, which would leave the app running with its timers
/// (e.g. the idle tick loop) alive. The RPC delivery itself is owned by the
/// C poll machinery and is unaffected by the Rust teardown; a late ack is
/// dropped by the generation gate together with this task.
pub async fn sleep() -> Result<(), Error> {
	unsafe extern "C" {
		fn rust_workq_request_shutdown();
	}

	let (sender, receiver) = oneshot::channel::<Result<(), Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	let rejected = unsafe {
		let enqueued = poll_cmd_sleep(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_simple),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data)
	};
	if rejected {
		// The mainboard never got the request: soft-killing the app now would
		// leave a dark, dead screen that nothing puts to sleep. Keep the app
		// and the backlight alive and hand the error to the caller.
		return receiver.await.unwrap_or(Ok(()));
	}

	unsafe { screen_backlight_set(0) };
	unsafe { rust_workq_request_shutdown() };

	// The queued shutdown cancels this task at its next suspension point, so
	// this await normally never resolves — it only completes if the ack wins
	// the race against the shutdown task.
	receiver.await.unwrap_or(Ok(()))
}

/// Subscribe to scanned barcode events.
///
/// Desktop-compatible semantics:
/// - each call creates a fresh receiver,
/// - the latest subscription replaces a previous one,
/// - `barcode_unsubscribe()` clears active sender.
pub fn barcode_subscribe() -> BarcodeReceiver {
	unsafe {
		BARCODE_GEN = BARCODE_GEN.wrapping_add(1);
		BARCODE_ACTIVE_GEN = BARCODE_GEN;
		barcode_queue_reset();
		barcode_waker_wake_and_clear();
	}
	BarcodeReceiver { generation: unsafe { BARCODE_ACTIVE_GEN } }
}

/// Unsubscribe from scanned barcode events.
pub fn barcode_unsubscribe() {
	unsafe {
		BARCODE_ACTIVE_GEN = 0;
		barcode_queue_clear();
		barcode_waker_wake_and_clear();
	}
}

pub fn keypad_subscribe() -> KeypadReceiver {
	unsafe {
		KEYPAD_GEN = KEYPAD_GEN.wrapping_add(1);
		KEYPAD_ACTIVE_GEN = KEYPAD_GEN;
		KEYPAD_PENDING = None;
		keypad_waker_wake_and_clear();
	}
	KeypadReceiver { generation: unsafe { KEYPAD_ACTIVE_GEN } }
}

pub fn keypad_unsubscribe() {
	unsafe {
		KEYPAD_ACTIVE_GEN = 0;
		KEYPAD_PENDING = None;
		keypad_waker_wake_and_clear();
	}
}

/// C entrypoint used by i2c_jb_bus scanned barcode handler.
#[unsafe(no_mangle)]
pub extern "C" fn rust_bus_barcode_emit(barcode: *const c_char) {
	if barcode.is_null() {
		return;
	}

	let barcode = unsafe { CStr::from_ptr(barcode) };
	let barcode = barcode.to_string_lossy().into_owned();

	submit(Duration::from_millis(0), move |_| {
		unsafe {
			if BARCODE_ACTIVE_GEN == 0 {
				return;
			}

			barcode_queue_push_back(barcode);
			barcode_waker_wake_and_clear();
		}
	});
}

/// C entrypoint used by i2c_jb_bus keypad event handler.
#[unsafe(no_mangle)]
pub extern "C" fn rust_bus_keypad_emit(button_type: i32, is_keypress: bool) {
	if !is_keypress {
		return;
	}

	let Some(key) = keypad_key_from_button_type(button_type) else {
		return;
	};

	submit(Duration::from_millis(0), move |_| {
		unsafe {
			if KEYPAD_ACTIVE_GEN == 0 {
				return;
			}

			let waker_ptr = core::ptr::addr_of_mut!(KEYPAD_WAKER);
			if let Some(waker) = (*waker_ptr).take() {
				KEYPAD_PENDING = Some(key);
				waker.wake();
			}
		}
	});
}

/// Gets modem info asynchronously.
pub async fn modem_get_info() -> Result<ModemInfo, Error> {
	let (sender, receiver) = oneshot::channel::<Result<ModemInfo, Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_modem_get_info(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_modem_info),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_modem_info(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<ModemInfo, Error>>) };
    let error = error::from_jb_error(error);
	let payload = if error.code == 0 {
		payload_from_parts(data, size)
	} else {
		None
	};

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "modem_get_info response payload is invalid".to_string(),
					}))
					.ok();
				return;
			};

			match PollModemGetInfoResponse::decode(payload.as_slice()) {
				Ok(response) => {
					sender.send(Ok(response)).ok();
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollModemGetInfoResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Gets battery info asynchronously.
pub async fn battery_get_info() -> Result<BatteryInfo, Error> {
	let (sender, receiver) = oneshot::channel::<Result<BatteryInfo, Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_battery_get_info(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_battery_info),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_battery_info(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<BatteryInfo, Error>>) };
    let error = error::from_jb_error(error);
	let payload = if error.code == 0 {
		payload_from_parts(data, size)
	} else {
		None
	};

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "battery_get_info response payload is invalid".to_string(),
					}))
					.ok();
				return;
			};

			match PollBatteryGetInfoResponse::decode(payload.as_slice()) {
				Ok(response) => {
					sender.send(Ok(response)).ok();
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollBatteryGetInfoResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Gets version info asynchronously.
pub async fn version_info() -> Result<VersionInfo, Error> {
	let (sender, receiver) = oneshot::channel::<Result<VersionInfo, Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_version_info(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_version_info),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_version_info(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<VersionInfo, Error>>) };
    let error = error::from_jb_error(error);
	let payload = if error.code == 0 {
		payload_from_parts(data, size)
	} else {
		None
	};

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "version_info response payload is invalid".to_string(),
					}))
					.ok();
				return;
			};

			match PollVersionInfoResponse::decode(payload.as_slice()) {
				Ok(response) => {
					sender.send(Ok(response)).ok();
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollVersionInfoResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}

/// Gets device settings asynchronously.
pub async fn get_device_settings() -> Result<DeviceSettings, Error> {
	crate::device_settings_cache::get().await
}

pub(crate) async fn fetch_device_settings() -> Result<DeviceSettings, Error> {
	let (sender, receiver) = oneshot::channel::<Result<DeviceSettings, Error>>();
	let user_data = Box::into_raw(Box::new(sender));
	// SAFETY: `user_data` is the sender boxed for this very call.
	unsafe {
		let enqueued = poll_cmd_get_device_settings(
			i2c_jb_bus_get_bus(i2c_jb_bus_get()),
			Some(cb_device_settings),
			user_data as *mut _,
		);
		reclaim_on_enqueue_error(enqueued, user_data);
	}
	receiver.await.unwrap()
}

unsafe extern "C" fn cb_device_settings(error: *const jb_error_t, data: *const u8, size: usize, user_data: *mut core::ffi::c_void) {
	let sender = unsafe { Box::from_raw(user_data as *mut oneshot::Sender<Result<DeviceSettings, Error>>) };
    let error = error::from_jb_error(error);
    let payload = if error.code == 0 {
        if data.is_null() || size == 0 {
            None
        } else {
            Some(unsafe { core::slice::from_raw_parts(data, size).to_vec() })
        }
    } else {
        None
    };

	submit(Duration::from_millis(0), move |_| {
		if error.code == 0 {
			let Some(payload) = payload else {
				sender
					.send(Err(Error {
						code: -22,
						message: "get_device_settings response payload is empty".to_string(),
					}))
					.ok();
				return;
			};

			match PollGetDeviceSettingsResponse::decode(payload.as_slice()) {
				Ok(response) => {
					if let Some(settings) = response.settings {
						sender.send(Ok(settings)).ok();
					} else {
						sender
							.send(Err(Error {
								code: -22,
								message: "PollGetDeviceSettingsResponse.settings is missing".to_string(),
							}))
							.ok();
					}
				}
				Err(decode_err) => {
					sender
						.send(Err(Error {
							code: -22,
							message: format!("failed to decode PollGetDeviceSettingsResponse protobuf: {}", decode_err),
						}))
						.ok();
				}
			}
		} else {
			sender.send(Err(error)).ok();
		}
	});
}
