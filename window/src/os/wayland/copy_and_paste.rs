use anyhow::{anyhow, bail};
use smithay_client_toolkit as toolkit;
use nix::fcntl::OFlag;
use std::io::Write;
use std::os::fd::AsRawFd;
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

        if let Clipboard::PrimarySelection = clipboard {
            // Try the compositor-provided offer first.
            {
                let wayland_state = conn.wayland_state.borrow();
                let device = wayland_state
                    .primary_selection_device
                    .as_ref()
                    .ok_or_else(|| anyhow!("no primary selection device"))?;
                if let Some(offer) = device.data().selection_offer() {
                    return Ok(offer.receive(TEXT_MIME_TYPE.to_string())?);
                }
            }
            // Same-client fallback: mirror the regular clipboard path below. When
            // WezTerm owns the primary selection and another WezTerm window pastes,
            // SCTK's primary_selection_device.selection_offer() returns None (the
            // compositor sent a null offer), and we serve the cached text directly.
            let data = conn
                .wayland_state
                .borrow()
                .primary_selection_source
                .as_ref()
                .map(|(_, text)| text.clone());
            if let Some(data) = data {
                return serve_same_client("primary selection", data);
            }
            bail!("no primary selection offer");
        }

        // Regular clipboard: use the cached selection offer stored when the compositor
        // last signalled a selection event via DataDeviceHandler::selection.
        if let Some(offer) = self.data_offer.as_ref() {
            return Ok(offer.receive(TEXT_MIME_TYPE.to_string())?);
        }

        // Same-client fallback: when WezTerm owns the clipboard and another WezTerm
        // window is focused, the compositor sends wl_data_device.selection with a null
        // offer, because clients are expected to serve their own clipboard data. Under
        // normal focus conditions DataDeviceHandler::selection will have called
        // clear_selection() on this CopyAndPaste, so data_offer is None and control
        // reaches here. Serve the cached clipboard text through a local pipe so the
        // existing ReadPipe-based paste path is unchanged.
        let data = conn
            .wayland_state
            .borrow()
            .copy_paste_source
            .as_ref()
            .map(|(_, text)| text.clone());

        if let Some(data) = data {
            return serve_same_client("clipboard", data);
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
        self.data_offer = None;

        let conn = crate::Connection::get().unwrap().wayland();
        let qh = conn.event_queue.borrow().handle();
        let mut wayland_state = conn.wayland_state.borrow_mut();
        let last_serial = *wayland_state.last_serial.borrow();

        let primary_selection = if let Clipboard::PrimarySelection = clipboard {
            wayland_state.primary_selection_device.as_ref()
        } else {
            None
        };

        match primary_selection {
            Some(primary_selection) => {
                let manager = wayland_state.primary_selection_manager.as_ref().unwrap();
                let source = manager.create_selection_source(&qh, [TEXT_MIME_TYPE]);
                source.set_selection(&primary_selection, last_serial);
                wayland_state
                    .primary_selection_source
                    .replace((source, data));
            }
            None => {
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

fn write_selection_to_pipe(fd: WritePipe, text: &str) -> anyhow::Result<()> {
    write_pipe_with_timeout(fd, text.as_bytes())
}

/// Spawn a background thread that writes `data` into `pipe` using
/// `write_selection_to_pipe`. Wrapped in `catch_unwind` so a panic in the
/// writer does not abort the process; any panic or error is logged with
/// `label` for context. Returns the spawn error if thread creation fails so
/// the caller can decide whether to propagate or only log.
pub(super) fn spawn_clipboard_writer(
    label: &'static str,
    pipe: WritePipe,
    data: String,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("wezterm-clipboard-write".to_string())
        .spawn(move || {
            log::debug!("{} write: {} bytes", label, data.len());
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_selection_to_pipe(pipe, &data)
            })) {
                Err(e) => log::error!("{} write thread panicked: {:?}", label, e),
                Ok(Err(e)) => log::error!(
                    "{} write failed: {} — paste will receive empty/partial data",
                    label, e
                ),
                Ok(Ok(())) => {}
            }
        })
        .map(|_| ())
}

/// Serve `data` to a same-client paste: create a pipe, hand the read end to
/// the caller, and spawn a background writer for the write end.
fn serve_same_client(label: &'static str, data: String) -> anyhow::Result<ReadPipe> {
    let (read_fd, write_fd) = nix::unistd::pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| anyhow!("failed to create pipe: {}", e))?;
    let write_pipe = WritePipe::from(write_fd);
    let read_pipe = ReadPipe::from(read_fd);
    spawn_clipboard_writer(label, write_pipe, data)
        .map_err(|e| anyhow!("failed to spawn clipboard write thread: {}", e))?;
    Ok(read_pipe)
}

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

    while !buf.is_empty() {
        // 3 s per-iteration timeout; a single write stall beyond this aborts the transfer
        let ret = unsafe { libc::poll(&mut pfd, 1, 3000) };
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
            } else {
                bail!(
                    "unexpected poll revents {:#x} while writing to clipboard pipe",
                    pfd.revents
                );
            }
        } else if ret == 0 {
            bail!("timed out waiting for clipboard reader");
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
            return;
        };

        if let Some((ps_source, data)) = &self.primary_selection_source {
            if ps_source.inner() != source {
                return;
            }
            if let Err(e) = spawn_clipboard_writer("primary selection", write_pipe, data.clone()) {
                log::error!(
                    "failed to spawn clipboard write thread: {} \
                     — paste will receive empty/partial data",
                    e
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
