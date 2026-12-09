//! Sound cards behind PipeWire, by name. cpal lists only the ALSA devices
//! it can open, and PipeWire holds the USB codecs, so Setup offered only
//! "pipewire" and "default", both PipeWire's default device. Ion writes an
//! ALSA PCM for each PipeWire sink and source (pipewire-alsa's
//! `playback_node` / `capture_node`) to `alsa-pipewire.conf` in its
//! settings folder and adds that file to `ALSA_CONFIG_PATH` at start. ALSA
//! reads the file again when it changes, so Rescan finds a radio plugged in
//! later.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// ALSA's own configuration, read before Ion's file.
const ALSA_CONF: &str = "/usr/share/alsa/alsa.conf";
/// pipewire-alsa's definition of the `pipewire` PCM type.
const PIPEWIRE_ALSA: [&str; 2] = [
    "/usr/share/alsa/alsa.conf.d/50-pipewire.conf",
    "/etc/alsa/conf.d/50-pipewire.conf",
];
pub const IN_PREFIX: &str = "pw_in_";
pub const OUT_PREFIX: &str = "pw_out_";

struct Node {
    name: String,
    description: String,
    input: bool,
}

/// (PCM name, label) for Setup.
static LABELS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn file() -> PathBuf {
    crate::config::Config::dir().join("alsa-pipewire.conf")
}

/// First thing in `main`, before any other thread: writes the PCMs and
/// points ALSA at them. Does nothing without PipeWire's tools and ALSA
/// plugin.
pub fn prepare() {
    let path = match std::env::var("ALSA_CONFIG_PATH") {
        Ok(p) if !p.is_empty() => p,
        _ if Path::new(ALSA_CONF).is_file() => ALSA_CONF.to_string(),
        _ => return,
    };
    if !PIPEWIRE_ALSA.iter().any(|p| Path::new(p).is_file()) || !refresh() {
        return;
    }
    let path = format!("{path}:{}", file().display());
    // SAFETY: no other thread exists yet to read the environment.
    unsafe { std::env::set_var("ALSA_CONFIG_PATH", path) };
}

/// Reads PipeWire's sinks and sources and rewrites the PCM file when they
/// changed; false without `pw-dump` or when the file cannot be written.
pub fn refresh() -> bool {
    let Some(nodes) = nodes() else {
        return false;
    };
    let mut labels: Vec<(String, String)> = Vec::new();
    let mut text = String::new();
    for n in &nodes {
        let prefix = if n.input { IN_PREFIX } else { OUT_PREFIX };
        let id = format!("{prefix}{}", sanitize(&n.name));
        let twin = nodes
            .iter()
            .any(|m| m.input == n.input && m.name != n.name && m.description == n.description);
        let label = if twin {
            format!("{} · {}", n.description, n.name)
        } else {
            n.description.clone()
        };
        let key = if n.input { "capture_node" } else { "playback_node" };
        text.push_str(&format!(
            "pcm.{id} {{\n    type pipewire\n    {key} \"{}\"\n    hint {{ show on description \"{}\" }}\n}}\n",
            quote(&n.name),
            quote(&label)
        ));
        labels.push((id, label));
    }
    *LABELS.lock().unwrap_or_else(|e| e.into_inner()) = labels;
    let f = file();
    if std::fs::read_to_string(&f).is_ok_and(|old| old == text) {
        return true;
    }
    if let Some(dir) = f.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    match std::fs::write(&f, text) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("{}: {e}", f.display());
            false
        }
    }
}

/// What Setup shows for a device name: the PipeWire description for one
/// of ours.
pub fn label(name: &str) -> Option<String> {
    LABELS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(id, _)| id == name)
        .map(|(_, l)| l.clone())
}

fn nodes() -> Option<Vec<Node>> {
    let out = Command::new("pw-dump").output().ok().filter(|o| o.status.success())?;
    let all: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut v = Vec::new();
    for o in all.as_array()? {
        if o["type"] != "PipeWire:Interface:Node" {
            continue;
        }
        let p = &o["info"]["props"];
        let Some(name) = p["node.name"].as_str() else {
            continue;
        };
        let class = p["media.class"].as_str().unwrap_or("");
        let description = ["node.description", "node.nick"]
            .iter()
            .find_map(|k| p[*k].as_str())
            .unwrap_or(name)
            .to_string();
        let (out, inp) = match class {
            "Audio/Sink" => (true, false),
            "Audio/Duplex" => (true, true),
            c if c.starts_with("Audio/Source") => (false, true),
            _ => (false, false),
        };
        for input in [false, true].into_iter().filter(|&i| if i { inp } else { out }) {
            v.push(Node {
                name: name.to_string(),
                description: description.clone(),
                input,
            });
        }
    }
    Some(v)
}

/// A PCM name ALSA reads as one word: no dots (key separators) or colons
/// (arguments).
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_names_are_one_word() {
        assert_eq!(
            sanitize("alsa_output.usb-Burr-Brown_CODEC-00.analog-stereo"),
            "alsa_output_usb-Burr-Brown_CODEC-00_analog-stereo"
        );
        assert_eq!(quote(r#"a "b" \c"#), r#"a \"b\" \\c"#);
    }
}
