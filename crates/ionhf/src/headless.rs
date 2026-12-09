//! The modem with no window (`ionhf --headless`), for a gateway or BBS
//! machine: the radio, the link and the host interface as the settings
//! file has them, the log to `logs/ionhf.log` and to stderr. Nothing is
//! written back to the settings. Ctrl-C or SIGTERM unkeys and stops.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ion::link::State;

use crate::Modem;
use crate::app::{burst_line, start_modem};
use crate::config::Config;
use crate::engine::{Msg, UiEvent};
use crate::history::History;
use crate::ion_engine::{IonCmd, IonEvent};
use crate::logbook::{Kind, Logbook};
use crate::theme;

static STOP: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
fn on_signals() {
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }
    let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

#[cfg(windows)]
fn on_signals() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::core::BOOL;

    unsafe extern "system" fn stop(_: u32) -> BOOL {
        STOP.store(true, Ordering::Relaxed);
        // On a closed console or a logoff the process ends when this
        // returns: give the radio time to unkey.
        let end = Instant::now() + Duration::from_secs(4);
        while !STOPPED.load(Ordering::Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        1
    }
    // SAFETY: the handler touches atomics and sleeps, on a thread Windows starts for it.
    unsafe {
        SetConsoleCtrlHandler(Some(stop), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn on_signals() {}

/// A release build for Windows has no console of its own: take the
/// terminal it was started from, so Ctrl-C reaches it.
pub fn attach_console() {
    #[cfg(windows)]
    // SAFETY: no arguments but a constant; failing (no parent console) is fine.
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

struct Headless {
    answer: bool,
    cmds: crossbeam_channel::Sender<IonCmd>,
    logbook: Logbook,
    hist: History,
    last_state: State,
}

impl Headless {
    fn line(&mut self, kind: Kind, text: impl Into<String>) {
        let text = text.into();
        match kind {
            Kind::Error => log::warn!("{text}"),
            _ => log::info!("{text}"),
        }
        self.logbook.push(kind, text);
    }

    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        match text.strip_prefix("! ") {
            Some(e) => self.line(Kind::Error, e),
            None => self.line(Kind::Link, text),
        }
    }

    fn event(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Spectrum(_) | UiEvent::Status(_) | UiEvent::Radio(_) => {}
            UiEvent::Warning(w) => self.line(Kind::Error, w),
            UiEvent::Host(note) => self.line(Kind::Host, note),
            UiEvent::Ion(IonEvent::Status(s)) => {
                let from = std::mem::replace(&mut self.last_state, s.state);
                if s.state != from {
                    match s.state {
                        State::Connecting | State::Connected if from == State::Listening => self.hist.new_link(),
                        State::Disconnected | State::Failed if self.answer => {
                            let _ = self.cmds.send(IonCmd::Listen);
                        }
                        _ => {}
                    }
                }
                self.hist.on_status(&s);
                let rows = self.hist.rows.len().min(s.bursts.len());
                let lines: Vec<_> = self
                    .hist
                    .rows
                    .iter()
                    .skip(self.hist.rows.len() - rows)
                    .map(burst_line)
                    .collect();
                for (kind, line) in lines {
                    self.line(kind, line);
                }
            }
            UiEvent::Ion(IonEvent::Received(bytes)) => {
                self.note(format!("{} received, no host", theme::bytes(bytes.len() as u64)))
            }
            UiEvent::Ion(IonEvent::Note(text)) => {
                let text = text.strip_prefix("Ion: ").unwrap_or(&text).to_string();
                self.note(text);
            }
            UiEvent::Ion(IonEvent::Plot(_) | IonEvent::Net(_)) => {}
        }
    }
}

/// Runs until a stop signal (or `quit` seconds, for tests); false if the
/// host interface could not start.
pub fn run(cfg: &Config, loopback: bool, mut modem: Modem, connect: Option<&str>, quit: Option<f64>) -> bool {
    on_signals();
    start_modem(cfg, loopback, &modem.msgs, &modem.threads, false);
    let cmds = modem.threads.ion.cmds.clone();
    let mut h = Headless {
        answer: cfg.answer,
        cmds: cmds.clone(),
        logbook: Logbook::new(),
        hist: History::new(),
        last_state: State::Idle,
    };
    h.note(format!(
        "Ion {} · {} · headless",
        env!("CARGO_PKG_VERSION"),
        if loopback {
            "loopback (LOOP answers)"
        } else {
            cfg.radio.backend.short()
        }
    ));
    if cfg.answer {
        let _ = cmds.send(IonCmd::Listen);
    }
    let host = match crate::host::spawn(
        cfg.host_port,
        cmds.clone(),
        modem.threads.ui_tx.clone(),
        modem.threads.radio.levels(),
    ) {
        Ok(host) => Some(host),
        Err(e) => {
            h.note(format!("! host port {}: {e}", cfg.host_port));
            None
        }
    };
    let ok = host.is_some();
    if let (true, Some(call)) = (ok, connect) {
        h.hist.new_link();
        let _ = cmds.send(IonCmd::Connect(call.trim().to_ascii_uppercase()));
    }

    let started = Instant::now();
    while ok && !STOP.load(Ordering::Relaxed) && quit.is_none_or(|q| started.elapsed().as_secs_f64() < q) {
        if let Ok(ev) = modem.events.recv_timeout(Duration::from_millis(100)) {
            h.event(ev);
        }
    }

    h.note("Stopping");
    // The host ports first: the radio can take seconds to let go, and
    // an Ion started meanwhile would find them still open.
    drop(host);
    let _ = cmds.send(IonCmd::Stop);
    let _ = modem.msgs.send(Msg::Shutdown);
    if let Some(e) = modem.threads.engine.take() {
        let _ = e.join();
    }
    modem.threads.radio.stop();
    STOPPED.store(true, Ordering::Relaxed);
    ok
}
