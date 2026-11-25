//! One complete Ion station driven by audio: the link [`Station`], every
//! streaming receiver and the codecs. The host feeds it received 48 kHz
//! audio and plays the bursts it hands out.

use std::collections::VecDeque;
use std::sync::Arc;

use super::audio::{self, PhyAir, Receivers, RxPlot};
use super::frame::{AckInfo, Frame, Kind, Life, Tiny};
use super::harq::Soft;
use super::report::ChanClass;
use super::station::{Air, CONTROL, Config, Incoming, State, Station, TINY, frame_bits, user_hi, user_session};
use super::stream::{self, Ctl, STREAM, TONES};
use crate::chan::ChannelMeas;
use crate::level::{LADDER, Wave};

/// One burst sent or heard, for the operator's log.
#[derive(Clone, Debug)]
pub struct BurstNote {
    /// We sent it.
    pub tx: bool,
    /// Ladder level, for a data burst.
    pub level: Option<usize>,
    /// "DATA L6 MFSK R0 ×7", "ACK 2 111111 +6 dB", "CONREQ A>B", ...
    pub what: String,
    /// Heard: its SNR, and its codewords that failed.
    pub snr_db: Option<f32>,
    pub lost: u32,
    /// Sent: seconds on the air, lead-in included.
    pub secs: f64,
    /// A connect request: (from, to).
    pub calls: Option<(String, String)>,
    /// An ACK: the SNR it reports (how its sender hears the other side).
    pub reported_db: Option<f32>,
    /// When it was noted, on the clock of [`Node::poll`] and
    /// [`Node::push_audio`]: sent, as it was keyed; heard, once decoded
    /// (NaN: a net's burst, not timed).
    pub at: f64,
    /// Its codewords (none in a tiny burst).
    pub frames: u32,
    pub heard: Option<HeardNote>,
}

/// What the receiver measured of a burst heard.
#[derive(Clone, Copy, Debug)]
pub struct HeardNote {
    /// Seconds on the air, from its level and codewords.
    pub secs: f64,
    pub chan: ChannelMeas,
    /// The audio it came in: peak and RMS over about its length, and the
    /// RMS of the 0.3 s before it (NaN: not that much kept). Full scale
    /// is 1; the burst's decode trails its end, so the spans are a few
    /// tenths of a second late.
    pub audio: [f32; 3],
}

/// The level of the audio heard, in blocks of 0.1 s.
#[derive(Default)]
struct Meter {
    blocks: VecDeque<(f32, f32)>,
    peak: f32,
    sum: f32,
    n: usize,
}

impl Meter {
    const BLOCK: usize = 4_800;
    const KEEP: usize = 300;

