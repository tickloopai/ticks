use crossterm::{
    cursor::{Hide, Show},
    event::{
        Event, EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    style::Print,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::{Stream, StreamExt};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    fs::File,
    io::{IsTerminal, Stdout},
    os::fd::AsRawFd,
};
use tick_provider::error::{Error, Result};

static TERMINAL_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
static PANIC_TTY: std::sync::Mutex<Option<File>> = std::sync::Mutex::new(None);
static PANIC_TERMIOS: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);
const INPUT_POLL_TIMEOUT_MS: i32 = 50;
const ESCAPE_SEQUENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(35);

/// Asks the terminal to report presses and releases of the mouse buttons and the wheel, as SGR
/// reports, and no motion. A Tick that acts on clicks writes it once it entered its session, which
/// takes it back at its end.
pub const CLICKS_ON: &str = "\x1b[?1000h\x1b[?1006h";
const CLICKS_OFF: &str = "\x1b[?1006l\x1b[?1000l";

pub struct TerminalSession {
    pub terminal: Terminal<crate::viewport::ViewportBackend<CrosstermBackend<Stdout>>>,
    raw: bool,
    alternate: bool,
}

pub struct VisibleTerminalSession {
    pub terminal: Terminal<crate::viewport::ViewportBackend<CrosstermBackend<File>>>,
    tty: File,
    original_termios: libc::termios,
}

impl VisibleTerminalSession {
    pub fn enter(maximum: Option<ratatui::layout::Size>) -> Result<Self> {
        let tty = open_controlling_tty().map_err(|error| {
            Error::usage(format!("Native Tick needs a controlling TTY: {error}"))
        })?;
        let fd = tty.as_raw_fd();
        if unsafe { libc::tcgetpgrp(fd) } != unsafe { libc::getpgrp() } {
            return Err(Error::usage(
                "Native Tick must run in the controlling TTY's foreground process group",
            ));
        }
        let terminal = Terminal::new(crate::viewport::ViewportBackend::with_tty(
            CrosstermBackend::new(tty.try_clone()?),
            maximum,
            tty.try_clone()?,
        ))?;
        let mut original_termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original_termios) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut raw_termios = original_termios;
        unsafe {
            libc::cfmakeraw(&mut raw_termios);
        }
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw_termios) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut session = Self {
            terminal,
            tty,
            original_termios,
        };
        if let Err(error) = execute!(
            session.terminal.backend_mut(),
            EnterAlternateScreen,
            Hide,
            crossterm::event::EnableFocusChange,
            Print(crate::viewport::BUBBLING_ON)
        ) {
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original_termios) };
            return Err(error.into());
        }
        *PANIC_TTY.lock().unwrap_or_else(|error| error.into_inner()) =
            Some(session.tty.try_clone()?);
        *PANIC_TERMIOS
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(original_termios);
        install_panic_hook();
        TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(session)
    }
}

impl Drop for VisibleTerminalSession {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        let _ =
            unsafe { libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &self.original_termios) };
        let _ = execute!(
            self.terminal.backend_mut(),
            Print(CLICKS_OFF),
            crossterm::event::DisableFocusChange,
            LeaveAlternateScreen,
            Show
        );
        *PANIC_TTY.lock().unwrap_or_else(|error| error.into_inner()) = None;
        *PANIC_TERMIOS
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

impl TerminalSession {
    pub fn enter() -> Result<Self> {
        Self::enter_with_size(None)
    }

    pub fn enter_with_size(maximum: Option<ratatui::layout::Size>) -> Result<Self> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Err(Error::usage(
                "interactive mode requires a TTY; use --once for redirected output",
            ));
        }
        let terminal = Terminal::new(crate::viewport::ViewportBackend::new(
            CrosstermBackend::new(std::io::stdout()),
            maximum,
        ))?;
        let mut session = Self {
            terminal,
            raw: false,
            alternate: false,
        };
        enable_raw_mode()?;
        session.raw = true;
        session.alternate = true;
        execute!(session.terminal.backend_mut(), EnterAlternateScreen, Hide)?;
        install_panic_hook();
        TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(session)
    }
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = disable_raw_mode();
                if let Some(tty) = PANIC_TTY
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_mut()
                {
                    if let Some(original) = PANIC_TERMIOS
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_ref()
                    {
                        let _ =
                            unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, original) };
                    }
                    let _ = execute!(tty, Print(CLICKS_OFF), LeaveAlternateScreen, Show);
                } else {
                    let _ = execute!(
                        std::io::stdout(),
                        Print(CLICKS_OFF),
                        LeaveAlternateScreen,
                        Show
                    );
                }
            }
            previous(info);
        }));
    });
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        if self.raw {
            let _ = disable_raw_mode();
        }
        if self.alternate {
            let _ = execute!(
                self.terminal.backend_mut(),
                Print(CLICKS_OFF),
                LeaveAlternateScreen,
                Show
            );
        }
    }
}

