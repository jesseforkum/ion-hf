//! Bursts to audio and back: frames through the LDPC codec and the right
//! PHY (MFSK floor, slice, long-guard or normal OFDM, the lifeline), and
//! every receiver listening at once. Tiny messages are header-only bursts.
//! A cued burst ([`Outgoing::cue`]) goes out behind an MFSK cue that the
//! receivers hand to the OFDM receiver (`PhyRx::cue`).

use ion_dsp::channel::{Channel, Profile, add_awgn};
use ion_dsp::dsp::{AUDIO_RATE, NoiseGen, noise_sigma};
use ion_dsp::ionos::{self, Ionos};
use ion_dsp::qrm::Qrm;

use super::harq::Soft;
use super::sim::{Medium, ModelAir, scheduled};
use super::station::{
    Air, CONTROL, CUE_MODE, Config, Expected, Incoming, Outgoing, TINY, frame_bits, user_code, user_session,
};
use super::stream;
use crate::fec;
use crate::level::{
    FLOOR_WAVE, FrameSize, Guard, LADDER, LIFELINE_LAYOUT, LIFELINE_MODE, NARROW_MFSK_LAYOUT, NARROW_MFSK_MODE,
    NARROW_MFSK_WAVE, Wave,
};
use crate::phy::{self, Constellation, DataMode, Numerology, PhyRx, Pilots, TxOptions};
use crate::phy_mfsk::{self, MfskBurst, MfskRx};
use crate::slots::{OFFSETS_HZ, SLOTS, SlotMeter};

/// OFDM width. Off: 2.45 kHz (275–2725 Hz around a 1500 Hz centre), inside
/// the US 2.8 kHz HF data limit by FCC §97.3(a)(8). On: the 2.75 kHz
/// layouts (`Numerology::NormalWide`, `LongWide`), whose normal-guard
/// levels occupy more than 2.8 kHz. Both ends of a link must use the same
/// width.
pub const WIDE: bool = false;

/// Audio centre of every Ion waveform.
pub const CENTER_HZ: f32 = if WIDE { 1600.0 } else { 1500.0 };

/// The OFDM numerology of guard `g` at the link's width (the slice is the
/// same at either width, on [`CENTER_HZ`] like every other burst).
pub fn numerology(g: Guard) -> Numerology {
    match g {
        Guard::Normal => Numerology::of(false, WIDE),
        Guard::Long => Numerology::of(true, WIDE),
        Guard::Slice => Numerology::Slice,
        Guard::Narrow => Numerology::Narrow,
    }
}

/// The guard of a received OFDM burst's numerology.
pub fn guard_of(num: Numerology) -> Guard {
    match num {
        Numerology::Slice | Numerology::Slim | Numerology::Half | Numerology::Quarter | Numerology::Sixth => {
            Guard::Slice
        }
        Numerology::Narrow => Guard::Narrow,
        Numerology::Long | Numerology::LongWide => Guard::Long,
        Numerology::Normal | Numerology::NormalWide => Guard::Normal,
    }
}

/// Lowest and highest OFDM carrier, audio Hz (for display).
pub fn ofdm_band_hz() -> (f32, f32) {
    let half = phy::info_for(numerology(Guard::Normal)).bandwidth_hz / 2.0;
    (CENTER_HZ - half, CENTER_HZ + half)
}

/// Constellation and pilot pattern of burst `code`.
fn shape(code: usize) -> (Constellation, Pilots) {
    match code {
        TINY | CONTROL => (Constellation::Qpsk, Pilots::Robust),
        l => (LADDER[l].constellation, LADDER[l].pilots),
    }
}

/// Transmit options of an OFDM burst `code`: the level's low-PAPR mode
/// when it has one, else the plain clip for its constellation.
pub fn tx_options(code: usize) -> TxOptions {
    let (c, p) = shape(code);
    if let Some((headroom_db, spread)) = td_clip_pick(code) {
        return TxOptions {
            clip_db: None,
            spread,
            data_gain_db: 0.0,
            hdr_clip_db: None,
            td_clip: Some(phy::TdClip {
                headroom_db,
                overshoot: &[1.0, 2.0, 3.0],
            }),
            ..TxOptions::for_burst(c, p)
        };
    }
    match code {
        l if l < LADDER.len() && LADDER[l].low_papr => TxOptions::low_papr(c, p),
        _ => TxOptions::for_burst(c, p),
    }
}

/// Doppler spread (Hz) a peer reports from which the whole-burst clipper
/// eases by [`TD_EASE_DB`]: IONOS MPD measures 2.0–2.6 Hz, MPP mostly
/// 1.1–1.4 Hz, MPG under 1.3 Hz.
pub const TD_EASE_DOPPLER_HZ: f32 = 1.8;
/// Extra clip headroom on fast fading, dB.
pub const TD_EASE_DB: f32 = 2.0;

/// [`tx_options`] of a data burst, eased on fast fading.
fn tx_options_eased(code: usize, ease: bool) -> TxOptions {
    let mut opt = tx_options(code);
    if ease && let Some(td) = opt.td_clip.as_mut() {
        td.headroom_db += TD_EASE_DB;
    }
    opt
}