    fn push(&mut self, samples: &[f32]) {
        for &v in samples {
            self.peak = self.peak.max(v.abs());
            self.sum += v * v;
            self.n += 1;
            if self.n == Self::BLOCK {
                if self.blocks.len() == Self::KEEP {
                    self.blocks.pop_front();
                }
                self.blocks.push_back((self.peak, self.sum / Self::BLOCK as f32));
                (self.peak, self.sum, self.n) = (0.0, 0.0, 0);
            }
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn read(&self, secs: f64) -> [f32; 3] {
        let k = ((secs * 10.0).ceil() as usize).clamp(1, self.blocks.len().max(1));
        let from = self.blocks.len().saturating_sub(k);
        let rms = |b: &mut dyn Iterator<Item = &(f32, f32)>| {
            let (s, n) = b.fold((0f32, 0usize), |a, x| (a.0 + x.1, a.1 + 1));
            if n == 0 { f32::NAN } else { (s / n as f32).sqrt() }
        };
        let peak = self.blocks.iter().skip(from).fold(f32::NAN, |m, x| m.max(x.0));
        [
            peak,
            rms(&mut self.blocks.iter().skip(from)),
            rms(&mut self.blocks.iter().skip(from.saturating_sub(3)).take(from.min(3))),
        ]
    }
}

/// A data burst heard, as its receiver saw it ([`Node::set_plot`]).
#[derive(Clone, Debug)]
pub struct BurstPlot {
    pub plot: RxPlot,
    /// Its log line ([`BurstNote::what`]), SNR and failed codewords.
    pub what: String,
    pub snr_db: f32,
    pub lost: u32,
}

/// A burst's log line, the calls of a connect request and the SNR an ACK
/// reports.
type Described = (String, Option<(String, String)>, Option<f32>);

/// The channel class an ACK reports, as the log shows it.
fn class_tags(c: ChanClass) -> &'static str {
    match (c.echo, c.doppler) {
        (false, false) => "",
        (true, false) => " ECHO",
        (false, true) => " DOPPLER",
        (true, true) => " ECHO DOPPLER",
    }
}

/// What a burst is, from its header and (control bursts) first frame.
fn describe(wave: Wave, code: usize, user: u16, extra: u16, first: Option<&[u8]>, frames: usize) -> Described {
    let mut reported = None;
    if wave == Wave::Lifeline && code == TINY {
        let what = match Life::decode(user_hi(user), extra) {
            Some(Life::Probe { snr_db }) => {
                reported = snr_db;
                snr_db.map_or("PROBE".into(), |s| format!("PROBE {s:+.0} dB"))
            }
            Some(Life::Report { snr_db }) => {
                reported = Some(snr_db);
                format!("REPORT {snr_db:+.0} dB")
            }
            Some(Life::Bye { weak }) => if weak { "BYE WEAK" } else { "BYE" }.into(),
            Some(Life::ByeAck) => "BYEACK".into(),
            None => "LIFELINE".into(),
        };
        return (what, None, reported);
    }
    let what = match code {
        TINY => match Tiny::decode(user_hi(user), extra) {
            Some(Tiny::Ack {
                burst,
                bitmap,
                snr_db,
                want_turn,
                want_disc,
                stored,
                class,
                ..
            }) => {
                reported = Some(snr_db);
                format!(
                    "ACK {burst} {bitmap:06b} {snr_db:+.0} dB{}{}{}{}",
                    class_tags(class),
                    if stored { " HARQ" } else { "" },
                    if want_turn { " TURN?" } else { "" },
                    if want_disc { " DISC?" } else { "" },
                )
            }
            Some(Tiny::ConnAck { snr_db, class, .. }) => {
                reported = Some(snr_db);
                format!("CONACK {snr_db:+.0} dB{}", class_tags(class))
            }
            Some(Tiny::Poll) => "POLL".into(),
            Some(Tiny::Turn { .. }) => "TURN".into(),
            Some(Tiny::Idle) => "IDLE".into(),
            Some(Tiny::DiscReq) => "DISC".into(),
            Some(Tiny::DiscAck) => "DISCACK".into(),
            None => "TINY".into(),
        },
        CONTROL => match first.and_then(Frame::decode) {
            Some(f) if f.kind == Kind::ConnReq => {
                let text: String = f
                    .payload
                    .iter()
                    .map(|&c| if c.is_ascii_graphic() { c as char } else { ' ' })
                    .collect();
                let mut it = text.split_whitespace();
                let (from, to) = (
                    it.next().unwrap_or("?").to_string(),
                    it.next().unwrap_or("?").to_string(),
                );
                return (format!("CONREQ {from}>{to}"), Some((from, to)), None);
            }
            Some(f) if f.kind == Kind::Stream => match Ctl::from_bytes(&f.payload) {
                Some(Ctl::Start { opt, len, .. }) => {
                    format!(
                        "STREAM START {len} B {}",
                        stream::OPTS[(opt as usize).min(stream::OPTS.len() - 1)].name
                    )
                }
                Some(Ctl::Go { opt, .. }) => {
                    format!(
                        "STREAM GO {}",
                        stream::OPTS[(opt as usize).min(stream::OPTS.len() - 1)].name
                    )
                }
                Some(Ctl::End { .. }) => "STREAM END".into(),
                Some(Ctl::Report { done, snr_db, .. }) => {
                    reported = Some(snr_db);
                    format!("STREAM REPORT {}", if done { "done" } else { "not done" })
                }
                None => "STREAM".into(),
            },
            Some(f) if f.kind == Kind::Ack => match AckInfo::from_bytes(&f.payload) {
                Some(a) => {
                    reported = Some(a.snr_db);
                    format!(
                        "ACK {} {} ok {:+.0} dB{}",
                        a.burst,
                        a.bitmap.count_ones(),
                        a.snr_db,
                        a.report.map_or("", |r| class_tags(r.class))
                    )
                }
                None => "ACK".into(),
            },
            _ => "CTRL".into(),
        },
        STREAM => format!(
            "PERIOD {}",
            stream::OPTS[((extra & 0xFF) as usize).min(stream::OPTS.len() - 1)].name
        ),
        TONES => stream::Msg::from_code(extra & 0xFF).map_or("TONES".into(), |m| m.name().to_string()),
        // Received long-frame bursts arrive as soft bits: no count yet.
        l if frames == 0 => format!("DATA {}", crate::sounding::level_name(l, LADDER[l].wave)),
        l => format!("DATA {} ×{frames}", crate::sounding::level_name(l, LADDER[l].wave)),
    };
    (what, None, reported)
}

/// Default silence before each burst: covers the radio's PTT-to-RF delay so
/// the preamble is not clipped.
pub const DEFAULT_LEAD_S: f64 = 0.2;

/// Silence between a CW ID and the burst after it.
const ID_GAP_S: f64 = 0.3;

/// [`PhyAir`] plus the lead-in silence.
pub struct NodeAir {
    pub lead_s: f64,
}

impl Air for NodeAir {
    fn duration(&self, wave: Wave, code: usize, bits: usize) -> f64 {
        self.lead_s + PhyAir.duration(wave, code, bits)
    }

