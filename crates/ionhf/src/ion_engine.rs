//! The Ion worker thread: owns the link [`Node`], the broadcast groups
//! a host program opens ([`BcastStation`]) and, while one is up, a net
//! ([`NetNode`], in place of the link); takes
//! received audio from the DSP thread and commands from the UI, and hands
//! back bursts to transmit, status and received bytes. Decoding a burst
//! takes tens of milliseconds, so it stays off the DSP and loopback threads.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ion::link::bcast::{BcastConfig, BcastEvent, BcastStation};
use ion::link::net::{
    Caps, MAX_LINE, MAX_OFFERS, NetConfig, NetEvent, NetNode, NetStats, ObjectId, Precedence, RosterEntry, Traffic,
};
use ion::link::node::{DEFAULT_LEAD_S, NodeAir};
use ion::link::{Air, Gear, Node, Role, State};

use crate::engine::{Msg, SAMPLE_RATE, UiEvent};

/// CW ID at least this often during a link, and once at its end (§97.119:
/// the calls inside Ion frames do not count while the protocol is not
/// publicly documented). Under 10 minutes, as the next burst may be late.
const ID_EVERY_S: f64 = 570.0;
/// A broadcast run has ended once nothing more has gone for this long:
/// its CW ID.
const BCAST_ID_HOLD_S: f64 = 10.0;
/// From the end of the closing station's CW ID to the start of ours.
const ID_GAP_S: f64 = 1.5;
/// After a link the station that did not close it holds its broadcasts
/// this much longer than the one that did, seconds: long enough to hear
/// the other's burst begin.
const BCAST_AFTER_LINK_S: f64 = 4.0;
/// In a net, past [`ID_EVERY_S`]: how long net control waits for a burst
/// of its own that nobody answers before it takes any gap for its ID.
const NET_ID_GRACE_S: f64 = 20.0;
/// How long a host program's DISCONNECT waits for what is queued to go.
pub const HOST_DRAIN_S: f64 = 30.0;
/// Net control sends its Close this many times, a longest burst apart
/// (`NetStation::close`); it has gone once nothing more has gone for a
/// longest burst and this long.
const NET_CLOSE_BURSTS: f64 = 3.0;
const NET_END_SLACK_S: f64 = 1.0;

/// From the DSP thread.
#[derive(Debug)]
pub enum IonIn {
    /// Received audio (48 kHz), only while we are not keyed.
    Audio(Vec<f32>),
    /// Our burst has finished playing (or was aborted).
    TxDone,
    /// Received samples not passed on (we were keyed, or just after).
    Gap(usize),
}

/// From the UI.
#[derive(Clone, Debug)]
pub enum IonCmd {
    SetCall(String),
    Listen,
    Connect(String),
    Send(Vec<u8>),
    /// Close the link politely (this keys the radio for the goodbye).
    Disconnect,
    /// Close it once what is queued has been acknowledged, within
    /// [`HOST_DRAIN_S`] (a host program's DISCONNECT).
    DisconnectWhenSent,
    /// Drop everything locally, without transmitting.
    Stop,
    /// As [`IonCmd::Stop`], but a net that is up stays (a host client that
    /// never attached to it): there is no link while one is.
    StopLink,
    /// End a call or link now (a host program gave up): what is on the
    /// air stops, then our CW ID goes out if we have keyed since the last.
    GiveUp,
    /// Extra level for OFDM bursts on the air, dB (0 to 3).
    SetOfdmDb(f32),
    /// The link's choice of level, from the next link on (at once while
    /// none is up).
    SetGear(Gear),
    /// The whole-burst clipper on or off, from the next burst on.
    SetBurstClip(bool),
    /// Offer the stream gear, from the next link on (at once while none
    /// is up).
    SetStream(bool),
    /// Whether a link narrows itself for QRM (`Config::auto_narrow`).
    SetAutoNarrow(bool),
    /// Keep a record of every link in this folder (`crate::session`;
    /// `None`: keep none).
    Record(Option<std::path::PathBuf>),
    /// A Winlink host interface takes the link's received bytes and status
    /// (`None`: it has gone).
    AttachHost(Option<Sender<crate::host::HostIn>>),
    /// A host program opens a broadcast group on its KISS port `port`.
    GroupOpen(u8, String),
    GroupClose(u8),
    /// A frame for the group on `port`; `tag`: told back once it is sent.
    GroupSend(u8, Vec<u8>, Option<u16>),
    /// KISS persistence P for every group.
    GroupPersist(u8),
    /// Decode plots of the bursts heard (off by default).
    Plot(bool),
    /// The third we ask slice bursts in (`ion::slots`: 0 the centre, 1
    /// below, 2 above; `None`: the slot meter's), at once.
    SetSlice(Option<u8>),
    /// Keep the link to the slice levels both ways, at once.
    SetNarrow(bool),
    /// A 500 Hz station (the host's `BW500`): calls and answers in the
    /// narrow wave only. Takes effect once no link is up.
    SetBw500(bool),
    /// Run the net with this name, as net control (not while a link is up).
    NetStart(String),
    /// Join this net (empty: the first one heard).
    NetJoin(String),
    /// Member: traffic for net control. Net control: a bulletin for all.
    NetSend(Vec<u8>),
    /// As [`IonCmd::NetSend`], counted in [`NetStatus::items`] (the Net
    /// section's traffic, so it can tell when its own is delivered).
    NetItem(Vec<u8>),
    /// Net control: a message for one member. Member: for net control only
    /// (taken as such before it is known).
    NetSendTo(String, Vec<u8>),
    /// After a `NetSend`/`NetSendTo` from a host's ACKMODE frame: tells the
    /// host (as [`crate::host::HostIn::GroupSent`]) once the net has it.
    NetAck(u16),
    /// Net control: check-ins open or closed.
    NetCheckins(bool),
    /// Net control: a beacon now, not at the end of the interval.
    NetBeacon,
    /// Net control: close the net (transmits). Member: leave it (keys
    /// nothing but our CW ID).
    NetClose,
    /// What we announce at check-in, from the next net on.
    NetCaps(Caps),
    /// The check-in line, at most [`MAX_LINE`] bytes (empty: none).
    NetLine(String),
    /// The traffic we list.
    NetTraffic(Traffic),
    /// Net control: an object to offer the net.
    NetOffer(Vec<u8>),
    /// Net control: stop offering it.
    NetWithdraw(ObjectId),
    /// Net control: the calls expected to check in, from the next net on.
    NetRegulars(Vec<String>),
    /// Where a member keeps the objects it receives, from the next net on
    /// (`None`: only while in the net).
    NetStore(Option<std::path::PathBuf>),
    /// A host's CLEANTXBUFFER: drop what is queued (`upto`: only host
    /// offsets before it); `vara`: the limbo counts as gone. Answered with
    /// [`crate::host::HostIn::Clean`].
    Clean {
        upto: Option<u64>,
        vara: bool,
    },
    /// A host's TIMEOUT: close the link after this long idle, this link and
    /// later ones (`None`: never).
    IdleClose(Option<f64>),
    /// A host's TXPOWER: everything we transmit this many dB below the
    /// operator's drive, from the next burst (see [`host_gain`]).
    TxPowerDb(f32),
    /// The operator's CW ID setting. Off: we key none, at a link's end or
    /// during one; one on the air ends, and the waits for other stations'
    /// IDs stay.
    SetCwId(bool),
    /// A host's RETRIES: its calls go out this many times (`None`: Ion's
    /// own count), from the next call on.
    CallTries(Option<u32>),
}

/// Most a host may take the transmit audio down, dB.
pub const TX_POWER_MIN_DB: f32 = -60.0;

