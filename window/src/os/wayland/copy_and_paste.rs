use anyhow::{anyhow, bail};
use nix::fcntl::OFlag;
use smithay_client_toolkit as toolkit;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use toolkit::data_device_manager::data_offer::SelectionOffer;
use toolkit::data_device_manager::{ReadPipe, WritePipe};
use toolkit::primary_selection::device::PrimarySelectionDeviceHandler;
use toolkit::primary_selection::selection::PrimarySelectionSourceHandler;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1;

use crate::{Clipboard, ConnectionOps};

use super::data_device::TEXT_MIME_TYPE;
use super::state::WaylandState;

/// Shared slot where background clipboard-writer threads record their most
/// recent failure so the next `get_clipboard_data` call can surface it to the
/// user instead of silently returning an empty read. One slot per clipboard
/// kind — a failed primary-selection write must not be reported against the
/// next regular clipboard paste (and vice versa), otherwise the user sees a
/// spurious error for an unrelated operation and the real read is suppressed.
///
/// The slots themselves live on `WaylandState` because the
/// `copy_paste_source` / `primary_selection_source` they report against are
/// global to the connection: a failure is a property of the clipboard, not
/// of whichever window happens to be focused at paste time.
pub(super) type LastWriterError = Arc<Mutex<Option<String>>>;

#[derive(Default)]
pub struct CopyAndPaste {
    data_offer: Option<SelectionOffer>,
}

impl std::fmt::Debug for CopyAndPaste {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        fmt.debug_struct("CopyAndPaste")
            .field("data_offer", &self.data_offer.is_some())
            .finish()
    }
}