    fn max_bits(&self, wave: Wave, code: usize) -> usize {
        PhyAir.max_bits(wave, code)
    }

    fn lead_s(&self) -> f64 {
        self.lead_s
    }
}

pub struct Node {
    ofdm_gain: f32,
    station: Station,
    rx: Receivers,
    bursts: Vec<Incoming>,
    lead: usize,
    /// Our burst is out (handed to the host and not yet finished).
    on_air: bool,
    /// SNR of the last burst we decoded.
    pub last_snr_db: Option<f32>,
    /// Bursts decoded, and their codewords that failed.
    pub bursts_heard: u32,
    pub codewords_failed: u32,
    journal: Vec<BurstNote>,
    meter: Meter,
    /// Mid-link CW ID this often (None: never, as in simulation).
    id_every_s: Option<f64>,
    /// We key ours (the waits for the peer's stay either way).
    own_id: bool,
    /// When we last keyed, and the peer whose ID length the station knows.
    last_key: f64,
    id_peer: String,
    /// Broadcast groups' bursts (by their ids) are kept for them as well.
    groups: Vec<u8>,
    group_in: Vec<Incoming>,
    plots: Vec<BurstPlot>,
    /// Stream gear, sending side: the audio heard since our period ended,
    /// for the tone detector, until it has decided.
    watch: Option<Vec<f32>>,
}

impl Node {
    pub fn new(cfg: Config, lead_s: f64) -> Self {
        let air: Arc<dyn Air> = Arc::new(NodeAir { lead_s });
        Self {
            ofdm_gain: 1.0,
            station: Station::new(cfg, air),
            rx: Receivers::new(),
            bursts: Vec::new(),
            lead: (lead_s * 48_000.0) as usize,
            on_air: false,
            last_snr_db: None,
            bursts_heard: 0,
            codewords_failed: 0,
            journal: Vec::new(),
            meter: Meter::default(),
            groups: Vec::new(),
            group_in: Vec::new(),
            plots: Vec::new(),
            id_every_s: None,
            own_id: true,
            last_key: f64::NEG_INFINITY,
            id_peer: String::new(),
            watch: None,
        }
    }