/// Linear gain for a host's TXPOWER of `db`. Never above 1: a host can
/// only lower Ion's output below what the operator set, never raise it.
pub fn host_gain(db: f32) -> f32 {
    let db = if db.is_nan() {
        0.0
    } else {
        db.clamp(TX_POWER_MIN_DB, 0.0)
    };
    10f32.powf(db / 20.0).min(1.0)
}

/// Audio to the transmitter, at a host's TXPOWER of `db`.
fn key(engine: &Sender<Msg>, db: f32, mut audio: Vec<f32>) {
    let g = host_gain(db);
    if g < 1.0 {
        for x in &mut audio {
            *x *= g;
        }
    }
    let _ = engine.send(Msg::IonTx(audio));
}

/// R, W, P or E, as the host interface writes a precedence.
pub fn precedence_letter(p: Precedence) -> char {
    match p {
        Precedence::Routine => 'R',
        Precedence::Welfare => 'W',
        Precedence::Priority => 'P',
        Precedence::Emergency => 'E',
    }
}

pub fn precedence_of(letter: &str) -> Option<Precedence> {
    [
        Precedence::Routine,
        Precedence::Welfare,
        Precedence::Priority,
        Precedence::Emergency,
    ]
    .into_iter()
    .find(|&p| letter.len() == 1 && letter.starts_with(precedence_letter(p)))
}

/// "2 P SHORT", as `NET TRAFFIC` writes traffic.
pub fn traffic_words(t: Traffic) -> String {
    let short = if t.short { " SHORT" } else { "" };
    format!("{} {}{short}", t.items, precedence_letter(t.precedence))
}

/// The net as the UI and the host interface see it.
#[derive(Clone, Debug, Default)]
pub struct NetStatus {
    pub ncs: bool,
    pub net: String,
    pub ncs_call: Option<String>,
    /// Member: our slot.
    pub slot: Option<u8>,
    /// Net control: everyone checked in.
    pub roster: Vec<RosterEntry>,
    /// Member: the stations announced so far.
    pub members: Vec<(u8, String)>,
    /// Member: the relay we go through (net control cannot reach us).
    pub relay: Option<String>,
    /// Member: the stations we relay for.
    pub leaves: Vec<String>,
    /// What we announced at check-in.
    pub caps: Caps,
    /// Net control: check-ins open.
    pub open: bool,
    /// Bytes still to send.
    pub pending: usize,
    /// Net control closed it (its Close bursts may still be going out).
    pub closed: bool,
    pub rounds: u32,
    /// The traffic we listed at check-in.
    pub traffic: Traffic,
    /// The objects on offer by index, which `RosterEntry::holds` counts
    /// in (a member: as last heard).
    pub offers: [Option<ObjectId>; MAX_OFFERS],
    /// [`IonCmd::NetItem`]s handled so far (ever, not per net).
    pub items: u32,
    /// Net control: seconds to the next beacon (check-ins open).
    pub beacon_in: Option<f64>,
    pub stats: NetStats,
}

#[derive(Clone, Debug)]
pub struct IonStatus {
    pub state: State,
    pub role: Role,
    pub peer: String,
    pub level: usize,
    /// SNR of the last burst heard.
    pub snr_db: Option<f32>,
    pub bytes_acked: u64,
    pub bytes_received: u64,
    pub pending: usize,
    pub data_bursts: u32,
    pub frames_resent: u32,
    /// HARQ increments we sent.
    pub increments_sent: u32,
    /// Receiving side: codewords decoded only thanks to HARQ combining,
    /// and codewords still lost after combining.
    pub harq_recovered: u32,
    pub codewords_failed: u32,
    pub polls: u32,
    pub on_air: bool,
    /// A burst is being received.
    pub busy: bool,
    /// Seconds since the link came up (0 when not connected).
    pub connected_s: f64,
    /// The level the peer's last SNR report allows.
    pub target_level: usize,
    pub frames_sent: u32,
    pub control_bursts: u32,
    /// Seconds we have been on the air this link.
    pub airtime_s: f64,
    /// Bursts sent and heard since the last status.
    pub bursts: Vec<ion::link::node::BurstNote>,
    /// The third of the passband our slice bursts go in (the peer's pick)
    /// and the one our receivers would like the peer's in, 0 the centre, 1
    /// below, 2 above (`ion::slots`); each third's score here (lower is
    /// cleaner).
    pub slot_tx: u8,
    pub slot_rx: u8,
    pub band: [f32; 3],
    /// The link holds below the floor (`ion` docs/link.md, Lifeline).
    pub holding: bool,
    /// The slice pinned by hand (`None`: the meter's pick), and whether
    /// the link is narrowed: by us (for QRM or by hand), by the peer.
    pub slice_pick: Option<u8>,
    /// Narrow held by hand (ours).
    pub narrow_hand: bool,
    /// A 500 Hz station ([`IonCmd::SetBw500`]), and whether the link (or
    /// the call under way) is a 500 Hz one.
    pub bw500: bool,
    pub link500: bool,
    pub narrow: bool,
    pub peer_narrow: bool,
    /// Why the link ended, once it has.
    pub end: Option<ion::link::station::End>,
    /// Broadcast groups open, and the stations heard in them lately (call,
    /// S/N), newest first.
    pub groups: Vec<String>,
    pub heard: Vec<(String, f32)>,
    /// Our CW ID is on the air.
    pub cw_id: bool,
    /// Listening, and a burst that may be a call is coming in.
    pub call_in: bool,
    /// The stream gear and the cues.
    pub stream: Box<StreamView>,
    /// The net we are in, if any.
    pub net: Option<Box<NetStatus>>,
    /// A host's CLEANTXBUFFER limbo, unsettled: host offsets from, the
    /// first byte not yet acknowledged, to; and its bytes unacknowledged
    /// (in `pending`).
    pub limbo: Option<(u64, u64, u64)>,
    pub limbo_bytes: usize,
}

/// What the stream and cue lamps need.
#[derive(Clone, Debug, Default)]
pub struct StreamView {
    pub gear: ion::link::StreamStatus,
    /// Cues we sent and heard so far.
    pub cues: u64,
}

#[derive(Clone, Debug)]
pub enum IonEvent {
    Status(Box<IonStatus>),
    Received(Vec<u8>),
    Note(String),
    /// A burst heard, as its receiver saw it ([`IonCmd::Plot`]).
    Plot(Arc<ion::link::node::BurstPlot>),
    /// Something happened in the net. [`NetEvent::Closed`] also when we
    /// leave it, or it is dropped.
    Net(NetEvent),
}

/// The worker's command channel, and its audio channel for the DSP thread.
pub struct IonHandle {
    pub cmds: Sender<IonCmd>,
    pub audio: Sender<IonIn>,
    _thread: std::thread::JoinHandle<()>,
}

/// How long `call`'s CW ID keys the radio, s.
fn id_secs(call: &str) -> f64 {
    DEFAULT_LEAD_S + ion::sounding::cw(&format!("DE {call}")).len() as f64 / SAMPLE_RATE as f64
}

/// Mid-net CW ID now, `keyed_s` after we first keyed since the last:
/// net control after a burst of its own that nobody answers at once (or,
/// past [`NET_ID_GRACE_S`], after any), a member after any of its own.
fn net_id_now(ncs: bool, keyed_s: f64, answer_expected: bool) -> bool {
    keyed_s >= ID_EVERY_S && (!ncs || !answer_expected || keyed_s >= ID_EVERY_S + NET_ID_GRACE_S)
}