/// Resolves at SIGINT or SIGTERM. Input ends there rather than posing as Ctrl+C, which an open
/// editor takes as cancel: a signal always ends the Tick.
#[cfg(unix)]
fn termination_signal() -> Result<impl std::future::Future<Output = ()>> {
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

pub fn input_events() -> Result<std::pin::Pin<Box<dyn Stream<Item = std::io::Result<Event>>>>> {
    let keyboard = EventStream::new();
    #[cfg(unix)]
    {
        Ok(Box::pin(keyboard.take_until(termination_signal()?)))
    }
    #[cfg(not(unix))]
    {
        Ok(Box::pin(keyboard))
    }
}

pub fn visible_input_events()
-> Result<std::pin::Pin<Box<dyn Stream<Item = std::io::Result<Event>>>>> {
    use std::io::Read;
    let mut tty = open_controlling_tty()?;
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    tokio::task::spawn_blocking(move || {
        let mut escape = Vec::new();
        let mut escape_started = None;
        let mut utf8 = Vec::new();
        loop {
            if sender.is_closed() {
                return;
            }
            let poll_timeout = if escape.is_empty() {
                INPUT_POLL_TIMEOUT_MS
            } else {
                ESCAPE_SEQUENCE_TIMEOUT.as_millis() as i32
            };
            let ready = wait_readable(tty.as_raw_fd(), poll_timeout);
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = sender.blocking_send(Err(error));
                return;
            }
            if ready == 0 {
                if !escape.is_empty() {
                    escape.clear();
                    escape_started = None;
                    if sender
                        .blocking_send(Ok(Event::Key(KeyEvent::new(
                            KeyCode::Esc,
                            KeyModifiers::NONE,
                        ))))
                        .is_err()
                    {
                        return;
                    }
                }
                continue;
            }
            let mut bytes = [0u8; 256];
            let read = match tty.read(&mut bytes) {
                Ok(read) => read,
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    return;
                }
            };
            if read == 0 {
                return;
            }
            for byte in &bytes[..read] {
                if escape_started.is_some_and(|started: tokio::time::Instant| {
                    started.elapsed() >= ESCAPE_SEQUENCE_TIMEOUT
                }) {
                    escape.clear();
                    escape_started = None;
                    if sender
                        .blocking_send(Ok(Event::Key(KeyEvent::new(
                            KeyCode::Esc,
                            KeyModifiers::NONE,
                        ))))
                        .is_err()
                    {
                        return;
                    }
                }
                let event = if escape.starts_with(MOUSE_REPORT) {
                    escape.push(*byte);
                    match mouse_report(&escape) {
                        MouseReport::Partial => None,
                        MouseReport::Event(event) => Some(Event::Mouse(event)),
                        MouseReport::Dropped => {
                            escape.clear();
                            escape_started = None;
                            None
                        }
                    }
                } else if !escape.is_empty() {
                    escape.push(*byte);
                    match escape.as_slice() {
                        b"\x1b[A" => {
                            Some(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)))
                        }
                        b"\x1b[B" => {
                            Some(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)))
                        }
                        b"\x1b[C" => Some(Event::Key(KeyEvent::new(
                            KeyCode::Right,
                            KeyModifiers::NONE,
                        ))),
                        b"\x1b[D" => {
                            Some(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)))
                        }
                        b"\x1b[Z" => Some(Event::Key(KeyEvent::new(
                            KeyCode::BackTab,
                            KeyModifiers::SHIFT,
                        ))),
                        b"\x1b[I" | b"\x1b[O" => {
                            let focused = escape.as_slice() == b"\x1b[I";
                            TERMINAL_FOCUSED.store(focused, std::sync::atomic::Ordering::Relaxed);
                            Some(if focused {
                                Event::FocusGained
                            } else {
                                Event::FocusLost
                            })
                        }
                        b"\x1b[H" => {
                            Some(Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)))
                        }
                        b"\x1b[F" => {
                            Some(Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)))
                        }
                        b"\x1b[5~" => Some(Event::Key(KeyEvent::new(
                            KeyCode::PageUp,
                            KeyModifiers::NONE,
                        ))),
                        b"\x1b[6~" => Some(Event::Key(KeyEvent::new(
                            KeyCode::PageDown,
                            KeyModifiers::NONE,
                        ))),
                        _ if escape.len() >= 4
                            || !b"\x1b[".starts_with(&escape) && !escape.starts_with(b"\x1b[") =>
                        {
                            Some(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)))
                        }
                        _ => None,
                    }
                } else if *byte == 0x1b {
                    escape.push(*byte);
                    escape_started = Some(tokio::time::Instant::now());
                    None
                } else if *byte == 3 {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Char('c'),
                        KeyModifiers::CONTROL,
                    )))
                } else if *byte == 14 {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Char('n'),
                        KeyModifiers::CONTROL,
                    )))
                } else if *byte == 16 {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Char('p'),
                        KeyModifiers::CONTROL,
                    )))
                } else if *byte == b'\r' || *byte == b'\n' {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Enter,
                        KeyModifiers::NONE,
                    )))
                } else if *byte == 8 || *byte == 127 {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Backspace,
                        KeyModifiers::NONE,
                    )))
                } else if *byte == b'\t' {
                    Some(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)))
                } else if !utf8.is_empty() || *byte >= 128 {
                    utf8.push(*byte);
                    match std::str::from_utf8(&utf8) {
                        Ok(character) => character.chars().next().map(|character| {
                            Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
                        }),
                        Err(error) if error.error_len().is_none() => None,
                        Err(_) => {
                            utf8.clear();
                            None
                        }
                    }
                } else if byte.is_ascii_graphic() || *byte == b' ' {
                    Some(Event::Key(KeyEvent::new(
                        KeyCode::Char(*byte as char),
                        KeyModifiers::NONE,
                    )))
                } else {
                    None
                };
                if let Some(event) = event {
                    escape.clear();
                    escape_started = None;
                    utf8.clear();
                    if sender.blocking_send(Ok(event)).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let keyboard = tokio_stream::wrappers::ReceiverStream::new(receiver);
    #[cfg(unix)]
    {
        let resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
        let resize =
            tokio_stream::wrappers::SignalStream::new(resize).map(|_| Ok(Event::Resize(0, 0)));
        Ok(Box::pin(
            futures_util::stream::select(keyboard, resize).take_until(termination_signal()?),
        ))
    }
    #[cfg(not(unix))]
    {
        Ok(Box::pin(keyboard))
    }
}

