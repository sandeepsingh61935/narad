//! Clipboard + paste via RemoteDesktop / libei (FR-INS-1/2/3).

use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, KeyState, NotifyKeyboardKeycodeOptions, RemoteDesktop,
    SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use enumflags2::BitFlags;
use futures_util::StreamExt;
use reis::{ei, handshake::ei_handshake_blocking, Interface, PendingRequestResult};
use tracing::{info, warn};

/// Outcome of an insert attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    /// Text pasted into the focused field.
    Inserted,
    /// Paste failed or unavailable; text left on clipboard (FR-INS-3).
    Copied,
}

fn restore_token_path() -> PathBuf {
    crate::paths::resolve_data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("insert")
        .join("restore_token")
}

fn read_restore_token() -> Option<String> {
    fs::read_to_string(restore_token_path())
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn write_restore_token(token: &str) -> Result<()> {
    let path = restore_token_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, token)?;
    Ok(())
}

fn clear_restore_token() -> Result<()> {
    let path = restore_token_path();
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

static ACTIVE_PORTAL_TEXT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);
static PORTAL_TRANSFER_SPAWNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static LAST_INSERTED_TEXT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

fn ensure_portal_transfer_handler() {
    if PORTAL_TRANSFER_SPAWNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let clipboard = match Clipboard::new().await {
            Ok(c) => c,
            Err(err) => {
                warn!("clipboard portal: {err}");
                PORTAL_TRANSFER_SPAWNED.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
        };
        let transfers = match clipboard.receive_selection_transfer::<RemoteDesktop>().await {
            Ok(stream) => stream,
            Err(err) => {
                warn!("SelectionTransfer stream: {err}");
                PORTAL_TRANSFER_SPAWNED.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
        };
        futures_util::pin_mut!(transfers);
        while let Some((session, mime_type, serial)) = transfers.next().await {
            if mime_type != "text/plain" {
                let _ = clipboard
                    .selection_write_done(&session, serial, false)
                    .await;
                continue;
            }
            let active = ACTIVE_PORTAL_TEXT.read().ok().and_then(|g| g.clone());
            let success = match active {
                Some(text) => match clipboard.selection_write(&session, serial).await {
                    Ok(fd) => {
                        let mut file = std::fs::File::from(OwnedFd::from(fd));
                        std::io::Write::write_all(&mut file, text.as_bytes()).is_ok()
                    }
                    Err(err) => {
                        warn!("SelectionWrite failed: {err}");
                        false
                    }
                },
                None => false,
            };
            let _ = clipboard
                .selection_write_done(&session, serial, success)
                .await;
        }
    });
}


/// CreateSession → SelectDevices → RequestClipboard → Start (order required by portal).
async fn open_remote_desktop_session(
    forget_token: bool,
) -> Result<(RemoteDesktop, ashpd::desktop::Session<RemoteDesktop>, bool)> {
    if forget_token {
        clear_restore_token()?;
    }

    let remote = RemoteDesktop::new()
        .await
        .context("connect RemoteDesktop portal")?;
    let session = remote
        .create_session(CreateSessionOptions::default())
        .await
        .context("RemoteDesktop.CreateSession")?;

    let mut select = SelectDevicesOptions::default()
        .set_devices(BitFlags::from(DeviceType::Keyboard))
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(token) = read_restore_token() {
        select = select.set_restore_token(token.as_str());
    }

    remote
        .select_devices(&session, select)
        .await
        .context("SelectDevices")?
        .response()
        .context("SelectDevices response")?;

    let clipboard = Clipboard::new().await.context("Clipboard portal")?;
    clipboard
        .request(&session, RequestClipboardOptions::default())
        .await
        .context("RequestClipboard (must be before Start)")?;

    let started = remote
        .start(&session, None, StartOptions::default())
        .await
        .context("RemoteDesktop.Start")?
        .response()
        .context("Start response")?;

    let clipboard_enabled = started.is_clipboard_enabled();
    if let Some(token) = started.restore_token() {
        let _ = write_restore_token(token);
    }
    Ok((remote, session, clipboard_enabled))
}

async fn advertise_clipboard(
    clipboard: &Clipboard,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    text: &str,
) -> Result<()> {
    ensure_portal_transfer_handler();
    if let Ok(mut g) = ACTIVE_PORTAL_TEXT.write() {
        *g = Some(text.to_owned());
    }
    clipboard
        .set_selection(
            session,
            SetSelectionOptions::default().set_mime_types(&["text/plain"]),
        )
        .await
        .context("Clipboard.SetSelection")?;
    Ok(())
}

/// Paste via libei (preferred) with portal NotifyKeyboardKeycode fallback.
async fn paste_chord(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    terminal: bool,
) -> Result<()> {
    match remote
        .connect_to_eis(session, ConnectToEISOptions::default())
        .await
    {
        Ok(fd) => {
            let stream = UnixStream::from(OwnedFd::from(fd));
            tokio::task::spawn_blocking(move || libei_paste(stream, terminal))
                .await
                .context("libei join")??;
            Ok(())
        }
        Err(err) => {
            warn!(error = %err, "ConnectToEIS failed; falling back to NotifyKeyboardKeycode");
            portal_paste(remote, session, terminal).await
        }
    }
}