/// Our own station's node, with OFDM at the on-air level (the loopback test
/// stations stay at 0 dB).
fn on_air_node(call: &str, gear: Gear, stream: bool, ofdm_db: f32, idle_close: Option<f64>) -> Node {
    let mut cfg = Node::config(call);
    cfg.gear = gear;
    cfg.stream = stream;
    let mut n = Node::new(cfg, DEFAULT_LEAD_S);
    n.set_ofdm_gain_db(ofdm_db);
    n.set_id_every(Some(ID_EVERY_S));
    n.station_mut().set_idle_close(idle_close);
    n
}

pub fn spawn(my_call: String, engine: Sender<Msg>, ui: Sender<UiEvent>, repaint: Box<dyn Fn() + Send>) -> IonHandle {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
    let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
    let thread = std::thread::Builder::new()
        .name("ion".into())
        .spawn(move || Worker::new(my_call, engine, ui, repaint).run(cmd_rx, audio_rx))
        .expect("spawn ion thread");
    IonHandle {
        cmds: cmd_tx,
        audio: audio_tx,
        _thread: thread,
    }
}

struct Worker {
    node: Node,
    /// Extra level for our OFDM bursts, dB.
    ofdm_db: f32,
    gear: Gear,
    stream: bool,
    /// A Winlink host (Pat, Winlink Express) driving the link.
    host: Option<Sender<crate::host::HostIn>>,
    call: String,
    engine: Sender<Msg>,
    ui: Sender<UiEvent>,
    repaint: Box<dyn Fn() + Send>,
    start: Instant,
    last_state: State,
    connected_at: Option<f64>,
    /// We have keyed since our last CW ID.
    keyed_since_id: bool,
    /// When our CW ID goes out (the link has ended).
    id_due: Option<f64>,
    /// Our CW ID is playing.
    id_on_air: bool,
    /// The call our owed CW ID is for, when it is not ours any more.
    id_call: Option<String>,
    /// We asked for the goodbye (so we ID first).
    closing: bool,
    /// Broadcast groups, beside the link; sessions go first.
    bcast: BcastStation,
    /// KISS port → group, and back.
    ports: BTreeMap<u8, usize>,
    /// The broadcast burst is on the air.
    bcast_on_air: bool,
    /// When we first keyed after our last CW ID.
    keyed_from: Option<f64>,
    /// Decode plots wanted (kept across new nodes).
    plot: bool,
    slice_pick: Option<u8>,
    narrow: bool,
    auto_narrow: bool,
    bw500: bool,
    /// The stream was on at the last look (for the log).
    streaming: bool,
    recorder: Option<crate::session::Recorder>,
    /// Broadcast bursts sent since the last status, for the log.
    bcast_sent: Vec<ion::link::node::BurstNote>,
    /// The net, while one is up: it has the radio, and `node` is neither
    /// fed nor polled.
    net: Option<NetNode>,
    /// Its longest burst, when our last burst in it ended, and net
    /// control's Close bursts sent so far.
    net_max_burst_s: f64,
    net_tx_end: f64,
    net_close_sent: u32,
    net_items: u32,
    net_caps: Caps,
    net_line: String,
    net_traffic: Traffic,
    net_store: Option<std::path::PathBuf>,
    net_regulars: Vec<String>,
    /// The host's TIMEOUT, for every link.
    idle_close: Option<f64>,
    /// The host's TXPOWER, dB (0: the operator's drive).
    tx_db: f32,
    /// The operator's setting: we key CW IDs.
    cw_id: bool,
    /// The host's RETRIES, as tries.
    call_tries: Option<u32>,
}

impl Worker {
    fn new(call: String, engine: Sender<Msg>, ui: Sender<UiEvent>, repaint: Box<dyn Fn() + Send>) -> Self {
        let bcast_call = call.clone();
        Self {
            node: on_air_node(&call, Gear::default(), true, ion::link::audio::OFDM_AIR_GAIN_DB, None),
            ofdm_db: ion::link::audio::OFDM_AIR_GAIN_DB,
            gear: Gear::default(),
            stream: true,
            host: None,
            call,
            engine,
            ui,
            repaint,
            start: Instant::now(),
            last_state: State::Idle,
            connected_at: None,
            keyed_since_id: false,
            id_due: None,
            id_on_air: false,
            id_call: None,
            closing: false,
            bcast: BcastStation::new(
                BcastConfig::new(&bcast_call),
                Arc::new(NodeAir { lead_s: DEFAULT_LEAD_S }) as Arc<dyn Air>,
            ),
            ports: BTreeMap::new(),
            bcast_on_air: false,
            keyed_from: None,
            plot: false,
            slice_pick: None,
            narrow: false,
            auto_narrow: false,
            recorder: None,
            bw500: false,
            streaming: false,
            bcast_sent: Vec::new(),
            net: None,
            net_max_burst_s: 0.0,
            net_tx_end: 0.0,
            net_close_sent: 0,
            net_items: 0,
            net_caps: Caps::default(),
            net_line: String::new(),
            net_traffic: Traffic::default(),
            net_store: None,
            net_regulars: Vec::new(),
            idle_close: None,
            tx_db: 0.0,
            cw_id: true,
            call_tries: None,
        }
    }

    fn send_host(&mut self, m: crate::host::HostIn) {
        if let Some(h) = &self.host
            && h.send(m).is_err()
        {
            self.host = None;
        }
    }

    /// A limbo the link has settled, for the host.
    fn settled(&mut self) {
        if let Some(s) = self.node.station_mut().take_settled() {
            self.send_host(crate::host::HostIn::Settled(s));
        }
    }

    fn port_of(&self, group: usize) -> Option<u8> {
        self.ports.iter().find(|(_, g)| **g == group).map(|(&p, _)| p)
    }

    /// What the groups heard and sent, for the host.
    fn bcast_events(&mut self) {
        use crate::host::HostIn;
        for e in self.bcast.take_events() {
            let m = match e {
                BcastEvent::Frame { group, data } => self.port_of(group).map(|p| HostIn::GroupFrame(p, data)),
                BcastEvent::Heard { group, call, snr_db } => {
                    self.port_of(group).map(|p| HostIn::GroupHeard(p, call, snr_db))
                }
                BcastEvent::Lost { group, frames } => self.port_of(group).map(|p| HostIn::GroupLost(p, frames)),
                BcastEvent::Dropped { group, .. } => self.port_of(group).map(|p| HostIn::GroupDropped(p, 1)),
                BcastEvent::Sent { tag } => Some(HostIn::GroupSent(tag)),
            };
            if let Some(m) = m {
                self.send_host(m);
            }
        }
    }

    /// A CW ID for `call`, with the PTT lead-in.
    fn id_audio(call: &str) -> Vec<f32> {
        let mut a = vec![0.0; (DEFAULT_LEAD_S * SAMPLE_RATE as f64) as usize];
        a.extend(ion::sounding::cw(&format!("DE {call}")));
        a
    }

    /// A new link or net: a CW ID still owed for the last goes first.
    fn id_before_session(&mut self, now: f64) {
        if let Some(t) = self.id_due.as_mut() {
            *t = t.min(now);
        }
    }