/// Experiment (`ION_TDCLIP=1`): the whole-burst clipper's headroom (dB) and
/// spreading for ladder level `code`, as picked in PR #1's ladder table.
fn td_clip_pick(code: usize) -> Option<(f32, bool)> {
    if !phy::td_clip_on() {
        return None;
    }
    static SHIFT: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    let shift = *SHIFT.get_or_init(|| {
        std::env::var("ION_TD_SHIFT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0)
    });
    let (h, spread) = match code {
        5..=7 | 9 | 10 => (-3.0, true),
        8 => (-1.0, true),
        11 => (0.0, true),
        12 => (1.0, true),
        13 => (3.5, false),
        14 => (4.0, false),
        15 => (7.0, false),
        16 => (6.0, false),
        _ => return None,
    };
    Some((h + shift, spread))
}

/// Air time from the PHYs' burst arithmetic.
pub struct PhyAir;

impl Air for PhyAir {
    fn duration(&self, wave: Wave, code: usize, bits: usize) -> f64 {
        match (code, wave) {
            (stream::TONES, _) => return stream::tones::answer_samples() as f64 / AUDIO_RATE as f64,
            (stream::STREAM, Wave::Ofdm(_)) => {
                return phy::burst_samples_with(Numerology::Normal, stream::pilots(), Constellation::Qpsk, bits) as f64
                    / AUDIO_RATE as f64;
            }
            (stream::STREAM, Wave::Mfsk(m)) => return phy_mfsk::burst_samples(m, bits) as f64 / AUDIO_RATE as f64,
            _ => {}
        }
        let (c, p) = shape(code);
        let samples = match wave {
            Wave::Ofdm(g) => phy::burst_samples_with(numerology(g), p, c, bits),
            // GF(32) short frames: 205 tones each (`fec::nb`).
            Wave::Mfsk(m) => phy_mfsk::burst_samples(m, 5 * mfsk_symbols(code, bits)),
            Wave::Lifeline => {
                phy_mfsk::burst_samples_with(LIFELINE_LAYOUT, LIFELINE_MODE, 5 * mfsk_symbols(code, bits))
            }
            Wave::Mfsk500 => {
                phy_mfsk::burst_samples_with(NARROW_MFSK_LAYOUT, NARROW_MFSK_MODE, 5 * mfsk_symbols(code, bits))
            }
        };
        if samples == 0 {
            // A PHY not built yet: use the model's numbers.
            return ModelAir::default().duration(wave, code, bits);
        }
        samples as f64 / AUDIO_RATE as f64
    }

    fn max_bits(&self, wave: Wave, code: usize) -> usize {
        let (c, p) = shape(code);
        match wave {
            Wave::Ofdm(g) => phy::capacity_bits_with(numerology(g), p, c, phy::MAX_DATA_SYMBOLS),
            Wave::Mfsk(m) => phy_mfsk::max_bits(m),
            Wave::Lifeline => phy_mfsk::max_bits(LIFELINE_MODE),
            Wave::Mfsk500 => phy_mfsk::max_bits(NARROW_MFSK_MODE),
        }
    }
}

/// A station config for `call` (sizes come from the ladder and codes).
pub fn config(call: &str) -> Config {
    Config::new(call)
}

pub fn bytes_to_bits(b: &[u8]) -> Vec<u8> {
    b.iter().flat_map(|&x| (0..8).rev().map(move |i| x >> i & 1)).collect()
}

pub fn bits_to_bytes(b: &[u8]) -> Vec<u8> {
    b.chunks(8)
        .map(|c| c.iter().fold(0u8, |a, &x| a << 1 | (x & 1)))
        .collect()
}

/// Long frames (the main code) rather than short ones.
fn is_long(code: usize) -> bool {
    code < LADDER.len() && LADDER[code].frame == FrameSize::Long
}

fn encode_frames(b: &Outgoing) -> Vec<u8> {
    let mut bits = Vec::new();
    for (i, f) in b.frames.iter().enumerate() {
        let info = bytes_to_bits(f);
        if is_long(b.code) {
            let (from, n) = b.span(i);
            bits.extend(fec::encode_span(&info, from, n));
        } else {
            bits.extend(fec::encode_short(&info));
        }
    }
    bits
}

/// Extra level for OFDM bursts on the air, dB. Every waveform is built to
/// peak at `ion_dsp::TX_LEVEL`, where the steady MFSK and CW carriers set the
/// station's power. OFDM at the same peak reads lower on a power meter;
/// this default brings it level. Simulations leave OFDM at 0 dB (they set
/// SNR against each burst's own power).
pub const OFDM_AIR_GAIN_DB: f32 = 1.2;
/// The most extra OFDM level allowed: steady carriers never change, and
/// OFDM never peaks more than 3 dB above them.
pub const OFDM_AIR_GAIN_MAX_DB: f32 = 3.0;

/// Linear OFDM gain for `db` (clamped to 0..=[`OFDM_AIR_GAIN_MAX_DB`]).
pub fn ofdm_gain(db: f32) -> f32 {
    10f32.powf(db.clamp(0.0, OFDM_AIR_GAIN_MAX_DB) / 20.0)
}

/// Extra on-air level of OFDM level `code`, dB, so it averages the same
/// power as the full-width QPSK levels at the same drive. The slice's 13
/// carriers clip to a lower mean at the same peak; the long-guard levels
/// are already there, and 8PSK and QAM average lower by their shape and
/// stay as they are.
pub fn level_trim_db(code: usize) -> f32 {
    match LADDER.get(code) {
        Some(l) if l.wave == Wave::Ofdm(Guard::Slice) && phy::td_clip_on() => TD_SLICE_TRIM_DB,
        Some(l) if l.wave == Wave::Ofdm(Guard::Slice) => match l.rate {
            fec::Rate::R1_3 => 0.6,
            fec::Rate::R1_2 => 0.95,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

/// [`level_trim_db`] of the slice levels under the whole-burst clipper.
const TD_SLICE_TRIM_DB: f32 = 0.45;

/// [`transmit`] as it goes on the air: OFDM bursts scaled by `ofdm_gain`
/// and their level's [`level_trim_db`], together never more than
/// [`OFDM_AIR_GAIN_MAX_DB`] above the steady carriers. A cue stays at
/// `TX_LEVEL`, as loud as every MFSK burst: the gain is the OFDM part's.
pub fn transmit_with(b: &Outgoing, ofdm_gain: f32) -> Vec<f32> {
    let mut a = modulate(b);
    if matches!(b.wave, Wave::Ofdm(_)) && b.code != stream::TONES {
        let cap = 10f32.powf(OFDM_AIR_GAIN_MAX_DB / 20.0);
        let g = (ofdm_gain * 10f32.powf(level_trim_db(b.code) / 20.0)).min(cap);
        if g != 1.0 {
            for x in &mut a {
                *x = (*x * g).clamp(-1.0, 1.0);
            }
        }
    }
    behind_cue(b, a)
}

/// Data symbols field of a cue's `extra`; the 6 bits above it carry the
/// burst's `extra` (its HARQ parity field).
const CUE_NSYM_BITS: u32 = 10;

/// `a` (burst `b`'s audio) behind `b`'s cue, if it has one: an MFSK
/// header-only burst of its own kind carrying `b.user`, and in its `extra`
/// the OFDM data symbols and `b.extra`. The rest of the OFDM header follows
/// from the level in `user`.
fn behind_cue(b: &Outgoing, a: Vec<f32>) -> Vec<f32> {
    let Wave::Ofdm(g) = b.wave else {
        return a;
    };
    if !b.cue {
        return a;
    }
    debug_assert!(
        g != Guard::Slice && b.code < LADDER.len(),
        "a cue is for full-band data bursts"
    );
    let (c, p) = shape(b.code);
    let nsym = phy::data_symbols_with(numerology(g), p, c, b.coded_bits());
    let extra = nsym as u16 | (b.extra & 0x3F) << CUE_NSYM_BITS;
    let mut out = phy_mfsk::modulate_cue(CUE_MODE, b.user, extra, CENTER_HZ);
    out.extend_from_slice(&a);
    out
}

/// What a cue announces: the OFDM guard and the burst as the OFDM receiver
/// should expect it. `None` for a cue no full-band level matches.
pub fn cue_of(b: &MfskBurst) -> Option<(Guard, phy::Cue)> {
    let code = user_code(Wave::Ofdm(Guard::Normal), b.user);
    let lv = LADDER.get(code)?;
    let g = match lv.wave {
        Wave::Ofdm(g @ (Guard::Normal | Guard::Long)) => g,
        _ => return None,
    };
    let nsym = (b.extra & ((1 << CUE_NSYM_BITS) - 1)) as usize;
    if nsym == 0 || nsym > phy::MAX_DATA_SYMBOLS {
        return None;
    }
    let opt = tx_options(code);
    Some((
        g,
        phy::Cue {
            start: b.start_sample + phy_mfsk::cue_samples(b.mode) as u64,
            f_hz: b.freq_offset_hz,
            constellation: lv.constellation,
            data_symbols: nsym,
            user: b.user,
            extra: b.extra >> CUE_NSYM_BITS,
            pilots: lv.pilots,
            mode: DataMode::new(opt.spread, opt.data_gain_db),
            // The cue's own CRC vouched for the burst: it is taken
            // whatever its preamble correlation.
            trust: true,
        },
    ))
}

/// GF(32) code rate of the short frames of burst `code` (control frames
/// and the floor: 1/4).
fn nb_rate(code: usize) -> fec::Rate {
    match LADDER.get(code) {
        Some(l) if l.frame == FrameSize::Short => l.rate,
        _ => fec::Rate::R1_4,
    }
}

/// Code symbols an MFSK burst `code` of `bits` coded bits (whole short
/// frames as the station counts them, [`frame_bits`]) sends: one GF(32)
/// codeword of [`fec::nb::n_for`] tones per frame.
fn mfsk_symbols(code: usize, bits: usize) -> usize {
    if bits == 0 {
        return 0;
    }
    bits.div_ceil(frame_bits(code, 1)) * fec::nb::n_for(nb_rate(code))
}

/// The GF(32) codewords of an MFSK burst's frames (all short: the MFSK
/// levels and control frames), one tone per symbol.
fn encode_frames_nb(b: &Outgoing) -> Vec<u8> {
    let rate = nb_rate(b.code);
    b.frames
        .iter()
        .flat_map(|f| fec::nb::encode_bits_at(rate, fec::nb::link_layout(), &bytes_to_bits(f)))
        .collect()
}

/// Encodes and modulates a burst (behind its cue, if it has one).
pub fn transmit(b: &Outgoing) -> Vec<f32> {
    behind_cue(b, modulate(b))
}

/// A tone answer ([`stream::TONES`]): the session's pair for its message,
/// `off_hz` off the grid, at `TX_LEVEL` like every steady signal.
pub fn transmit_tones(b: &Outgoing, off_hz: f32) -> Vec<f32> {
    let seed = stream::plan_seed(super::station::user_session(b.user), (b.extra >> 8) as u8);
    match stream::Msg::from_code(b.extra & 0xFF) {
        Some(m) => stream::tones::synth(&stream::tones::Plan::new(seed), m, off_hz),
        None => Vec::new(),
    }
}

/// A stream period ([`stream::STREAM`]): its frames' codewords in the
/// option's waveform (`extra` holds the option).
fn modulate_period(b: &Outgoing) -> Vec<f32> {
    let o = ((b.extra & 0xFF) as usize).min(stream::OPTS.len() - 1);
    match stream::OPTS[o].fam {
        stream::Fam::Ofdm => {
            let n = stream::OPTS[o].n;
            let bits: Vec<u8> = b
                .frames
                .iter()
                .flat_map(|f| fec::encode_span(&bytes_to_bits(f), 0, n))
                .collect();
            phy::modulate_full(
                numerology(Guard::Normal),
                Constellation::Qpsk,
                b.user,
                0,
                &bits,
                CENTER_HZ,
                &tx_options(stream::OFDM_LEVEL),
            )
        }
        stream::Fam::Mfsk(m, r) => {
            let syms: Vec<u8> = b
                .frames
                .iter()
                .flat_map(|f| fec::nb::encode_bits_at(r, fec::nb::link_layout(), &bytes_to_bits(f)))
                .collect();
            phy_mfsk::modulate_symbols(m, b.user, b.extra, &syms, CENTER_HZ)
        }
    }
}

/// [`transmit`] without the cue.
fn modulate(b: &Outgoing) -> Vec<f32> {
    match b.code {
        stream::TONES => return transmit_tones(b, 0.0),
        stream::STREAM => return modulate_period(b),
        _ => {}
    }
    match b.wave {
        Wave::Mfsk(m) => {
            debug_assert!(!is_long(b.code), "long frames on MFSK");
            phy_mfsk::modulate_symbols(m, b.user, b.extra, &encode_frames_nb(b), CENTER_HZ)
        }
        Wave::Lifeline => {
            debug_assert!(!is_long(b.code), "long frames on the lifeline");
            let syms = encode_frames_nb(b);
            phy_mfsk::modulate_symbols_with(LIFELINE_LAYOUT, LIFELINE_MODE, b.user, b.extra, &syms, CENTER_HZ)
        }
        Wave::Mfsk500 => {
            debug_assert!(!is_long(b.code), "long frames on the 500 Hz MFSK");
            let syms = encode_frames_nb(b);
            phy_mfsk::modulate_symbols_with(NARROW_MFSK_LAYOUT, NARROW_MFSK_MODE, b.user, b.extra, &syms, CENTER_HZ)
        }
        Wave::Ofdm(g) => {
            let (c, _) = shape(b.code);
            // A tiny message has no frames: a header-only burst. A data
            // burst's header has no room for `extra`.
            let bits = encode_frames(b);
            let extra = if bits.is_empty() { b.extra } else { 0 };
            phy::modulate_full(
                numerology(g),
                c,
                b.user,
                extra,
                &bits,
                center_of(b),
                &tx_options_eased(b.code, b.td_ease),
            )
        }
    }
}

/// The slot a data burst asks for in its `extra` (`Station`'s
/// `slice_slots`; 0 the centre).
pub fn slot_of(extra: u16) -> usize {
    match (extra & 3) as usize {
        s if s < SLOTS => s,
        _ => 0,
    }
}

/// Audio centre of burst `b`: a slice-wave burst in its slot
/// ([`Outgoing::slot`], or a data burst's `extra`; [`crate::slots`]),
/// everything else at [`CENTER_HZ`].
pub fn center_of(b: &Outgoing) -> f32 {
    match (b.wave, b.slot) {
        (Wave::Ofdm(Guard::Slice), Some(k)) => CENTER_HZ + OFFSETS_HZ[(k as usize).min(SLOTS - 1)],
        (Wave::Ofdm(Guard::Slice), None) if b.code < LADDER.len() => CENTER_HZ + OFFSETS_HZ[slot_of(b.extra)],
        _ => CENTER_HZ,
    }
}

/// Splits LLRs into codewords and decodes them, every codeword whole and on
/// its own (no HARQ).
fn decode_frames(code: usize, llrs: &[f32]) -> Vec<Option<Vec<u8>>> {
    let (n, short) = match code {
        CONTROL => (fec::n_short(), true),
        l if l < LADDER.len() => (LADDER[l].coded_bits(), LADDER[l].frame == FrameSize::Short),
        _ => return Vec::new(),
    };
    llrs.chunks_exact(n)
        .map(|w| {
            let bits = if short {
                fec::decode_short(w)
            } else {
                fec::decode(LADDER[code].rate, w)
            };
            bits.map(|b| bits_to_bytes(&b))
        })
        .collect()
}

/// Frames and soft bits of a data part: long-frame data bursts go to the
/// station undecoded (it knows which slots are HARQ increments).
fn split(code: usize, llrs: &[f32]) -> (Vec<Option<Vec<u8>>>, Option<Soft>) {
    if is_long(code) {
        (Vec::new(), Some(Soft::Llrs(llrs.to_vec())))
    } else {
        (decode_frames(code, llrs), None)
    }
}

/// The frames of `inc` decoded each on its own, as if nothing were stored
/// (a long-frame burst without HARQ increments, or a test).
pub fn decode_alone(inc: &Incoming) -> Vec<Option<Vec<u8>>> {
    match &inc.soft {
        Some(Soft::Llrs(llrs)) => decode_frames(inc.code, llrs),
        _ => inc.frames.clone(),
    }
}

/// A received OFDM burst as the link sees it.
pub fn decode(b: &phy::RxBurst) -> Incoming {
    let code = user_code(Wave::Ofdm(guard_of(b.numerology)), b.user);
    // A header-only burst is a tiny message whatever its code claims.
    let (code, frames, soft) = if b.header_only {
        (TINY, Vec::new(), None)
    } else {
        let (frames, soft) = split(code, &b.llrs);
        (code, frames, soft)
    };
    Incoming {
        wave: Wave::Ofdm(guard_of(b.numerology)),
        code,
        user: b.user,
        extra: b.extra,
        frames,
        soft,
        snr_db: b.snr_db,
        chan: crate::chan::ChannelMeas {
            freq_hz: b.freq_offset_hz,
            clock_ppm: b.clock_ppm,
            ..b.chan
        },
        slot: 0,
        thirds: [f32::NAN; 3],
        qrm_db: [f32::NAN; 3],
        third: None,
        grid: b.grid.clone(),
    }
}

/// A received MFSK burst as the link sees it.
pub fn decode_mfsk(b: &MfskBurst) -> Incoming {
    decode_mfsk_as(b, Wave::Mfsk(b.mode))
}

/// A burst the 500 Hz MFSK's receiver heard, as the link sees it.
pub fn decode_mfsk500(b: &MfskBurst) -> Incoming {
    decode_mfsk_as(b, NARROW_MFSK_WAVE)
}

fn decode_mfsk_as(b: &MfskBurst, wave: Wave) -> Incoming {
    let code = user_code(wave, b.user);
    let (frames, soft) = if code == TINY {
        (Vec::new(), None)
    } else if is_long(code) {
        split(code, &b.llrs)
    } else if code == CONTROL || code < LADDER.len() {
        // Short frames: GF(32) codewords on the tone metrics.
        let frames = phy_mfsk::decode_short_frames_at(b, nb_rate(code), &[])
            .into_iter()
            .map(|f| f.map(|bits| bits_to_bytes(&bits)))
            .collect();
        (frames, None)
    } else {
        (Vec::new(), None)
    };
    Incoming {
        wave,
        code,
        user: b.user,
        extra: b.extra,
        frames,
        soft,
        snr_db: b.snr_db,
        chan: b.chan,
        slot: 0,
        thirds: [f32::NAN; 3],
        qrm_db: [f32::NAN; 3],
        third: None,
        grid: None,
    }
}

/// A burst the lifeline's receiver heard, as the link sees it.
pub fn decode_lifeline(b: &MfskBurst) -> Incoming {
    Incoming {
        wave: Wave::Lifeline,
        ..decode_mfsk(b)
    }
}

/// One received burst with what a net receiver needs beyond
/// [`Incoming`]: where it sat in the audio, and (MFSK) the burst itself,
/// for decoding again with a priori knowledge.
#[derive(Clone, Debug)]
pub struct Heard {
    pub inc: Incoming,
    /// Audio samples (counted from the first sample given to the
    /// receivers) of the burst's first and one-past-last sample.
    pub start_sample: u64,
    pub end_sample: u64,
    pub mfsk: Option<MfskBurst>,
}

/// Audio samples of a received MFSK burst.
fn mfsk_len(b: &MfskBurst) -> u64 {
    phy_mfsk::burst_samples(b.mode, b.llrs.len()) as u64
}

/// Audio samples of a burst the lifeline's receiver heard.
fn lifeline_len(b: &MfskBurst) -> u64 {
    phy_mfsk::burst_samples_with(LIFELINE_LAYOUT, b.mode, b.llrs.len()) as u64
}

/// Audio samples of a burst the 500 Hz MFSK's receiver heard.
fn mfsk500_len(b: &MfskBurst) -> u64 {
    phy_mfsk::burst_samples_with(NARROW_MFSK_LAYOUT, b.mode, b.llrs.len()) as u64
}

/// The lifeline's receiver: R1/7 on the link's centre, moved to the
/// frequency offset the peer's last bursts came in at, since its pull-in
/// (±35 Hz) is half R0's. It tries R1's headers only, so a false start
/// (which keeps it busy until every header it tries has failed) ends
/// after R1's.
struct LifelineRx {
    rx: MfskRx,
    /// Its centre less [`CENTER_HZ`], Hz.
    offset_hz: f32,
    /// The receivers' audio sample `rx` started at.
    base: u64,
}

/// The lifeline's receiver moves once the offset heard is this far from
/// its own, Hz: well inside its pull-in.
const LIFELINE_RETUNE_HZ: f32 = 8.0;

fn lifeline_rx(offset_hz: f32) -> MfskRx {
    let mut rx = MfskRx::with_layout(LIFELINE_LAYOUT, CENTER_HZ + offset_hz);
    rx.set_modes(&[LIFELINE_MODE]);
    rx
}

/// The 500 Hz MFSK's receiver, kept as the lifeline's is.
fn mfsk500_rx(offset_hz: f32) -> MfskRx {
    let mut rx = MfskRx::with_layout(NARROW_MFSK_LAYOUT, CENTER_HZ + offset_hz);
    rx.set_modes(&[NARROW_MFSK_MODE]);
    rx
}

/// A stretched MFSK receiver over `samples` (the first is audio sample
/// `from`), a block at a time: it moves to the offset last heard once that
/// is [`LIFELINE_RETUNE_HZ`] from its own, and its own bursts move that
/// offset.
fn run_stretched(
    l: &mut LifelineRx,
    make: fn(f32) -> MfskRx,
    out: &mut Vec<MfskBurst>,
    offset_hz: &mut f32,
    follow: Option<u8>,
    samples: &[f32],
    from: u64,
) {
    let mut at = from;
    for block in samples.chunks(LIFELINE_BLOCK) {
        if (*offset_hz - l.offset_hz).abs() > LIFELINE_RETUNE_HZ {
            *l = LifelineRx {
                rx: make(*offset_hz),
                offset_hz: *offset_hz,
                base: at,
            };
        }
        let n = out.len();
        l.rx.process(block, out);
        for b in &mut out[n..] {
            b.start_sample += l.base;
            if follow.is_none_or(|s| s == user_session(b.user)) {
                *offset_hz = l.offset_hz + b.freq_offset_hz;
            }
        }
        at += block.len() as u64;
    }
}

/// Audio samples the lifeline's receiver takes at a time (0.1 s), so it
/// can move between bursts within one long stretch of audio.
const LIFELINE_BLOCK: usize = 4800;

/// Audio samples of a received OFDM burst.
fn ofdm_len(b: &phy::RxBurst) -> u64 {
    let pilots = if b.header_only { Pilots::Robust } else { b.pilots };
    phy::burst_samples_with(b.numerology, pilots, b.constellation, b.llrs.len()) as u64
}

/// The PHY header of an expected OFDM burst in guard `g`, as
/// [`transmit`] would send it.
fn expected_header(g: Guard, x: &Expected) -> phy::ExpectedHeader {
    let (c, p) = shape(x.code);
    let opt = tx_options(x.code);
    let data = x.bits > 0;
    phy::ExpectedHeader {
        constellation: c,
        data_symbols: if data {
            phy::data_symbols_with(numerology(g), p, c, x.bits)
        } else {
            0
        },
        user: x.user,
        extra: if data { 0 } else { x.extra },
        pilots: p,
        mode: phy::DataMode::new(opt.spread, opt.data_gain_db),
    }
}

/// What a received burst's data looked like to the receiver, for a decode
/// plot; at most [`PLOT_MAX`] points, evenly over the burst.
#[derive(Clone, Debug)]
pub enum RxPlot {
    /// OFDM: the equalised data symbols (`phy::RxBurst::eq`) and the
    /// constellation they were sent in.
    Iq {
        constellation: Constellation,
        symbols: Vec<ion_dsp::dsp::Complex>,
    },
    /// MFSK, as Data2G plots its tones: per data symbol, 1 less the second
    /// likeliest value's share and the likeliest value's share (of the
    /// symbol's 32), from the tone metrics.
    Tones(Vec<[f32; 2]>),
}

pub const PLOT_MAX: usize = 1000;

fn ofdm_plot(b: &phy::RxBurst) -> Option<RxPlot> {
    (!b.eq.is_empty()).then(|| RxPlot::Iq {
        constellation: b.constellation,
        symbols: b.eq.clone(),
    })
}

fn mfsk_plot(b: &MfskBurst) -> Option<RxPlot> {
    // R0 and R1 both send one tone of 32 values a symbol.
    const VALS: usize = 32;
    let n = b.metrics.len() / VALS;
    if n == 0 {
        return None;
    }
    let shares = b
        .metrics
        .as_chunks::<VALS>()
        .0
        .iter()
        .step_by(n.div_ceil(PLOT_MAX))
        .map(|m| {
            let (mut top, mut second, mut sum) = (0f32, 0f32, 0f32);
            for &l in m {
                let p = l.exp();
                sum += p;
                if p > top {
                    second = top;
                    top = p;
                } else if p > second {
                    second = p;
                }
            }
            [1.0 - second / sum, top / sum]
        })
        .collect();
    Some(RxPlot::Tones(shares))
}

/// Every receiver at once, on the same audio: the full-band OFDM guards,
/// the slice in each of the three thirds of the passband
/// ([`crate::slots`]), MFSK, the lifeline, and the slot meter.
pub struct Receivers {
    ofdm: PhyRx,
    ofdm_long: PhyRx,
    ofdm_slice: [PhyRx; SLOTS],
    mfsk: MfskRx,
    /// The narrow OFDM wave's receiver: a 500 Hz station's, in place of
    /// the others ([`Receivers::set_bw500`], `narrow_only`), or beside
    /// them ([`Receivers::hear_narrow`]).
    narrow: Option<PhyRx>,
    narrow_only: bool,
    /// The 500 Hz MFSK's receiver, with the narrow OFDM one.
    mfsk500: Option<LifelineRx>,
    mfsk500_out: Vec<MfskBurst>,
    lifeline: Option<LifelineRx>,
    ofdm_out: Vec<phy::RxBurst>,
    /// Per entry of `ofdm_out`: the slot of the slice receiver that heard
    /// it, or none (a full-band burst).
    ofdm_slot: Vec<Option<usize>>,
    mfsk_out: Vec<MfskBurst>,
    lifeline_out: Vec<MfskBurst>,
    /// Frequency offset of the last burst heard of session `follow` (of
    /// any, if none), Hz.
    offset_hz: f32,
    follow: Option<u8>,
    meter: SlotMeter,
    /// The meter's pick, stamped on every burst heard.
    slot: u8,
    cues_heard: u64,
    /// What the OFDM receivers were last told to expect.
    expected: Vec<Expected>,
    /// Decode plots are wanted ([`Receivers::set_plot`]); those of the
    /// last [`Receivers::process`], in its bursts' order.
    plot: bool,
    plots: Vec<Option<RxPlot>>,
    /// The stream gear's period acquisition, and the periods it handed
    /// over in the last [`Receivers::process`].
    stream: stream::acq::Acq,
    stream_out: Vec<Incoming>,
    /// Samples counted on our clock but never given to the receivers
    /// ([`Receivers::skip`]).
    skipped: u64,
    /// The MFSK period expectation last set: (start, user).
    mfsk_expect: Option<(u64, u16)>,
}

/// Audio samples [`Receivers`] hand each receiver at a time (20 ms).
const RUN_BLOCK: usize = 960;

/// How old the meter's frames are before they count: a burst decoded at
/// its end masks the frames it covered, and in real time a busy receiver
/// masks as it goes.
const METER_LAG_S: f32 = 1.0;

impl Receivers {
    pub fn new() -> Self {
        Self {
            ofdm: PhyRx::with_numerology(numerology(Guard::Normal), CENTER_HZ),
            ofdm_long: PhyRx::with_numerology(numerology(Guard::Long), CENTER_HZ),
            ofdm_slice: std::array::from_fn(|k| {
                PhyRx::with_numerology(numerology(Guard::Slice), CENTER_HZ + OFFSETS_HZ[k])
            }),
            mfsk: MfskRx::new(CENTER_HZ),
            narrow: None,
            narrow_only: false,
            mfsk500: None,
            mfsk500_out: Vec::new(),
            lifeline: Some(LifelineRx {
                rx: lifeline_rx(0.0),
                offset_hz: 0.0,
                base: 0,
            }),
            ofdm_out: Vec::new(),
            ofdm_slot: Vec::new(),
            mfsk_out: Vec::new(),
            lifeline_out: Vec::new(),
            offset_hz: 0.0,
            follow: None,
            meter: SlotMeter::new(CENTER_HZ, AUDIO_RATE, METER_LAG_S),
            slot: 0,
            cues_heard: 0,
            expected: Vec::new(),
            plot: false,
            plots: Vec::new(),
            stream: stream::acq::Acq::new(),
            stream_out: Vec::new(),
            skipped: 0,
            mfsk_expect: None,
        }
    }

    /// Without the lifeline's receiver.
    pub fn without_lifeline() -> Self {
        Self {
            lifeline: None,
            ..Self::new()
        }
    }

    /// A 500 Hz station: only the narrow OFDM receiver and the lifeline's
    /// run, so nothing wider is heard or answered.
    ///
    /// For new receivers, before any audio: each receiver counts its own
    /// samples, and one that sits out or starts late is out of step with
    /// the rest.
    pub fn set_bw500(&mut self, on: bool) {
        if on != self.narrow_only {
            self.narrow_only = on;
            self.narrow_rx(on);
        }
    }

    fn narrow_rx(&mut self, on: bool) {
        self.narrow = on.then(|| PhyRx::with_numerology(numerology(Guard::Narrow), CENTER_HZ));
        self.mfsk500 = on.then(|| LifelineRx {
            rx: mfsk500_rx(0.0),
            offset_hz: 0.0,
            base: 0,
        });
    }

    /// A 2.45 kHz station that hears 500 Hz calls as well (and answers
    /// them in 500 Hz): the narrow receiver beside the others. For new
    /// receivers, as [`Receivers::set_bw500`].
    pub fn hear_narrow(&mut self, on: bool) {
        if !self.narrow_only && on != self.narrow.is_some() {
            self.narrow_rx(on);
        }
    }

    /// The stream the station listens for (`Station::stream_listen`).
    pub fn stream_listen(&mut self, l: Option<stream::Listen>) {
        self.stream.set(l);
        if !self.stream.active() && self.mfsk_expect.take().is_some() {
            self.mfsk.expect(None);
        }
    }

    /// Our own burst ended at clock sample `at` (now if `None`): the
    /// stream's first period is timed from our Go.
    pub fn stream_tx_end(&mut self, at: Option<u64>) {
        self.stream.note_tx_end(at);
    }

    /// The stream acquisition's carrier offset (Hz) and counters.
    pub fn stream_state(&self) -> (f32, stream::acq::AcqStats) {
        (self.stream.offset_hz(), self.stream.stats)
    }

    /// Our clock, samples: everything heard and skipped.
    pub fn clock(&self) -> u64 {
        self.stream.clock()
    }

    /// `n` samples we did not hear (we were transmitting, or a simulation
    /// skipped silence): the receivers do not see them, the clock counts
    /// them.
    pub fn skip(&mut self, n: usize) {
        self.skipped += n as u64;
        self.stream.skip(n);
    }

    /// Points the MFSK receiver at the MFSK period due, if one is.
    fn stream_expect_mfsk(&mut self) {
        let want = self.stream.mfsk_expect();
        let key = want.as_ref().map(|w| (w.0, w.2.user));
        if key == self.mfsk_expect {
            return;
        }
        self.mfsk_expect = key;
        self.mfsk.expect(want.map(|(start, tol, h)| phy_mfsk::Expect {
            start_sample: start.saturating_sub(self.skipped),
            tol_samples: tol,
            header: Some(h),
            alt: None,
            min_score: phy_mfsk::EXPECT_MIN_SCORE,
            min_margin: phy_mfsk::EXPECT_MIN_MARGIN,
        }));
    }

    /// Runs every receiver and the meter over `samples`: the bursts land in
    /// `ofdm_out` (slots in `ofdm_slot`) and `mfsk_out`, and each burst's
    /// stretch of audio is left out of the meter's thirds it covered.
    fn run(&mut self, samples: &[f32]) {
        self.ofdm_out.clear();
        self.ofdm_slot.clear();
        self.mfsk_out.clear();
        self.stream_out.clear();
        self.lifeline_out.clear();
        self.mfsk500_out.clear();
        let from = self.meter.samples();
        self.meter.push(samples);
        let to = self.meter.samples();
        // In blocks, MFSK first: a cue reaches the OFDM receiver while the
        // burst it announces is still in that receiver's ring (2 s).
        for block in samples.chunks(RUN_BLOCK) {
            if let Some(rx) = self.narrow.as_mut() {
                rx.process(block, &mut self.ofdm_out);
                self.ofdm_slot.resize(self.ofdm_out.len(), None);
                if self.narrow_only {
                    continue;
                }
            }
            let m0 = self.mfsk_out.len();
            if self.stream.active() {
                self.stream_expect_mfsk();
            }
            self.mfsk.process(block, &mut self.mfsk_out);
            let mut k = m0;
            while k < self.mfsk_out.len() {
                if self.stream.active() {
                    let start = self.mfsk_out[k].start_sample + self.skipped;
                    if let Some(inc) = self.stream.take_mfsk(&self.mfsk_out[k], start) {
                        self.mfsk_out.remove(k);
                        self.stream_out.push(inc);
                        continue;
                    }
                }
                if !self.mfsk_out[k].cue {
                    k += 1;
                    continue;
                }
                let b = self.mfsk_out.remove(k);
                self.cues_heard += 1;
                match cue_of(&b) {
                    Some((Guard::Long, c)) => self.ofdm_long.cue(c),
                    Some((_, c)) => self.ofdm.cue(c),
                    None => {}
                }
            }
            self.ofdm.process(block, &mut self.ofdm_out);
            self.ofdm_long.process(block, &mut self.ofdm_out);
            self.ofdm_slot.resize(self.ofdm_out.len(), None);
            for (k, rx) in self.ofdm_slice.iter_mut().enumerate() {
                rx.process(block, &mut self.ofdm_out);
                self.ofdm_slot.resize(self.ofdm_out.len(), Some(k));
            }
            self.stream.push(block, &mut self.stream_out);
        }
        // While a stream is on, its periods come from the acquisition
        // alone: a header the link's own receivers caught is a copy.
        if let Some(s) = self.stream.session() {
            let keep: Vec<bool> = self
                .ofdm_out
                .iter()
                .map(|b| !stream::is_period_user(b.user, s))
                .collect();
            let mut it = keep.iter();
            self.ofdm_out.retain(|_| *it.next().unwrap());
            let mut it = keep.iter();
            self.ofdm_slot.retain(|_| *it.next().unwrap());
        }
        let follow = |user: u16| self.follow.is_none_or(|s| s == user_session(user));
        let full = self
            .ofdm_out
            .iter()
            .filter(|b| follow(b.user))
            .map(|b| b.freq_offset_hz);
        let mfsk = self
            .mfsk_out
            .iter()
            .filter(|b| follow(b.user))
            .map(|b| b.freq_offset_hz);
        if let Some(off) = full.chain(mfsk).last() {
            self.offset_hz = off;
        }
        self.run_lifeline(samples, from);
        // Bursts heard: out of the thirds they covered (all, full-band;
        // the lifeline sits in the centre's).
        for (b, slot) in self.ofdm_out.iter().zip(&self.ofdm_slot) {
            self.meter.mask(b.start_sample, b.start_sample + ofdm_len(b), *slot);
        }
        for b in &self.mfsk_out {
            self.meter.mask(b.start_sample, b.start_sample + mfsk_len(b), None);
        }
        for b in &self.lifeline_out {
            self.meter
                .mask(b.start_sample, b.start_sample + lifeline_len(b), Some(0));
        }
        for b in &self.mfsk500_out {
            self.meter
                .mask(b.start_sample, b.start_sample + mfsk500_len(b), Some(0));
        }
        // Bursts under way.
        if self.ofdm.busy() || self.ofdm_long.busy() || self.mfsk.busy() {
            self.meter.mask(from, to, None);
        }
        for (k, rx) in self.ofdm_slice.iter().enumerate() {
            if rx.busy() {
                self.meter.mask(from, to, Some(k));
            }
        }
        self.slot = self.meter.best() as u8;
    }

    /// The lifeline's receiver over `samples` (the first is audio sample
    /// `from`), a block at a time: it moves to the offset last heard once
    /// that is [`LIFELINE_RETUNE_HZ`] from its own (a burst of the peer's
    /// has just ended, so none of its is under way), and its own bursts
    /// move that offset (drift over a hold).
    fn run_lifeline(&mut self, samples: &[f32], from: u64) {
        if let Some(l) = self.lifeline.as_mut() {
            run_stretched(
                l,
                lifeline_rx,
                &mut self.lifeline_out,
                &mut self.offset_hz,
                self.follow,
                samples,
                from,
            );
        }
        if let Some(l) = self.mfsk500.as_mut() {
            run_stretched(
                l,
                mfsk500_rx,
                &mut self.mfsk500_out,
                &mut self.offset_hz,
                self.follow,
                samples,
                from,
            );
        }
    }

    /// Follow the frequency offset of session `s`'s bursts only (`None`:
    /// of every burst).
    pub fn follow(&mut self, s: Option<u8>) {
        self.follow = s;
    }

    /// The frequency offset of the last burst heard, Hz, and where the
    /// lifeline's receiver listens (offset from [`CENTER_HZ`]).
    pub fn offsets_hz(&self) -> (f32, Option<f32>) {
        (self.offset_hz, self.lifeline.as_ref().map(|l| l.offset_hz))
    }

    /// Feeds 48 kHz audio; appends every burst completed in it.
    pub fn process(&mut self, samples: &[f32], out: &mut Vec<Incoming>) {
        self.run(samples);
        let slot = self.slot;
        let thirds = if self.meter.ready() {
            self.meter.scores()
        } else {
            [f32::NAN; 3]
        };
        out.extend(self.ofdm_out.iter().zip(&self.ofdm_slot).map(|(b, k)| Incoming {
            slot,
            thirds,
            qrm_db: self.qrm_db(b, *k),
            third: k.map(|k| k as u8),
            ..decode(b)
        }));
        out.extend(self.mfsk_out.iter().map(|b| Incoming {
            slot,
            thirds,
            ..decode_mfsk(b)
        }));
        out.append(&mut self.stream_out);
        out.extend(self.lifeline_out.iter().map(|b| Incoming {
            slot,
            thirds,
            ..decode_lifeline(b)
        }));
        out.extend(self.mfsk500_out.iter().map(|b| Incoming {
            slot,
            thirds,
            ..decode_mfsk500(b)
        }));
        self.plots.clear();
        if self.plot {
            self.plots.extend(self.ofdm_out.iter().map(ofdm_plot));
            self.plots.extend(self.mfsk_out.iter().map(mfsk_plot));
        }
    }

    /// Make decode plots of the bursts heard (off by default).
    pub fn set_plot(&mut self, on: bool) {
        self.plot = on;
    }

    /// The decode plots of the bursts the last [`Receivers::process`]
    /// appended, in order (none while plots are off).
    pub fn take_plots(&mut self) -> Vec<Option<RxPlot>> {
        std::mem::take(&mut self.plots)
    }

    /// [`Receivers::process`], with each burst's place in the audio and
    /// the raw MFSK burst.
    pub fn process_heard(&mut self, samples: &[f32], out: &mut Vec<Heard>) {
        self.run(samples);
        let slot = self.slot;
        let thirds = if self.meter.ready() {
            self.meter.scores()
        } else {
            [f32::NAN; 3]
        };
        out.extend(self.ofdm_out.iter().zip(&self.ofdm_slot).map(|(b, k)| Heard {
            inc: Incoming {
                slot,
                thirds,
                qrm_db: self.qrm_db(b, *k),
                third: k.map(|k| k as u8),
                ..decode(b)
            },
            start_sample: b.start_sample,
            end_sample: b.start_sample + ofdm_len(b),
            mfsk: None,
        }));
        out.extend(self.mfsk_out.drain(..).map(|b| Heard {
            inc: Incoming {
                slot,
                ..decode_mfsk(&b)
            },
            start_sample: b.start_sample,
            end_sample: b.start_sample + mfsk_len(&b),
            mfsk: Some(b),
        }));
        out.extend(self.lifeline_out.drain(..).map(|b| Heard {
            inc: Incoming {
                slot,
                ..decode_lifeline(&b)
            },
            start_sample: b.start_sample,
            end_sample: b.start_sample + lifeline_len(&b),
            mfsk: Some(b),
        }));
        out.extend(self.mfsk500_out.drain(..).map(|b| Heard {
            inc: Incoming {
                slot,
                ..decode_mfsk500(&b)
            },
            start_sample: b.start_sample,
            end_sample: b.start_sample + mfsk500_len(&b),
            mfsk: Some(b),
        }));
    }

    /// A slice burst's measure of the QRM in the other thirds (`k`: the
    /// third it was heard in).
    fn qrm_db(&self, b: &phy::RxBurst, k: Option<usize>) -> [f32; SLOTS] {
        match k {
            Some(k) => self
                .meter
                .qrm_db(b.start_sample, b.start_sample + ofdm_len(b), k, b.snr_db),
            None => [f32::NAN; SLOTS],
        }
    }

    /// The slot meter's pick (0 the centre) and each third's score.
    pub fn slot(&self) -> (u8, [f32; SLOTS]) {
        (self.slot, self.meter.scores())
    }

    /// The OFDM bursts the station expects next ([`super::Station::expected`]):
    /// each OFDM receiver tests a header that fails its check against
    /// those of its own numerology ([`PhyRx::expect`]).
    pub fn expect(&mut self, e: &[Expected]) {
        if self.expected == e {
            return;
        }
        self.expected = e.to_vec();
        let of = |g: Guard| -> Vec<phy::ExpectedHeader> {
            e.iter()
                .filter(|x| x.wave == Wave::Ofdm(g))
                .map(|x| expected_header(g, x))
                .collect()
        };
        self.ofdm.expect(&of(Guard::Normal));
        self.ofdm_long.expect(&of(Guard::Long));
        if let Some(rx) = self.narrow.as_mut() {
            rx.expect(&of(Guard::Narrow));
        }
        let slice = of(Guard::Slice);
        for rx in &mut self.ofdm_slice {
            rx.expect(&slice);
        }
    }

    /// See [`MfskRx::expect`]: a burst the MFSK receiver should look for.
    pub fn expect_mfsk(&mut self, e: Option<phy_mfsk::Expect>) {
        self.mfsk.expect(e);
    }

    #[doc(hidden)]
    pub fn mfsk_stats(&self) -> phy_mfsk::debug::RxStats {
        self.mfsk.stats()
    }

    /// Cues heard so far.
    pub fn cues_heard(&self) -> u64 {
        self.cues_heard
    }

    /// A burst of the ladder's waveforms is coming in.
    pub fn busy(&self) -> bool {
        self.ofdm.busy()
            || self.ofdm_long.busy()
            || self.ofdm_slice.iter().any(PhyRx::busy)
            || self.mfsk.busy()
            || self.narrow.as_ref().is_some_and(PhyRx::busy)
    }

    /// A control burst in the floor waveform is coming in, its header
    /// read: what a call is (and other links' control bursts down there).
    ///
    /// A 500 Hz station's calls come in the narrow OFDM wave, whose
    /// receiver does not show a header before the burst's end: any burst
    /// it has synchronised to counts.
    pub fn control_in(&self) -> bool {
        if self.narrow.as_ref().is_some_and(PhyRx::busy) {
            return true;
        }
        if let Some(l) = &self.mfsk500
            && l.rx
                .receiving()
                .any(|(_, user)| user_code(NARROW_MFSK_WAVE, user) == CONTROL)
        {
            return true;
        }
        self.mfsk.receiving().any(|(mode, user)| {
            let wave = Wave::Mfsk(mode);
            wave == FLOOR_WAVE && user_code(wave, user) == CONTROL
        })
    }

    /// A lifeline burst may be coming in. Apart from [`Self::busy`]: the
    /// lifeline's receiver starts on other signals in its 400 Hz now and
    /// then and takes up to 6 s to give them up, which only a link in a
    /// hold should wait for.
    pub fn lifeline_busy(&self) -> bool {
        self.lifeline.as_ref().is_some_and(|l| l.rx.busy())
    }

    /// A 500 Hz MFSK burst may be coming in; apart from [`Self::busy`] as
    /// the lifeline's, and for a link that is using that MFSK.
    pub fn mfsk500_busy(&self) -> bool {
        self.mfsk500.as_ref().is_some_and(|l| l.rx.busy())
    }
}

impl Default for Receivers {
    fn default() -> Self {
        Self::new()
    }
}

/// Seconds of audio a simulated stream period carries before and after
/// it: the timekeeping's widest window and its margin.
const STREAM_LEAD_S: f64 = 0.8;

impl AudioMedium {
    /// A tone answer through its path, heard by the sending side's detector.
    fn carry_tones(&mut self, from: usize, burst: &Outgoing, snr_db: f32) -> Option<Incoming> {
        let tx = transmit_tones(burst, 0.0);
        let lead = (0.1 * AUDIO_RATE) as usize;
        let mut input = vec![0.0; lead];
        input.extend_from_slice(&tx);
        input.resize(input.len() + 2 * lead, 0.0);
        let mut out = vec![0.0; input.len()];
        let power = ion_dsp::TX_LEVEL * ion_dsp::TX_LEVEL / 2.0;
        match &mut self.paths {
            Paths::Watterson(ch) => {
                ch[from].process(&input, &mut out);
                let sigma = noise_sigma(power, snr_db, 2400.0, AUDIO_RATE);
                add_awgn(&mut out, sigma, &mut self.noise);
            }
            Paths::Ionos(ch, _) => ch[from].process(&input, Some((power, snr_db)), &mut out),
        }
        let seed = stream::plan_seed(super::station::user_session(burst.user), (burst.extra >> 8) as u8);
        let plan = stream::tones::Plan::new(seed);
        let h = stream::tones::detect(&plan, &out, 0, 3 * lead, stream::tones::MARK);
        h.msg.map(|m| Incoming {
            wave: burst.wave,
            code: stream::TONES,
            user: burst.user,
            extra: m.code() | (burst.extra & 0xFF00),
            frames: Vec::new(),
            soft: None,
            snr_db: 10.0 * h.score.max(1e-3).log10(),
            chan: crate::chan::ChannelMeas::of_snr(0.0),
            slot: 0,
            thirds: [f32::NAN; 3],
            qrm_db: [f32::NAN; 3],
            third: None,
            grid: None,
        })
    }
}

/// The two directions' channels.
enum Paths {
    /// Watterson channels (`ion_dsp::channel`); SNR in 2.4 kHz against the
    /// burst's mean power.
    Watterson(Box<[Channel; 2]>),
    /// IONOS SIM (`ion_dsp::ionos`); S:N in its bandwidth against the
    /// reference.
    Ionos(Box<[Ionos; 2]>, ionos::Reference),
}

/// Both directions through their own fading channel, each into its own
/// set of receivers.
pub struct AudioMedium {
    /// SNR in dB: in 2.4 kHz against the burst's mean power, or with
    /// [`AudioMedium::peak_referenced`] against a steady tone at the
    /// bursts' common peak (`TX_LEVEL`), as a transmitter limited by its
    /// peak power sends them; on IONOS, in 3 kHz against the
    /// [`ionos::Reference`] given.
    pub snr_db: f32,
    /// (from, SNR): from each time on, `snr_db` is its value instead
    /// (times ascending).
    pub schedule: Vec<(f64, f32)>,
    /// Added to the SNR of what each station sends, dB: a lopsided link.
    pub dir_db: [f32; 2],
    pep: bool,
    paths: Paths,
    receivers: [Receivers; 2],
    noise: NoiseGen,
    heard: Vec<Incoming>,
    /// Where each side's receivers' audio last ended, seconds.
    heard_to: [f64; 2],
    /// Where each side's own last burst ended, seconds.
    sent_to: [f64; 2],
    /// QRM each side hears, dB over a steady tone at our peak.
    qrm: [Vec<(Qrm, f32)>; 2],
    /// What each station's transmitter does to its audio (filter, ALC).
    pub tx_rig: [Option<Rig>; 2],
    /// What each station's receiver does to what it hears (filter, AGC).
    pub rx_rig: [Option<Rig>; 2],
}

/// A radio's part in the audio path, in place.
pub type Rig = Box<dyn FnMut(&mut [f32])>;

/// With QRM, the receivers also hear up to this much of the silence
/// before each burst (noise and the QRM), so the slot meter sees it.
const QRM_GAP_S: f64 = 4.0;

impl AudioMedium {
    pub fn new(profile: Profile, snr_db: f32, seed: u64) -> Self {
        Self {
            snr_db,
            paths: Paths::Watterson(Box::new([
                Channel::from_profile(profile, seed),
                Channel::from_profile(profile, seed ^ 0x5555),
            ])),
            receivers: [Receivers::new(), Receivers::new()],
            noise: NoiseGen::new(seed ^ 0xA5A5),
            heard: Vec::new(),
            schedule: Vec::new(),
            dir_db: [0.0; 2],
            pep: false,
            heard_to: [0.0; 2],
            sent_to: [0.0; 2],
            qrm: [Vec::new(), Vec::new()],
            tx_rig: [None, None],
            rx_rig: [None, None],
        }
    }

    /// Both stations' receivers as 500 Hz stations' ([`Receivers::set_bw500`]).
    pub fn set_bw500(&mut self, on: bool) {
        for rx in &mut self.receivers {
            rx.set_bw500(on);
        }
    }

    /// Through IONOS SIM (`paths` 2 or 4, 3 kHz bandwidth). With
    /// [`ionos::Reference::Peak`] the bursts are the on-air ones (OFDM at
    /// [`OFDM_AIR_GAIN_DB`] and its level trim) and S:N is against a sine
    /// at each burst's own peak, as the box is levelled (on the modem's
    /// peaks) and calibrated (with a sine); with `Mean`, against each
    /// burst's mean power.
    pub fn ionos(mode: ionos::Mode, paths: usize, reference: ionos::Reference, snr_db: f32, seed: u64) -> Self {
        Self {
            snr_db,
            paths: Paths::Ionos(
                Box::new([
                    Ionos::new(mode, paths, 3000, seed),
                    Ionos::new(mode, paths, 3000, seed ^ 0x5555),
                ]),
                reference,
            ),
            receivers: [Receivers::new(), Receivers::new()],
            noise: NoiseGen::new(seed ^ 0xA5A5),
            heard: Vec::new(),
            schedule: Vec::new(),
            dir_db: [0.0; 2],
            pep: false,
            heard_to: [0.0; 2],
            sent_to: [0.0; 2],
            qrm: [Vec::new(), Vec::new()],
            tx_rig: [None, None],
            rx_rig: [None, None],
        }
    }

    /// Noise against a steady tone at `ion_dsp::TX_LEVEL` (the peak every
    /// burst is built to) instead of each burst's own mean power: the
    /// constant-envelope MFSK sees the same SNR either way, OFDM as much
    /// less as its mean power sits below its peak.
    pub fn peak_referenced(mut self, on: bool) -> Self {
        self.pep = on;
        self
    }

    /// The receivers of side `k` (0 or 1).
    pub fn receivers(&self, k: usize) -> &Receivers {
        &self.receivers[k]
    }

    /// Watterson paths only: both directions arrive `offset_hz` off.
    pub fn with_offset(mut self, offset_hz: f32) -> Self {
        if let Paths::Watterson(ch) = &mut self.paths {
            let [a, b] = std::mem::replace(
                &mut **ch,
                [
                    Channel::from_profile(Profile::Awgn, 0),
                    Channel::from_profile(Profile::Awgn, 0),
                ],
            );
            **ch = [a.with_offset(offset_hz, 0.0), b.with_offset(offset_hz, 0.0)];
        }
        self
    }

    /// Side `k` (0 or 1) hears `q` at `db` over a steady tone at our peak
    /// (`ion_dsp::TX_LEVEL`), through its bursts and the silence before
    /// them ([`QRM_GAP_S`]), along with any QRM given before.
    pub fn with_qrm(mut self, k: usize, q: Qrm, db: f32) -> Self {
        self.qrm[k].push((q, db));
        self
    }

    /// Without the lifeline's receivers.
    pub fn without_lifeline(mut self) -> Self {
        self.receivers = [Receivers::without_lifeline(), Receivers::without_lifeline()];
        self
    }
}

impl Medium for AudioMedium {
    fn expect(&mut self, to: usize, e: &[Expected]) {
        self.receivers[to].expect(e);
    }

    fn stream(&mut self, to: usize, l: Option<stream::Listen>) {
        self.receivers[to].stream_listen(l);
    }

    fn stream_stats(&self, to: usize) -> Option<stream::acq::AcqStats> {
        Some(self.receivers[to].stream_state().1)
    }

    fn carry(&mut self, from: usize, burst: &Outgoing, start: f64, end: f64) -> Option<Incoming> {
        // Our own burst: the stream's first period is timed from the end
        // of our Go.
        self.receivers[from].stream_tx_end(Some((end * AUDIO_RATE as f64) as u64));
        let snr_db = scheduled(&self.schedule, start).unwrap_or(self.snr_db) + self.dir_db[from];
        if burst.code == stream::TONES {
            return self.carry_tones(from, burst, snr_db);
        }
        let on_air = matches!(self.paths, Paths::Ionos(_, ionos::Reference::Peak));
        let mut tx = if on_air {
            transmit_with(burst, ofdm_gain(OFDM_AIR_GAIN_DB))
        } else {
            transmit(burst)
        };
        if tx.is_empty() {
            return None;
        }
        if let Some(rig) = &mut self.tx_rig[from] {
            rig(&mut tx);
        }
        // S:N is the burst's own: a cue in front of it does not move the
        // reference.
        let body = &tx[if burst.cue { phy_mfsk::cue_samples(CUE_MODE) } else { 0 }..];
        let power = if self.pep {
            ion_dsp::TX_LEVEL * ion_dsp::TX_LEVEL / 2.0
        } else {
            body.iter().map(|x| x * x).sum::<f32>() / body.len() as f32
        };
        // Lead-in and tail of noise around the burst, and the channel delay.
        // A stream period gets room for the timekeeping's search window.
        // The lifeline's receiver runs k = 7 times slower: its detector and
        // its last symbols want as much more.
        let to = 1 - from;
        let (lead_s, tail_s) = if burst.code == stream::STREAM {
            ((start - self.heard_to[to]).clamp(0.1, STREAM_LEAD_S), STREAM_LEAD_S)
        } else if burst.wave == Wave::Lifeline {
            let k = LIFELINE_LAYOUT.k as f64;
            (0.5 * k, 0.6 * k)
        } else if burst.wave == Wave::Mfsk500 {
            let k = NARROW_MFSK_LAYOUT.k as f64;
            (0.5 * k, 0.6 * k)
        } else {
            (0.1, 0.1)
        };
        let lead = (lead_s * AUDIO_RATE as f64) as usize;
        let tail = (tail_s * AUDIO_RATE as f64) as usize;
        let latency = match &self.paths {
            Paths::Watterson(ch) => ch[from].latency(),
            Paths::Ionos(ch, _) => ch[from].latency(),
        };
        let mut input = vec![0.0; lead];
        input.extend_from_slice(&tx);
        input.resize(input.len() + latency + tail, 0.0);
        let first = ((start - lead_s) * AUDIO_RATE as f64).max(0.0) as u64;
        let gap = first.saturating_sub(self.receivers[to].clock());
        self.sent_to[from] = end;
        let sigma = noise_sigma(power, snr_db, 2400.0, AUDIO_RATE);
        let peak = ion_dsp::TX_LEVEL * ion_dsp::TX_LEVEL / 2.0;
        if !self.qrm[to].is_empty() {
            // The silence before the burst, from the end of our own last
            // burst (deaf while sending) and at most QRM_GAP_S of it.
            let own = (self.sent_to[to] * AUDIO_RATE as f64) as u64;
            let from_s = first.saturating_sub((QRM_GAP_S * AUDIO_RATE as f64) as u64).max(own);
            let clock = self.receivers[to].clock();
            if from_s > clock {
                self.receivers[to].skip((from_s - clock) as usize);
            }
            let clock = self.receivers[to].clock();
            if first > clock {
                let mut quiet = vec![0f32; (first - clock) as usize];
                add_awgn(&mut quiet, sigma, &mut self.noise);
                for (q, db) in &mut self.qrm[to] {
                    q.add(&mut quiet, clock, peak * 10f32.powf(*db / 10.0));
                }
                let mut none = Vec::new();
                self.receivers[to].process(&quiet, &mut none);
            }
        } else {
            self.receivers[to].skip(gap as usize);
        }
        self.heard_to[to] = start - lead_s + input.len() as f64 / AUDIO_RATE as f64;
        let mut out = vec![0.0; input.len()];
        match &mut self.paths {
            Paths::Watterson(ch) => {
                ch[from].process(&input, &mut out);
                add_awgn(&mut out, sigma, &mut self.noise);
            }
            Paths::Ionos(ch, reference) => {
                // Peak: a sine at this burst's own peak, as the box is
                // levelled on each modem's peaks (OFDM's air gain and level
                // trim buy nothing here).
                let p = match reference {
                    ionos::Reference::Peak => ion_dsp::ionos::reference_power(body, ionos::Reference::Peak),
                    ionos::Reference::Mean => power,
                };
                ch[from].process(&input, Some((p, snr_db)), &mut out);
            }
        }
        let clock = self.receivers[to].clock();
        for (q, db) in &mut self.qrm[to] {
            q.add(&mut out, clock, peak * 10f32.powf(*db / 10.0));
        }
        if let Some(rig) = &mut self.rx_rig[to] {
            rig(&mut out);
        }
        self.heard.clear();
        self.receivers[1 - from].process(&out, &mut self.heard);
        // One burst, one answer: a stream period the timekeeping gave up
        // on during another burst is not this burst.
        let period = burst.code == stream::STREAM;
        self.heard.drain(..).find(|i| (i.code == stream::STREAM) == period)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_burst(cue: bool) -> Outgoing {
        let level = LADDER.iter().position(|l| l.wave == Wave::Ofdm(Guard::Normal)).unwrap();
        Outgoing {
            td_ease: false,
            wave: LADDER[level].wave,
            code: level,
            user: super::super::station::user_bits(level, 0x5A, 2),
            extra: 3,
            frames: vec![vec![0x6B; LADDER[level].frame_bytes()]; 2],
            spans: Vec::new(),
            cue,
            slot: None,
        }
    }

    #[test]
    fn a_cue_is_no_louder_than_mfsk_and_leaves_the_ofdm_as_it_was() {
        let cue_len = phy_mfsk::cue_samples(CUE_MODE);
        let peak = |a: &[f32]| a.iter().fold(0f32, |m, x| m.max(x.abs()));
        let mfsk = phy_mfsk::modulate(CUE_MODE, 0x1234, 0x5678, &[], CENTER_HZ);
        // At the most OFDM gain there is: the cue does not follow it.
        for gain in [1.0, ofdm_gain(OFDM_AIR_GAIN_MAX_DB)] {
            let plain = transmit_with(&data_burst(false), gain);
            let cued = transmit_with(&data_burst(true), gain);
            assert_eq!(cued.len(), cue_len + plain.len());
            assert!(peak(&cued[..cue_len]) <= peak(&mfsk) * 1.0001);
            assert!(peak(&cued[..cue_len]) <= ion_dsp::TX_LEVEL * 1.0001);
            assert_eq!(&cued[cue_len..], &plain[..]);
        }
        let b = data_burst(true);
        assert!((b.duration(&PhyAir) - data_burst(false).duration(&PhyAir) - cue_len as f64 / 48_000.0).abs() < 1e-9);
    }

    #[test]
    fn a_tone_answer_is_no_louder_than_mfsk_and_leaves_the_ofdm_as_it_was() {
        let peak = |a: &[f32]| a.iter().fold(0f32, |m, x| m.max(x.abs()));
        let mfsk = phy_mfsk::modulate(CUE_MODE, 0x1234, 0x5678, &[], CENTER_HZ);
        let plain = transmit_with(&data_burst(false), 1.0);
        for m in stream::Msg::ALL {
            let b = Outgoing {
                td_ease: false,
                wave: crate::level::FLOOR_WAVE,
                code: stream::TONES,
                user: super::super::station::user_bits(CONTROL, 0x5A, 0),
                extra: m.code() | 7 << 8,
                frames: Vec::new(),
                spans: Vec::new(),
                cue: false,
                slot: None,
            };
            // At the most OFDM gain there is, and pre-corrected for an
            // offset: the tones do not follow the OFDM gain.
            for (gain, off) in [(1.0, 0.0), (ofdm_gain(OFDM_AIR_GAIN_MAX_DB), 0.0), (1.0, 15.0)] {
                let mut t = transmit_with(&b, gain);
                if off != 0.0 {
                    t = transmit_tones(&b, off);
                }
                assert_eq!(t.len(), stream::tones::answer_samples());
                assert!(peak(&t) <= peak(&mfsk) * 1.0001, "{m:?}");
                assert!(peak(&t) <= ion_dsp::TX_LEVEL * 1.0001, "{m:?}");
            }
        }
        // A stream period's OFDM is the level it borrows, gain and all.
        let o = stream::opt_index("QPSK 1/4");
        let period = Outgoing {
            td_ease: false,
            wave: Wave::Ofdm(Guard::Normal),
            code: stream::STREAM,
            user: stream::period_user(o, 0x5A),
            extra: o as u16 | 7 << 8,
            frames: vec![vec![0x6B; fec::K / 8]; stream::codewords(o)],
            spans: vec![(0, stream::OPTS[o].n); stream::codewords(o)],
            cue: false,
            slot: None,
        };
        let g = ofdm_gain(OFDM_AIR_GAIN_DB);
        let base = transmit_with(&period, 1.0);
        let on_air = transmit_with(&period, g);
        assert!(
            on_air
                .iter()
                .zip(&base)
                .all(|(a, b)| (a - (b * g).clamp(-1.0, 1.0)).abs() < 1e-6)
        );
        assert!(peak(&base) <= peak(&plain) * 1.05);
        // An MFSK period is a steady carrier, as every MFSK burst.
        let m = stream::opt_index("R1 1/2");
        let mfsk_period = Outgoing {
            td_ease: false,
            wave: Wave::Mfsk(phy_mfsk::MfskMode::R1),
            code: stream::STREAM,
            user: stream::period_user(m, 0x5A),
            extra: m as u16 | 7 << 8,
            frames: vec![vec![0x11; fec::K_SHORT / 8]; stream::mfsk_frames(m)],
            spans: Vec::new(),
            cue: false,
            slot: None,
        };
        assert!(peak(&transmit_with(&mfsk_period, ofdm_gain(OFDM_AIR_GAIN_MAX_DB))) <= ion_dsp::TX_LEVEL * 1.0001);
    }

    #[test]
    fn a_cued_burst_is_heard_with_its_extra() {
        let b = data_burst(true);
        let mut audio = vec![0.0; 4_800];
        audio.extend(transmit(&b));
        audio.extend(vec![0.0; 48_000]);
        let mut rx = Receivers::new();
        let mut out = Vec::new();
        rx.process(&audio, &mut out);
        assert_eq!(rx.cues_heard(), 1);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].code, out[0].user, out[0].extra), (b.code, b.user, 3));
        assert!(decode_alone(&out[0]).iter().all(Option::is_some));
    }

    #[test]
    fn bits_and_bytes_round_trip() {
        let b = vec![0x00, 0xFF, 0xA5, 0x3C];
        let bits = bytes_to_bits(&b);
        assert_eq!(&bits[16..24], &[1, 0, 1, 0, 0, 1, 0, 1]);
        assert_eq!(bits_to_bytes(&bits), b);
    }
}