/// Backspace via the same libei session, with portal NotifyKeyboardKeycode fallback.
async fn backspace_chord(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    count: usize,
) -> Result<()> {
    match remote
        .connect_to_eis(session, ConnectToEISOptions::default())
        .await
    {
        Ok(fd) => {
            let stream = UnixStream::from(OwnedFd::from(fd));
            tokio::task::spawn_blocking(move || libei_backspaces(stream, count))
                .await
                .context("libei join")??;
            Ok(())
        }
        Err(err) => {
            warn!(error = %err, "ConnectToEIS failed; falling back to NotifyKeyboardKeycode");
            portal_backspaces(remote, session, count).await
        }
    }
}

const KEY_LEFTCTRL: i32 = 29;
const KEY_LEFTSHIFT: i32 = 42;
const KEY_V: i32 = 47;
/// Linux evdev `KEY_BACKSPACE`. One press+release deletes one Unicode scalar.
pub(crate) const KEY_BACKSPACE: i32 = 14;

async fn portal_key(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    keycode: i32,
    state: KeyState,
) -> Result<()> {
    remote
        .notify_keyboard_keycode(
            session,
            keycode,
            state,
            NotifyKeyboardKeycodeOptions::default(),
        )
        .await
        .context("NotifyKeyboardKeycode")?;
    Ok(())
}

async fn portal_paste(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    terminal: bool,
) -> Result<()> {
    if terminal {
        portal_key(remote, session, KEY_LEFTSHIFT, KeyState::Pressed).await?;
    }
    portal_key(remote, session, KEY_LEFTCTRL, KeyState::Pressed).await?;
    portal_key(remote, session, KEY_V, KeyState::Pressed).await?;
    portal_key(remote, session, KEY_V, KeyState::Released).await?;
    portal_key(remote, session, KEY_LEFTCTRL, KeyState::Released).await?;
    if terminal {
        portal_key(remote, session, KEY_LEFTSHIFT, KeyState::Released).await?;
    }
    Ok(())
}

async fn portal_backspaces(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    count: usize,
) -> Result<()> {
    for _ in 0..count {
        portal_key(remote, session, KEY_BACKSPACE, KeyState::Pressed).await?;
        portal_key(remote, session, KEY_BACKSPACE, KeyState::Released).await?;
    }
    Ok(())
}

// Linux evdev keycodes (KEY_LEFTCTRL = 29, KEY_LEFTSHIFT = 42, KEY_V = 47, KEY_BACKSPACE = 14)
pub const EI_CTRL: u32 = 29;
pub const EI_SHIFT: u32 = 42;
pub const EI_V: u32 = 47;
pub const EI_BACKSPACE: u32 = 14;

fn libei_paste(stream: UnixStream, terminal: bool) -> Result<()> {
    libei_with_keyboard(stream, move |kb| {
        let press = |keyboard: &ei::Keyboard, code: u32, down: bool| {
            let state = if down {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            };
            keyboard.key(code, state);
        };
        if terminal {
            press(kb, EI_SHIFT, true);
        }
        press(kb, EI_CTRL, true);
        press(kb, EI_V, true);
        press(kb, EI_V, false);
        press(kb, EI_CTRL, false);
        if terminal {
            press(kb, EI_SHIFT, false);
        }
    })
}

fn libei_backspaces(stream: UnixStream, count: usize) -> Result<()> {
    libei_with_keyboard(stream, move |kb| {
        for _ in 0..count {
            kb.key(EI_BACKSPACE, ei::keyboard::KeyState::Press);
            kb.key(EI_BACKSPACE, ei::keyboard::KeyState::Released);
        }
    })
}

/// Same libei keyboard session paste uses. `emit` runs once the keyboard is ready.
fn libei_with_keyboard(stream: UnixStream, emit: impl FnOnce(&ei::Keyboard)) -> Result<()> {
    let mut emit = Some(emit);
    struct DeviceData {
        keyboard: Option<ei::Keyboard>,
    }

    let context = ei::Context::new(stream).context("ei::Context")?;
    let _ = context.handshake();
    context.flush()?;
    let handshake =
        ei_handshake_blocking(&context, "naradd", ei::handshake::ContextType::Sender)
            .context("libei handshake")?;

    let mut last_serial = handshake.serial;
    let mut sequence = 0u32;
    let mut keyboard_masks: HashMap<ei::Seat, u64> = HashMap::new();
    let mut devices: HashMap<ei::Device, DeviceData> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        context.read()?;
        while let Some(result) = context.pending_event() {
            let event = match result {
                PendingRequestResult::Request(request) => request,
                PendingRequestResult::ParseError(err) => bail!("libei parse: {err}"),
                PendingRequestResult::InvalidObject(_) => continue,
            };
            match event {
                ei::Event::Connection(_c, request) => {
                    if let ei::connection::Event::Ping { ping } = request {
                        ping.done(0);
                    }
                }
                ei::Event::Seat(seat, request) => match request {
                    ei::seat::Event::Capability { mask, interface } => {
                        if interface == ei::Keyboard::NAME {
                            keyboard_masks.insert(seat, mask);
                        }
                    }
                    ei::seat::Event::Done => {
                        if let Some(mask) = keyboard_masks.remove(&seat) {
                            seat.bind(mask);
                        }
                    }
                    ei::seat::Event::Device { device } => {
                        devices.insert(device, DeviceData { keyboard: None });
                    }
                    _ => {}
                },
                ei::Event::Device(device, request) => match request {
                    ei::device::Event::Interface { object } => {
                        if let Some(data) = devices.get_mut(&device) {
                            if object.interface() == ei::Keyboard::NAME {
                                data.keyboard = object.clone().downcast();
                            }
                        }
                    }
                    ei::device::Event::Done => {
                        if let Some(data) = devices.get(&device) {
                            if let Some(ref kb) = data.keyboard {
                                device.start_emulating(sequence, last_serial);
                                sequence = sequence.wrapping_add(1);
                                let _ = sequence;
                                if let Some(emit) = emit.take() {
                                    emit(kb);
                                }
                                device.frame(last_serial, 0);
                                device.stop_emulating(last_serial);
                                context.flush()?;
                                return Ok(());
                            }
                        }
                    }
                    ei::device::Event::Resumed { serial } => last_serial = serial,
                    _ => {}
                },
                _ => {}
            }
        }
        context.flush()?;
    }
    Err(anyhow!("timed out waiting for libei keyboard"))
}

