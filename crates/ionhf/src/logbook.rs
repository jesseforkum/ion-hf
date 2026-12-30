//! The log: every note, burst and host event, kept for the Log view and
//! written as it happens to `logs/ionhf.log` in the settings folder
//! ([`Config::dir`]), which rolls over to `ionhf.1.log` .. `ionhf.3.log`
//! by size. With a window, the modem's events reach the file from a thread
//! of their own ([`Logbook::keep`]): a window that is hidden or minimised
//! is not painted, and what waits for a frame would be written late.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{LineWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossbeam_channel::Receiver;
use eframe::egui::{self, Color32, RichText, text::LayoutJob};
use ion::link::State;

use crate::config::Config;
use crate::engine::UiEvent;
use crate::history::History;
use crate::ion_engine::IonEvent;
use crate::theme;

/// Lines kept for the view (the file keeps everything).
const KEEP: usize = 20_000;
/// The file rolls over past this many bytes; this many old ones stay.
const ROLL_BYTES: u64 = 2_000_000;
const OLD_FILES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Link,
    Tx,
    Rx,
    Host,
    Error,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Link => "LINK",
            Kind::Tx => "TX",
            Kind::Rx => "RX",
            Kind::Host => "HOST",
            Kind::Error => "ERR",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Kind::Link => theme::OK,
            Kind::Tx => theme::US,
            Kind::Rx => theme::PEER,
            Kind::Host => theme::NET,
            Kind::Error => theme::BAD,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Link,
    Bursts,
    Host,
    Errors,
}

impl Filter {
    const ALL: [Filter; 5] = [Filter::All, Filter::Link, Filter::Bursts, Filter::Host, Filter::Errors];

    fn name(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Link => "Link",
            Filter::Bursts => "Bursts",
            Filter::Host => "Host",
            Filter::Errors => "Errors",
        }
    }

    fn passes(self, k: Kind) -> bool {
        match self {
            Filter::All => true,
            Filter::Link => k == Kind::Link,
            Filter::Bursts => matches!(k, Kind::Tx | Kind::Rx),
            Filter::Host => k == Kind::Host,
            Filter::Errors => k == Kind::Error,
        }
    }
}

pub struct Line {
    /// UTC, "HH:MM:SS".
    pub at: String,
    pub kind: Kind,
    pub text: String,
}

impl Line {
    fn plain(&self) -> String {
        format!("{} {:<4} {}", self.at, self.kind.tag(), self.text)
    }
}

/// The log file, rolled over by size.
struct LogFile {
    dir: PathBuf,
    out: LineWriter<File>,
    bytes: u64,
}

impl LogFile {
    fn path(dir: &std::path::Path, n: usize) -> PathBuf {
        if n == 0 {
            dir.join("ionhf.log")
        } else {
            dir.join(format!("ionhf.{n}.log"))
        }
    }

    fn open(dir: PathBuf) -> std::io::Result<LogFile> {
        std::fs::create_dir_all(&dir)?;
        let f = OpenOptions::new().create(true).append(true).open(Self::path(&dir, 0))?;
        let bytes = f.metadata().map_or(0, |m| m.len());
        Ok(LogFile {
            dir,
            out: LineWriter::new(f),
            bytes,
        })
    }

    fn roll(&mut self) -> std::io::Result<()> {
        let _ = self.out.flush();
        for n in (0..OLD_FILES).rev() {
            let from = Self::path(&self.dir, n);
            if from.exists() {
                std::fs::rename(&from, Self::path(&self.dir, n + 1))?;
            }
        }
        *self = LogFile::open(self.dir.clone())?;
        Ok(())
    }

    fn write(&mut self, line: &str) {
        if self.bytes > ROLL_BYTES
            && let Err(e) = self.roll()
        {
            log::warn!("log roll-over: {e}");
        }
        if self.out.write_all(line.as_bytes()).is_ok() {
            self.bytes += line.len() as u64;
        }
    }
}

/// The log file, shared by the window and the thread that keeps it.
#[derive(Clone)]
struct LogSink(Arc<Mutex<Option<LogFile>>>);

impl LogSink {
    fn write(&self, kind: Kind, text: &str) {
        let Ok(mut file) = self.0.lock() else { return };
        if let Some(f) = file.as_mut() {
            f.write(&format!(
                "{} {:<4} {}\n",
                chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ"),
                kind.tag(),
                text
            ));
        }
    }
}

/// The lines the modem's events make, as the window shows them.
struct EventLines {
    hist: History,
    last_state: State,
}

impl EventLines {
    fn note(text: &str) -> (Kind, String) {
        match text.strip_prefix("! ") {
            Some(e) => (Kind::Error, e.to_string()),
            None => (Kind::Link, text.to_string()),
        }
    }

