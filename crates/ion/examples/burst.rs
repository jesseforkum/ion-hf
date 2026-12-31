//! One data burst of a ladder level as audio, and back, for test benches
//! that bring their own channel.
//!
//! cargo run -p ion --release --example burst -- info LEVEL
//! cargo run -p ion --release --example burst -- tx LEVEL FRAMES < payload > audio
//! cargo run -p ion --release --example burst -- rx LEVEL FRAMES < audio > payload
//!
//! Audio is 48 kHz mono f32 little-endian. `info` prints the payload bytes
//! of one frame. `tx` takes FRAMES times that many bytes; `rx` writes as
//! many, a frame that did not decode as zeros.

use std::io::{self, Read, Write};

use ion::level::{LADDER, is_narrow};
use ion::link::audio::{self, Receivers};
use ion::link::frame::{Frame, Kind};
use ion::link::station::{Outgoing, user_bits};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let level: usize = args.get(2).and_then(|v| v.parse().ok()).expect("LEVEL");
    let lv = LADDER[level];
    let size = lv.frame_bytes();
    let payload = Frame::max_payload(size);
    if args[1] == "info" {
        println!("{payload}");
        return;
    }
    let frames: usize = args.get(3).and_then(|v| v.parse().ok()).expect("FRAMES");
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input).expect("stdin");
    let mut out = Vec::new();
    match args[1].as_str() {
        "tx" => {
            assert_eq!(input.len(), frames * payload, "payload length");
            let b = Outgoing {
                wave: lv.wave,
                code: level,
                user: user_bits(level, 7, 1),
                extra: 0,
                frames: input
                    .chunks(payload)
                    .enumerate()
                    .map(|(i, p)| {
                        let mut f = Frame::new(Kind::Data, i as u32);
                        f.payload = p.to_vec();
                        f.encode(size)
                    })
                    .collect(),
                spans: Vec::new(),
                cue: false,
                td_ease: false,
                slot: None,
            };
            for x in audio::transmit(&b) {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        "rx" => {
            let samples: Vec<f32> = input
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            let mut rx = Receivers::new();
            rx.set_bw500(is_narrow(level));
            let mut heard = Vec::new();
            rx.process(&samples, &mut heard);
            out = vec![0; frames * payload];
            if let Some(inc) = heard.iter().find(|i| i.code == level) {
                for (f, slot) in audio::decode_alone(inc).iter().zip(out.chunks_mut(payload)) {
                    if let Some(p) = f
                        .as_deref()
                        .and_then(Frame::decode)
                        .filter(|f| f.payload.len() == payload)
                    {
                        slot.copy_from_slice(&p.payload);
                    }
                }
            }
        }
        other => panic!("unknown command {other}"),
    }
    io::stdout().lock().write_all(&out).expect("stdout");
}