/// How an SGR mouse report starts: `ESC [ < code ; column ; row`, then `M` for a press or `m` for a
/// release.
const MOUSE_REPORT: &[u8] = b"\x1b[<";
/// Longer than any report of three 16-bit numbers.
const MAX_MOUSE_REPORT_BYTES: usize = 24;
const MOUSE_SHIFT: u16 = 4;
const MOUSE_ALT: u16 = 8;
const MOUSE_CONTROL: u16 = 16;
const MOUSE_WHEEL_UP: u16 = 64;
const MOUSE_WHEEL_DOWN: u16 = 65;

#[derive(Debug, PartialEq, Eq)]
enum MouseReport {
    /// More bytes are to come.
    Partial,
    Event(MouseEvent),
    /// Not a report of a button or the wheel, such as one of motion.
    Dropped,
}

/// Reads what `report`, which starts with [`MOUSE_REPORT`], holds so far.
fn mouse_report(report: &[u8]) -> MouseReport {
    let Some((&end, numbers)) = report[MOUSE_REPORT.len()..].split_last() else {
        return MouseReport::Partial;
    };
    let is_press = match end {
        b'M' => true,
        b'm' => false,
        b'0'..=b'9' | b';' if report.len() < MAX_MOUSE_REPORT_BYTES => {
            return MouseReport::Partial;
        }
        _ => return MouseReport::Dropped,
    };
    let numbers: Option<Vec<u16>> = std::str::from_utf8(numbers).ok().and_then(|numbers| {
        numbers
            .split(';')
            .map(|number| number.parse().ok())
            .collect()
    });
    let Some(&[code, column, row]) = numbers.as_deref() else {
        return MouseReport::Dropped;
    };
    let mut modifiers = KeyModifiers::NONE;
    for (bit, modifier) in [
        (MOUSE_SHIFT, KeyModifiers::SHIFT),
        (MOUSE_ALT, KeyModifiers::ALT),
        (MOUSE_CONTROL, KeyModifiers::CONTROL),
    ] {
        modifiers.set(modifier, code & bit != 0);
    }
    let button = |button| {
        if is_press {
            MouseEventKind::Down(button)
        } else {
            MouseEventKind::Up(button)
        }
    };
    let kind = match code & !(MOUSE_SHIFT | MOUSE_ALT | MOUSE_CONTROL) {
        0 => button(MouseButton::Left),
        1 => button(MouseButton::Middle),
        2 => button(MouseButton::Right),
        MOUSE_WHEEL_UP => MouseEventKind::ScrollUp,
        MOUSE_WHEEL_DOWN => MouseEventKind::ScrollDown,
        _ => return MouseReport::Dropped,
    };
    MouseReport::Event(MouseEvent {
        kind,
        column: column.saturating_sub(1),
        row: row.saturating_sub(1),
        modifiers,
    })
}