    fn of(&mut self, ev: &UiEvent) -> Vec<(Kind, String)> {
        match ev {
            UiEvent::Warning(w) => vec![(Kind::Error, w.clone())],
            UiEvent::Host(note) => vec![(Kind::Host, note.clone())],
            UiEvent::Ion(IonEvent::Status(s)) => {
                let from = std::mem::replace(&mut self.last_state, s.state);
                if from == State::Listening && matches!(s.state, State::Connecting | State::Connected) {
                    self.hist.new_link();
                }
                self.hist.on_status(s);
                let rows = self.hist.rows.len().min(s.bursts.len());
                self.hist
                    .rows
                    .iter()
                    .skip(self.hist.rows.len() - rows)
                    .map(crate::app::burst_line)
                    .collect()
            }
            UiEvent::Ion(IonEvent::Received(bytes)) => {
                vec![Self::note(&format!(
                    "{} received, no host",
                    theme::bytes(bytes.len() as u64)
                ))]
            }
            UiEvent::Ion(IonEvent::Note(text)) => vec![Self::note(text.strip_prefix("Ion: ").unwrap_or(text))],
            _ => Vec::new(),
        }
    }
}

pub struct Logbook {
    lines: VecDeque<Line>,
    file: LogSink,
    filter: Filter,
    search: String,
    /// The view was at its newest line when last drawn.
    live: bool,
    jump_live: bool,
}

impl Logbook {
    pub fn new() -> Self {
        let file = match LogFile::open(Self::dir()) {
            Ok(f) => Some(f),
            Err(e) => {
                log::warn!("{}: {e}", Self::dir().display());
                None
            }
        };
        Logbook {
            lines: VecDeque::new(),
            file: LogSink(Arc::new(Mutex::new(file))),
            filter: Filter::All,
            search: String::new(),
            live: true,
            jump_live: false,
        }
    }

    pub fn dir() -> PathBuf {
        Config::dir().join("logs")
    }