    /// On the air: a CW ID ahead of our first burst after each `every_s`
    /// of the link's ID clock ([`Station::link_t0`]), which the peer keeps
    /// too: its waits allow for our ID, ours for its.
    pub fn set_id_every(&mut self, every_s: Option<f64>) {
        self.id_every_s = every_s;
    }

    /// Off: we key no mid-link CW ID of our own. The peer may still key
    /// its own, and our waits go on allowing for it.
    pub fn set_own_id(&mut self, on: bool) {
        self.own_id = on;
    }

    /// Listening, with a burst coming in that may be a call
    /// ([`Receivers::control_in`]); whose, and for whom, its end tells.
    pub fn call_in(&self) -> bool {
        self.station.state() == State::Listening && self.rx.control_in()
    }

    /// Bursts sent and heard since the last call (at most the last 256).
    pub fn take_journal(&mut self) -> Vec<BurstNote> {
        std::mem::take(&mut self.journal)
    }

    /// Keep a decode plot of every data burst heard (off by default).
    pub fn set_plot(&mut self, on: bool) {
        self.rx.set_plot(on);
        if !on {
            self.plots.clear();
        }
    }

    /// Decode plots since the last call (at most the last 8).
    pub fn take_plots(&mut self) -> Vec<BurstPlot> {
        std::mem::take(&mut self.plots)
    }

    fn note(&mut self, n: BurstNote) {
        if self.journal.len() >= 256 {
            self.journal.remove(0);
        }
        self.journal.push(n);
    }

    /// A station config sized for the real codes, for `call`.
    pub fn config(call: &str) -> Config {
        audio::config(call)
    }

    pub fn station(&self) -> &Station {
        &self.station
    }

    pub fn station_mut(&mut self) -> &mut Station {
        &mut self.station
    }

    /// A 500 Hz station ([`Config::bw500`]): its calls and its receivers.
    /// For a new node ([`Receivers::set_bw500`]).
    pub fn set_bw500(&mut self, on: bool) {
        self.station.set_bw500(on);
        self.rx.set_bw500(on);
    }

    pub fn bw500(&self) -> bool {
        self.station.config().bw500
    }

    /// A 2.45 kHz station that answers 500 Hz calls too
    /// ([`Receivers::hear_narrow`]).
    pub fn hear_narrow(&mut self, on: bool) {
        self.rx.hear_narrow(on);
    }

    /// Received audio, 48 kHz, ending at `now`. Not decoded while our own
    /// burst is out (so we never decode ourselves), but counted on the
    /// receivers' clock.
    pub fn push_audio(&mut self, samples: &[f32], now: f64) {
        if self.on_air {
            self.rx.skip(samples.len());
            self.meter.clear();
            return;
        }
        self.meter.push(samples);
        self.bursts.clear();
        self.rx.expect(&self.station.expected());
        self.rx.stream_listen(self.station.stream_listen());
        self.rx.follow(self.station.session());
        self.rx.process(samples, &mut self.bursts);
        self.watch_tones(samples, now);
        let mut plots = self.rx.take_plots().into_iter();
        for inc in std::mem::take(&mut self.bursts) {
            let plot = plots.next().flatten();
            self.bursts_heard += 1;
            if self.groups.contains(&user_session(inc.user)) {
                self.group_in.push(inc.clone());
            }
            // Long-frame codewords are decoded (and counted) by the station.
            let before = self.station.stats().codewords_failed;
            self.last_snr_db = Some(inc.snr_db);
            self.station.on_rx(&inc, now);
            let long_failed = self.station.stats().codewords_failed - before;
            let short_failed = if inc.soft.is_some() {
                0
            } else {
                inc.frames.iter().filter(|f| f.is_none()).count() as u32
            };
            let lost = long_failed.max(short_failed);
            self.codewords_failed += lost;
            let first = inc.frames.first().and_then(|f| f.as_deref());
            let (what, calls, reported_db) = describe(inc.wave, inc.code, inc.user, inc.extra, first, inc.frames.len());
            if let Some(plot) = plot.filter(|_| inc.code < LADDER.len()) {
                if self.plots.len() >= 8 {
                    self.plots.remove(0);
                }
                self.plots.push(BurstPlot {
                    plot,
                    what: what.clone(),
                    snr_db: inc.snr_db,
                    lost,
                });
            }
            let frames = match &inc.soft {
                Some(Soft::Llrs(l)) if inc.code < LADDER.len() => l.len() / LADDER[inc.code].coded_bits(),
                _ => inc.frames.len(),
            };
            let secs = if inc.code < LADDER.len() || inc.code == CONTROL || inc.code == TINY {
                PhyAir.duration(inc.wave, inc.code, frame_bits(inc.code, frames))
            } else {
                0.0
            };
            self.note(BurstNote {
                tx: false,
                level: (inc.code < LADDER.len()).then_some(inc.code),
                what,
                snr_db: Some(inc.snr_db),
                lost,
                secs: 0.0,
                calls,
                reported_db,
                at: now,
                frames: frames as u32,
                heard: Some(HeardNote {
                    secs,
                    chan: inc.chan,
                    audio: self.meter.read(secs),
                }),
            });
        }
    }