impl CopyAndPaste {
    pub(super) fn create() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Default::default()))
    }

    pub(super) fn get_clipboard_data(&mut self, clipboard: Clipboard) -> anyhow::Result<ReadPipe> {
        let conn = crate::Connection::get().unwrap().wayland();

        // Snapshot the per-kind error slot up front (cloning the Arc is cheap)
        // so we can both check it now and, on the same-client path, hand it to
        // the writer thread without holding any wayland_state borrow later.
        //
        // The slot lives on `WaylandState` rather than `CopyAndPaste` because
        // the underlying source is global to the connection — a writer failure
        // attributed to the wrong (per-window) slot would be silently lost on
        // the next paste in a different window and spuriously replayed on a
        // window that never initiated the copy.
        let error_slot = {
            let ws = conn.wayland_state.try_borrow().map_err(|e| {
                anyhow!("internal error: clipboard read re-entered wayland_state: {}", e)
            })?;
            match clipboard {
                Clipboard::PrimarySelection => ws.last_primary_error.clone(),
                _ => ws.last_clipboard_error.clone(),
            }
        };

        // Surface any failure from a prior background writer thread for the
        // *same* clipboard kind so the user learns about it instead of silently
        // receiving truncated/empty data. Keyed per-kind so a primary-selection
        // failure does not poison the next regular clipboard paste.
        if let Some(err) = lock_last_error(&error_slot).take() {
            bail!(
                "a previous copy operation's background writer failed; \
                 please copy again: {}",
                err
            );
        }

        if let Clipboard::PrimarySelection = clipboard {
            // Read both the compositor offer and the cached same-client source under
            // a single borrow, then drop it before any Wayland I/O. Holding
            // `wayland_state.borrow()` across any code path that may re-enter
            // `WaylandState` (SCTK callbacks, event dispatch, future internal changes
            // in `offer.receive()`) would panic with `BorrowMutError`. Scoping the
            // borrow here keeps the invariant local and obvious.
            enum Primary {
                Offer(toolkit::primary_selection::offer::PrimarySelectionOffer),
                Cached(String),
            }
            let source = {
                // `try_borrow` turns a re-entrant access (which would otherwise
                // panic with `BorrowError` deep in the stack) into a localized
                // error that points at the offending call site. This should
                // not happen today but guards against a future regression
                // where `get_clipboard_data` is called from a callback that
                // already holds the borrow.
                let ws = conn.wayland_state.try_borrow().map_err(|e| {
                    anyhow!(
                        "internal error: primary selection read re-entered wayland_state: {}",
                        e
                    )
                })?;
                let device = ws
                    .primary_selection_device
                    .as_ref()
                    .ok_or_else(|| anyhow!("no primary selection device"))?;
                if let Some(offer) = device.data().selection_offer() {
                    Primary::Offer(offer)
                } else if let Some((_, text)) = ws.primary_selection_source.as_ref() {
                    // Same-client fallback: when WezTerm owns the primary selection and
                    // another WezTerm window pastes, SCTK reports a null offer (the
                    // compositor sent one) and we serve the cached text directly.
                    Primary::Cached(text.clone())
                } else {
                    bail!(
                        "primary selection paste failed: no data available \
                         (selection may be empty or the source application may have exited)"
                    );
                }
            };
            return match source {
                Primary::Offer(offer) => Ok(offer.receive(TEXT_MIME_TYPE.to_string())?),
                Primary::Cached(data) => {
                    serve_same_client("primary selection", data, error_slot)
                }
            };
        }

        // Regular clipboard: use the cached selection offer stored when the compositor
        // last signalled a selection event via DataDeviceHandler::selection.
        //
        // On this happy path we do not hold any `wayland_state` borrow across
        // `offer.receive()`, so SCTK re-entrancy cannot trigger a
        // `BorrowMutError`. (The same-client fallback below does take a
        // short-lived `try_borrow` but drops it before any I/O.) The outer
        // `CopyAndPaste` mutex is held for the duration of this call, but
        // `offer.receive()` only performs Wayland I/O and does not re-enter
        // `CopyAndPaste`, so no deadlock is possible.
        if let Some(offer) = self.data_offer.as_ref() {
            return Ok(offer.receive(TEXT_MIME_TYPE.to_string())?);
        }

        // Same-client fallback: when WezTerm owns the clipboard and another WezTerm
        // window is focused, the compositor sends wl_data_device.selection with a null
        // offer, because clients are expected to serve their own clipboard data. In
        // that case `data_offer` is None (DataDeviceHandler::selection cleared it on
        // the null offer), and we serve the cached clipboard text through a local
        // pipe so the existing ReadPipe-based paste path is unchanged.
        let data = conn
            .wayland_state
            .try_borrow()
            .map_err(|e| {
                anyhow!("internal error: regular clipboard read re-entered wayland_state: {}", e)
            })?
            .copy_paste_source
            .as_ref()
            .map(|(_, text)| text.clone());

        if let Some(data) = data {
            return serve_same_client("clipboard", data, error_slot);
        }

        bail!(
            "clipboard paste failed: no clipboard data available \
             (clipboard may be empty or the source application may have exited)"
        )
    }

    pub(super) fn set_clipboard_data(&mut self, clipboard: Clipboard, data: String) {
        // A fresh copy invalidates any cached external `data_offer` — pasting
        // right after this call must read the just-copied text, not whatever
        // external app owned the selection before. Without this clear, there
        // is a race window until the compositor sends the new selection event
        // where a same-window paste would read from the stale external offer.
        //
        // Clearing `data_offer` happens before we touch `wayland_state` so the
        // outer `CopyAndPaste` mutex — already held by the caller — cannot
        // interact with the re-entrancy check below.
        self.data_offer = None;

        let conn = crate::Connection::get().unwrap().wayland();
        let qh = conn.event_queue.borrow().handle();
        // Match the defensive `try_borrow` pattern used in `get_clipboard_data`:
        // a re-entrant write (e.g. from a callback already holding the borrow)
        // would otherwise panic deep in the stack with `BorrowMutError`. A
        // failed copy is recoverable; a GUI panic is not.
        let mut wayland_state = match conn.wayland_state.try_borrow_mut() {
            Ok(ws) => ws,
            Err(e) => {
                log::error!(
                    "set_clipboard_data: wayland_state already borrowed — \
                     dropping copy to avoid panic: {}",
                    e
                );
                return;
            }
        };
        let last_serial = *wayland_state.last_serial.borrow();

        // Replacing the payload invalidates any pending failure that was
        // recorded against the *previous* payload — surfacing it on the next
        // paste would blame the user's fresh copy for an unrelated stale
        // failure.
        //
        // We swap in a *fresh* `Arc<Mutex<None>>` rather than clearing the
        // existing one so that a still-running writer from the previous
        // payload (which captured the old Arc at spawn time) cannot deposit
        // its failure into the new payload's slot. The stale writer ends up
        // writing into an Arc nobody will ever read; `get_clipboard_data`
        // reads whichever Arc is currently installed on `WaylandState`.
        match clipboard {
            Clipboard::PrimarySelection => {
                wayland_state.last_primary_error = Arc::new(Mutex::new(None));
            }
            _ => {
                wayland_state.last_clipboard_error = Arc::new(Mutex::new(None));
            }
        }

        let primary_selection = if let Clipboard::PrimarySelection = clipboard {
            wayland_state.primary_selection_device.as_ref()
        } else {
            None
        };

        match primary_selection {
            Some(primary_selection) => {
                // `primary_selection_device` and `primary_selection_manager`
                // are populated together when the compositor advertises
                // primary-selection support, so reaching here with a device
                // but no manager would be a bug. Handle it gracefully anyway
                // rather than panicking in a GUI thread.
                let Some(manager) = wayland_state.primary_selection_manager.as_ref() else {
                    log::error!(
                        "set_clipboard_data: primary_selection_device present but \
                         primary_selection_manager is None — dropping copy"
                    );
                    return;
                };
                let source = manager.create_selection_source(&qh, [TEXT_MIME_TYPE]);
                source.set_selection(&primary_selection, last_serial);
                wayland_state
                    .primary_selection_source
                    .replace((source, data));
            }
            None => {
                if let Clipboard::PrimarySelection = clipboard {
                    log::warn!(
                        "primary selection requested but compositor offers no \
                         primary selection device; falling back to regular clipboard"
                    );
                }
                let data_device = &wayland_state.data_device;
                let source = wayland_state
                    .data_device_manager_state
                    .create_copy_paste_source(&qh, vec![TEXT_MIME_TYPE]);
                source.set_selection(data_device.as_ref().unwrap(), last_serial);
                wayland_state.copy_paste_source.replace((source, data));
            }
        }
    }

    pub(super) fn confirm_selection(&mut self, offer: SelectionOffer) {
        self.data_offer.replace(offer);
    }

    pub(super) fn clear_selection(&mut self) {
        self.data_offer = None;
    }
}