    /// The link has ended: our CW ID, now if we closed it (or it failed),
    /// else once the peer's own ID is over.
    ///
    /// Broadcasts wait for both IDs (a station sending its ID does not hear
    /// the other's broadcast, and would start its own on top of it), and
    /// the two stations do not start together: the one that closed the
    /// link goes first, the other [`BCAST_AFTER_LINK_S`] later, by when it
    /// hears the first.
    fn schedule_id(&mut self, now: f64, peer: &str) {
        if !peer.is_empty() {
            let ids = id_secs(&self.call) + id_secs(peer) + 2.0 * ID_GAP_S + 2.0 * DEFAULT_LEAD_S;
            let turn = if self.closing { 0.0 } else { BCAST_AFTER_LINK_S };
            self.bcast.hold_until(now + ids + turn);
        }
        if !self.keyed_since_id || self.id_due.is_some() {
            return;
        }
        let wait = if self.closing || peer.is_empty() {
            0.0
        } else {
            id_secs(peer) + ID_GAP_S
        };
        self.id_due = Some(now + wait);
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Before the node goes: its link's record takes its totals, and the
    /// bursts not yet shown go out with this last status.
    fn close_record(&mut self) {
        if !self.recorder.as_ref().is_some_and(|r| r.is_open()) {
            return;
        }
        let s = self.status_now();
        let now = self.now();
        if let Some(name) = self.recorder.as_mut().and_then(|r| r.close(&s, now)) {
            self.note(format!("Ion: session record {name}"));
        }
        self.send_host(crate::host::HostIn::Status(Box::new(s.clone())));
        self.event(IonEvent::Status(Box::new(s)));
    }

    fn event(&self, ev: IonEvent) {
        let _ = self.ui.try_send(UiEvent::Ion(ev));
        (self.repaint)();
    }

    fn note(&self, text: impl Into<String>) {
        self.event(IonEvent::Note(text.into()));
    }

    /// A fresh node (keeps nothing of the old link).
    fn reset(&mut self) {
        if self.node.on_air() {
            let _ = self.engine.send(Msg::Abort);
        }
        let cut_short = !matches!(
            self.node.station().state(),
            State::Idle | State::Listening | State::Disconnected | State::Failed
        );
        self.node.station_mut().end_limbo();
        self.settled();
        self.close_record();
        self.node = on_air_node(&self.call, self.gear, self.stream, self.ofdm_db, self.idle_close);
        self.node.set_plot(self.plot);
        self.node.set_own_id(self.cw_id);
        self.node.station_mut().set_slot_pick(self.slice_pick);
        self.node.station_mut().set_narrow(self.narrow);
        self.node.station_mut().set_qrm_narrow(self.auto_narrow);
        self.node.set_bw500(self.bw500);
        self.connected_at = None;
        self.closing = false;
        // A link cut short still gets its ID, before anything new; one
        // already scheduled (after the peer's own) or playing stands.
        if cut_short && self.keyed_since_id && self.id_due.is_none() && !self.id_on_air {
            self.id_due = Some(self.now());
        }
    }

    /// The channel is in use: the net's receiver while a net is up (the
    /// link's hears nothing then), else the link's.
    fn channel_busy(&self) -> bool {
        match &self.net {
            Some(n) => n.busy(),
            None => self.node.busy(),
        }
    }

    fn linked(&self) -> bool {
        matches!(
            self.node.station().state(),
            State::Connecting | State::Connected | State::Disconnecting
        )
    }

    /// A net in place of the link (which stays as it was, unheard, until
    /// the net is over).
    fn start_net(&mut self, name: String, ncs: bool) {
        let name = name.trim().to_ascii_uppercase();
        let why = if self.call.is_empty() || (ncs && name.is_empty()) {
            Some("! a net needs your call (Setup) and a net name")
        } else if self.bw500 {
            Some("! 500 Hz only: a net is 2.45 kHz wide")
        } else if self.linked() {
            Some("! a link is up: no net until it ends")
        } else if self.node.on_air() {
            Some("! a burst is on the air: no net until it ends")
        } else {
            None
        };
        if let Some(why) = why {
            self.note(why);
            self.send_host(crate::host::HostIn::Net(NetEvent::Closed));
            return;
        }
        if self.net.is_some() {
            self.note("! already in a net");
            return;
        }
        self.id_before_session(self.now());
        let mut cfg = NetConfig::new(&self.call, &name, ncs);
        cfg.caps = self.net_caps;
        cfg.line = self.net_line.clone();
        cfg.traffic = self.net_traffic;
        cfg.store = self.net_store.clone();
        cfg.regulars = self.net_regulars.clone();
        self.net_max_burst_s = cfg.max_burst_s;
        self.net_tx_end = self.now();
        self.net_close_sent = 0;
        let mut n = NetNode::new(cfg, DEFAULT_LEAD_S);
        n.set_ofdm_gain_db(self.ofdm_db);
        self.net = Some(n);
        self.note(match (ncs, name.is_empty()) {
            (true, _) => format!("Ion net {name}: net control"),
            (false, true) => "Ion net: joining the first net heard".to_string(),
            (false, false) => format!("Ion net {name}: joining"),
        });
    }

    /// Ends our part in the net at once (a member leaves; net control's
    /// net just stops), with our CW ID now if `id`.
    fn leave_net(&mut self, id: bool) {
        let Some(mut n) = self.net.take() else { return };
        if n.on_air() {
            let _ = self.engine.send(Msg::Abort);
        }
        let mut events = n.station_mut().take_events();
        if !n.station().closed() {
            events.push(NetEvent::Closed);
        }
        self.forward_net(events);
        if id && self.keyed_since_id && self.id_due.is_none() && !self.id_on_air {
            self.id_due = Some(self.now());
        }
    }

    /// Net events to the screen and the host.
    fn forward_net(&mut self, events: Vec<NetEvent>) {
        for e in events {
            self.send_host(crate::host::HostIn::Net(e.clone()));
            self.event(IonEvent::Net(e));
        }
    }

    /// A new check-in line or traffic, to the net we are in (the next one
    /// takes them at check-in).
    fn apply_net_prefs(&mut self) {
        let Some(n) = self.net.as_mut() else { return };
        n.set_line(&self.net_line);
        n.set_traffic(self.net_traffic);
    }

    /// The net is over: net control's once its Close bursts have gone (our
    /// CW ID at once), a member's once it heard the Close (its CW ID after
    /// the rest of net control's and its CW ID, members in slot order).
    fn net_over(&mut self, now: f64) {
        let Some(n) = &self.net else { return };
        let s = n.station();
        if !s.closed() || n.on_air() {
            return;
        }
        let name = s.net_name().to_string();
        if s.is_ncs() {
            if self.net_close_sent == 0 || now < self.net_tx_end + self.net_max_burst_s + NET_END_SLACK_S {
                return;
            }
            self.leave_net(true);
        } else {
            let ncs = s.ncs_call().unwrap_or_default().to_string();
            let slot = s.slot().unwrap_or(0) as f64;
            let wait = NET_CLOSE_BURSTS * self.net_max_burst_s
                + NET_END_SLACK_S
                + id_secs(&ncs)
                + ID_GAP_S
                + slot * (id_secs(&self.call) + ID_GAP_S);
            let relaying = s.close_pending();
            if self.keyed_since_id && self.id_due.is_none() && !self.id_on_air {
                self.id_due = Some(now + wait);
            }
            // A relay passes the Close on to its leaves first (its ID still
            // counted from when it heard the Close).
            if relaying {
                return;
            }
            self.leave_net(false);
        }
        self.note(format!("Ion net {name}: closed"));
    }

    /// Mid-net CW ID, once [`ID_EVERY_S`] has passed since we first keyed:
    /// right after a burst of ours that nobody answers at once (net
    /// control), or after any of ours (a member, which may cost it an
    /// acknowledgement it then misses).
    fn net_id_due(&self, now: f64) -> bool {
        let Some(n) = &self.net else { return false };
        let s = n.station();
        self.keyed_from
            .is_some_and(|t| net_id_now(s.is_ncs(), now - t, s.expectation(now).is_some()))
    }

    fn net_status(&self) -> Option<NetStatus> {
        let n = self.net.as_ref()?;
        let s = n.station();
        Some(NetStatus {
            ncs: s.is_ncs(),
            net: s.net_name().to_string(),
            ncs_call: s
                .ncs_call()
                .map(str::to_string)
                .or_else(|| s.is_ncs().then(|| self.call.clone())),
            slot: s.slot(),
            roster: if s.is_ncs() { s.roster(self.now()) } else { Vec::new() },
            members: s.members().iter().map(|(&k, v)| (k, v.clone())).collect(),
            relay: s.relay_call(),
            leaves: s.leaf_calls(),
            caps: s.caps(),
            open: s.is_open(),
            pending: s.pending(),
            closed: s.closed(),
            rounds: s.stats.rounds,
            traffic: self.net_traffic,
            offers: s.offers(),
            items: self.net_items,
            beacon_in: s.beacon_in(self.now()),
            stats: s.stats.clone(),
        })
    }

    fn net_command(&mut self, cmd: IonCmd) {
        match cmd {
            IonCmd::NetStart(name) => self.start_net(name, true),
            IonCmd::NetJoin(name) => self.start_net(name, false),
            IonCmd::NetSend(bytes) => match self.net.as_mut() {
                Some(n) => n.station_mut().send(&bytes),
                None => self.note("! not in a net"),
            },
            IonCmd::NetItem(bytes) => {
                self.net_items += 1;
                self.net_command(IonCmd::NetSend(bytes));
            }
            IonCmd::NetSendTo(call, bytes) => {
                let call = call.trim().to_ascii_uppercase();
                let ok = self.net.as_mut().is_some_and(|n| {
                    let s = n.station_mut();
                    if s.is_ncs() {
                        s.send_to(&call, &bytes)
                    } else if s.ncs_call().is_none_or(|c| c == call) {
                        s.send(&bytes);
                        true
                    } else {
                        false
                    }
                });
                if !ok {
                    self.note(format!("! not sent: {call} is not in the net, or not net control"));
                }
            }
            IonCmd::NetAck(tag) => {
                if self.net.is_some() {
                    self.send_host(crate::host::HostIn::GroupSent(tag));
                }
            }
            IonCmd::NetCheckins(open) => {
                if let Some(n) = self.net.as_mut().filter(|n| n.station().is_ncs()) {
                    n.station_mut().set_open(open);
                }
            }
            IonCmd::NetBeacon => {
                if let Some(n) = self.net.as_mut().filter(|n| n.station().is_ncs()) {
                    n.station_mut().beacon_now();
                }
            }
            IonCmd::NetClose => match self.net.as_ref().map(|n| n.station().is_ncs()) {
                Some(true) => {
                    if let Some(n) = self.net.as_mut() {
                        n.station_mut().close();
                    }
                }
                Some(false) => {
                    let name = self.net.as_ref().map(|n| n.station().net_name().to_string());
                    self.leave_net(true);
                    self.note(format!("Ion net {}: left", name.unwrap_or_default()));
                }
                None => {}
            },
            IonCmd::NetCaps(c) => self.net_caps = c,
            IonCmd::NetLine(line) => {
                let mut line = line.trim().to_string();
                while line.len() > MAX_LINE {
                    line.pop();
                }
                self.net_line = line;
                self.apply_net_prefs();
            }
            IonCmd::NetTraffic(t) => {
                self.net_traffic = t;
                self.apply_net_prefs();
            }
            IonCmd::NetOffer(data) => match self.net.as_mut().filter(|n| n.station().is_ncs()) {
                Some(n) => {
                    let id = n.offer(&data);
                    self.note(format!("Ion net: offering {id}"));
                }
                None => self.note("! only net control offers objects"),
            },
            IonCmd::NetWithdraw(id) => {
                if let Some(n) = self.net.as_mut().filter(|n| n.station().is_ncs()) {
                    n.station_mut().withdraw(id);
                }
            }
            IonCmd::NetRegulars(calls) => {
                self.net_regulars = calls
                    .iter()
                    .map(|c| c.trim().to_ascii_uppercase())
                    .filter(|c| !c.is_empty())
                    .collect();
            }
            IonCmd::NetStore(dir) => self.net_store = dir,
            _ => {}
        }
    }

    fn command(&mut self, cmd: IonCmd) {
        let now = self.now();
        match cmd {
            IonCmd::SetCall(c) => {
                let c = c.trim().to_ascii_uppercase();
                if c != self.call {
                    self.leave_net(true);
                    if self.keyed_since_id {
                        self.id_call.get_or_insert_with(|| self.call.clone());
                    }
                    self.bcast.set_call(&c);
                    self.call = c;
                    self.reset();
                }
            }
            IonCmd::Listen => {
                if self.call.is_empty() {
                    self.note("! set your call in Settings first");
                    return;
                }
                self.reset();
                self.node.station_mut().listen();
                self.note(format!("Ion: listening as {}", self.call));
            }
            IonCmd::Connect(peer) => {
                let peer = peer.trim().to_ascii_uppercase();
                if self.call.is_empty() || peer.is_empty() || peer.contains(char::is_whitespace) {
                    self.note("! Ion needs your call (Settings) and one call to connect to");
                    return;
                }
                if self.net.is_some() {
                    self.note("! in a net: no link until it ends");
                    return;
                }
                self.reset();
                self.id_before_session(now);
                if let Some(n) = self.call_tries {
                    self.node.station_mut().set_call_tries(n);
                }
                self.node.station_mut().connect(&peer, now);
                self.note(format!("Ion: calling {peer}"));
            }
            IonCmd::Send(bytes) => self.node.station_mut().send(&bytes),
            IonCmd::Disconnect => {
                self.closing = true;
                self.node.station_mut().disconnect();
            }
            IonCmd::DisconnectWhenSent => {
                self.closing = true;
                self.node.station_mut().disconnect_when_sent(now, HOST_DRAIN_S);
            }
            IonCmd::StopLink if self.net.is_some() => {}
            IonCmd::Stop | IonCmd::StopLink => {
                // Stop cuts a CW ID or a broadcast burst that is playing,
                // and drops the broadcast queue, too.
                if self.id_on_air || self.bcast_on_air {
                    self.id_on_air = false;
                    self.bcast_on_air = false;
                    let _ = self.engine.send(Msg::Abort);
                }
                let mut dropped: BTreeMap<usize, u32> = BTreeMap::new();
                for g in self.bcast.abort() {
                    *dropped.entry(g).or_default() += 1;
                }
                for (g, n) in dropped {
                    if let Some(p) = self.port_of(g) {
                        self.send_host(crate::host::HostIn::GroupDropped(p, n));
                    }
                }
                self.leave_net(false);
                self.reset();
                // Stop keys nothing, not even the ID (it goes out at the end
                // of the next link instead).
                self.id_due = None;
                self.id_call = None;
                self.note("Ion: stopped");
            }
            IonCmd::GiveUp => {
                let calling = self.node.station().state() == State::Connecting;
                self.reset();
                self.note(if calling {
                    "Ion: stopped calling"
                } else {
                    "Ion: stopped"
                });
            }
            IonCmd::AttachHost(h) => self.host = h,
            IonCmd::Clean { upto, vara } => {
                let r = self.node.station_mut().clean(upto, vara);
                self.send_host(crate::host::HostIn::Clean(r));
                // BUFFER as it now stands, at once.
                let s = self.status();
                self.send_host(crate::host::HostIn::Status(Box::new(s.clone())));
                self.event(IonEvent::Status(Box::new(s)));
            }
            IonCmd::IdleClose(s) => {
                self.idle_close = s;
                self.node.station_mut().set_idle_close(s);
            }
            IonCmd::TxPowerDb(db) => self.tx_db = db,
            IonCmd::SetCwId(on) => {
                self.cw_id = on;
                self.node.set_own_id(on);
            }
            IonCmd::CallTries(n) => self.call_tries = n,
            IonCmd::GroupOpen(port, name) => {
                if let Some(old) = self.ports.remove(&port) {
                    self.bcast.close(old);
                }
                let g = self.bcast.open(&name);
                self.ports.insert(port, g);
            }
            IonCmd::GroupClose(port) => {
                if let Some(g) = self.ports.remove(&port) {
                    let n = self.bcast.close(g).len() as u32;
                    if n > 0 {
                        self.send_host(crate::host::HostIn::GroupDropped(port, n));
                    }
                }
            }
            IonCmd::GroupSend(port, data, tag) => {
                let sent = self.ports.get(&port).is_some_and(|&g| self.bcast.send(g, &data, tag));
                if !sent {
                    self.send_host(crate::host::HostIn::GroupDropped(port, 1));
                }
            }
            IonCmd::GroupPersist(p) => self.bcast.set_persistence(p),
            IonCmd::Plot(on) => {
                self.plot = on;
                self.node.set_plot(on);
            }
            IonCmd::SetSlice(k) => {
                self.slice_pick = k;
                self.node.station_mut().set_slot_pick(k);
            }
            IonCmd::SetNarrow(on) => {
                self.narrow = on;
                self.node.station_mut().set_narrow(on);
            }
            IonCmd::SetBw500(on) => {
                if on && self.net.is_some() {
                    self.note("! a net is up: it is 2.45 kHz wide");
                } else if on != self.bw500 {
                    self.bw500 = on;
                    self.note(if on { "500 Hz links only" } else { "2.45 kHz links" });
                }
                // A link that is up keeps its width: applied once it ends
                // (`run`).
            }
            IonCmd::SetOfdmDb(db) => {
                self.ofdm_db = db;
                self.node.set_ofdm_gain_db(db);
                if let Some(n) = self.net.as_mut() {
                    n.set_ofdm_gain_db(db);
                }
            }
            IonCmd::SetBurstClip(on) => ion::phy::set_td_clip(on),
            IonCmd::SetGear(g) => {
                self.gear = g;
                self.refresh_idle();
            }
            IonCmd::SetStream(on) => {
                self.stream = on;
                self.refresh_idle();
            }
            IonCmd::SetAutoNarrow(on) => {
                self.auto_narrow = on;
                self.refresh_idle();
            }
            IonCmd::Record(dir) => self.recorder = dir.map(crate::session::Recorder::new),
            net => self.net_command(net),
        }
    }

    /// A fresh node for new settings, unless a link is up.
    fn refresh_idle(&mut self) {
        match self.node.station().state() {
            State::Idle | State::Disconnected | State::Failed => self.reset(),
            State::Listening => {
                self.reset();
                self.node.station_mut().listen();
            }
            _ => {}
        }
    }

    /// A log line when the stream gear starts or stops.
    fn stream_note(&mut self) {
        let s = self.node.station().stream_status();
        if s.on == self.streaming {
            return;
        }
        self.streaming = s.on;
        let opt = s.opt.map_or("", |o| ion::link::stream::OPTS[o].name);
        self.note(if s.on {
            format!(
                "Ion: stream on, {} {opt}",
                if s.sending { "sending" } else { "receiving" }
            )
        } else {
            format!("Ion: stream off after {} periods", s.period)
        });
    }

    fn status(&mut self) -> IonStatus {
        let s = self.status_now();
        if let Some(mut r) = self.recorder.take() {
            if let Some(name) = r.on_status(&self.call, &s, self.now(), || self.settings()) {
                self.note(format!("Ion: session record {name}"));
            }
            self.recorder = Some(r);
        }
        s
    }

    /// The settings a link runs under, for its record.
    fn settings(&self) -> std::collections::BTreeMap<String, String> {
        let mut set: std::collections::BTreeMap<String, String> = [
            ("gear", format!("{:?}", self.gear)),
            ("stream", self.stream.to_string()),
            ("ofdm_db", self.ofdm_db.to_string()),
            ("bw500", self.bw500.to_string()),
            ("auto_narrow", self.auto_narrow.to_string()),
            ("narrow", self.narrow.to_string()),
            ("slice", format!("{:?}", self.slice_pick)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        set.extend(std::env::vars().filter(|(k, _)| k.starts_with("ION_")));
        set
    }

    fn status_now(&mut self) -> IonStatus {
        let mut bursts = self.node.take_journal();
        bursts.append(&mut self.bcast_sent);
        if let Some(n) = self.net.as_mut() {
            bursts.append(&mut n.take_journal());
        }
        let (_, band) = self.node.band();
        let s = self.node.station();
        let st = s.stats();
        let (narrow, peer_narrow, slot_rx) = s.narrow_state();
        IonStatus {
            slice_pick: self.slice_pick,
            narrow_hand: self.narrow,
            bw500: self.bw500,
            link500: s.link500(),
            narrow,
            peer_narrow,
            slot_tx: s.slots().0,
            slot_rx,
            band,
            target_level: s.target_level(),
            frames_sent: st.frames_sent,
            control_bursts: st.control_bursts,
            airtime_s: st.airtime_s,
            bursts,
            state: s.state(),
            role: s.role(),
            peer: s.peer().to_string(),
            level: s.level(),
            snr_db: self.node.last_snr_db,
            bytes_acked: st.bytes_acked,
            bytes_received: st.bytes_received,
            pending: s.pending(),
            data_bursts: st.data_bursts,
            frames_resent: st.frames_resent,
            increments_sent: st.increments_sent,
            harq_recovered: st.harq_recovered,
            codewords_failed: st.codewords_failed,
            polls: st.polls,
            on_air: self.node.on_air()
                || self.bcast_on_air
                || self.id_on_air
                || self.net.as_ref().is_some_and(NetNode::on_air),
            busy: self.channel_busy(),
            connected_s: self.connected_at.map_or(0.0, |t| self.now() - t),
            holding: s.holding(),
            end: s.end(),
            groups: self.bcast.groups(),
            heard: self.bcast.heard(self.now()),
            cw_id: self.id_on_air,
            call_in: self.net.is_none() && self.node.call_in(),
            stream: Box::new(StreamView {
                gear: s.stream_status(),
                cues: st.cued_bursts as u64 + self.node.cues_heard(),
            }),
            net: self.net_status().map(Box::new),
            limbo: s.limbo(),
            limbo_bytes: s.limbo_bytes(),
        }
    }

    fn run(mut self, cmds: Receiver<IonCmd>, audio: Receiver<IonIn>) {
        let mut last_status = Instant::now();
        loop {
            loop {
                match cmds.try_recv() {
                    Ok(c) => self.command(c),
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => return,
                }
            }
            let first = match audio.recv_timeout(Duration::from_millis(10)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            for m in first.into_iter().chain(audio.try_iter()) {
                let now = self.now();
                if matches!(m, IonIn::TxDone) && self.id_on_air {
                    self.id_on_air = false;
                    self.keyed_since_id = false;
                    self.keyed_from = None;
                    continue;
                }
                if matches!(m, IonIn::TxDone) && self.bcast_on_air {
                    self.bcast_on_air = false;
                    self.bcast.on_tx_done(now);
                    // Broadcast traffic identifies at the end of each run,
                    // and at least every ID_EVERY_S while it goes on.
                    let due = if self.keyed_from.is_some_and(|t| now - t >= ID_EVERY_S) {
                        now
                    } else {
                        now + BCAST_ID_HOLD_S
                    };
                    self.id_due = Some(match self.id_due {
                        Some(d) if d <= now => d,
                        _ => due,
                    });
                    continue;
                }
                match (m, self.net.as_mut()) {
                    (IonIn::Audio(samples), Some(n)) => n.push_audio(&samples, now),
                    (IonIn::TxDone, Some(n)) => {
                        n.tx_done(now);
                        self.net_tx_end = now;
                        if self.net_id_due(now) {
                            self.id_due.get_or_insert(now);
                        }
                    }
                    (IonIn::Gap(_), Some(_)) => {}
                    (IonIn::Audio(samples), None) => self.node.push_audio(&samples, now),
                    (IonIn::TxDone, None) => self.node.tx_done(now),
                    (IonIn::Gap(n), None) => self.node.push_gap(n),
                }
            }
            let now = self.now();
            // The width changed and no link is up: a new node, whose
            // receivers start together.
            if self.node.bw500() != self.bw500 && !self.linked() && !self.node.on_air() {
                let listening = self.node.station().state() == State::Listening;
                self.reset();
                if listening {
                    self.node.station_mut().listen();
                }
            }
            // The groups' bursts, as the link's receivers decoded them.
            self.node.set_groups(&self.bcast.ids());
            for inc in self.node.take_group() {
                self.bcast.on_rx(&inc, now);
            }
            self.bcast.set_busy(self.node.busy());
            self.bcast_events();
            let link_idle = matches!(
                self.node.station().state(),
                State::Idle | State::Listening | State::Disconnected | State::Failed
            );
            if !link_idle {
                // A link was taken (a call heard) while an ID was owed.
                self.id_before_session(now);
            }
            if !self.cw_id && !self.id_on_air {
                // No CW ID of ours: none is owed, and nothing waits for one.
                self.id_due = None;
                self.id_call = None;
                self.keyed_since_id = false;
                self.keyed_from = None;
            }
            // In a net, past the grace: any gap, so a quiet net (where every
            // burst of net control's is answered, and no burst of a member's
            // may come) still hears our ID.
            if let Some(n) = &self.net
                && !n.on_air()
                && !self.id_on_air
                && self.keyed_from.is_some_and(|t| now - t >= ID_EVERY_S + NET_ID_GRACE_S)
            {
                self.id_due.get_or_insert(now);
            }
            // The CW ID when it is due and the channel is ours; nothing
            // else keys while it plays, or while it waits for the channel
            // (status still goes out).
            let id_waiting = self.id_due.is_some_and(|t| now >= t);
            if !self.id_on_air
                && !self.bcast_on_air
                && id_waiting
                && !self.channel_busy()
                && !self.net.as_ref().is_some_and(NetNode::on_air)
            {
                self.id_due = None;
                self.id_on_air = true;
                // The net waits it out (no audio comes in while we are keyed).
                if let Some(n) = self.net.as_mut() {
                    n.station_mut().set_busy(true);
                }
                let call = self.id_call.take().unwrap_or_else(|| self.call.clone());
                key(&self.engine, self.tx_db, Self::id_audio(&call));
                self.note(format!("Ion: CW ID (DE {call})"));
            }
            let hold_tx = self.id_on_air || id_waiting;
            // Broadcast only between sessions, as Data2G's host, and
            // never in a net.
            // A 500 Hz station broadcasts on its own ladder, once its
            // receivers are the 500 Hz ones.
            self.bcast.set_bw500(self.bw500);
            if !hold_tx
                && link_idle
                && self.node.bw500() == self.bw500
                && self.net.is_none()
                && !self.bcast_on_air
                && !self.node.on_air()
                && let Some(b) = self.bcast.poll_tx(now)
            {
                let mut audio = vec![0.0; (DEFAULT_LEAD_S * SAMPLE_RATE as f64) as usize];
                audio.extend(ion::link::audio::transmit_with(
                    &b,
                    ion::link::audio::ofdm_gain(self.ofdm_db),
                ));
                self.bcast_on_air = true;
                self.keyed_since_id = true;
                self.keyed_from.get_or_insert(now);
                self.bcast_sent.push(ion::link::node::BurstNote {
                    tx: true,
                    level: Some(b.code),
                    what: format!(
                        "BCAST {} ×{}",
                        ion::sounding::level_name(b.code, b.wave),
                        b.frames.len()
                    ),
                    snr_db: None,
                    lost: 0,
                    secs: audio.len() as f64 / SAMPLE_RATE as f64,
                    calls: None,
                    reported_db: None,
                    at: now,
                    frames: b.frames.len() as u32,
                    heard: None,
                });
                key(&self.engine, self.tx_db, audio);
            }
            if let Some(n) = self.net.as_mut() {
                if !hold_tx
                    && !self.bcast_on_air
                    && let Some(burst) = n.poll(now)
                {
                    self.keyed_since_id = true;
                    self.keyed_from.get_or_insert(now);
                    if n.station().closed() {
                        self.net_close_sent += 1;
                    }
                    key(&self.engine, self.tx_db, burst);
                }
                let events = n.station_mut().take_events();
                self.forward_net(events);
                self.net_over(now);
            } else if !hold_tx
                && !self.bcast_on_air
                && let Some(burst) = self.node.poll(now)
            {
                self.keyed_since_id = true;
                self.keyed_from.get_or_insert(now);
                key(&self.engine, self.tx_db, burst);
            }
            for p in self.node.take_plots() {
                self.event(IonEvent::Plot(Arc::new(p)));
            }
            self.settled();
            let got = self.node.station_mut().take_received();
            if !got.is_empty() {
                match &self.host {
                    // Winlink traffic is for the host program, not the screen.
                    Some(h) => {
                        let n = got.len();
                        if h.send(crate::host::HostIn::Received(got)).is_err() {
                            self.host = None;
                        }
                        log::debug!("Winlink host: {n} bytes received");
                    }
                    None => self.event(IonEvent::Received(got)),
                }
            }
            self.stream_note();
            let state = self.node.station().state();
            if state != self.last_state {
                match state {
                    State::Connected => {
                        self.connected_at.get_or_insert(now);
                    }
                    State::Disconnecting => {}
                    _ => self.connected_at = None,
                }
                let peer = self.node.station().peer().to_string();
                if matches!(state, State::Disconnected | State::Failed) {
                    self.schedule_id(now, &peer);
                    self.closing = false;
                }
                use ion::link::station::End;
                let end = self.node.station().end();
                self.note(match (state, end) {
                    (State::Connected, _) => format!("Ion: connected to {peer}"),
                    (_, Some(End::Weak { .. })) => format!("Ion: disconnected from {peer}, the path too weak"),
                    (_, Some(End::LinkLost)) => format!("Ion: link to {peer} lost"),
                    (_, Some(End::Idle { .. })) => format!("Ion: link to {peer} closed, idle"),
                    (_, Some(End::NoAnswer)) => format!("Ion: no answer from {peer}"),
                    (State::Disconnected, _) => "Ion: disconnected".to_string(),
                    (State::Failed, _) => format!("Ion: link to {peer} failed"),
                    (other, _) => format!("Ion: {other:?}"),
                });
                self.last_state = state;
            }
            if last_status.elapsed() >= Duration::from_millis(250) {
                last_status = Instant::now();
                let s = self.status();
                if let Some(h) = &self.host
                    && h.send(crate::host::HostIn::Status(Box::new(s.clone()))).is_err()
                {
                    self.host = None;
                }
                self.event(IonEvent::Status(Box::new(s)));
            }
        }
    }
}

// -- loopback test station ------------------------------------------------------

/// The loopback radio's line to the simulated Ion station.
pub struct PeerLink {
    /// What the peer hears (48 kHz blocks).
    pub to_peer: Sender<Vec<f32>>,
    /// Bursts the peer transmits, to mix into our receive audio.
    pub from_peer: Receiver<Vec<f32>>,
}

/// "LOOP": listens, answers calls and sends every line back prefixed with
/// "LOOP copies: ". Runs on its own thread so its decoding never stalls the
/// loopback audio. Dropping the [`PeerLink`] ends it.
pub fn spawn_peer() -> PeerLink {
    let (to_peer, heard) = crossbeam_channel::unbounded::<Vec<f32>>();
    let (send, from_peer) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("ion-peer".into())
        .spawn(move || {
            let start = Instant::now();
            let fresh = || {
                let mut n = Node::new(Node::config("LOOP"), DEFAULT_LEAD_S);
                n.hear_narrow(true);
                n.station_mut().listen();
                n
            };
            let mut node = fresh();
            let mut on_air_until: Option<f64> = None;
            let mut line: Vec<u8> = Vec::new();
            loop {
                let first = match heard.recv_timeout(Duration::from_millis(20)) {
                    Ok(b) => Some(b),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                for block in first.into_iter().chain(heard.try_iter()) {
                    node.push_audio(&block, start.elapsed().as_secs_f64());
                }
                let now = start.elapsed().as_secs_f64();
                if on_air_until.is_some_and(|t| now >= t) {
                    on_air_until = None;
                    node.tx_done(now);
                }
                if let Some(burst) = node.poll(now) {
                    on_air_until = Some(now + burst.len() as f64 / SAMPLE_RATE as f64);
                    if send.send(burst).is_err() {
                        return;
                    }
                }
                // Echo whole lines.
                line.extend(node.station_mut().take_received());
                while let Some(i) = line.iter().position(|&b| b == b'\n') {
                    let mut reply = b"LOOP copies: ".to_vec();
                    reply.extend(line.drain(..=i));
                    node.station_mut().send(&reply);
                }
                if matches!(node.station().state(), State::Disconnected | State::Failed) && on_air_until.is_none() {
                    node = fresh();
                    line.clear();
                }
            }
        })
        .expect("spawn ion peer");
    PeerLink { to_peer, from_peer }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ion::link::net::{NetConfig, NetStation};
    use ion::link::net_sim::{NetSim, SimStation};
    use ion::link::sim::ModelAir;
    use ion::link::{Air, Incoming, Outgoing};

    use super::*;

    /// A net station that keys its CW ID by the worker's rules: after a
    /// burst of its own ([`net_id_now`]), or in any gap past the grace,
    /// nothing else keyed while the ID waits or plays.
    struct IdStation {
        s: NetStation,
        on_air: bool,
        busy: bool,
        keyed_from: Option<f64>,
        id_due: bool,
        id_until: f64,
        /// (first keyed, ID keyed).
        spans: Vec<(f64, f64)>,
    }

    impl SimStation for IdStation {
        fn poll_tx(&mut self, now: f64) -> Option<Outgoing> {
            if now < self.id_until || self.on_air {
                return None;
            }
            if self.keyed_from.is_some_and(|t| now - t >= ID_EVERY_S + NET_ID_GRACE_S) {
                self.id_due = true;
            }
            if self.id_due {
                if !self.busy {
                    self.id_due = false;
                    self.spans.push((self.keyed_from.take().unwrap(), now));
                    self.id_until = now + id_secs(self.s.call());
                    self.s.set_busy(true);
                }
                return None;
            }
            let b = self.s.poll_tx(now)?;
            self.on_air = true;
            self.keyed_from.get_or_insert(now);
            Some(b)
        }

        fn on_tx_done(&mut self, t: f64) {
            self.on_air = false;
            self.s.on_tx_done(t);
            let expected = self.s.expectation(t).is_some();
            if self
                .keyed_from
                .is_some_and(|k| net_id_now(self.s.is_ncs(), t - k, expected))
            {
                self.id_due = true;
            }
        }

        fn on_rx_at(&mut self, inc: &Incoming, now: f64, air: Option<(f64, f64)>) {
            // Deaf while keyed.
            if now >= self.id_until {
                self.s.on_rx_at(inc, now, air);
            }
        }

        fn set_busy(&mut self, busy: bool) {
            self.busy = busy;
            self.s.set_busy(busy || self.id_due);
        }
    }

    /// A quiet net, check-ins closed (no beacons) and nobody with traffic:
    /// every burst of net control's is a poll that is answered, yet both it
    /// and its members identify at least every 10 minutes.
    #[test]
    fn a_quiet_net_identifies_every_ten_minutes() {
        let air: Arc<dyn Air> = Arc::new(ModelAir::default());
        let station = |call: &str, ncs: bool| IdStation {
            s: NetStation::new(NetConfig::new(call, "TNARES", ncs), air.clone()),
            on_air: false,
            busy: false,
            keyed_from: None,
            id_due: false,
            id_until: 0.0,
            spans: Vec::new(),
        };
        let stations = vec![station("N0NCS", true), station("KJ5ET", false), station("AG5B", false)];
        let mut sim = NetSim::new(stations, 10.0, air.clone(), 7);
        let ok = sim.run_until(900.0, |s| s.stations[1..].iter().all(|m| m.s.slot().is_some()));
        assert!(ok, "the members never joined");
        sim.stations[0].s.set_open(false);
        sim.run_until(sim.t + 3600.0, |_| false);
        for st in &sim.stations {
            let call = st.s.call();
            assert!(st.spans.len() >= 5, "{call}: IDs {:?}", st.spans);
            for &(from, id) in &st.spans {
                assert!(id - from <= 600.0, "{call}: keyed at {from:.0} s, ID at {id:.0} s");
            }
            if let Some(from) = st.keyed_from {
                assert!(sim.t - from <= 600.0, "{call}: no ID since {from:.0} s");
            }
        }
        assert!(sim.stations[0].s.stats.replies > 100, "the net kept going");
    }

    /// No TXPOWER a host can send raises the output above the operator's
    /// drive.
    #[test]
    fn host_gain_never_raises_the_output() {
        let mut db = -80.0f32;
        while db <= 40.0 {
            assert!(host_gain(db) <= 1.0, "{db}");
            db += 0.05;
        }
        for db in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            1e-9,
            0.0,
            -0.0,
        ] {
            let g = host_gain(db);
            assert!((0.0..=1.0).contains(&g), "{db}: {g}");
        }
        assert_eq!(host_gain(0.0), 1.0);
        assert!((host_gain(-6.0) - 0.501).abs() < 0.001);
        assert!((host_gain(-60.0) - 0.001).abs() < 1e-5);
        assert_eq!(host_gain(-100.0), host_gain(-60.0));
    }

    /// Peak of the worker's first burst (our call to LOOP), with this
    /// TXPOWER sent to it first.
    fn call_peak(db: Option<f32>) -> f32 {
        let (engine, bursts) = crossbeam_channel::unbounded();
        let (ui, _ui) = crossbeam_channel::unbounded();
        let h = spawn("N0ABC".into(), engine, ui, Box::new(|| {}));
        if let Some(db) = db {
            h.cmds.send(IonCmd::TxPowerDb(db)).unwrap();
        }
        h.cmds.send(IonCmd::Connect("LOOP".into())).unwrap();
        loop {
            if let Msg::IonTx(a) = bursts.recv_timeout(Duration::from_secs(10)).expect("a burst") {
                return a.iter().fold(0f32, |m, x| m.max(x.abs()));
            }
        }
    }

    /// TXPOWER scales the whole burst down from the next one, and the
    /// worker itself holds anything over 0 dB at the operator's drive.
    #[test]
    fn txpower_scales_bursts_down_only() {
        let full = call_peak(None);
        assert!(full > 0.1);
        let six = call_peak(Some(-6.0));
        assert!((six / full - host_gain(-6.0)).abs() < 1e-4, "{six} of {full}");
        for db in [0.0, 3.0, 20.0, f32::INFINITY, f32::NAN] {
            assert!(call_peak(Some(db)) <= full, "{db}");
        }
    }
}