/// Whether the hosted Tick's card has the user's focus, as the host last reported it; a card
/// starts without it.
static TERMINAL_FOCUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn has_focus() -> bool {
    TERMINAL_FOCUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Waits up to `timeout_ms` for `fd` to have input, as `poll(2)` does: positive when it has,
/// zero on timeout, negative on error. macOS answers `poll` on `/dev/tty` with POLLNVAL at once,
/// which would leave a lone Esc waiting for the next key, so this uses `select(2)`.
fn wait_readable(fd: std::os::fd::RawFd, timeout_ms: i32) -> i32 {
    let mut readable: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe {
        libc::FD_ZERO(&mut readable);
        libc::FD_SET(fd, &mut readable);
    }
    // The field types are left to inference: libc deprecates naming `time_t` and `suseconds_t`
    // on musl, whose widths are changing.
    let mut timeout = libc::timeval {
        tv_sec: (timeout_ms / 1000) as _,
        tv_usec: ((timeout_ms % 1000) * 1000) as _,
    };
    unsafe {
        libc::select(
            fd + 1,
            &mut readable,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut timeout,
        )
    }
}

fn open_controlling_tty() -> std::io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .or_else(|_| {
            let fd = unsafe { libc::dup(libc::STDERR_FILENO) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let tty = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
            if !std::io::IsTerminal::is_terminal(&tty) {
                return Err(std::io::Error::other("stderr is not a TTY"));
            }
            Ok(tty)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> MouseReport {
        MouseReport::Event(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        })
    }

    #[test]
    fn an_sgr_report_is_a_press_a_release_or_a_turn_of_the_wheel_at_its_cell() {
        let left = MouseButton::Left;
        for (report, expected) in [
            (
                "\x1b[<0;12;3M",
                event(MouseEventKind::Down(left), 11, 2, KeyModifiers::NONE),
            ),
            (
                "\x1b[<0;12;3m",
                event(MouseEventKind::Up(left), 11, 2, KeyModifiers::NONE),
            ),
            (
                "\x1b[<18;1;1M",
                event(
                    MouseEventKind::Down(MouseButton::Right),
                    0,
                    0,
                    KeyModifiers::CONTROL,
                ),
            ),
            (
                "\x1b[<65;300;40M",
                event(MouseEventKind::ScrollDown, 299, 39, KeyModifiers::NONE),
            ),
        ] {
            assert_eq!(mouse_report(report.as_bytes()), expected, "{report:?}");
            // Every part of it on the way waits for the rest.
            for length in MOUSE_REPORT.len()..report.len() {
                assert_eq!(
                    mouse_report(&report.as_bytes()[..length]),
                    MouseReport::Partial
                );
            }
        }
    }

    #[test]
    fn a_report_of_motion_or_a_broken_one_is_dropped() {
        for report in [
            "\x1b[<32;5;5M",
            "\x1b[<0;5M",
            "\x1b[<0;5;99999M",
            "\x1b[<0;5;x",
            "\x1b[<000000000000000000000",
        ] {
            assert_eq!(
                mouse_report(report.as_bytes()),
                MouseReport::Dropped,
                "{report:?}"
            );
        }
    }
}