impl WaylandState {
    pub(super) fn resolve_copy_and_paste(&mut self) -> Option<Arc<Mutex<CopyAndPaste>>> {
        let active_surface_id = self.active_surface_id.borrow();
        let active_surface_id = active_surface_id.as_ref()?;
        let pending = self.surface_to_pending.get(&active_surface_id)?;
        Some(Arc::clone(&pending.lock().unwrap().copy_and_paste))
    }
}

/// Maximum concurrent background clipboard-writer threads. A stalled reader
/// is dropped within `POLL_ITERATION_TIMEOUT_MS` and a slow-trickle reader is
/// bounded by `TOTAL_TRANSFER_DEADLINE`, so each slot is held for at most a
/// few tens of seconds. The cap bounds worst-case thread/FD usage from rapid
/// or hostile paste targets.
const MAX_CONCURRENT_WRITERS: usize = 16;
static ACTIVE_WRITERS: AtomicUsize = AtomicUsize::new(0);

/// RAII guard for the `ACTIVE_WRITERS` counter so that the increment/decrement
/// invariant is local and survives any future early-return, panic, or refactor.
struct ActiveWriterGuard;

impl ActiveWriterGuard {
    fn acquire() -> Result<Self, usize> {
        // CAS loop rather than fetch_add+conditional_sub so we never
        // transiently exceed the cap, which a concurrent observer could
        // spuriously refuse on. (Note: this does not retry when the cap is
        // actually full — a writer about to `Drop` and free a slot can still
        // cause a legitimate refusal here.)
        let mut active = ACTIVE_WRITERS.load(Ordering::Acquire);
        loop {
            if active >= MAX_CONCURRENT_WRITERS {
                return Err(active);
            }
            match ACTIVE_WRITERS.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Self),
                Err(observed) => active = observed,
            }
        }
    }
}