fn copy_via_wl_copy(text: &str) -> Result<()> {
    let status = std::process::Command::new("wl-copy")
        .arg("--")
        .arg(text)
        .status()
        .context("spawn wl-copy")?;
    if !status.success() {
        bail!("wl-copy exited {status}");
    }
    Ok(())
}

/// Snapshot clipboard via `wl-paste`. Never logs contents (NFR-S-4).
fn snapshot_clipboard_wl() -> Option<String> {
    let output = std::process::Command::new("wl-paste")
        .args(["-n", "-t", "text/plain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn clear_clipboard_wl() -> Result<()> {
    let status = std::process::Command::new("wl-copy")
        .arg("--clear")
        .status()
        .context("spawn wl-copy --clear")?;
    if !status.success() {
        bail!("wl-copy --clear exited {status}");
    }
    Ok(())
}

/// Snapshot current clipboard text before SetSelection (FR-INS-2). Never logs contents (NFR-S-4).
async fn snapshot_clipboard(
    clipboard: &Clipboard,
    session: &ashpd::desktop::Session<RemoteDesktop>,
) -> Option<String> {
    let raw = match snapshot_clipboard_wl() {
        Some(s) => Some(s),
        None => match clipboard.selection_read(session, "text/plain").await {
            Ok(fd) => {
                let mut file = std::fs::File::from(OwnedFd::from(fd));
                let mut buf = Vec::new();
                if std::io::Read::read_to_end(&mut file, &mut buf).is_ok() {
                    String::from_utf8(buf).ok()
                } else {
                    None
                }
            }
            Err(_) => None,
        },
    };

    // If the snapshot matches what Narad itself just inserted, treat it as empty prior clipboard
    if let Some(ref current) = raw {
        if let Ok(last_guard) = LAST_INSERTED_TEXT.read() {
            if let Some(ref last) = *last_guard {
                if current.trim() == last.trim() {
                    return None;
                }
            }
        }
    }
    raw
}

/// Restore prior clipboard after a successful paste. Errors are non-fatal.
fn restore_clipboard_text(text: &str) -> Result<()> {
    copy_via_wl_copy(text)
}

// Per-task paste record so parallel/integration tests do not share one portal stand-in.
// Always compiled: production never scopes these; try_with falls through to the portal.
tokio::task_local! {
    static TEST_INSERT_LOG: std::sync::Arc<std::sync::Mutex<Vec<String>>>;
    static TEST_INSERT_TERMINAL: std::sync::Arc<std::sync::Mutex<Vec<bool>>>;
    static TEST_FORCE_COPY: ();
    pub(crate) static TEST_PRIMARY_SELECTION: std::sync::Arc<std::sync::Mutex<Option<String>>>;
}

#[cfg(test)]
thread_local! {
    static TEST_PRIMARY_SELECTION_FALLBACK: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
}

/// Record paste text for `fut` and skip the portal.
///
/// Available outside `cfg(test)` so integration tests can exercise commit paths
/// without talking to the desktop portal.
pub async fn with_test_inserts<T>(
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    TEST_INSERT_LOG.scope(log, fut).await
}

/// Record paste text and the terminal-chord flag, and force the copied outcome.
#[cfg(test)]
pub(crate) async fn with_test_copied_inserts<T>(
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    chords: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    TEST_INSERT_LOG
        .scope(
            log,
            TEST_INSERT_TERMINAL.scope(chords, TEST_FORCE_COPY.scope((), fut)),
        )
        .await
}

/// Mock primary selection during `fut`.
#[cfg(test)]
pub(crate) async fn with_test_primary_selection<T>(
    selection: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    TEST_PRIMARY_SELECTION.scope(selection, fut).await
}

/// Set mock primary selection for synchronous thread contexts.
#[cfg(test)]
#[allow(dead_code)]
pub fn set_test_primary_selection(text: Option<String>) {
    TEST_PRIMARY_SELECTION_FALLBACK.with(|cell| {
        if let Ok(mut lock) = cell.lock() {
            *lock = text;
        }
    });
}

// Per-task Backspace record. Tests must not open the real keyboard portal.
#[cfg(test)]
tokio::task_local! {
    static TEST_BACKSPACE_LOG: std::sync::Arc<std::sync::Mutex<Vec<i32>>>;
}

/// Reads current text selection via `wl-paste` primary clipboard (FR-INS-6).
pub fn read_primary_selection() -> Option<String> {
    #[cfg(test)]
    {
        if let Ok(arc) = TEST_PRIMARY_SELECTION.try_with(|s| s.clone()) {
            if let Ok(guard) = arc.lock() {
                return guard.as_deref().and_then(|s| {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                });
            }
        }
        let fallback = TEST_PRIMARY_SELECTION_FALLBACK.with(|cell| {
            cell.lock().ok().and_then(|guard| guard.clone())
        });
        if let Some(text) = fallback {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            } else {
                return Some(trimmed.to_string());
            }
        }
    }

    let output = std::process::Command::new("wl-paste")
        .args(["-n", "--primary", "-t", "text/plain"])
        .output();

    let output = match output {
        Ok(out) if out.status.success() => Some(out),
        _ => std::process::Command::new("wl-paste")
            .args(["-n", "-t", "text/plain"])
            .output()
            .ok()
            .filter(|out| out.status.success()),
    }?;

    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Record Backspaces for `fut` and skip the portal.
#[cfg(test)]
pub(crate) async fn with_test_backspaces<T>(
    log: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    TEST_BACKSPACE_LOG.scope(log, fut).await
}

/// `Ok(true)` when this build recorded the keys and must not open the portal.
fn skip_backspaces_for_test(count: usize) -> Result<bool> {
    #[cfg(test)]
    {
        return match TEST_BACKSPACE_LOG.try_with(|log| {
            log.lock()
                .expect("test backspace entries")
                .extend(std::iter::repeat(KEY_BACKSPACE).take(count));
        }) {
            Ok(()) => Ok(true),
            Err(_) => Err(anyhow!("backspace test log is not set")),
        };
    }
    #[cfg(not(test))]
    {
        let _ = count;
        Ok(false)
    }
}

/// Send `count` Backspace keypresses. Callers pass `text.chars().count()` (Unicode scalars).
pub async fn send_backspaces(count: usize) -> Result<()> {
    if skip_backspaces_for_test(count)? {
        return Ok(());
    }

    if count == 0 {
        return Ok(());
    }

    let (remote, session, _) = open_remote_desktop_session(false)
        .await
        .context("RemoteDesktop for backspace")?;
    backspace_chord(&remote, &session, count).await?;
    info!(count, "backspace sequence sent");
    Ok(())
}

/// GTK app ids and wm_class names that paste with Ctrl+Shift+V (FR-INS-2).
const TERMINAL_APPS: &[&str] = &[
    "org.gnome.Terminal",
    "gnome-terminal",
    "org.gnome.Console",
    "kgx",
    "org.gnome.Ptyxis",
    "ptyxis",
];

/// True only for GNOME Terminal, Console, and Ptyxis. Unknown apps stay Ctrl+V.
pub(crate) fn uses_terminal_paste(app_id: Option<&str>) -> bool {
    match app_id {
        Some(id) => TERMINAL_APPS.iter().any(|known| *known == id),
        None => false,
    }
}

/// Chord shown on the copied pill for the paste that just failed.
pub(crate) fn paste_hint(terminal: bool) -> &'static str {
    if terminal {
        "Ctrl+Shift+V"
    } else {
        "Ctrl+V"
    }
}

/// Insert `text` at the focused cursor; on failure leave it on the clipboard (FR-INS-1/2/3).
///
/// `terminal` selects Ctrl+Shift+V for GNOME Terminal, Console, and Ptyxis, otherwise Ctrl+V.
pub async fn insert_text(text: &str, terminal: bool) -> InsertOutcome {
    // Integration + unit tests scope TEST_INSERT_LOG via `with_test_inserts`.
    if let Ok(log) = TEST_INSERT_LOG.try_with(|log| log.clone()) {
        log.lock().expect("test insert entries").push(text.to_string());
        let _ = TEST_INSERT_TERMINAL.try_with(|flags| {
            flags.lock().expect("test paste chords").push(terminal);
        });
        let force_copy = TEST_FORCE_COPY.try_with(|_| ()).is_ok();
        return if text.is_empty() || force_copy {
            InsertOutcome::Copied
        } else {
            InsertOutcome::Inserted
        };
    }

    if text.is_empty() {
        return InsertOutcome::Copied;
    }

    let session_result = match open_remote_desktop_session(false).await {
        Ok((r, s, true)) => Ok((r, s)),
        Ok((_, _, false)) => {
            warn!("clipboard_enabled=false on restore; retrying with fresh token");
            let _ = clear_restore_token();
            match open_remote_desktop_session(true).await {
                Ok((r, s, true)) => Ok((r, s)),
                Ok((_, _, false)) => Err(anyhow!("clipboard still disabled")),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };

    let (remote, session) = match session_result {
        Ok(pair) => pair,
        Err(err) => {
            warn!(error = %err, "RemoteDesktop unavailable; falling back to wl-copy");
            match copy_via_wl_copy(text) {
                Ok(()) => return InsertOutcome::Copied,
                Err(e) => {
                    warn!(error = %e, "wl-copy also failed");
                    return InsertOutcome::Copied;
                }
            }
        }
    };

    let clipboard = match Clipboard::new().await {
        Ok(c) => c,
        Err(err) => {
            warn!(error = %err, "Clipboard portal failed");
            let _ = copy_via_wl_copy(text);
            return InsertOutcome::Copied;
        }
    };

    // FR-INS-2 / ARCHITECTURE §4: save → set → paste → restore (keep Narad text only for FR-INS-3).
    let prior = snapshot_clipboard(&clipboard, &session).await;

    // Always put text directly on the Wayland clipboard via wl-copy so every app can read it reliably
    if let Err(err) = copy_via_wl_copy(text) {
        warn!(error = %err, "copy_via_wl_copy failed");
    }

    // Best-effort portal selection advertise
    let _ = advertise_clipboard(&clipboard, &session, text).await;

    // Brief yield so the clipboard is ready across compositors.
    tokio::time::sleep(Duration::from_millis(60)).await;

    match paste_chord(&remote, &session, terminal).await {
        Ok(()) => {
            info!("paste chord sent");
            if let Ok(mut lock) = LAST_INSERTED_TEXT.write() {
                *lock = Some(text.to_string());
            }
            // Let the focused app finish reading our selection before restore (ADR-0010).
            tokio::time::sleep(Duration::from_millis(600)).await;
            match &prior {
                Some(prev) => match restore_clipboard_text(prev) {
                    Ok(()) => warn!("clipboard restore ok"),
                    Err(err) => warn!(error = %err, "clipboard restore failed"),
                },
                None => {
                    if let Err(err) = clear_clipboard_wl() {
                        warn!(error = %err, "clipboard clear failed");
                    } else {
                        warn!("clipboard cleared (no prior user clipboard)");
                    }
                }
            }
            if let Ok(mut g) = ACTIVE_PORTAL_TEXT.write() {
                *g = None;
            }
            InsertOutcome::Inserted
        }
        Err(err) => {
            warn!(error = %err, "paste failed; text remains on clipboard");
            InsertOutcome::Copied
        }
    }
}

/// US-QWERTY Linux kernel evdev `(keycode, shift)` mapping for printable ASCII.
pub fn ascii_to_evdev(ch: char) -> Option<(u32, bool)> {
    let pair = match ch {
        'a' => (30, false),
        'b' => (48, false),
        'c' => (46, false),
        'd' => (32, false),
        'e' => (18, false),
        'f' => (33, false),
        'g' => (34, false),
        'h' => (35, false),
        'i' => (23, false),
        'j' => (36, false),
        'k' => (37, false),
        'l' => (38, false),
        'm' => (50, false),
        'n' => (49, false),
        'o' => (24, false),
        'p' => (25, false),
        'q' => (16, false),
        'r' => (19, false),
        's' => (31, false),
        't' => (20, false),
        'u' => (22, false),
        'v' => (47, false),
        'w' => (17, false),
        'x' => (45, false),
        'y' => (21, false),
        'z' => (44, false),
        'A' => (30, true),
        'B' => (48, true),
        'C' => (46, true),
        'D' => (32, true),
        'E' => (18, true),
        'F' => (33, true),
        'G' => (34, true),
        'H' => (35, true),
        'I' => (23, true),
        'J' => (36, true),
        'K' => (37, true),
        'L' => (38, true),
        'M' => (50, true),
        'N' => (49, true),
        'O' => (24, true),
        'P' => (25, true),
        'Q' => (16, true),
        'R' => (19, true),
        'S' => (31, true),
        'T' => (20, true),
        'U' => (22, true),
        'V' => (47, true),
        'W' => (17, true),
        'X' => (45, true),
        'Y' => (21, true),
        'Z' => (44, true),
        '1' => (2, false),
        '!' => (2, true),
        '2' => (3, false),
        '@' => (3, true),
        '3' => (4, false),
        '#' => (4, true),
        '4' => (5, false),
        '$' => (5, true),
        '5' => (6, false),
        '%' => (6, true),
        '6' => (7, false),
        '^' => (7, true),
        '7' => (8, false),
        '&' => (8, true),
        '8' => (9, false),
        '*' => (9, true),
        '9' => (10, false),
        '(' => (10, true),
        '0' => (11, false),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '\t' => (15, false),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        '\n' => (28, false),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (57, false),
        _ => return None,
    };
    Some(pair)
}

enum EiBatchCmd {
    Keys {
        events: Vec<(u32, bool)>,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Close,
}

struct EiPersistentSender {
    tx: std::sync::mpsc::Sender<EiBatchCmd>,
}

impl EiPersistentSender {
    fn spawn(stream: UnixStream) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<EiBatchCmd>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        thread::Builder::new()
            .name("narad-ei-stream".into())
            .spawn(move || {
                let res = Self::worker_loop(stream, rx, ready_tx);
                if let Err(err) = res {
                    warn!(error = %err, "persistent libei worker exited");
                }
            })
            .context("spawn persistent libei worker")?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self { tx }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("timed out waiting for persistent libei keyboard")),
        }
    }

    fn worker_loop(
        stream: UnixStream,
        rx: std::sync::mpsc::Receiver<EiBatchCmd>,
        ready_tx: std::sync::mpsc::Sender<Result<()>>,
    ) -> Result<()> {
        struct DeviceData {
            keyboard: Option<ei::Keyboard>,
        }

        let context = ei::Context::new(stream).context("ei::Context")?;
        let _ = context.handshake();
        context.flush()?;
        let handshake = match ei_handshake_blocking(&context, "naradd", ei::handshake::ContextType::Sender) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready_tx.send(Err(anyhow!("libei handshake: {e}")));
                return Err(anyhow!("libei handshake: {e}"));
            }
        };

        let mut last_serial = handshake.serial;
        let mut sequence = 0u32;
        let mut keyboard_masks: HashMap<ei::Seat, u64> = HashMap::new();
        let mut devices: HashMap<ei::Device, DeviceData> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(10);

        let mut active_device: Option<ei::Device> = None;
        let mut active_kb: Option<ei::Keyboard> = None;

        while Instant::now() < deadline && active_kb.is_none() {
            thread::sleep(Duration::from_millis(5));
            context.read()?;
            while let Some(result) = context.pending_event() {
                let event = match result {
                    PendingRequestResult::Request(request) => request,
                    PendingRequestResult::ParseError(err) => {
                        let _ = ready_tx.send(Err(anyhow!("libei parse: {err}")));
                        bail!("libei parse: {err}");
                    }
                    PendingRequestResult::InvalidObject(_) => continue,
                };
                match event {
                    ei::Event::Connection(_c, request) => {
                        if let ei::connection::Event::Ping { ping } = request {
                            ping.done(0);
                        }
                    }
                    ei::Event::Seat(seat, request) => match request {
                        ei::seat::Event::Capability { mask, interface } => {
                            if interface == ei::Keyboard::NAME {
                                keyboard_masks.insert(seat, mask);
                            }
                        }
                        ei::seat::Event::Done => {
                            if let Some(mask) = keyboard_masks.remove(&seat) {
                                seat.bind(mask);
                            }
                        }
                        ei::seat::Event::Device { device } => {
                            devices.insert(device, DeviceData { keyboard: None });
                        }
                        _ => {}
                    },
                    ei::Event::Device(device, request) => match request {
                        ei::device::Event::Interface { object } => {
                            if let Some(data) = devices.get_mut(&device) {
                                if object.interface() == ei::Keyboard::NAME {
                                    data.keyboard = object.clone().downcast();
                                }
                            }
                        }
                        ei::device::Event::Done => {
                            if let Some(data) = devices.get(&device) {
                                if let Some(ref kb) = data.keyboard {
                                    device.start_emulating(sequence, last_serial);
                                    sequence = sequence.wrapping_add(1);
                                    active_device = Some(device.clone());
                                    active_kb = Some(kb.clone());
                                    break;
                                }
                            }
                        }
                        ei::device::Event::Resumed { serial } => last_serial = serial,
                        _ => {}
                    },
                    _ => {}
                }
            }
            context.flush()?;
        }

        let (Some(device), Some(kb)) = (active_device, active_kb) else {
            let _ = ready_tx.send(Err(anyhow!("no libei keyboard bound")));
            return Err(anyhow!("no libei keyboard bound"));
        };
        let _ = ready_tx.send(Ok(()));

        while let Ok(cmd) = rx.recv() {
            match cmd {
                EiBatchCmd::Keys { events, reply } => {
                    let res = (|| -> Result<()> {
                        for chunk in events.chunks(40) {
                            for &(code, down) in chunk {
                                let state = if down {
                                    ei::keyboard::KeyState::Press
                                } else {
                                    ei::keyboard::KeyState::Released
                                };
                                kb.key(code, state);
                            }
                            device.frame(last_serial, 0);
                            context.flush()?;
                            if events.len() > 40 {
                                thread::sleep(Duration::from_millis(2));
                            }
                        }
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                EiBatchCmd::Close => break,
            }
        }

        device.stop_emulating(last_serial);
        let _ = context.flush();
        Ok(())
    }

    async fn send_keys(&self, events: Vec<(u32, bool)>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(EiBatchCmd::Keys {
                events,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("libei worker channel closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("libei worker dropped reply"))??;
        Ok(())
    }
}

impl Drop for EiPersistentSender {
    fn drop(&mut self) {
        let _ = self.tx.send(EiBatchCmd::Close);
    }
}

/// Persistent session for low-latency live word streaming and span replacement in non-IBus windows.
pub struct StreamingTypingSession {
    remote: Option<RemoteDesktop>,
    session: Option<ashpd::desktop::Session<RemoteDesktop>>,
    clipboard: Option<Clipboard>,
    ei_sender: Option<EiPersistentSender>,
    prior_clipboard: Option<String>,
    touched_clipboard: bool,
    connect_failed: bool,
}

impl Default for StreamingTypingSession {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingTypingSession {
    pub fn new() -> Self {
        Self {
            remote: None,
            session: None,
            clipboard: None,
            ei_sender: None,
            prior_clipboard: None,
            touched_clipboard: false,
            connect_failed: false,
        }
    }

    fn build_ascii_key_events(text: &str) -> Option<Vec<(u32, bool)>> {
        let mut events = Vec::with_capacity(text.len() * 4);
        let mut shift_held = false;
        for ch in text.chars() {
            let (code, need_shift) = ascii_to_evdev(ch)?;
            if need_shift && !shift_held {
                events.push((EI_SHIFT, true));
                shift_held = true;
            } else if !need_shift && shift_held {
                events.push((EI_SHIFT, false));
                shift_held = false;
            }
            events.push((code, true));
            events.push((code, false));
        }
        if shift_held {
            events.push((EI_SHIFT, false));
        }
        Some(events)
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if self.session.is_some() {
            return Ok(());
        }
        if self.connect_failed {
            bail!("RemoteDesktop session previously failed for this utterance");
        }
        let res = match open_remote_desktop_session(false).await {
            Ok((r, s, true)) => Ok((r, s)),
            Ok((_, _, false)) => {
                let _ = clear_restore_token();
                match open_remote_desktop_session(true).await {
                    Ok((r, s, _)) => Ok((r, s)),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let (remote, session) = match res {
            Ok(pair) => pair,
            Err(e) => {
                self.connect_failed = true;
                return Err(e);
            }
        };
        if let Ok(fd) = remote
            .connect_to_eis(&session, ConnectToEISOptions::default())
            .await
        {
            let stream = UnixStream::from(OwnedFd::from(fd));
            if let Ok(sender) = EiPersistentSender::spawn(stream) {
                self.ei_sender = Some(sender);
            }
        }
        self.clipboard = Clipboard::new().await.ok();
        self.remote = Some(remote);
        self.session = Some(session);
        Ok(())
    }

    async fn send_keys_fast(&mut self, events: Vec<(u32, bool)>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.ensure_connected().await?;
        if let Some(ref sender) = self.ei_sender {
            if sender.send_keys(events.clone()).await.is_ok() {
                return Ok(());
            }
        }
        let Some(remote) = self.remote.as_ref() else {
            bail!("no RemoteDesktop handle");
        };
        let Some(session) = self.session.as_ref() else {
            bail!("no RemoteDesktop session");
        };
        for (code, down) in events {
            let st = if down { KeyState::Pressed } else { KeyState::Released };
            portal_key(remote, session, code as i32, st).await?;
        }
        Ok(())
    }

    async fn paste_chunk(&mut self, text: &str, terminal: bool) -> Result<()> {
        self.ensure_connected().await?;
        if !self.touched_clipboard {
            if let (Some(cb), Some(sess)) = (self.clipboard.as_ref(), self.session.as_ref()) {
                self.prior_clipboard = snapshot_clipboard(cb, sess).await;
            } else {
                self.prior_clipboard = snapshot_clipboard_wl();
            }
            self.touched_clipboard = true;
        }
        let _ = copy_via_wl_copy(text);
        if let (Some(cb), Some(sess)) = (self.clipboard.as_ref(), self.session.as_ref()) {
            let _ = advertise_clipboard(cb, sess, text).await;
        }
        tokio::time::sleep(Duration::from_millis(45)).await;
        let mut chord = Vec::with_capacity(6);
        if terminal {
            chord.push((EI_SHIFT, true));
        }
        chord.push((EI_CTRL, true));
        chord.push((EI_V, true));
        chord.push((EI_V, false));
        chord.push((EI_CTRL, false));
        if terminal {
            chord.push((EI_SHIFT, false));
        }
        self.send_keys_fast(chord).await
    }

    /// Emit incremental live text directly into the focused cursor without waiting for Stop.
    pub async fn emit_text(&mut self, text: &str, terminal: bool) -> InsertOutcome {
        if text.is_empty() {
            return InsertOutcome::Inserted;
        }
        if let Ok(log) = TEST_INSERT_LOG.try_with(|log| log.clone()) {
            log.lock().expect("test insert").push(text.to_string());
            let _ = TEST_INSERT_TERMINAL.try_with(|flags| {
                flags.lock().expect("test paste chords").push(terminal);
            });
            return InsertOutcome::Inserted;
        }

        if let Some(events) = Self::build_ascii_key_events(text) {
            match self.send_keys_fast(events).await {
                Ok(()) => {
                    if let Ok(mut lock) = LAST_INSERTED_TEXT.write() {
                        *lock = Some(text.to_string());
                    }
                    return InsertOutcome::Inserted;
                }
                Err(err) => {
                    warn!(error = %err, "live libei ascii typing failed; falling back to paste");
                }
            }
        }

        match self.paste_chunk(text, terminal).await {
            Ok(()) => {
                if let Ok(mut lock) = LAST_INSERTED_TEXT.write() {
                    *lock = Some(text.to_string());
                }
                InsertOutcome::Inserted
            }
            Err(err) => {
                warn!(error = %err, "live chunk paste failed; keeping text on clipboard");
                let _ = copy_via_wl_copy(text);
                InsertOutcome::Copied
            }
        }
    }

    /// Delete `backspaces` scalars and emit `new_text` cleanly (used by Stop extensions).
    pub async fn replace_span(
        &mut self,
        backspaces: usize,
        new_text: &str,
        terminal: bool,
    ) -> InsertOutcome {
        if let Ok(log) = TEST_INSERT_LOG.try_with(|log| log.clone()) {
            if backspaces > 0 {
                log.lock()
                    .expect("test insert")
                    .push(format!("<<BS:{backspaces}>>"));
            }
            if !new_text.is_empty() {
                log.lock().expect("test insert").push(new_text.to_string());
            }
            return InsertOutcome::Inserted;
        }

        if backspaces > 0 {
            let mut events = Vec::with_capacity(backspaces * 2);
            for _ in 0..backspaces {
                events.push((EI_BACKSPACE, true));
                events.push((EI_BACKSPACE, false));
            }
            if let Err(err) = self.send_keys_fast(events).await {
                warn!(error = %err, backspaces, "replace_span backspace failed");
                let _ = copy_via_wl_copy(new_text);
                return InsertOutcome::Copied;
            }
        }
        self.emit_text(new_text, terminal).await
    }

    /// Close persistent EIS handle and restore user clipboard once if any chunk pasted via clipboard.
    pub async fn finish(mut self) {
        self.ei_sender.take();
        if self.touched_clipboard {
            tokio::time::sleep(Duration::from_millis(600)).await;
            match &self.prior_clipboard {
                Some(prev) => {
                    let _ = restore_clipboard_text(prev);
                }
                None => {
                    let _ = clear_clipboard_wl();
                }
            }
            if let Ok(mut g) = ACTIVE_PORTAL_TEXT.write() {
                *g = None;
            }
        }
        if let Some(session) = self.session.take() {
            let _ = session.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_the_three_vte_apps_use_shift_paste() {
        assert!(uses_terminal_paste(Some("org.gnome.Terminal")));
        assert!(uses_terminal_paste(Some("gnome-terminal")));
        assert!(uses_terminal_paste(Some("org.gnome.Console")));
        assert!(uses_terminal_paste(Some("kgx")));
        assert!(uses_terminal_paste(Some("org.gnome.Ptyxis")));
        assert!(uses_terminal_paste(Some("ptyxis")));
        assert!(!uses_terminal_paste(Some("org.gnome.gedit")));
        assert!(!uses_terminal_paste(Some("code")));
        assert!(!uses_terminal_paste(None));
        assert_eq!(paste_hint(true), "Ctrl+Shift+V");
        assert_eq!(paste_hint(false), "Ctrl+V");
    }

    #[tokio::test]
    async fn backspaces_match_unicode_scalars() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let text = "café👍";
        with_test_backspaces(Arc::clone(&log), send_backspaces(text.chars().count()))
            .await
            .expect("backspaces");
        let keys = log.lock().expect("log").clone();
        assert_eq!(keys.len(), text.chars().count());
        assert!(keys.iter().all(|key| *key == KEY_BACKSPACE));
        assert_ne!(text.chars().count(), text.len());
    }

    #[tokio::test]
    async fn primary_selection_capture_and_trimming() {
        let mock = Arc::new(Mutex::new(Some("  selected text  ".to_string())));
        let captured = with_test_primary_selection(Arc::clone(&mock), async {
            read_primary_selection()
        })
        .await;
        assert_eq!(captured.as_deref(), Some("selected text"));

        let empty_mock = Arc::new(Mutex::new(Some("   \n\t ".to_string())));
        let empty_captured = with_test_primary_selection(empty_mock, async {
            read_primary_selection()
        })
        .await;
        assert_eq!(empty_captured, None);

        let none_mock = Arc::new(Mutex::new(None));
        let none_captured = with_test_primary_selection(none_mock, async {
            read_primary_selection()
        })
        .await;
        assert_eq!(none_captured, None);
    }

    #[test]
    fn evdev_keycodes_match_linux_kernel_constants_and_not_x11_offsets() {
        // Standard Linux input-event-codes:
        // KEY_LEFTCTRL = 29 (NOT 21 / KEY_Y)
        // KEY_LEFTSHIFT = 42 (NOT 34 / KEY_G)
        // KEY_V = 47 (NOT 39 / KEY_SEMICOLON)
        // KEY_BACKSPACE = 14 (NOT 6 / KEY_5)
        const EXPECTED_CTRL: u32 = 29;
        const EXPECTED_SHIFT: u32 = 42;
        const EXPECTED_V: u32 = 47;
        const EXPECTED_BACKSPACE: u32 = 14;

        assert_eq!(EI_CTRL, EXPECTED_CTRL);
        assert_eq!(EI_SHIFT, EXPECTED_SHIFT);
        assert_eq!(EI_V, EXPECTED_V);
        assert_eq!(EI_BACKSPACE, EXPECTED_BACKSPACE);

        // Guard against "- 8" regression that types "y;"
        assert_ne!(EI_CTRL, 21, "EI_CTRL must not map to KEY_Y (21)");
        assert_ne!(EI_V, 39, "EI_V must not map to KEY_SEMICOLON (39)");
        assert_ne!(EI_BACKSPACE, 6, "EI_BACKSPACE must not map to KEY_5 (6)");
    }

    #[test]
    fn ascii_to_evdev_covers_printable_ascii_and_rejects_unicode() {
        for ch in ' '..='~' {
            assert!(
                ascii_to_evdev(ch).is_some(),
                "missing evdev mapping for '{ch}'"
            );
        }
        assert_eq!(ascii_to_evdev('a'), Some((30, false)));
        assert_eq!(ascii_to_evdev('A'), Some((30, true)));
        assert_eq!(ascii_to_evdev(' '), Some((57, false)));
        assert_eq!(ascii_to_evdev('\n'), Some((28, false)));
        assert_eq!(ascii_to_evdev('é'), None);
        assert_eq!(ascii_to_evdev('₹'), None);

        let events = StreamingTypingSession::build_ascii_key_events("Hi!").expect("ascii");
        // Shift down, H press/release, Shift up, i press/release, Shift down, ! press/release, Shift up
        assert_eq!(events[0], (EI_SHIFT, true));
        assert_eq!(*events.last().unwrap(), (EI_SHIFT, false));
        assert!(StreamingTypingSession::build_ascii_key_events("café").is_none());
    }

    #[tokio::test]
    async fn streaming_typing_session_emits_and_replaces_spans_in_test_harness() {
        let log = Arc::new(Mutex::new(Vec::new()));
        with_test_inserts(Arc::clone(&log), async {
            let mut session = StreamingTypingSession::new();
            assert_eq!(
                session.emit_text("hello ", false).await,
                InsertOutcome::Inserted
            );
            assert_eq!(
                session.emit_text("world", false).await,
                InsertOutcome::Inserted
            );
            assert_eq!(
                session.replace_span(11, "HELLO WORLD!", false).await,
                InsertOutcome::Inserted
            );
            session.finish().await;
        })
        .await;

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "hello ".to_string(),
                "world".to_string(),
                "<<BS:11>>".to_string(),
                "HELLO WORLD!".to_string(),
            ]
        );
    }
}