    /// The modem's events go to the file from a thread of this, as they
    /// come, and on to the window, which shows their lines
    /// ([`Logbook::view`]) when it is next painted.
    pub fn keep(&self, events: Receiver<UiEvent>) -> Receiver<UiEvent> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let file = self.file.clone();
        std::thread::spawn(move || {
            let mut lines = EventLines {
                hist: History::new(),
                last_state: State::Idle,
            };
            for ev in events {
                for (kind, text) in lines.of(&ev) {
                    file.write(kind, &text);
                }
                if tx.send(ev).is_err() {
                    break;
                }
            }
        });
        rx
    }

    pub fn push(&mut self, kind: Kind, text: impl Into<String>) {
        let text = text.into();
        self.file.write(kind, &text);
        self.view(kind, text);
    }

    /// A line for the view only: [`Logbook::keep`] wrote it to the file.
    pub fn view(&mut self, kind: Kind, text: impl Into<String>) {
        let line = Line {
            at: chrono::Utc::now().format("%H:%M:%S").to_string(),
            kind,
            text: text.into(),
        };
        if self.lines.len() >= KEEP {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Show only errors, from the newest.
    pub fn show_errors(&mut self) {
        self.filter = Filter::Errors;
        self.jump_live = true;
    }

    fn shown(&self) -> Vec<&Line> {
        let needle = self.search.trim().to_lowercase();
        self.lines
            .iter()
            .filter(|l| self.filter.passes(l.kind))
            .filter(|l| needle.is_empty() || l.text.to_lowercase().contains(&needle))
            .collect()
    }

    /// The lines shown, as text.
    fn text(&self) -> String {
        self.shown().iter().map(|l| l.plain() + "\n").collect()
    }

    /// Writes the lines shown to a new file beside the log; says where.
    fn save(&mut self) {
        let path = Self::dir().join(format!("saved-{}.txt", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
        let text = self.text();
        match std::fs::create_dir_all(Self::dir()).and_then(|()| std::fs::write(&path, text)) {
            Ok(()) => self.push(Kind::Link, format!("Log saved: {}", path.display())),
            Err(e) => self.push(Kind::Error, format!("{}: {e}", path.display())),
        }
    }

    fn open_folder(&mut self) {
        let dir = Self::dir();
        let _ = std::fs::create_dir_all(&dir);
        let program = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        if let Err(e) = std::process::Command::new(program).arg(&dir).spawn() {
            self.push(Kind::Error, format!("{program} {}: {e}", dir.display()));
        }
    }

    /// Toolbar, then the lines: they follow the newest until scrolled
    /// back; LIVE returns to it.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let mut copy = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("LOG").monospace().strong().color(theme::MUTED));
            ui.add_space(6.0);
            for f in Filter::ALL {
                if ui.selectable_label(self.filter == f, f.name()).clicked() {
                    self.filter = f;
                }
            }
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search")
                    .desired_width(150.0),
            );
            if !self.search.is_empty() && ui.small_button("×").clicked() {
                self.search.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Folder").clicked() {
                    self.open_folder();
                }
                if ui.button("Save").clicked() {
                    self.save();
                }
                copy = ui.button("Copy").clicked();
                let live = self.live && !self.jump_live;
                let text =
                    RichText::new("LIVE")
                        .monospace()
                        .strong()
                        .color(if live { theme::OK } else { theme::MUTED });
                if ui
                    .add(egui::Button::new(text).selected(live))
                    .on_hover_text("Follow the newest")
                    .clicked()
                {
                    self.jump_live = true;
                }
            });
        });
        if copy {
            ui.ctx().copy_text(self.text());
        }
        ui.add_space(2.0);

        let shown = self.shown();
        let font = egui::FontId::monospace(12.0);
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        let mut area = egui::ScrollArea::both()
            .auto_shrink([false, false])
            .stick_to_bottom(true);
        if self.jump_live {
            // Not f32::MAX: show_rows makes a row number of it, which panics.
            let bottom = shown.len() as f32 * (row_h + ui.spacing().item_spacing.y);
            area = area.vertical_scroll_offset(bottom);
        }
        let style = ui.style().clone();
        let out = egui::Frame::new()
            .fill(theme::BG)
            .stroke(egui::Stroke::new(1.0, theme::LINE))
            .inner_margin(egui::Margin::symmetric(6, 4))
            .show(ui, |ui| {
                area.show_rows(ui, row_h, shown.len(), |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for l in &shown[range] {
                        let mut job = LayoutJob::default();
                        let ink = if l.kind == Kind::Error { theme::BAD } else { theme::TEXT };
                        for part in [
                            RichText::new(format!("{} ", l.at))
                                .font(font.clone())
                                .color(theme::MUTED),
                            RichText::new(format!("{:<5}", l.kind.tag()))
                                .font(font.clone())
                                .color(l.kind.color()),
                            RichText::new(&l.text).font(font.clone()).color(ink),
                        ] {
                            part.append_to(&mut job, &style, egui::FontSelection::Default, egui::Align::Center);
                        }
                        ui.add(egui::Label::new(job).extend());
                    }
                })
            })
            .inner;
        let bottom = out.state.clamped_offset().y + out.inner_rect.height() >= out.content_size.y - row_h;
        self.live = bottom;
        self.jump_live = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file gets an event's line when the event comes, before any
    /// window has taken it.
    #[test]
    fn events_reach_the_file_without_a_frame() {
        let dir = std::env::temp_dir().join(format!("ionhf-logbook-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let b = Logbook {
            lines: VecDeque::new(),
            file: LogSink(Arc::new(Mutex::new(Some(LogFile::open(dir.clone()).unwrap())))),
            filter: Filter::All,
            search: String::new(),
            live: false,
            jump_live: false,
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let out = b.keep(rx);
        tx.send(UiEvent::Host("Host connected from 127.0.0.1:1".into()))
            .unwrap();
        tx.send(UiEvent::Ion(IonEvent::Note("Ion: calling N0ZZZ".into())))
            .unwrap();
        tx.send(UiEvent::Ion(IonEvent::Note("! no radio".into()))).unwrap();
        let last = out.iter().nth(2);
        assert!(matches!(last, Some(UiEvent::Ion(IonEvent::Note(_)))));
        let text = std::fs::read_to_string(LogFile::path(&dir, 0)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].ends_with("HOST Host connected from 127.0.0.1:1"), "{text}");
        assert!(lines[1].ends_with("LINK calling N0ZZZ"), "{text}");
        assert!(
            lines[2].ends_with(&format!("{:<4} no radio", Kind::Error.tag())),
            "{text}"
        );
        assert!(b.lines.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn book(lines: usize) -> Logbook {
        let mut b = Logbook {
            lines: VecDeque::new(),
            file: LogSink(Arc::new(Mutex::new(None))),
            filter: Filter::All,
            search: String::new(),
            live: false,
            jump_live: false,
        };
        for n in 0..lines {
            b.push(Kind::Link, format!("line {n}"));
        }
        b
    }

    #[test]
    fn live_jumps_to_the_end() {
        for lines in [0, 3, 2000] {
            let mut b = book(lines);
            let ctx = egui::Context::default();
            for _ in 0..3 {
                b.jump_live = true;
                let _ = ctx.run_ui(egui::RawInput::default(), |ui| b.show(ui));
            }
            assert!(b.live, "{lines} lines");
        }
    }
}
