//! A record of every link, for comparing what was tried on the air: one
//! file per link in `logs/sessions`, one JSON object per line. `start`
//! (who, when, the settings in force), then every burst sent and heard
//! with what the receiver measured, the link's state as it changes, and
//! `end` with the totals. No payload is kept. [`report`] reads one file,
//! or the two stations' files of one link against each other.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{LineWriter, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use ion::link::State;
use ion::link::node::BurstNote;
use serde::{Deserialize, Serialize};

use crate::ion_engine::IonStatus;

/// The format's version.
const VERSION: u32 = 1;
/// Bursts from before a link (the call that began it) kept this long.
const BEFORE_S: f64 = 60.0;
/// A burst under this many seconds is a short one in [`report`].
const SHORT_S: f64 = 1.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "rec", rename_all = "lowercase")]
pub enum Rec {
    Start(Start),
    Burst(Burst),
    Link(Link),
    End(End),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Start {
    pub v: u32,
    pub app: String,
    pub utc: DateTime<Utc>,
    pub call: String,
    pub peer: String,
    /// Settings and `ION_*` switches in force.
    pub set: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Burst {
    /// Sent: when it was keyed. Heard: when it was decoded, a little
    /// after its end.
    pub utc: DateTime<Utc>,
    /// The same on the engine's clock, seconds.
    pub t: f64,
    pub tx: bool,
    pub what: String,
    pub level: Option<usize>,
    /// Codewords in it.
    pub frames: u32,
    /// Seconds on the air (sent: with the lead-in).
    pub secs: f64,
    /// Heard: SNR in 2.4 kHz, and codewords that failed.
    pub snr_db: Option<f32>,
    pub lost: u32,
    /// An ACK: the SNR it reports.
    pub reported_db: Option<f32>,
    pub delay_ms: Option<f32>,
    pub doppler_hz: Option<f32>,
    pub eff_db: Option<f32>,
    pub freq_hz: Option<f32>,
    pub clock_ppm: Option<f32>,
    /// The receive audio over the burst (full scale 1) and the RMS of
    /// the 0.3 s before it.
    pub peak: Option<f32>,
    pub rms: Option<f32>,
    pub before_rms: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub t: f64,
    pub state: String,
    pub role: String,
    pub level: usize,
    pub target: usize,
    pub narrow: bool,
    pub peer_narrow: bool,
    pub holding: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct End {
    pub utc: DateTime<Utc>,
    pub peer: String,
    pub state: String,
    pub connected_s: f64,
    pub airtime_s: f64,
    pub bytes_acked: u64,
    pub bytes_received: u64,
    pub data_bursts: u32,
    pub control_bursts: u32,
    pub frames_sent: u32,
    pub frames_resent: u32,
    pub increments_sent: u32,
    pub harq_recovered: u32,
    pub codewords_failed: u32,
    pub polls: u32,
}

fn some(v: f32) -> Option<f32> {
    v.is_finite().then_some(v)
}

fn burst(b: &BurstNote, now: f64, utc: DateTime<Utc>) -> Burst {
    let t = if b.at.is_finite() { b.at } else { now };
    let h = b.heard;
    let audio = h.map_or([f32::NAN; 3], |h| h.audio);
    Burst {
        utc: utc - Duration::microseconds(((now - t) * 1e6) as i64),
        t,
        tx: b.tx,
        what: b.what.clone(),
        level: b.level,
        frames: b.frames,
        secs: h.map_or(b.secs, |h| h.secs),
        snr_db: b.snr_db.and_then(some),
        lost: b.lost,
        reported_db: b.reported_db.and_then(some),
        delay_ms: h.and_then(|h| some(h.chan.delay_ms)),
        doppler_hz: h.and_then(|h| some(h.chan.doppler_hz)),
        eff_db: h.and_then(|h| some(h.chan.eff_snr_db)),
        freq_hz: h.and_then(|h| some(h.chan.freq_hz)),
        clock_ppm: h.and_then(|h| some(h.chan.clock_ppm)),
        peak: some(audio[0]),
        rms: some(audio[1]),
        before_rms: some(audio[2]),
    }
}

fn link(s: &IonStatus, now: f64) -> Link {
    Link {
        t: now,
        state: format!("{:?}", s.state),
        role: format!("{:?}", s.role),
        level: s.level,
        target: s.target_level,
        narrow: s.narrow,
        peer_narrow: s.peer_narrow,
        holding: s.holding,
    }
}

fn file_part(call: &str) -> String {
    let s: String = call
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if s.is_empty() { "unknown".into() } else { s }
}

struct Open {
    out: LineWriter<File>,
    name: String,
    last: Option<Link>,
    /// The longest the link has been up (the status forgets at its end).
    linked_s: f64,
}

impl Open {
    fn write(&mut self, r: &Rec) {
        if let Ok(line) = serde_json::to_string(r) {
            let _ = writeln!(self.out, "{line}");
        }
    }

    fn step(&mut self, s: &IonStatus, bursts: impl Iterator<Item = Burst>, now: f64) {
        for b in bursts {
            self.write(&Rec::Burst(b));
        }
        self.linked_s = self.linked_s.max(s.connected_s);
        let l = link(s, now);
        if self.last.as_ref().is_none_or(|p| Link { t: now, ..p.clone() } != l) {
            self.write(&Rec::Link(l.clone()));
            self.last = Some(l);
        }
    }
}

pub struct Recorder {
    dir: PathBuf,
    open: Option<Open>,
    before: VecDeque<Burst>,
}

impl Recorder {
    pub fn new(dir: PathBuf) -> Self {
        Recorder {
            dir,
            open: None,
            before: VecDeque::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The status as the engine sends it out, at `now` on its clock.
    /// `set`: the settings, asked for when a record begins. The name of a
    /// record just closed.
    pub fn on_status(
        &mut self,
        call: &str,
        s: &IonStatus,
        now: f64,
        set: impl FnOnce() -> BTreeMap<String, String>,
    ) -> Option<String> {
        let utc = Utc::now();
        let up = matches!(s.state, State::Connecting | State::Connected | State::Disconnecting);
        if up && self.open.is_none() {
            self.begin(call, s, utc, set());
        }
        let bursts = s.bursts.iter().map(|b| burst(b, now, utc));
        let Some(o) = &mut self.open else {
            self.before.extend(bursts);
            while self.before.front().is_some_and(|b| now - b.t > BEFORE_S) {
                self.before.pop_front();
            }
            return None;
        };
        o.step(s, bursts, now);
        if up {
            return None;
        }
        self.end(s, utc)
    }

    /// The link's node is about to be replaced: its record closes on the
    /// status as it stands, whose totals the next one no longer has.
    pub fn close(&mut self, s: &IonStatus, now: f64) -> Option<String> {
        let utc = Utc::now();
        let o = self.open.as_mut()?;
        o.step(s, s.bursts.iter().map(|b| burst(b, now, utc)), now);
        self.end(s, utc)
    }

    fn end(&mut self, s: &IonStatus, utc: DateTime<Utc>) -> Option<String> {
        let mut o = self.open.take()?;
        o.write(&Rec::End(End {
            utc,
            peer: s.peer.clone(),
            state: format!("{:?}", s.state),
            connected_s: o.linked_s,
            airtime_s: s.airtime_s,
            bytes_acked: s.bytes_acked,
            bytes_received: s.bytes_received,
            data_bursts: s.data_bursts,
            control_bursts: s.control_bursts,
            frames_sent: s.frames_sent,
            frames_resent: s.frames_resent,
            increments_sent: s.increments_sent,
            harq_recovered: s.harq_recovered,
            codewords_failed: s.codewords_failed,
            polls: s.polls,
        }));
        Some(o.name)
    }

    fn begin(&mut self, call: &str, s: &IonStatus, utc: DateTime<Utc>, set: BTreeMap<String, String>) {
        let name = format!(
            "{}-{}-{}.jsonl",
            utc.format("%Y%m%d-%H%M%SZ"),
            file_part(call),
            file_part(&s.peer)
        );
        let file = std::fs::create_dir_all(&self.dir).and_then(|()| File::create(self.dir.join(&name)));
        let out = match file {
            Ok(f) => LineWriter::new(f),
            Err(e) => {
                log::warn!("{}: {e}", self.dir.join(&name).display());
                return;
            }
        };
        let mut o = Open {
            out,
            name,
            last: None,
            linked_s: 0.0,
        };
        o.write(&Rec::Start(Start {
            v: VERSION,
            app: env!("CARGO_PKG_VERSION").into(),
            utc,
            call: call.into(),
            peer: s.peer.clone(),
            set,
        }));
        for b in self.before.drain(..) {
            o.write(&Rec::Burst(b));
        }
        self.open = Some(o);
    }
}

pub fn read(path: &Path) -> std::io::Result<Vec<Rec>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

fn data_bursts(recs: &[Rec], tx: bool) -> Vec<&Burst> {
    recs.iter()
        .filter_map(|r| match r {
            Rec::Burst(b) if b.tx == tx && b.level.is_some() && b.frames > 0 => Some(b),
            _ => None,
        })
        .collect()
}

/// Sums over the bursts of one level and length class.
#[derive(Default, Clone, Copy)]
struct Row {
    bursts: u32,
    unheard: u32,
    frames: u32,
    lost: u32,
    secs: f64,
    snr: f64,
    read: u32,
}

impl Row {
    fn line(&self, out: &mut String, level: usize, short: bool, paired: bool) {
        let snr = if self.read > 0 {
            format!("{:+.0}", self.snr / self.read as f64)
        } else {
            "-".into()
        };
        let unheard = if paired { self.unheard.to_string() } else { "-".into() };
        let _ = writeln!(
            out,
            "| L{level} | {} | {} | {unheard} | {}/{} | {snr} | {:.0} |",
            if short { "short" } else { "long" },
            self.bursts,
            self.lost,
            self.frames,
            self.secs
        );
    }
}

fn table(out: &mut String, rows: &BTreeMap<(usize, bool), Row>, paired: bool) {
    out.push_str("| Level | Length | Bursts | Unheard | Codewords lost | SNR dB | Air s |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|\n");
    for (&(level, long), r) in rows {
        r.line(out, level, !long, paired);
    }
}

/// The clock of `b`'s station against `a`'s, seconds: the median of how
/// long after each of `a`'s data bursts ended `b` noted one of the same
/// level and size.
fn clock_offset(sent: &[&Burst], heard: &[&Burst]) -> f64 {
    let mut d: Vec<f64> = sent
        .iter()
        .filter_map(|s| {
            let end = s.utc + Duration::microseconds((s.secs * 1e6) as i64);
            heard
                .iter()
                .filter(|h| h.level == s.level && h.frames == s.frames)
                .map(|h| (h.utc - end).num_milliseconds() as f64 / 1e3)
                .filter(|d| d.abs() < 30.0)
                .min_by(|x, y| x.abs().total_cmp(&y.abs()))
        })
        .collect();
    if d.is_empty() {
        return 0.0;
    }
    d.sort_by(f64::total_cmp);
    d[d.len() / 2]
}

/// What `from` sent against what `to` heard of it.
fn pair(out: &mut String, from: &[Rec], to: &[Rec]) {
    let sent = data_bursts(from, true);
    let heard = data_bursts(to, false);
    let off = clock_offset(&sent, &heard);
    let mut used = vec![false; heard.len()];
    let mut rows: BTreeMap<(usize, bool), Row> = BTreeMap::new();
    for s in &sent {
        let end = s.utc + Duration::microseconds(((s.secs + off) * 1e6) as i64);
        let r = rows.entry((s.level.unwrap_or(0), s.secs >= SHORT_S)).or_default();
        r.bursts += 1;
        r.frames += s.frames;
        r.secs += s.secs;
        let hit = heard
            .iter()
            .enumerate()
            .filter(|(i, h)| !used[*i] && h.level == s.level)
            .map(|(i, h)| (i, ((h.utc - end).num_milliseconds() as f64 / 1e3).abs()))
            .filter(|(_, d)| *d < 2.0)
            .min_by(|x, y| x.1.total_cmp(&y.1));
        match hit {
            Some((i, _)) => {
                used[i] = true;
                r.lost += heard[i].lost;
                if let Some(v) = heard[i].snr_db {
                    r.snr += v as f64;
                    r.read += 1;
                }
            }
            None => {
                r.unheard += 1;
                r.lost += s.frames;
            }
        }
    }
    table(out, &rows, true);
}

fn who(recs: &[Rec]) -> String {
    recs.iter()
        .find_map(|r| match r {
            Rec::Start(s) => Some(s.call.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "?".into())
}

fn single(out: &mut String, recs: &[Rec]) {
    for r in recs {
        match r {
            Rec::Start(s) => {
                let _ = writeln!(out, "{} with {} from {} (Ion HF {})", s.call, s.peer, s.utc, s.app);
                let set: Vec<String> = s.set.iter().map(|(k, v)| format!("{k}={v}")).collect();
                let _ = writeln!(out, "{}\n", set.join(" "));
            }
            Rec::End(e) => {
                let rate = |b: u64| {
                    if e.connected_s > 0.0 {
                        b as f64 * 8.0 / e.connected_s
                    } else {
                        0.0
                    }
                };
                let _ = writeln!(
                    out,
                    "{}: {:.0} s linked, {:.0} s on the air; sent {} bytes ({:.0} bit/s), received {} ({:.0} bit/s); \
                     frames {} sent, {} again; codewords failed {}, saved by HARQ {}\n",
                    e.state,
                    e.connected_s,
                    e.airtime_s,
                    e.bytes_acked,
                    rate(e.bytes_acked),
                    e.bytes_received,
                    rate(e.bytes_received),
                    e.frames_sent,
                    e.frames_resent,
                    e.codewords_failed,
                    e.harq_recovered
                );
            }
            _ => {}
        }
    }
    for (tx, title) in [(true, "Sent"), (false, "Heard")] {
        let mut rows: BTreeMap<(usize, bool), Row> = BTreeMap::new();
        for b in data_bursts(recs, tx) {
            let r = rows.entry((b.level.unwrap_or(0), b.secs >= SHORT_S)).or_default();
            r.bursts += 1;
            r.frames += b.frames;
            r.lost += b.lost;
            r.secs += b.secs;
            if let Some(v) = b.snr_db {
                r.snr += v as f64;
                r.read += 1;
            }
        }
        if !rows.is_empty() {
            let _ = writeln!(out, "{title}:");
            table(out, &rows, false);
            out.push('\n');
        }
    }
}

/// One record summed up by level and burst length; with a second, the
/// other station's of the same link, each side's bursts against what the
/// other heard of them.
pub fn report(paths: &[PathBuf]) -> std::io::Result<String> {
    let files: Vec<Vec<Rec>> = paths.iter().map(|p| read(p)).collect::<Result<_, _>>()?;
    let mut out = String::new();
    for f in &files {
        single(&mut out, f);
    }
    if let [a, b] = files.as_slice() {
        for (x, y) in [(a, b), (b, a)] {
            let _ = writeln!(out, "{} sent, {} heard:", who(x), who(y));
            pair(&mut out, x, y);
            out.push('\n');
        }
    }
    Ok(out)
}