    /// `n` samples the host did not hand over (we were keyed, or its echo
    /// was muted): they count on the receivers' clock, which the stream's
    /// timekeeping runs on.
    pub fn push_gap(&mut self, n: usize) {
        self.rx.skip(n);
    }

    /// Stream gear, sending side: after our period, listen for the
    /// receiver's tones, decide once the answer would be over, and hand
    /// what was heard to the station.
    fn watch_tones(&mut self, samples: &[f32], now: f64) {
        let Some(w) = self.station.stream_watch() else {
            self.watch = None;
            return;
        };
        let Some(buf) = self.watch.as_mut() else { return };
        buf.extend_from_slice(samples);
        let span = (stream::WATCH_S * 48_000.0) as usize;
        if buf.len() < span {
            return;
        }
        let buf = self.watch.take().unwrap();
        let plan = stream::tones::Plan::new(w.seed);
        let lo = 2_400;
        let h = stream::tones::detect(
            &plan,
            &buf,
            lo,
            span - stream::tones::answer_samples(),
            stream::tones::MARK,
        );
        if let Some(m) = h.msg {
            let inc = Incoming {
                wave: crate::level::FLOOR_WAVE,
                code: TONES,
                user: super::station::user_bits(CONTROL, self.station_session(), 0),
                extra: m.code() | ((w.seed & 0xFF) as u16) << 8,
                frames: Vec::new(),
                soft: None,
                snr_db: 10.0 * h.score.max(1e-3).log10(),
                chan: crate::chan::ChannelMeas::of_snr(0.0),
                slot: 0,
                thirds: [f32::NAN; 3],
                qrm_db: [f32::NAN; 3],
                third: None,
                grid: None,
            };
            self.station.on_rx(&inc, now);
            self.note(BurstNote {
                tx: false,
                level: None,
                what: m.name().into(),
                snr_db: None,
                lost: 0,
                secs: 0.0,
                calls: None,
                reported_db: None,
                at: now,
                frames: 0,
                heard: None,
            });
        }
    }

    fn station_session(&self) -> u8 {
        self.station.stream_seed().map_or(0, |s| (s >> 8) as u8)
    }

    /// Keep the bursts of the broadcast groups with these ids (for a
    /// [`super::bcast::BcastStation`] beside the link).
    pub fn set_groups(&mut self, ids: &[u8]) {
        if self.groups != ids {
            self.groups = ids.to_vec();
            self.group_in.clear();
        }
    }

    /// The groups' bursts heard since the last call.
    pub fn take_group(&mut self) -> Vec<Incoming> {
        std::mem::take(&mut self.group_in)
    }

    /// Receiving a burst, or transmitting one: not the moment to key. The
    /// lifeline's receiver counts only while the link holds.
    pub fn busy(&self) -> bool {
        // While streaming the schedule is the stream's: a receiver chasing
        // noise must not hold a period or an answer back.
        self.on_air
            || (self.rx.busy() && !self.station.streaming())
            || self.station.holding() && self.rx.lifeline_busy()
            || self.station.in_mfsk500() && self.rx.mfsk500_busy()
    }