impl Drop for ActiveWriterGuard {
    fn drop(&mut self) {
        ACTIVE_WRITERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lock the shared last-error slot, recovering from poisoning rather than
/// propagating a panic into the GUI thread. A panic inside a writer thread
/// while holding the lock would otherwise poison it and crash the next paste.
fn lock_last_error(slot: &LastWriterError) -> std::sync::MutexGuard<'_, Option<String>> {
    slot.lock().unwrap_or_else(|p| {
        log::error!(
            "last_writer_error mutex was poisoned — a writer thread panicked \
             while holding it; recovering"
        );
        p.into_inner()
    })
}

/// Downcast the payload returned by `catch_unwind` to a human-readable string
/// so the panic message survives into the log instead of showing `Any { .. }`.
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// Record a writer failure both in the log and in the shared slot (if any) so
/// the next `get_clipboard_data` call can surface it to the user.
///
/// We always log immediately at error level so the failure is visible even if
/// the slot is later overwritten by another failure or never consumed (e.g.
/// the user never pastes again). The slot is best-effort attribution to the
/// next paste, not the source of truth.
///
/// When the slot already holds an unreported failure we keep the *first*
/// (root-cause) error and log the new one instead. A later failure is often a
/// downstream consequence of the first — clobbering the original would hide
/// the real diagnostic behind a symptom.
fn record_writer_error(last_error: &Option<LastWriterError>, label: &'static str, err: String) {
    log::error!("{} write failed: {}", label, err);
    if let Some(slot) = last_error {
        let mut guard = lock_last_error(slot);
        if let Some(prev) = guard.as_ref() {
            log::warn!(
                "{} write: keeping earlier unreported error ({}); \
                 discarding newer one to preserve root cause",
                label,
                prev
            );
            return;
        }
        *guard = Some(format!("{}: {}", label, err));
    }
}

/// Spawn a background thread that writes `data` into `pipe`. Wrapped in
/// `catch_unwind` so a panic in the writer is routed through `last_writer_error`
/// instead of being silently swallowed by the thread's default panic handler —
/// without this, a future bug in `write_pipe_with_timeout` would leave the user
/// with an empty paste and no diagnostic.
///
/// Returns `Err` if the writer could not be started (concurrency cap exceeded
/// or thread spawn failure) so same-client callers can `bail!` synchronously
/// instead of handing back a pipe whose writer never ran. Errors that occur
/// *after* the thread starts are reported asynchronously via `last_error`.
///
/// `last_error` is `Some` only for same-client pastes (where we have a window
/// to attribute the failure to). Compositor-driven writes to external readers
/// pass `None`; those failures are log-only because `send_request` has no
/// per-window slot to surface the error through.
///
/// TODO: route compositor-driven failures (external apps reading our
/// clipboard, e.g. Firefox) through a user-visible channel such as a toast,
/// instead of only the log. Today a hit on `MAX_CONCURRENT_WRITERS` or a
/// write failure means the external reader gets a truncated/empty paste
/// and the WezTerm user has no indication anything went wrong.
pub(super) fn spawn_clipboard_writer(
    label: &'static str,
    pipe: WritePipe,
    data: String,
    last_error: Option<LastWriterError>,
) -> anyhow::Result<()> {
    // Synchronous failures (cap reached, spawn failure) are reported via the
    // returned `Err` so the caller surfaces them on this paste. We deliberately
    // do *not* also write to `last_error` here, otherwise the next unrelated
    // paste would re-report the same failure.
    let guard = ActiveWriterGuard::acquire().map_err(|active| {
        let msg = format!(
            "refused to spawn {} writer thread: {} already active (>= cap {}) \
             — a previous paste target may be stalled; try again in a few seconds",
            label, active, MAX_CONCURRENT_WRITERS
        );
        log::error!("{}", msg);
        anyhow!(msg)
    })?;

    let thread_last_error = last_error;
    // Linux pthread names are capped at 15 bytes, so keep it short.
    let spawn_result = std::thread::Builder::new()
        .name("wt-clip-write".to_string())
        .spawn(move || {
            let _guard = guard; // released when this closure returns or unwinds
            let size = data.len();
            let start = std::time::Instant::now();
            log::debug!("{} write: {} bytes", label, size);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_pipe_with_timeout(pipe, data.as_bytes())
            }));
            match result {
                Ok(Ok(())) => {
                    log::debug!(
                        "{} write: {} bytes completed in {:?}",
                        label,
                        size,
                        start.elapsed()
                    );
                }
                Ok(Err(e)) => record_writer_error(
                    &thread_last_error,
                    label,
                    format!("{} ({} bytes, {:?} elapsed)", e, size, start.elapsed()),
                ),
                Err(payload) => record_writer_error(
                    &thread_last_error,
                    label,
                    format!("writer thread panicked: {}", panic_payload_message(&*payload)),
                ),
            }
        });

    if let Err(e) = spawn_result {
        let msg = format!("failed to spawn {} writer thread: {}", label, e);
        log::error!("{}", msg);
        bail!(msg);
    }
    Ok(())
}

/// Serve `data` to a same-client paste: create a pipe, hand the read end to
/// the caller, and spawn a background writer for the write end. Fails
/// synchronously if the writer cannot be started, so the caller never receives
/// a read pipe whose writer has already been refused.
fn serve_same_client(
    label: &'static str,
    data: String,
    last_error: LastWriterError,
) -> anyhow::Result<ReadPipe> {
    // nix's pipe2 returns (OwnedFd, OwnedFd); SCTK's `From<OwnedFd>` for
    // ReadPipe/WritePipe consumes the fd so there is no double-close risk.
    let (read_fd, write_fd) = nix::unistd::pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| anyhow!("failed to create pipe: {}", e))?;
    let write_pipe = WritePipe::from(write_fd);
    let read_pipe = ReadPipe::from(read_fd);
    spawn_clipboard_writer(label, write_pipe, data, Some(last_error))?;
    Ok(read_pipe)
}

