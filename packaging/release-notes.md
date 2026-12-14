**Beta.** Ion HF has been on the air since October 2026, and its measured results come from simulation (Watterson channels and a port of the IONOS SIM channel simulator), which has tracked on-air results well. The link protocol works with alpha.6; Ion Net and 500 Hz links need beta 1 at every station.

## New in this version

- **500 Hz links.** A second ladder in a narrow MFSK and OFDM for a 500 Hz filter, chosen by the calling station: the host's `BW500`, or **500 Hz** in the app. Both stations must be set to 500 Hz; a 2.45 kHz station does not hear a 500 Hz call.
- **Ion Net.** Directed nets with net control and members: check-ins, traffic, announcements and files, a net log saved as it goes (text, CSV and ICS-309), and a Net screen. Protocol 3; every station needs beta 1.
- **Headless mode.** `ionhf --headless` runs the modem with no window, for a gateway or BBS. `ionhf TCPIP <host> <port>` starts it the way RMS Trimode starts a VARA modem.
- **Session recorder.** Each link leaves a record in `logs/sessions`: the settings, every burst sent and heard with its level, SNR, delay and Doppler, and the totals. No payload is kept. `ionhf --report FILE [FILE]` sums one up, or pairs the records of both stations. `record = false` turns it off.
- **Keying.** PTT by the host program, a separate PTT port for RTS/DTR in Setup, and BPQ's Hamlib emulator as a radio.
- **Linux with PipeWire.** Sound cards are listed by name, and transmit audio no longer breaks up when PipeWire asks for more than 30 ms of audio at a time.
- **Host interface.** Data2G's `TIMEOUT`, `TXPOWER` (reduce-only), `CLEANTXBUFFER` and `RETRIES`; `PENDING` for scanners; `IONHF ON`, the same as `DATA2G ON`, so a host program can tell Ion from Data2G.
- **QRM.** A steady carrier in the band no longer spreads its noise across the receiver. A link can narrow to a slice of the band around QRM; it is off by default (`auto_narrow`), because on real radios it narrowed clean links.
- **Link fixes from the air.** One odd burst no longer moves the link's level; a QAM burst wiped by a fade is sent again fresh; broadcasts wait for both stations' IDs.
- A waterfall switch in Setup, and a CW ID setting.

## Download

| System | File |
|---|---|
| Windows 10/11 | `IonHF-…-windows.zip`: unzip, run `ionhf.exe` |
| macOS 11+ (Apple silicon and Intel) | `IonHF-…-macos.dmg`: drag Ion HF to Applications |
| Debian 12+, Ubuntu 22.04+ | `ionhf_…_amd64.deb`: `sudo apt install ./ionhf_…_amd64.deb` |
| Other Linux (x86_64) | `IonHF-…-linux-x86_64.tar.gz`: unpack, run `ionhf` |

`SHA256SUMS.txt` lists each file's checksum.

The builds are not signed:

- **Windows:** at the SmartScreen warning choose *More info*, then *Run anyway*.
- **macOS:** the first time, right-click Ion HF and choose *Open*. Allow the microphone when asked; that is how Ion hears the radio.

## First run

1. **Setup:** your call, then the radio link (TCI, CI-V, CAT, rigctld, or a sound card with RTS/DTR/VOX keying) and the audio devices.
2. Try it without a radio first: `ionhf --loopback --connect LOOP` calls a simulated station that sends back what it receives; or point a host program at Ion with `--loopback` and connect to `LOOP`.
3. On the air, Ion sends a CW ID at the end of every link and every 9.5 minutes during one. *Esc* or *Abort* stops transmitting at any time.

Ion answers calls on its own while no link is up. Beta 1 links with alpha.6 stations; Ion Net and 500 Hz links need beta 1 at both ends.

## Report problems

Open an issue with what you did, what happened, your system and radio, and `ion.log` from the settings folder (see `README.txt` in the download).

## Licence

Ion HF is now licensed under Apache-2.0 (LICENSE, with the credit in NOTICE). Releases up to 0.1.0-alpha.4 were GPL-3.0-or-later and stay so.