    /// The slot meter: the third of the passband our receivers would have
    /// slice bursts in (0 the centre, 1 below, 2 above) and each third's
    /// score (lower is cleaner; `crate::slots`).
    pub fn band(&self) -> (u8, [f32; 3]) {
        self.rx.slot()
    }

    /// Audio to transmit now, if the station has something to send. The
    /// host plays it and calls [`Node::tx_done`] when the last sample has
    /// gone out.
    pub fn poll(&mut self, now: f64) -> Option<Vec<f32>> {
        if self.busy() {
            return None;
        }
        if let Some(every) = self.id_every_s
            && self.id_peer != self.station.peer()
        {
            self.id_peer = self.station.peer().to_string();
            let s = self.lead as f64 / 48_000.0
                + crate::sounding::cw(&format!("DE {}", self.id_peer)).len() as f64 / 48_000.0
                + ID_GAP_S;
            self.station.set_ids(every, s);
        }
        let b = self.station.poll_tx(now)?;
        let mut out = vec![0.0; self.lead];
        // The station ends a stream before an ID falls due; a period or an
        // answer never carries one (it would run into the other side's slot).
        let streamed = b.code == STREAM || b.code == TONES;
        if let (Some(every), Some(t0), false) = (self.id_every_s, self.station.link_t0(), streamed) {
            let due = t0 + ((now - t0) / every).floor() * every;
            if self.own_id && now - t0 >= every && due > self.last_key {
                out.extend(crate::sounding::cw(&format!("DE {}", self.station.call())));
                out.extend(std::iter::repeat_n(0.0, (ID_GAP_S * 48_000.0) as usize));
                self.note(BurstNote {
                    tx: true,
                    level: None,
                    what: "CW ID".into(),
                    snr_db: None,
                    lost: 0,
                    secs: out.len() as f64 / 48_000.0,
                    calls: None,
                    reported_db: None,
                    at: now,
                    frames: 0,
                    heard: None,
                });
            }
        }
        if b.code == TONES {
            out.extend(audio::transmit_tones(&b, self.rx.stream_state().0));
        } else {
            out.extend(audio::transmit_with(&b, self.ofdm_gain));
        }
        self.on_air = true;
        self.last_key = now;
        let first = b.frames.first().map(Vec::as_slice);
        let (mut what, calls, reported_db) = describe(b.wave, b.code, b.user, b.extra, first, b.frames.len());
        if b.cue {
            what.push_str(" CUE");
        }
        self.note(BurstNote {
            tx: true,
            level: (b.code < LADDER.len()).then_some(b.code),
            what,
            snr_db: None,
            lost: 0,
            secs: out.len() as f64 / 48_000.0,
            calls,
            reported_db,
            at: now,
            frames: b.frames.len() as u32,
            heard: None,
        });
        Some(out)
    }

    /// Extra level for OFDM bursts, dB ([`audio::ofdm_gain`]): on a real
    /// transmitter, so OFDM reads the same power as the steady carriers;
    /// 0 (the default) in simulation.
    pub fn set_ofdm_gain_db(&mut self, db: f32) {
        self.ofdm_gain = audio::ofdm_gain(db);
    }

    pub fn tx_done(&mut self, now: f64) {
        if self.on_air {
            self.on_air = false;
            self.station.on_tx_done(now);
            self.rx.stream_tx_end(None);
            self.watch = self.station.stream_watch().map(|_| Vec::new());
        }
    }

    /// MFSK cues our receivers have heard.
    pub fn cues_heard(&self) -> u64 {
        self.rx.cues_heard()
    }

    /// The stream acquisition's counters (receiving side).
    pub fn stream_acq(&self) -> stream::acq::AcqStats {
        self.rx.stream_state().1
    }

    pub fn on_air(&self) -> bool {
        self.on_air
    }
}