/// Per-iteration poll timeout: a single stalled `poll()` longer than this
/// aborts the transfer. Catches a fully wedged reader within ~3 s.
const POLL_ITERATION_TIMEOUT_MS: i32 = 3000;
/// Absolute deadline for the entire transfer. Without this, a hostile or
/// pathologically slow reader can drain a few bytes per `POLL_ITERATION_TIMEOUT`
/// indefinitely, holding a slot in `MAX_CONCURRENT_WRITERS` for an unbounded
/// amount of time. 30 s is generous for any realistic clipboard payload but
/// firmly bounds worst-case slot occupancy.
const TOTAL_TRANSFER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

fn write_pipe_with_timeout(mut file: WritePipe, data: &[u8]) -> anyhow::Result<()> {
    // set non-blocking I/O on the pipe
    // (adapted from FileDescriptor::set_non_blocking_impl in /filedescriptor/src/unix.rs)
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        bail!(
            "failed to change non-blocking mode: {}",
            std::io::Error::last_os_error()
        )
    }

    let mut pfd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };

    let mut buf = data;
    let start = std::time::Instant::now();

    while !buf.is_empty() {
        if start.elapsed() >= TOTAL_TRANSFER_DEADLINE {
            bail!(
                "clipboard write exceeded total deadline of {:?} ({} of {} bytes remaining)",
                TOTAL_TRANSFER_DEADLINE,
                buf.len(),
                data.len()
            );
        }
        let ret = unsafe { libc::poll(&mut pfd, 1, POLL_ITERATION_TIMEOUT_MS) };
        if ret > 0 {
            if pfd.revents & libc::POLLOUT != 0 {
                match file.write(buf) {
                    Ok(size) if size == 0 => {
                        bail!("zero byte write");
                    }
                    Ok(size) => {
                        buf = &buf[size..];
                    }
                    Err(e) => bail!("error writing to pipe: {}", e),
                }
            } else if pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                bail!("clipboard reader closed the pipe before all data was written");
            } else if pfd.revents & libc::POLLNVAL != 0 {
                // POLLNVAL means the fd is not open / not valid. This should
                // never happen because we own the WritePipe for the duration
                // of this function; if it does, it indicates an fd-lifetime
                // bug we want to be loud about rather than hide behind the
                // generic "unexpected revents" message.
                bail!(
                    "clipboard pipe fd became invalid mid-write (POLLNVAL); \
                     likely an fd-ownership bug"
                );
            } else {
                bail!(
                    "unexpected poll revents {:#x} while writing to clipboard pipe",
                    pfd.revents
                );
            }
        } else if ret == 0 {
            bail!(
                "timed out waiting for clipboard reader (no progress for {} ms)",
                POLL_ITERATION_TIMEOUT_MS
            );
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue; // EINTR — retry
            }
            bail!("poll() failed while writing to pipe: {}", err);
        }
    }

    Ok(())
}

impl PrimarySelectionDeviceHandler for WaylandState {
    fn selection(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        _primary_selection_device: &ZwpPrimarySelectionDeviceV1,
    ) {
        // SCTK tracks the current primary-selection offer on the device itself;
        // get_clipboard_data reads it directly and falls back to the cached
        // primary_selection_source on a null offer. No per-event work needed here.
    }
}

impl PrimarySelectionSourceHandler for WaylandState {
    fn send_request(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
        mime: String,
        write_pipe: toolkit::data_device_manager::WritePipe,
    ) {
        if mime != TEXT_MIME_TYPE {
            log::debug!(
                "primary selection send_request: ignoring unsupported mime {:?}",
                mime
            );
            return;
        };

        match &self.primary_selection_source {
            Some((ps_source, data)) if ps_source.inner() == source => {
                if let Err(e) =
                    spawn_clipboard_writer("primary selection", write_pipe, data.to_owned(), None)
                {
                    log::error!("primary selection send_request: {}", e);
                }
            }
            Some(_) => {
                // Compositor asked a stale source to serve data. Dropping the
                // WritePipe sends EOF to the reader; log so a source-lifecycle
                // bug is visible instead of appearing as a silent empty paste.
                log::warn!(
                    "primary selection send_request: stale source — \
                     current primary_selection_source does not match the requested one; \
                     reader will see empty data"
                );
            }
            None => {
                log::warn!(
                    "primary selection send_request: no primary_selection_source cached; \
                     reader will see empty data"
                );
            }
        }
    }

    fn cancelled(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
    ) {
        self.primary_selection_source.take();
        source.destroy();
    }
}
