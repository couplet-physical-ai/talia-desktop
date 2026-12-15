//! TALIA Band adapter (https://github.com/couplet-physical-ai/talia-band/blob/main/docs/protocol.md).
//!
//! Speaks the public `talia-band/0.1` envelope and safety model, using shared framing helpers plus a
//! few Band-only parts: the `finalized`, `set_time` and `haptic` operations; `key`, `flag`, `ask` and
//! `battery` events; and audio carried on the link (JSON `audio` lines over TCP/USB, the Omi audio
//! characteristic over BLE) as PCM16 (codec 0) or Opus (codec 20, decoded by `opus.rs`).
//!
//! The device is the source of truth: REC is only what the Band
//! reports (`capture_active` and `rec_indicator`), never a key press, a request or a timeout. A denied
//! command consumes nothing. After a reconnect the sequence restarts at 1, TALIA asks for a fresh
//! `status`, and nothing resumes on its own.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use crate::device::{fresh_id, is_fresh_event, round_trip, LineParser, Link, LinkNames, RawReply};
use crate::opus;

pub const CONTRACT: &str = "talia-band/0.1";
/// Audio lines carry base64 PCM (20 ms is about 1 KB) or Opus; leave room for longer chunks.
const MAX_LINE: usize = 64 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// First and longest wait between attempts to reach the emulator. Backing off keeps an idle TALIA
/// (no emulator running) to one refused loopback connect every 30 s.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// While connected, how often the link checks whether it must drop (out of sync, settings changed).
const LINK_CHECK: Duration = Duration::from_secs(1);
const NAMES: LinkNames = LinkNames { name: "TALIA Band", reconnect: "TALIA reconnects to it to get a fresh sequence" };

/// The protocol's audio format (§5): 16 kHz mono, as PCM16 LE (codec 0) or Opus (codec 20).
pub const SAMPLE_RATE: u32 = 16_000;
pub const CODEC_PCM16: u8 = 0;
pub const CODEC_OPUS: u8 = 20;
/// Lost codec-20 packets concealed per gap (200 ms). Opus concealment has faded to silence well before
/// this; the rest of a longer gap is left out, as a missing codec-0 chunk is.
const MAX_CONCEAL: u64 = 10;

/// Whether TALIA decodes a Band's audio codec. A Band that streams another codec is not recorded.
pub fn codec_supported(codec: u8) -> bool {
    matches!(codec, CODEC_PCM16 | CODEC_OPUS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Off,
    /// The emulator's JSON-lines port (protocol §1). Loopback addresses only.
    Tcp(String),
    /// Bluetooth LE (feature `ble`).
    Ble,
}

/// Whether this build can talk to a Band over Bluetooth.
pub const BLE_AVAILABLE: bool = cfg!(feature = "ble");

/// The Band TALIA is paired with (Settings > TALIA Band > Pair). Once set, a hello from any other
/// `device_id` is refused and, over Bluetooth, only this peripheral is dialled. Unpaired, any Band
/// may connect so it can be shown and paired, but the host acts on nothing it sends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pin {
    pub device_id: String,
    /// The OS's Bluetooth peripheral id, when paired over Bluetooth.
    pub peripheral_id: Option<String>,
}

/// The Band's last reported state, as the UI shows it.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct BandView {
    /// How the Band is connected, e.g. `TCP 127.0.0.1:47800` or `Bluetooth`.
    pub link: String,
    pub contract: String,
    pub model: String,
    pub device_id: String,
    pub boot_id: String,
    pub connection_id: String,
    pub state: String,
    pub session_id: Option<String>,
    pub fault: Option<String>,
    pub capture_active: bool,
    pub rec_indicator: bool,
    pub local_stop_confirmed: bool,
    pub remote_finalized: bool,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    /// 0 = PCM16 16 kHz, 20 = Opus.
    pub codec: u8,
    pub firmware: Option<String>,
    pub hardware: Option<String>,
    pub event_seq: u64,
}

impl BandView {
    /// Applies a fresh device report. Battery and codec fields can come with any event; the session
    /// snapshot only with events that carry a `state`.
    fn apply(&mut self, event: &Value) {
        let text = |key: &str| event.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| event.get(key).and_then(Value::as_bool).unwrap_or(false);
        if let Some(pct) = event.get("battery_pct").and_then(Value::as_u64) {
            self.battery_pct = Some(pct.min(100) as u8);
        }
        if let Some(charging) = event.get("charging").and_then(Value::as_bool) {
            self.charging = charging;
        }
        if let Some(codec) = event.get("codec").and_then(Value::as_u64) {
            self.codec = codec.min(255) as u8;
        }
        if let Some(seq) = event.get("event_seq").and_then(Value::as_u64) {
            self.event_seq = seq;
        }
        let Some(state) = text("state") else {
            return;
        };
        self.state = state;
        self.session_id = text("session_id");
        self.fault = text("fault");
        self.capture_active = flag("capture_active");
        // REC follows the Band's own indicator readback, never a request.
        self.rec_indicator = flag("rec_indicator") && self.capture_active;
        self.local_stop_confirmed = flag("local_stop_confirmed");
        self.remote_finalized = flag("remote_finalized");
        if let Some(id) = text("connection_id") {
            self.connection_id = id;
        }
        if let Some(revision) = event.get("revision") {
            let label = |k: &str| revision.get(k).and_then(Value::as_str).map(str::to_string);
            self.firmware = label("firmware").or(self.firmware.take());
            self.hardware = label("hardware").or(self.hardware.take());
        }
    }

    /// Device-confirmed recording: the only thing TALIA shows as REC.
    pub fn is_recording(&self) -> bool {
        self.state == "recording" && self.capture_active && self.rec_indicator
    }
}

/// A raw button gesture (`kind: "key"`). Only a press is acted on; double press and hold arrive as
/// their own `flag` and `ask` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Press,
    Double,
    HoldStart,
    HoldEnd,
    Hold3s,
}

impl Gesture {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "press" => Self::Press,
            "double" => Self::Double,
            "hold_start" => Self::HoldStart,
            "hold_end" => Self::HoldEnd,
            "hold_3s" => Self::Hold3s,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Session,
    /// Hold-to-ask audio; never part of the session recording.
    Ask,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub stream: Stream,
    pub session_id: Option<String>,
    pub samples: Vec<i16>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Link up and identity known (after the hello and a fresh status snapshot).
    Connected(BandView),
    /// A newer device state (a reply, a state change or a battery report).
    State(BandView),
    /// A raw gesture, stamped on arrival.
    Key(Gesture, Instant),
    /// Double press while recording.
    Flag { session_id: Option<String>, t_ms: Option<u64> },
    /// Hold-to-ask boundary (`start` / `end`).
    Ask { session_id: Option<String>, phase: String, t_ms: Option<u64> },
    Audio(Audio),
    Disconnected,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Accepted(Box<BandView>),
    /// Rejected by the Band; nothing changed on it.
    Denied(String),
}

/// Patterns the protocol defines for `haptic`.
pub const HAPTICS: [&str; 4] = ["ack", "double", "error", "answer_ready"];

#[derive(Default)]
pub struct TaliaBand {
    link: Mutex<Option<Link>>,
    view: Mutex<Option<BandView>>,
    /// One command round trip at a time (each `seq` must be exactly the next).
    in_flight: Mutex<()>,
    /// Which transport to use; changing it drops the current link.
    transport: Mutex<Option<Transport>>,
    wake: Condvar,
    generation: AtomicU64,
    /// Tests that replay protocol transcripts send every command themselves.
    manual_reconcile: std::sync::atomic::AtomicBool,
    pin: Mutex<Option<Pin>>,
    /// The Bluetooth peripheral of the current link, for pairing.
    peripheral: Mutex<Option<String>>,
}

impl TaliaBand {
    pub fn view(&self) -> Option<BandView> {
        self.view.lock().unwrap().clone()
    }

    /// Switches transport (from Settings). The current link, if any, drops within a second; nothing
    /// resumes on the new one until the Band reports its state.
    pub fn set_transport(&self, transport: Transport) {
        let mut current = self.transport.lock().unwrap();
        if current.as_ref() != Some(&transport) {
            *current = Some(transport);
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.wake.notify_all();
        }
    }

    /// Pairs with one Band (or, with None, forgets it). A link to a different Band drops at once
    /// and is refused when it reconnects.
    pub fn set_pin(&self, pin: Option<Pin>) {
        let mut current = self.pin.lock().unwrap();
        if *current == pin {
            return;
        }
        let connected = self.view().map(|v| v.device_id);
        let drop_link = matches!((&pin, &connected), (Some(p), Some(id)) if p.device_id != *id);
        *current = pin;
        drop(current);
        if drop_link {
            let _transport = self.transport.lock().unwrap();
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.wake.notify_all();
        }
    }

    /// Whether a Band introducing itself as `device_id` may connect.
    fn accepts(&self, device_id: &str) -> bool {
        self.pin.lock().unwrap().as_ref().is_none_or(|p| p.device_id == device_id)
    }

    /// The Bluetooth peripheral id of the current link, if it is over Bluetooth.
    pub fn peripheral_id(&self) -> Option<String> {
        self.peripheral.lock().unwrap().clone()
    }

    fn command(&self, op: &str, session_id: Option<&str>, body: Value) -> anyhow::Result<Reply> {
        let _turn = self.in_flight.lock().unwrap();
        match round_trip(&self.link, CONTRACT, &NAMES, op, session_id, body, REPLY_TIMEOUT)? {
            // The link thread has already absorbed the reply's event in order; this returns the
            // view as it stands (absorbing again is a no-op for a duplicate).
            RawReply::Accepted(event) => Ok(Reply::Accepted(Box::new(self.absorb(&event).0))),
            RawReply::Denied(code) => Ok(Reply::Denied(code)),
        }
    }

    /// Folds `event` into the view if it is a genuine, newer report from this Band. Returns the view
    /// and whether the event was fresh.
    fn absorb(&self, event: &Value) -> (BandView, bool) {
        let mut view = self.view.lock().unwrap();
        let view = view.get_or_insert_with(BandView::default);
        let fresh = is_fresh_event(CONTRACT, &view.device_id, &view.boot_id, view.event_seq, event);
        if fresh {
            view.apply(event);
        }
        (view.clone(), fresh)
    }

    fn out_of_sync(&self) -> bool {
        self.link.lock().unwrap().as_ref().is_some_and(|l| l.out_of_sync)
    }

    pub fn status(&self) -> anyhow::Result<Reply> {
        self.command("status", None, json!({}))
    }

    /// Explicit consent for a new session. The Band has no speaker, so talk-back is always off.
    pub fn consent(&self, session_id: &str) -> anyhow::Result<Reply> {
        self.command(
            "consent",
            Some(session_id),
            json!({"recording": true, "talk_back": false, "destination": "transcription-backend", "retention": "transcription-backend-default"}),
        )
    }

    pub fn start(&self, session_id: &str) -> anyhow::Result<Reply> {
        self.command("start", Some(session_id), json!({}))
    }

    pub fn stop(&self, session_id: &str) -> anyhow::Result<Reply> {
        self.command("stop", Some(session_id), json!({}))
    }

    /// Confirms the transcription backend accepted the upload; the Band then reports `stopped`.
    pub fn finalized(&self, session_id: &str, recording_id: &str) -> anyhow::Result<Reply> {
        self.command("finalized", Some(session_id), json!({"remote": "transcription-backend", "recording_id": recording_id}))
    }

    /// Aligns the Band's flag and audio timestamps with this computer's clock.
    pub fn set_time(&self, unix_ms: u64) -> anyhow::Result<Reply> {
        self.command("set_time", None, json!({"unix_ms": unix_ms}))
    }

    pub fn haptic(&self, pattern: &str) -> anyhow::Result<Reply> {
        if !HAPTICS.contains(&pattern) {
            anyhow::bail!("unknown haptic pattern {pattern:?}");
        }
        self.command("haptic", None, json!({"pattern": pattern}))
    }

    pub fn new_session_id() -> String {
        fresh_id("session")
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// What a transport hands the link: control bytes (JSON lines, possibly split anywhere) or a BLE
/// audio notification.
pub(crate) enum Incoming {
    Control(Vec<u8>),
    #[cfg_attr(not(feature = "ble"), allow(dead_code))]
    OmiAudio(Vec<u8>),
}

/// Codec 20 for one Band session (§5). The Band restarts its encoder with every session, so each
/// session gets a fresh decoder. Lost packets are concealed (up to `MAX_CONCEAL` per gap) and a packet
/// that fails to decode is concealed like a lost one, so the audio keeps its timing.
struct OpusSession {
    session_id: Option<String>,
    decoder: Option<opus::Decoder>,
    /// The next `chunk_seq` expected (TCP/USB audio lines).
    next_seq: Option<u64>,
    decoded: u64,
    undecodable: u64,
    lost: u64,
    left_out: u64,
}

impl OpusSession {
    fn new(session_id: Option<String>) -> Self {
        let decoder = match opus::Decoder::new() {
            Ok(decoder) => Some(decoder),
            Err(err) => {
                log::warn!("TALIA Band: no Opus decoder ({err}); this session's audio is not recorded");
                None
            }
        };
        Self { session_id, decoder, next_seq: None, decoded: 0, undecodable: 0, lost: 0, left_out: 0 }
    }

    /// How many packets are missing before `chunk_seq` (one count for both streams, §5), or None for a
    /// repeated or late chunk. That is dropped: the audio after it has already been written.
    fn sequence(&mut self, chunk_seq: Option<u64>) -> Option<u64> {
        let Some(seq) = chunk_seq else { return Some(0) };
        let lost = match self.next_seq {
            Some(next) if seq < next => return None,
            Some(next) => seq - next,
            None => 0,
        };
        self.next_seq = Some(seq.saturating_add(1));
        Some(lost)
    }

    /// Decodes one packet that followed `lost` missing ones: up to `MAX_CONCEAL` × 320 concealed
    /// samples, then the packet's own 320 (concealed too if it doesn't decode).
    fn decode(&mut self, lost: u64, packet: &[u8]) -> Vec<i16> {
        let Some(decoder) = self.decoder.as_mut() else { return Vec::new() };
        let conceal = lost.min(MAX_CONCEAL);
        self.lost = self.lost.saturating_add(lost);
        self.left_out = self.left_out.saturating_add(lost - conceal);
        let mut samples = Vec::with_capacity((conceal as usize + 1) * opus::PACKET_SAMPLES);
        for _ in 0..conceal {
            samples.extend(decoder.conceal());
        }
        match decoder.decode(packet) {
            Ok(decoded) => {
                self.decoded += 1;
                samples.extend(decoded);
            }
            Err(err) => {
                if self.undecodable == 0 {
                    log::warn!("TALIA Band sent an Opus packet that doesn't decode ({err}); concealing it");
                }
                self.undecodable += 1;
                samples.extend(decoder.conceal());
            }
        }
        samples
    }
}

impl Drop for OpusSession {
    /// One line per session, so a lossy link shows in the log.
    fn drop(&mut self) {
        if self.decoded > 0 || self.undecodable > 0 || self.lost > 0 {
            log::info!(
                "TALIA Band Opus audio for {}: {} packets decoded, {} undecodable, {} lost; {} concealed, {} left out",
                self.session_id.as_deref().unwrap_or("no session"),
                self.decoded,
                self.undecodable,
                self.lost,
                self.undecodable.saturating_add(self.lost).saturating_sub(self.left_out),
                self.left_out
            );
        }
    }
}

/// Reassembles codec-20 BLE notifications into Opus packets (§5). Once the MTU fits a packet, each
/// notification is one packet (`frame_index` 0). Before the MTU exchange a packet is split into
/// fragments numbered from 0 on consecutive `packet_index`es, as Omi does. A gap in `packet_index` is
/// lost audio.
#[derive(Default)]
struct OmiAssembler {
    last_index: Option<u16>,
    /// The packet being put together: its bytes, fragments so far and the packets lost before it.
    pending: Option<(Vec<u8>, usize, u64)>,
    /// Fragments per packet, learnt from the last whole packet (1 once the MTU fits a packet). Until it
    /// is known, a packet is held until the next one starts.
    per_packet: Option<usize>,
    /// Packets lost since the last one started.
    lost: u64,
    /// Inside a packet whose start or middle was lost: the rest of its fragments are dropped.
    orphaned: bool,
}

impl OmiAssembler {
    /// Takes one notification and returns the packets it completes, each with the number of packets
    /// lost just before it.
    fn push(&mut self, index: u16, frame: u8, payload: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let mut done = Vec::new();
        if let Some(last) = self.last_index {
            let skipped = index.wrapping_sub(last).wrapping_sub(1);
            if skipped >= 0x8000 {
                return done; // a repeat or an older notification: that audio is already past
            }
            if skipped > 0 {
                let partial = self.pending.take().map_or(0, |p| p.1);
                let per = self.per_packet.unwrap_or(1);
                self.lost += (usize::from(skipped) + partial).div_ceil(per) as u64;
                self.orphaned = true;
            }
        }
        self.last_index = Some(index);
        if frame == 0 {
            if let Some((bytes, fragments, lost)) = self.pending.take() {
                // The next packet starts, so the held one was whole.
                self.per_packet = Some(fragments);
                done.push((lost, bytes));
            }
            self.orphaned = false;
            self.pending = Some((payload.to_vec(), 1, std::mem::take(&mut self.lost)));
        } else {
            match self.pending.as_mut() {
                Some((bytes, fragments, _)) if *fragments == usize::from(frame) => {
                    bytes.extend_from_slice(payload);
                    *fragments += 1;
                }
                _ => {
                    // A fragment whose packet didn't arrive whole before it: that packet is lost.
                    if self.pending.take().is_some() && !self.orphaned {
                        self.lost += 1;
                    }
                    self.orphaned = true;
                    if let Some(per) = self.per_packet.as_mut() {
                        *per = (*per).max(usize::from(frame) + 1);
                    }
                    return done;
                }
            }
        }
        if let (Some(per), Some((_, fragments, _))) = (self.per_packet, &self.pending) {
            if *fragments >= per {
                let (bytes, _, lost) = self.pending.take().expect("pending was just checked");
                done.push((lost, bytes));
            }
        }
        done
    }
}

/// Audio state for one connection: the current session's Opus decoder and BLE reassembly.
#[derive(Default)]
struct AudioIn {
    opus: Option<OpusSession>,
    omi: OmiAssembler,
    capturing: bool,
}

impl AudioIn {
    /// The Opus session for `session_id` (a fresh decoder when the session changes) and the BLE
    /// reassembly that goes with it.
    fn opus_for(&mut self, session_id: Option<&str>) -> (&mut OpusSession, &mut OmiAssembler) {
        if self.opus.as_ref().is_none_or(|s| s.session_id.as_deref() != session_id) {
            self.opus = Some(OpusSession::new(session_id.map(str::to_string)));
            self.omi = OmiAssembler::default();
        }
        (self.opus.as_mut().expect("opus session was just set"), &mut self.omi)
    }

    /// Follows the Band's `capture_active`. The Band sends no audio once capture ends, so the
    /// session's decoder is retired then and its counts logged.
    fn capture(&mut self, active: bool) {
        if self.capturing && !active {
            self.opus = None;
            self.omi = OmiAssembler::default();
        }
        self.capturing = active;
    }

    /// Decodes a JSON `audio` line (§5): PCM16 (codec 0) or one Opus packet (codec 20), per the line's
    /// `codec` (else `band_codec`). Other codecs and rates are dropped rather than written as noise.
    fn line(&mut self, message: &Value, band_codec: u8) -> Option<Audio> {
        use base64::Engine;
        let codec = message.get("codec").and_then(Value::as_u64).unwrap_or(u64::from(band_codec));
        let rate = message.get("sample_rate_hz").and_then(Value::as_u64).unwrap_or(SAMPLE_RATE as u64);
        if rate != SAMPLE_RATE as u64 {
            return None;
        }
        let data = message.get("data").and_then(Value::as_str)?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
        let stream = match message.get("stream").and_then(Value::as_str) {
            Some("ask") => Stream::Ask,
            _ => Stream::Session,
        };
        let session_id = message.get("session_id").and_then(Value::as_str).map(str::to_string);
        let samples = match codec {
            0 => pcm16(&bytes),
            20 => {
                let (session, _) = self.opus_for(session_id.as_deref());
                let lost = session.sequence(message.get("chunk_seq").and_then(Value::as_u64))?;
                session.decode(lost, &bytes)
            }
            _ => return None,
        };
        (!samples.is_empty()).then_some(Audio { stream, session_id, samples })
    }

    /// Decodes one Omi audio notification (§5) for the Band's reported codec and session. Codec 20
    /// fragments are reassembled first, so a notification can complete no packet or (after a held
    /// one) two.
    fn omi(&mut self, frame: &[u8], view: &BandView) -> Option<Vec<i16>> {
        match view.codec {
            CODEC_PCM16 => decode_omi_frame(frame),
            CODEC_OPUS if frame.len() >= 3 => {
                let (session, omi) = self.opus_for(view.session_id.as_deref());
                let packets = omi.push(u16::from_le_bytes([frame[0], frame[1]]), frame[2], &frame[3..]);
                let samples: Vec<i16> = packets.iter().flat_map(|(lost, packet)| session.decode(*lost, packet)).collect();
                (!samples.is_empty()).then_some(samples)
            }
            _ => None,
        }
    }
}

/// Decodes one codec-0 Omi audio notification (§5): `[packet u16 LE][frame u8][PCM16 LE]`.
fn decode_omi_frame(frame: &[u8]) -> Option<Vec<i16>> {
    (frame.len() >= 3).then(|| pcm16(&frame[3..]))
}

fn pcm16(bytes: &[u8]) -> Vec<i16> {
    bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect()
}

/// Turns a fresh event into what the host acts on.
fn classify(view: BandView, event: &Value, at: Instant) -> Event {
    let text = |k: &str| event.get(k).and_then(Value::as_str).map(str::to_string);
    let t_ms = event.get("t_ms").and_then(Value::as_u64);
    match event.get("kind").and_then(Value::as_str) {
        Some("key") => match text("gesture").as_deref().and_then(Gesture::parse) {
            Some(g) => Event::Key(g, at),
            None => Event::State(view),
        },
        Some("flag") => Event::Flag { session_id: text("session_id"), t_ms },
        Some("ask") => Event::Ask { session_id: text("session_id"), phase: text("phase").unwrap_or_default(), t_ms },
        _ => Event::State(view),
    }
}

/// Runs one connection: handles the hello, replies, events and audio arriving on `incoming` and
/// returns when the transport closes, the link falls out of sync or the transport setting changes.
fn serve(
    band: &Arc<TaliaBand>,
    link_label: &str,
    incoming: Receiver<Incoming>,
    outbox: Sender<String>,
    events: Sender<Event>,
) -> std::io::Result<()> {
    let generation = band.generation.load(Ordering::SeqCst);
    let waiting: Arc<Mutex<HashMap<String, Sender<Value>>>> = Arc::default();
    let mut parser = LineParser::with_limit(MAX_LINE);
    let mut audio_in = AudioIn::default();
    loop {
        let chunk = match incoming.recv_timeout(LINK_CHECK) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {
                if band.out_of_sync() {
                    return Err(std::io::Error::other("link out of sync after an unanswered command"));
                }
                if band.generation.load(Ordering::SeqCst) != generation {
                    return Ok(());
                }
                continue;
            }
        };
        let bytes = match chunk {
            Incoming::Control(bytes) => bytes,
            Incoming::OmiAudio(frame) => {
                let Some(view) = band.view() else { continue };
                if let Some(samples) = audio_in.omi(&frame, &view) {
                    let audio = Audio { stream: Stream::Session, session_id: view.session_id, samples };
                    let _ = events.send(Event::Audio(audio));
                }
                continue;
            }
        };
        for message in parser.push(&bytes) {
            match message.get("type").and_then(Value::as_str) {
                Some("hello") => on_hello(band, link_label, &message, &outbox, &waiting, &events)?,
                Some("response") => {
                    // Accepted replies carry the request_id. Denials carry none: the Band answers
                    // every line exactly once and in order, and TALIA has one command in flight, so
                    // a reply without a (known) id belongs to that command.
                    let id = message.get("request_id").and_then(Value::as_str).unwrap_or_default();
                    let tx = {
                        let mut waiting = waiting.lock().unwrap();
                        match waiting.remove(id) {
                            Some(tx) => Some(tx),
                            None if message.get("request_id").is_none() && waiting.len() == 1 => {
                                let only = waiting.keys().next().cloned().unwrap_or_default();
                                waiting.remove(&only)
                            }
                            None => None,
                        }
                    };
                    if let Some(tx) = tx {
                        // Absorb the reply's state here, in arrival order: an event the Band sent
                        // after this reply (a flag, a battery report) has a higher event_seq, and
                        // absorbing it first would make this state change look stale.
                        if message.get("accepted").and_then(Value::as_bool) == Some(true) {
                            if let Some(event) = message.get("event") {
                                band.absorb(event);
                            }
                        }
                        let _ = tx.send(message.clone());
                    }
                }
                Some("event") => {
                    if let Some(event) = message.get("event") {
                        // Garbage, duplicates and replays from before a reconnect are dropped.
                        let (view, fresh) = band.absorb(event);
                        if fresh {
                            // Every event carries the full snapshot after its change: a press that
                            // stops capture locally arrives as a `key` event in `stopping`. Report
                            // the state first, then the gesture, flag or ask.
                            let kind = event.get("kind").and_then(Value::as_str).unwrap_or("state");
                            if !matches!(kind, "state" | "battery") && event.get("state").is_some() {
                                let _ = events.send(Event::State(view.clone()));
                            }
                            let _ = events.send(classify(view, event, Instant::now()));
                        }
                    }
                }
                // Audio only counts on an identified link.
                Some("audio") if band.link.lock().unwrap().is_some() => {
                    let codec = band.view().map_or(CODEC_PCM16, |v| v.codec);
                    if let Some(audio) = audio_in.line(&message, codec) {
                        let _ = events.send(Event::Audio(audio));
                    }
                }
                _ => {}
            }
        }
        audio_in.capture(band.view().is_some_and(|v| v.capture_active));
    }
}

fn on_hello(
    band: &Arc<TaliaBand>,
    link_label: &str,
    hello: &Value,
    outbox: &Sender<String>,
    waiting: &Arc<Mutex<HashMap<String, Sender<Value>>>>,
    events: &Sender<Event>,
) -> std::io::Result<()> {
    let field = |k: &str| hello.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    // v0.x needs exact identifier equality.
    if field("contract") != CONTRACT {
        log::warn!("TALIA Band speaks {:?}; TALIA needs {CONTRACT}", field("contract"));
        return Ok(());
    }
    // Paired: only that Band. Anything else is dropped before it gets a link or a view.
    if !band.accepts(&field("device_id")) {
        log::warn!("TALIA Band {:?} is not the paired Band; refusing it", field("device_id"));
        return Err(std::io::Error::new(ErrorKind::PermissionDenied, "not the paired TALIA Band"));
    }
    // A hello starts a new connection: sequence 1, nothing resumes, and the state is reconciled
    // from a fresh status snapshot.
    *band.link.lock().unwrap() = Some(Link {
        outbox: outbox.clone(),
        waiting: waiting.clone(),
        device_id: field("device_id"),
        connection_id: field("connection_id"),
        next_seq: 1,
        out_of_sync: false,
    });
    let mut view = band.view.lock().unwrap();
    // Same boot: keep the highest event_seq seen, so late events from before the reconnect stay stale.
    let seen = view
        .as_ref()
        .filter(|v| v.boot_id == field("boot_id") && v.device_id == field("device_id"))
        .map_or(0, |v| v.event_seq);
    let mut fresh = BandView {
        link: link_label.to_string(),
        contract: CONTRACT.into(),
        model: field("model"),
        device_id: field("device_id"),
        boot_id: field("boot_id"),
        connection_id: field("connection_id"),
        firmware: hello.get("firmware").and_then(Value::as_str).map(str::to_string),
        hardware: hello.get("hardware").and_then(Value::as_str).map(str::to_string),
        event_seq: seen,
        ..BandView::default()
    };
    if let Some(pct) = hello.get("battery_pct").and_then(Value::as_u64) {
        fresh.battery_pct = Some(pct.min(100) as u8);
    }
    fresh.codec = hello.get("codec").and_then(Value::as_u64).unwrap_or(0).min(255) as u8;
    *view = Some(fresh);
    drop(view);
    if band.manual_reconcile.load(Ordering::SeqCst) {
        return Ok(());
    }
    let band = band.clone();
    let events = events.clone();
    thread::spawn(move || {
        match band.status() {
            Ok(Reply::Accepted(view)) => {
                let _ = events.send(Event::Connected(*view));
            }
            Ok(Reply::Denied(code)) => {
                log::warn!("TALIA Band denied status: {code}");
                return;
            }
            Err(err) => {
                log::warn!("TALIA Band status: {err:#}");
                return;
            }
        }
        match band.set_time(now_ms()) {
            Ok(Reply::Accepted(view)) => {
                let _ = events.send(Event::State(*view));
            }
            Ok(Reply::Denied(code)) => log::warn!("TALIA Band denied set_time: {code}"),
            Err(err) => log::warn!("TALIA Band set_time: {err:#}"),
        }
    });
    Ok(())
}

/// Hands each event to `on_event` in order on one thread, so handlers may send commands (and wait
/// for replies the link thread must keep reading).
fn dispatcher(on_event: Arc<dyn Fn(Event) + Send + Sync>) -> Sender<Event> {
    let (events, queue) = mpsc::channel::<Event>();
    thread::spawn(move || {
        for event in queue {
            on_event(event);
        }
    });
    events
}

/// Starts the background link with `transport`. `on_event` runs on the link's dispatcher thread.
pub fn spawn(transport: Transport, on_event: impl Fn(Event) + Send + Sync + 'static) -> Arc<TaliaBand> {
    let band = Arc::new(TaliaBand::default());
    band.set_transport(transport);
    let link = band.clone();
    let on_event: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(on_event);
    thread::Builder::new()
        .name("talia-band-ble".into())
        .spawn(move || {
            let mut retry = RETRY_FIRST;
            loop {
                let (transport, generation) = {
                    let mut current = link.transport.lock().unwrap();
                    // Off: sleep until Settings changes it. No polling.
                    while matches!(*current, None | Some(Transport::Off)) {
                        current = link.wake.wait(current).unwrap();
                    }
                    (current.clone().unwrap(), link.generation.load(Ordering::SeqCst))
                };
                let result = match &transport {
                    Transport::Tcp(addr) => run_tcp(addr, &link, on_event.clone()),
                    Transport::Ble => run_ble(&link, on_event.clone()),
                    Transport::Off => Ok(()),
                };
                let was_connected = link.view.lock().unwrap().take().is_some();
                *link.link.lock().unwrap() = None;
                match result {
                    Err(err) if !was_connected => log::debug!("TALIA Band not reachable: {err}"),
                    Err(err) => log::warn!("TALIA Band link: {err}"),
                    Ok(()) => {}
                }
                if was_connected {
                    on_event(Event::Disconnected);
                    retry = RETRY_FIRST;
                }
                // Wait before retrying, unless the transport setting changes.
                let current = link.transport.lock().unwrap();
                if link.generation.load(Ordering::SeqCst) == generation {
                    let _ = link.wake.wait_timeout(current, retry).unwrap();
                    retry = (retry * 2).min(RETRY_MAX);
                } else {
                    retry = RETRY_FIRST;
                }
            }
        })
        .expect("spawning TALIA Band thread");
    band
}

/// Resolves `addr`, refusing anything but loopback: the TCP link has no pairing or encryption.
fn loopback(addr: &str) -> std::io::Result<SocketAddr> {
    addr.to_socket_addrs()?
        .find(|a| a.ip().is_loopback())
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, format!("{addr} is not a loopback address")))
}

fn run_tcp(addr: &str, band: &Arc<TaliaBand>, on_event: Arc<dyn Fn(Event) + Send + Sync>) -> std::io::Result<()> {
    let addr = loopback(addr)?;
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_nodelay(true)?;
    let mut writer = stream.try_clone()?;
    let mut reader = stream.try_clone()?;
    let (outbox, lines) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in lines {
            if writer.write_all(format!("{line}\n").as_bytes()).is_err() {
                break;
            }
        }
    });
    let (tx, incoming) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(Incoming::Control(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let result = serve(band, &format!("TCP {addr}"), incoming, outbox, dispatcher(on_event));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    result
}

#[cfg(not(feature = "ble"))]
fn run_ble(_band: &Arc<TaliaBand>, _on_event: Arc<dyn Fn(Event) + Send + Sync>) -> std::io::Result<()> {
    Err(std::io::Error::new(ErrorKind::Unsupported, "this build has no Bluetooth support (cargo feature `ble`)"))
}

#[cfg(feature = "ble")]
fn run_ble(band: &Arc<TaliaBand>, on_event: Arc<dyn Fn(Event) + Send + Sync>) -> std::io::Result<()> {
    tauri::async_runtime::block_on(ble::session(band.clone(), on_event)).map_err(std::io::Error::other)
}

/// Which scanned peripheral (`(os id, advertises the TALIA service or name)`) to dial. Paired over
/// Bluetooth: that peripheral only, whatever it advertises. Otherwise the first TALIA Band, which
/// connects unpaired (shown, not acted on) until the user pairs it.
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
fn pick_peripheral(candidates: &[(String, bool)], pin: Option<&Pin>) -> Option<usize> {
    match pin.and_then(|p| p.peripheral_id.as_deref()) {
        Some(paired) => candidates.iter().position(|(id, _)| id == paired),
        None => candidates.iter().position(|(_, advertises)| *advertises),
    }
}

/// BLE transport (protocol §1): TALIA control service (host writes JSON lines to RX, the Band notifies
/// on TX) and the Omi audio characteristic.
#[cfg(feature = "ble")]
mod ble {
    use super::*;
    use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
    use btleplug::platform::{Manager, Peripheral};
    use futures::StreamExt;
    use uuid::Uuid;

    pub const CONTROL_SERVICE: Uuid = Uuid::from_u128(0x7a11a000_0b1d_4e5a_9c3f_5e1d2c3b4a00);
    pub const CONTROL_RX: Uuid = Uuid::from_u128(0x7a11a001_0b1d_4e5a_9c3f_5e1d2c3b4a00);
    pub const CONTROL_TX: Uuid = Uuid::from_u128(0x7a11a002_0b1d_4e5a_9c3f_5e1d2c3b4a00);
    pub const AUDIO_DATA: Uuid = Uuid::from_u128(0x19b10001_e8f2_537e_4f6c_d104768a1214);
    /// Without a negotiated MTU, write in chunks that fit the BLE minimum (23 − 3).
    const CHUNK: usize = 20;
    const SCAN_FOR: Duration = Duration::from_secs(4);

    async fn find(manager: &Manager, pin: Option<&Pin>) -> anyhow::Result<Peripheral> {
        let adapter = manager
            .adapters()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no Bluetooth adapter"))?;
        adapter.start_scan(ScanFilter { services: vec![CONTROL_SERVICE] }).await?;
        tokio::time::sleep(SCAN_FOR).await;
        let _ = adapter.stop_scan().await;
        let mut found = Vec::new();
        for p in adapter.peripherals().await? {
            let Some(props) = p.properties().await? else { continue };
            let advertises = props.services.contains(&CONTROL_SERVICE) || props.local_name.as_deref() == Some("TALIA Band");
            found.push((p, advertises));
        }
        let candidates: Vec<(String, bool)> = found.iter().map(|(p, a)| (p.id().to_string(), *a)).collect();
        match pick_peripheral(&candidates, pin) {
            Some(i) => Ok(found.swap_remove(i).0),
            None if pin.is_some_and(|p| p.peripheral_id.is_some()) => anyhow::bail!("the paired TALIA Band is not nearby"),
            None => anyhow::bail!("no TALIA Band advertising nearby"),
        }
    }

    pub async fn session(band: Arc<TaliaBand>, on_event: Arc<dyn Fn(Event) + Send + Sync>) -> anyhow::Result<()> {
        let manager = Manager::new().await?;
        let pin = band.pin.lock().unwrap().clone();
        let peripheral = find(&manager, pin.as_ref()).await?;
        // Bonding is left to the OS on connect, and the Band currently pairs Just Works: there is no
        // numeric comparison, so the link itself proves nothing about which Band this is. TALIA pins
        // the Band instead: once paired, only its peripheral is dialled and a hello with another
        // device_id is refused (`on_hello`). A button-started pairing window and bonded-only
        // connections are being added to the firmware.
        peripheral.connect().await?;
        *band.peripheral.lock().unwrap() = Some(peripheral.id().to_string());
        peripheral.discover_services().await?;
        let chars = peripheral.characteristics();
        let get = |uuid: Uuid| chars.iter().find(|c| c.uuid == uuid).cloned();
        let rx = get(CONTROL_RX).ok_or_else(|| anyhow::anyhow!("TALIA Band has no control RX characteristic"))?;
        let tx = get(CONTROL_TX).ok_or_else(|| anyhow::anyhow!("TALIA Band has no control TX characteristic"))?;
        peripheral.subscribe(&tx).await?;
        if let Some(audio) = get(AUDIO_DATA) {
            peripheral.subscribe(&audio).await?;
        }
        let mut notifications = peripheral.notifications().await?;
        let (incoming_tx, incoming) = mpsc::channel();
        let pump = tauri::async_runtime::spawn(async move {
            while let Some(n) = notifications.next().await {
                let chunk = match n.uuid {
                    CONTROL_TX => Incoming::Control(n.value),
                    AUDIO_DATA => Incoming::OmiAudio(n.value),
                    _ => continue,
                };
                if incoming_tx.send(chunk).is_err() {
                    break;
                }
            }
        });
        let (outbox, lines) = mpsc::channel::<String>();
        let writer = peripheral.clone();
        thread::spawn(move || {
            for line in lines {
                let bytes = format!("{line}\n").into_bytes();
                for chunk in bytes.chunks(CHUNK) {
                    let sent = tauri::async_runtime::block_on(writer.write(&rx, chunk, WriteType::WithResponse));
                    if sent.is_err() {
                        return;
                    }
                }
            }
        });
        let link_band = band.clone();
        let served = tauri::async_runtime::spawn_blocking(move || {
            serve(&link_band, "Bluetooth", incoming, outbox, dispatcher(on_event))
        })
        .await;
        pump.abort();
        *band.peripheral.lock().unwrap() = None;
        let _ = peripheral.disconnect().await;
        served??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn snapshot(seq: u64, state: &str, capture: bool) -> Value {
        json!({
            "contract": CONTRACT, "device_id": "band-3f9a1c", "boot_id": "boot-7",
            "connection_id": "connection-1", "event_seq": seq, "request_id": null, "kind": "state",
            "state": state, "session_id": "session-4", "fault": null, "capture_active": capture,
            "rec_indicator": capture, "playback_active": false, "local_stop_confirmed": !capture,
            "remote_finalized": false, "battery_pct": 81, "charging": false, "codec": 0,
            "revision": {"firmware": "0.1.0", "hardware": "xiao-nrf52840-sense", "upstream": "transcription-backend"},
            "capabilities": {"recording": true, "talk_back": false, "flag": true, "ask": true}
        })
    }

    fn known_band() -> TaliaBand {
        let band = TaliaBand::default();
        *band.view.lock().unwrap() = Some(BandView {
            device_id: "band-3f9a1c".into(),
            boot_id: "boot-7".into(),
            connection_id: "connection-1".into(),
            ..Default::default()
        });
        band
    }

    #[test]
    fn view_follows_device_truth_and_never_rolls_back() {
        let band = known_band();
        let (v, fresh) = band.absorb(&snapshot(4, "recording", true));
        assert!(fresh && v.is_recording() && v.battery_pct == Some(81));
        assert_eq!(v.firmware.as_deref(), Some("0.1.0"));
        assert_eq!(band.absorb(&snapshot(3, "connecting", false)).0.state, "recording", "older event");
        assert!(!band.absorb(&snapshot(4, "idle", false)).1, "duplicate");
        let mut wrong = snapshot(9, "idle", false);
        wrong["contract"] = json!("external-controller/0.1");
        assert!(!band.absorb(&wrong).1, "an event from another controller protocol is not a Band event");
        let mut other_boot = snapshot(10, "idle", false);
        other_boot["boot_id"] = json!("boot-8");
        assert!(!band.absorb(&other_boot).1);
        let mut no_seq = snapshot(11, "idle", false);
        no_seq.as_object_mut().unwrap().remove("event_seq");
        assert!(!band.absorb(&no_seq).1);
        assert_eq!(band.view().unwrap().state, "recording");
    }

    #[test]
    fn rec_needs_capture_and_indicator_and_the_recording_state() {
        let mut view = BandView::default();
        let mut e = snapshot(1, "recording", true);
        e["rec_indicator"] = json!(false);
        view.apply(&e);
        assert!(!view.is_recording());
        view.apply(&snapshot(2, "connecting", true));
        assert!(!view.is_recording(), "connecting is never REC, whatever the flags say");
    }

    #[test]
    fn battery_and_gesture_events_keep_the_session_snapshot() {
        let band = known_band();
        band.absorb(&snapshot(1, "recording", true));
        let battery = json!({"contract": CONTRACT, "device_id": "band-3f9a1c", "boot_id": "boot-7",
            "event_seq": 2, "request_id": null, "kind": "battery", "battery_pct": 64, "charging": true});
        let (v, fresh) = band.absorb(&battery);
        assert!(fresh && v.is_recording() && v.battery_pct == Some(64) && v.charging);
        let flag = json!({"contract": CONTRACT, "device_id": "band-3f9a1c", "boot_id": "boot-7",
            "event_seq": 3, "kind": "flag", "t_ms": 9000, "session_id": "session-4"});
        let (v, fresh) = band.absorb(&flag);
        assert!(fresh);
        assert_eq!(
            classify(v, &flag, Instant::now()),
            Event::Flag { session_id: Some("session-4".into()), t_ms: Some(9000) }
        );
        let ask = json!({"kind": "ask", "phase": "start", "t_ms": 10});
        assert!(matches!(classify(BandView::default(), &ask, Instant::now()), Event::Ask { phase, .. } if phase == "start"));
        let key = json!({"kind": "key", "gesture": "press"});
        assert!(matches!(classify(BandView::default(), &key, Instant::now()), Event::Key(Gesture::Press, _)));
    }

    #[test]
    fn audio_lines_and_omi_frames_decode_to_pcm16() {
        use base64::Engine;
        let pcm: Vec<u8> = [1i16, -2, 300].iter().flat_map(|s| s.to_le_bytes()).collect();
        let line = json!({"type": "audio", "stream": "session", "session_id": "session-4", "chunk_seq": 1,
            "codec": 0, "sample_rate_hz": 16000, "t_ms": 20,
            "data": base64::engine::general_purpose::STANDARD.encode(&pcm)});
        let mut audio_in = AudioIn::default();
        let audio = audio_in.line(&line, CODEC_PCM16).unwrap();
        assert_eq!(audio.samples, vec![1, -2, 300]);
        assert_eq!(audio.stream, Stream::Session);
        let mut ask = line.clone();
        ask["stream"] = json!("ask");
        assert_eq!(audio_in.line(&ask, CODEC_PCM16).unwrap().stream, Stream::Ask);
        assert_eq!(audio_in.line(&line, CODEC_OPUS).unwrap().samples, vec![1, -2, 300], "the line's codec wins");
        let mut other = line.clone();
        other["codec"] = json!(7);
        assert!(audio_in.line(&other, CODEC_PCM16).is_none(), "an unknown codec is dropped, not written as noise");
        let mut rate = line.clone();
        rate["sample_rate_hz"] = json!(8000);
        assert!(audio_in.line(&rate, CODEC_PCM16).is_none());
        assert!(audio_in.opus.is_none(), "codec 0 never touches the Opus decoder");
        let mut frame = vec![7, 0, 1];
        frame.extend_from_slice(&pcm);
        let view = BandView { session_id: Some("session-4".into()), ..Default::default() };
        assert_eq!(audio_in.omi(&frame, &view), Some(vec![1, -2, 300]));
        assert_eq!(audio_in.omi(&[1, 2], &view), None);
        assert_eq!(audio_in.omi(&frame, &BandView { codec: 7, ..view.clone() }), None);
        assert!(!codec_supported(7) && codec_supported(CODEC_PCM16) && codec_supported(CODEC_OPUS));
    }

    // --- Codec 20 (Opus) against the firmware's test vector (tests/fixtures/opus) ------------------

    use crate::opus::tests::packets;

    fn reference() -> Vec<i16> {
        crate::opus::tests::pcm(&crate::opus::tests::fixture("opus-tv.decoded.pcm"))
    }

    fn opus_line(session: &str, seq: u64, packet: &[u8]) -> Value {
        use base64::Engine;
        json!({"type": "audio", "stream": "session", "session_id": session, "chunk_seq": seq, "codec": 20,
            "sample_rate_hz": 16000, "t_ms": seq.saturating_sub(1).saturating_mul(20),
            "data": base64::engine::general_purpose::STANDARD.encode(packet)})
    }

    /// Omi notifications for `packets`: `fragment`-byte pieces numbered from 0, `packet_index` from `start`.
    fn notifications(packets: &[Vec<u8>], start: u16, fragment: usize) -> Vec<Vec<u8>> {
        let mut index = start;
        let mut out = Vec::new();
        for packet in packets {
            for (k, piece) in packet.chunks(fragment).enumerate() {
                let mut n = index.to_le_bytes().to_vec();
                n.push(k as u8);
                n.extend_from_slice(piece);
                out.push(n);
                index = index.wrapping_add(1);
            }
        }
        out
    }

    fn opus_view(session: &str) -> BandView {
        BandView { codec: CODEC_OPUS, session_id: Some(session.into()), capture_active: true, ..Default::default() }
    }

    fn samples(audio: Option<Audio>) -> usize {
        audio.map_or(0, |a| a.samples.len())
    }

    #[test]
    fn opus_audio_lines_decode_the_firmware_vector_bit_exactly() {
        let mut audio_in = AudioIn::default();
        let mut out = Vec::new();
        for (i, packet) in packets().iter().enumerate() {
            let mut line = opus_line("session-4", i as u64 + 1, packet);
            // An ask in the middle shares the session's encoder and chunk_seq (§5).
            let ask = (60..70).contains(&i);
            if ask {
                line["stream"] = json!("ask");
            }
            let audio = audio_in.line(&line, CODEC_OPUS).unwrap();
            assert_eq!((audio.samples.len(), audio.stream == Stream::Ask), (320, ask));
            out.extend(audio.samples);
        }
        assert!(out == reference(), "TCP codec 20 reproduces the reference decode bit for bit");
        let session = audio_in.opus.as_ref().unwrap();
        assert_eq!((session.decoded, session.lost, session.undecodable), (150, 0, 0));
    }

    #[test]
    fn opus_gaps_are_concealed_up_to_a_bound_and_late_chunks_dropped() {
        let packets = packets();
        let mut audio_in = AudioIn::default();
        assert_eq!(samples(audio_in.line(&opus_line("s", 1, &packets[0]), CODEC_OPUS)), 320);
        // Chunks 2 and 3 lost: concealed, so the audio keeps its length and timing.
        assert_eq!(samples(audio_in.line(&opus_line("s", 4, &packets[3]), CODEC_OPUS)), 3 * 320);
        assert_eq!(samples(audio_in.line(&opus_line("s", 4, &packets[3]), CODEC_OPUS)), 0, "a repeat is dropped");
        assert_eq!(samples(audio_in.line(&opus_line("s", 2, &packets[1]), CODEC_OPUS)), 0, "late audio is dropped");
        // A huge jump conceals at most MAX_CONCEAL packets; the rest is left out, as for codec 0.
        let bounded = (MAX_CONCEAL as usize + 1) * 320;
        assert_eq!(samples(audio_in.line(&opus_line("s", 1_000_000, &packets[4]), CODEC_OPUS)), bounded);
        assert_eq!(samples(audio_in.line(&opus_line("s", u64::MAX, &packets[5]), CODEC_OPUS)), bounded);
        // A packet that doesn't decode is concealed like a lost one; the next one still decodes.
        let mut audio_in = AudioIn::default();
        assert_eq!(samples(audio_in.line(&opus_line("t", 1, &packets[0]), CODEC_OPUS)), 320);
        assert_eq!(samples(audio_in.line(&opus_line("t", 2, &[0xB1, 1, 2, 3]), CODEC_OPUS)), 320);
        assert_eq!(samples(audio_in.line(&opus_line("t", 3, &[]), CODEC_OPUS)), 320);
        let mut bad = opus_line("t", 4, &packets[3]);
        bad["data"] = json!("not base64!");
        assert!(audio_in.line(&bad, CODEC_OPUS).is_none());
        assert_eq!(samples(audio_in.line(&opus_line("t", 5, &packets[4]), CODEC_OPUS)), 2 * 320, "chunk 4 concealed");
        let session = audio_in.opus.as_ref().unwrap();
        assert_eq!((session.decoded, session.undecodable, session.lost, session.left_out), (2, 2, 1, 0));
    }

    #[test]
    fn each_opus_session_gets_a_fresh_decoder() {
        let packets = packets();
        let reference = reference();
        let mut audio_in = AudioIn::default();
        for (i, packet) in packets[..20].iter().enumerate() {
            audio_in.line(&opus_line("session-a", i as u64 + 1, packet), CODEC_OPUS).unwrap();
        }
        // The Band restarts its encoder for session-b; only a fresh decoder matches the reference from
        // its first sample.
        let fresh: Vec<i16> = (0..10)
            .flat_map(|i| audio_in.line(&opus_line("session-b", i as u64 + 1, &packets[i]), CODEC_OPUS).unwrap().samples)
            .collect();
        assert!(fresh == reference[..3200]);
        let mut stale = opus::Decoder::new().unwrap();
        for packet in &packets[..20] {
            stale.decode(packet).unwrap();
        }
        let reused: Vec<i16> = packets[..10].iter().flat_map(|p| stale.decode(p).unwrap()).collect();
        assert!(reused != reference[..3200], "a reused decoder would not");
        // Capture ending retires the session's decoder (and logs its counts).
        audio_in.capture(true);
        audio_in.capture(false);
        assert!(audio_in.opus.is_none());
    }

    #[test]
    fn opus_notifications_decode_whole_or_fragmented() {
        let reference = reference();
        // 79 bytes: one notification per packet once the MTU fits it. 17 bytes: the 20-byte ATT
        // payload before the MTU exchange, so 5 fragments per packet. packet_index wraps past 65535.
        for fragment in [79, 17] {
            let mut audio_in = AudioIn::default();
            let view = opus_view("session-4");
            let out: Vec<i16> =
                notifications(&packets(), 65_500, fragment).iter().filter_map(|n| audio_in.omi(n, &view)).flatten().collect();
            assert!(out == reference, "BLE codec 20 in {fragment}-byte notifications is bit-exact");
        }
    }

    #[test]
    fn opus_notification_loss_is_concealed() {
        let reference = reference();
        let view = opus_view("session-4");
        // Whole packets: notifications 10..13 lost, so three packets are concealed.
        let mut audio_in = AudioIn::default();
        let whole = notifications(&packets(), 0, 79);
        let out: Vec<i16> = whole
            .iter()
            .enumerate()
            .filter(|(i, _)| !(10..13).contains(i))
            .filter_map(|(_, n)| audio_in.omi(n, &view))
            .flatten()
            .collect();
        assert_eq!(out.len(), 150 * 320, "concealment keeps the timing");
        assert!(out[..3200] == reference[..3200]);
        let session = audio_in.opus.as_ref().unwrap();
        assert_eq!((session.decoded, session.lost), (147, 3));
        // A repeated notification is ignored.
        assert_eq!(audio_in.omi(&whole[149], &view), None);
        // Fragments: the middle of packet 20 lost, so that packet is concealed and the rest decode.
        let mut audio_in = AudioIn::default();
        let pieces = notifications(&packets(), 0, 17);
        let out: Vec<i16> = pieces
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 20 * 5 + 2)
            .filter_map(|(_, n)| audio_in.omi(n, &view))
            .flatten()
            .collect();
        assert_eq!(out.len(), 150 * 320);
        assert!(out[..20 * 320] == reference[..20 * 320]);
        let session = audio_in.opus.as_ref().unwrap();
        assert_eq!((session.decoded, session.lost), (149, 1));
        // A fragment whose packet start was never seen is dropped, not decoded.
        let mut audio_in = AudioIn::default();
        assert_eq!(audio_in.omi(&pieces[1], &view), None);
        assert_eq!(audio_in.omi(&pieces[2], &view), None);
    }

    #[test]
    fn serve_decodes_opus_by_the_hello_codec_and_session() {
        let band = Arc::new(TaliaBand::default());
        band.manual_reconcile.store(true, Ordering::SeqCst);
        let (in_tx, incoming) = mpsc::channel();
        let (outbox, _sent) = mpsc::channel::<String>();
        let (events, got) = mpsc::channel();
        let b = band.clone();
        let server = thread::spawn(move || serve(&b, "test", incoming, outbox, events));
        let control = |msg: Value| Incoming::Control(format!("{msg}\n").into_bytes());
        in_tx.send(control(json!({"type": "hello", "contract": CONTRACT, "model": "TALIA Band",
            "device_id": "band-3f9a1c", "boot_id": "boot-7", "connection_id": "connection-1", "codec": 20}))).unwrap();
        let mut recording = snapshot(1, "recording", true);
        recording["codec"] = json!(20);
        in_tx.send(control(json!({"type": "event", "event": recording}))).unwrap();
        // BLE: the first packet is held until the second starts, then both decode.
        for n in notifications(&packets()[..3], 9, 79) {
            in_tx.send(Incoming::OmiAudio(n)).unwrap();
        }
        // TCP/USB: a line for a new session starts a fresh decoder.
        in_tx.send(control(opus_line("session-5", 1, &packets()[0]))).unwrap();
        drop(in_tx);
        server.join().unwrap().unwrap();
        let audio: Vec<Audio> = got.try_iter().filter_map(|e| if let Event::Audio(a) = e { Some(a) } else { None }).collect();
        let lens: Vec<usize> = audio.iter().map(|a| a.samples.len()).collect();
        assert_eq!(lens, [640, 320, 320]);
        assert_eq!(audio[0].session_id.as_deref(), Some("session-4"));
        let reference = reference();
        assert!(audio[..2].iter().flat_map(|a| a.samples.clone()).collect::<Vec<_>>() == reference[..960]);
        assert!(audio[2].samples == reference[..320] && audio[2].session_id.as_deref() == Some("session-5"));
    }

    #[test]
    fn only_loopback_addresses_are_dialled() {
        assert!(loopback("127.0.0.1:47800").is_ok());
        assert!(loopback("[::1]:47800").is_ok());
        assert!(loopback("198.51.100.5:47800").is_err());
        assert!(loopback("203.0.113.20:47800").is_err());
    }

    #[test]
    fn unknown_haptic_patterns_are_not_sent() {
        let band = TaliaBand::default();
        let err = band.haptic("find").unwrap_err().to_string();
        assert!(err.contains("unknown haptic"), "{err}");
        assert!(band.haptic("ack").unwrap_err().to_string().contains("not connected"));
    }

    // --- An in-test Band that follows talia-band/0.1 over the real TCP transport -----------------

    /// Minimal device side of the protocol: validates every envelope field, enforces `seq`, denies
    /// before any side effect, and confirms REC only after consent + start.
    struct FakeBand {
        state: String,
        session: Option<String>,
        seq: u64,
        event_seq: u64,
        connection: String,
        used: std::collections::HashSet<String>,
        log: Arc<Mutex<Vec<Value>>>,
    }

    impl FakeBand {
        fn snapshot(&mut self, request_id: Option<&str>) -> Value {
            self.event_seq += 1;
            let capture = self.state == "recording";
            json!({"contract": CONTRACT, "device_id": "band-test", "boot_id": "boot-1",
                "connection_id": self.connection, "event_seq": self.event_seq, "request_id": request_id,
                "kind": "state", "state": self.state, "session_id": self.session, "fault": null,
                "capture_active": capture, "rec_indicator": capture, "playback_active": false,
                "local_stop_confirmed": self.state == "stopping" || self.state == "stopped",
                "remote_finalized": self.state == "stopped", "battery_pct": 77, "charging": false, "codec": 0,
                "revision": {"firmware": "test", "hardware": "fake"}})
        }

        fn handle(&mut self, cmd: &Value) -> Value {
            self.log.lock().unwrap().push(cmd.clone());
            let id = cmd["request_id"].as_str().unwrap_or("").to_string();
            // Denials carry no request_id (protocol §2); the host matches them by position.
            let deny = |code: &str| json!({"type": "response", "accepted": false, "code": code});
            if cmd["contract"] != CONTRACT {
                return deny("incompatible_contract");
            }
            if cmd["device_id"] != "band-test" || cmd["connection_id"] != self.connection.as_str() {
                return deny("stale_connection");
            }
            if cmd["seq"].as_u64() != Some(self.seq + 1) {
                return deny("stale_sequence");
            }
            if !self.used.insert(id.clone()) {
                return deny("replayed_request");
            }
            let session = cmd["session_id"].as_str().map(str::to_string);
            let next = match (cmd["op"].as_str().unwrap_or(""), self.state.as_str()) {
                ("status" | "set_time" | "haptic", _) => None,
                ("consent", "idle" | "armed" | "stopped") => {
                    self.session = session;
                    Some("consented")
                }
                ("start", "consented") if session == self.session => Some("recording"),
                ("stop", "recording") if session == self.session => Some("stopping"),
                ("finalized", "stopping") if session == self.session && cmd["body"]["recording_id"].is_string() => {
                    Some("stopped")
                }
                ("playback", _) => return deny("unsupported"),
                _ => return deny("invalid_state"),
            };
            self.seq += 1;
            if let Some(next) = next {
                self.state = next.into();
            }
            let event = self.snapshot(Some(&id));
            json!({"type": "response", "request_id": id, "accepted": true, "event": event})
        }
    }

    /// Serves one connection per accept; returns the command log.
    fn fake_band(listener: TcpListener, connections: usize, script: fn(&mut FakeBand, &mut TcpStream)) -> Arc<Mutex<Vec<Value>>> {
        let log: Arc<Mutex<Vec<Value>>> = Arc::default();
        let device_log = log.clone();
        thread::spawn(move || {
            let mut state = "idle".to_string();
            let mut session = None;
            let mut event_seq = 0;
            for n in 1..=connections {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut dev = FakeBand {
                    state: state.clone(),
                    session: session.clone(),
                    seq: 0,
                    event_seq,
                    connection: format!("connection-{n}"),
                    used: Default::default(),
                    log: device_log.clone(),
                };
                let hello = json!({"type": "hello", "contract": CONTRACT, "model": "TALIA Band", "device_id": "band-test",
                    "boot_id": "boot-1", "connection_id": dev.connection, "firmware": "test", "hardware": "fake",
                    "codec": 0, "battery_pct": 77});
                writeln!(stream, "{hello}").unwrap();
                script(&mut dev, &mut stream);
                state = dev.state.clone();
                session = dev.session.clone();
                event_seq = dev.event_seq;
            }
        });
        log
    }

    fn answer_commands(dev: &mut FakeBand, stream: &mut TcpStream) {
        let reader = BufReader::new(stream.try_clone().unwrap());
        for line in reader.lines() {
            let Ok(line) = line else { return };
            let msg: Value = serde_json::from_str(&line).unwrap();
            let reply = dev.handle(&msg["command"]);
            let recording = reply["event"]["state"] == "recording";
            let session = dev.session.clone();
            writeln!(stream, "{reply}").unwrap();
            if recording {
                // Device-side: once REC is confirmed, a double press and 3 chunks of audio.
                use base64::Engine;
                let data = base64::engine::general_purpose::STANDARD.encode([0u8; 640]);
                for chunk in 1..=3 {
                    let audio = json!({"type": "audio", "stream": "session", "session_id": session, "chunk_seq": chunk,
                        "codec": 0, "sample_rate_hz": 16000, "t_ms": chunk * 20, "data": data});
                    writeln!(stream, "{audio}").unwrap();
                }
                dev.event_seq += 1;
                let flag = json!({"type": "event", "event": {"contract": CONTRACT, "device_id": "band-test",
                    "boot_id": "boot-1", "connection_id": dev.connection, "event_seq": dev.event_seq,
                    "request_id": null, "kind": "flag", "t_ms": 1234, "session_id": session}});
                writeln!(stream, "{flag}").unwrap();
            }
        }
    }

    fn recv_until(rx: &Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = rx.recv_timeout(left).expect("event in time");
            if pred(&event) {
                return event;
            }
        }
    }

    #[test]
    fn a_whole_session_over_tcp_follows_the_contract() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let log = fake_band(listener, 1, answer_commands);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let band = spawn(Transport::Tcp(addr), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        let connected = recv_until(&rx, |e| matches!(e, Event::Connected(_)));
        let Event::Connected(view) = connected else { unreachable!() };
        assert_eq!((view.state.as_str(), view.battery_pct), ("idle", Some(77)));
        assert!(view.link.starts_with("TCP 127.0.0.1:"));
        recv_until(&rx, |e| matches!(e, Event::State(_))); // set_time follows the status

        let session = TaliaBand::new_session_id();
        assert!(matches!(band.consent(&session).unwrap(), Reply::Accepted(v) if v.state == "consented"));
        let Reply::Accepted(v) = band.start(&session).unwrap() else { panic!("start denied") };
        assert!(v.is_recording());
        let audio = recv_until(&rx, |e| matches!(e, Event::Audio(_)));
        let Event::Audio(audio) = audio else { unreachable!() };
        assert_eq!((audio.samples.len(), audio.session_id.as_deref()), (320, Some(session.as_str())));
        recv_until(&rx, |e| matches!(e, Event::Flag { t_ms: Some(1234), .. }));

        // A playback request is refused (no speaker) and consumes no sequence number.
        assert_eq!(band.command("playback", Some(&session), json!({})).unwrap(), Reply::Denied("unsupported".into()));
        assert!(matches!(band.stop(&session).unwrap(), Reply::Accepted(v) if v.state == "stopping" && !v.capture_active));
        assert!(matches!(band.finalized(&session, "m-abc123").unwrap(), Reply::Accepted(v) if v.state == "stopped" && v.remote_finalized));
        assert!(matches!(band.haptic("ack").unwrap(), Reply::Accepted(_)));

        let log = log.lock().unwrap();
        let ops: Vec<&str> = log.iter().map(|c| c["op"].as_str().unwrap()).collect();
        assert_eq!(ops, ["status", "set_time", "consent", "start", "playback", "stop", "finalized", "haptic"]);
        let seqs: Vec<u64> = log.iter().map(|c| c["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5, 5, 6, 7], "the denied playback did not use up seq 5");
        let ids: std::collections::HashSet<&str> = log.iter().map(|c| c["request_id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), log.len(), "every request_id is fresh");
        for c in log.iter() {
            assert_eq!(c["contract"], CONTRACT);
            assert_eq!((c["device_id"].as_str(), c["connection_id"].as_str()), (Some("band-test"), Some("connection-1")));
        }
        let consent = &log[2];
        assert_eq!(consent["body"], json!({"recording": true, "talk_back": false, "destination": "transcription-backend", "retention": "transcription-backend-default"}));
        assert!(log[1]["session_id"].is_null() && log[1]["body"]["unix_ms"].as_u64().unwrap() > 1_700_000_000_000);
        assert_eq!(log[6]["body"], json!({"remote": "transcription-backend", "recording_id": "m-abc123"}));
    }

    /// Answers the hello's status, then drops the link mid-session.
    fn record_then_drop(dev: &mut FakeBand, stream: &mut TcpStream) {
        let reader = BufReader::new(stream.try_clone().unwrap());
        for line in reader.lines() {
            let Ok(line) = line else { return };
            let msg: Value = serde_json::from_str(&line).unwrap();
            let reply = dev.handle(&msg["command"]);
            writeln!(stream, "{reply}").unwrap();
            if dev.state == "recording" {
                // Link lost: the Band faults and turns capture off (no offline buffer in v0.1).
                dev.state = "fault".into();
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    }

    #[test]
    fn a_reconnect_resets_the_sequence_and_resumes_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let log = fake_band(listener, 2, |dev, stream| {
            if dev.connection == "connection-1" {
                record_then_drop(dev, stream)
            } else {
                answer_commands(dev, stream)
            }
        });
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let band = spawn(Transport::Tcp(addr), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        recv_until(&rx, |e| matches!(e, Event::Connected(_)));
        let session = TaliaBand::new_session_id();
        band.consent(&session).unwrap();
        let _ = band.start(&session);
        recv_until(&rx, |e| matches!(e, Event::Disconnected));
        let Event::Connected(view) = recv_until(&rx, |e| matches!(e, Event::Connected(_))) else { unreachable!() };
        assert_eq!(view.connection_id, "connection-2");
        assert_eq!(view.state, "fault", "the Band reports the fault; TALIA must reconcile, not resume");
        thread::sleep(Duration::from_millis(200));
        let log = log.lock().unwrap();
        let second: Vec<(&str, u64)> = log
            .iter()
            .filter(|c| c["connection_id"] == "connection-2")
            .map(|c| (c["op"].as_str().unwrap(), c["seq"].as_u64().unwrap()))
            .collect();
        assert_eq!(second, [("status", 1), ("set_time", 2)], "fresh status first, sequence from 1, no start");
    }

    #[test]
    fn a_hello_with_another_contract_is_ignored() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            writeln!(s, r#"{{"type":"hello","contract":"talia-band/0.2","device_id":"band-x","boot_id":"b","connection_id":"connection-1"}}"#).unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let band = Arc::new(TaliaBand::default());
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let b = band.clone();
        thread::spawn(move || {
            let _ = run_tcp(&addr.to_string(), &b, Arc::new(move |e| {
                let _ = tx.lock().unwrap().send(e);
            }));
        });
        assert!(rx.recv_timeout(Duration::from_millis(1500)).is_err(), "no Connected for a v0.2 device");
        assert!(band.status().is_err(), "no link, so no commands");
    }

    fn pin(device_id: &str, peripheral_id: Option<&str>) -> Pin {
        Pin { device_id: device_id.into(), peripheral_id: peripheral_id.map(str::to_string) }
    }

    #[test]
    fn a_paired_band_is_the_only_one_that_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let log = fake_band(listener, 1, answer_commands);
        let band = Arc::new(TaliaBand::default());
        band.set_pin(Some(pin("band-mine", None)));
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let result = run_tcp(&addr, &band, Arc::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }));
        let err = result.expect_err("a hello from band-test is refused");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "no Connected, no events");
        assert!(band.view().is_none() && band.status().is_err(), "no view, no link, no commands");
        assert!(log.lock().unwrap().is_empty(), "not even a status was sent to it");
    }

    #[test]
    fn the_paired_band_connects_and_pairing_another_drops_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let log = fake_band(listener, 2, answer_commands);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let band = spawn(Transport::Off, move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        band.set_pin(Some(pin("band-test", None)));
        band.set_transport(Transport::Tcp(addr));
        let Event::Connected(view) = recv_until(&rx, |e| matches!(e, Event::Connected(_))) else { unreachable!() };
        assert_eq!(view.device_id, "band-test");
        assert_eq!(band.peripheral_id(), None, "TCP has no Bluetooth peripheral");

        // Pairing a different Band drops this one, and it is refused when it comes back.
        band.set_pin(Some(pin("band-other", None)));
        recv_until(&rx, |e| matches!(e, Event::Disconnected));
        thread::sleep(Duration::from_millis(2500));
        assert!(rx.try_iter().all(|e| !matches!(e, Event::Connected(_))), "no reconnect to an unpaired Band");
        assert!(log.lock().unwrap().iter().all(|c| c["connection_id"] == "connection-1"));
    }

    #[test]
    fn bluetooth_dials_only_the_paired_peripheral() {
        let scanned = [("AA:01".to_string(), false), ("AA:02".to_string(), true), ("AA:03".to_string(), true)];
        assert_eq!(pick_peripheral(&scanned, None), Some(1), "unpaired: the first TALIA Band");
        assert_eq!(pick_peripheral(&scanned, Some(&pin("band-1", Some("AA:03")))), Some(2));
        assert_eq!(pick_peripheral(&scanned, Some(&pin("band-1", Some("AA:09")))), None, "another Band nearby is not dialled");
        assert_eq!(pick_peripheral(&scanned, Some(&pin("band-1", None))), Some(1), "paired over TCP: the hello check decides");
    }

    /// Replays `protocol/fixtures/*.jsonl` from a talia-band checkout (TALIA_BAND_FIXTURES, or a
    /// sibling `talia-band` checkout next to this repo) when they exist.
    #[test]
    fn replays_talia_band_fixtures_when_available() {
        let dir = std::env::var_os("TALIA_BAND_FIXTURES").map(std::path::PathBuf::from).unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../talia-band/protocol/fixtures")
        });
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jsonl")).collect();
        paths.sort();
        for path in &paths {
            fixture::replay(path);
        }
        eprintln!("replayed {} talia-band fixtures from {}", paths.len(), dir.display());
    }

    mod fixture {
        use super::*;

        fn is_id(v: &Value) -> bool {
            v.as_str().is_some_and(|s| {
                s.len() <= 64
                    && s.starts_with(|c: char| c.is_ascii_lowercase())
                    && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            })
        }

        /// Plays the device side of a transcript into the link and has the host side send each
        /// command itself through `TaliaBand`, so the real envelope, `seq`, positional reply matching
        /// and state tracking are exercised. `sim` lines (physical stimuli) are skipped. Commands no
        /// conforming host would send (stale `seq`, reused or malformed ids, wrong device) are only
        /// checked to be denied without consuming a sequence number.
        pub fn replay(path: &std::path::Path) {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let lines: Vec<(String, Value)> = std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{name}: {e}: {l}"));
                    (v["dir"].as_str().unwrap_or("").to_string(), v["msg"].clone())
                })
                .collect();
            let band = Arc::new(TaliaBand::default());
            band.manual_reconcile.store(true, Ordering::SeqCst);
            let (in_tx, incoming) = mpsc::channel();
            let (outbox, sent) = mpsc::channel::<String>();
            let (events, got) = mpsc::channel();
            let b = band.clone();
            let server = thread::spawn(move || serve(&b, "fixture", incoming, outbox, events));
            let feed = |msg: &Value| in_tx.send(Incoming::Control(format!("{msg}\n").into_bytes())).unwrap();
            let settle = || thread::sleep(Duration::from_millis(5));
            let mut seen_ids = std::collections::HashSet::new();
            let mut last_state = None;
            let mut i = 0;
            while i < lines.len() {
                let (dir, msg) = &lines[i];
                i += 1;
                match dir.as_str() {
                    "d2h" => {
                        if let Some(state) = msg.pointer("/event/state").and_then(Value::as_str) {
                            last_state = Some(state.to_string());
                        }
                        feed(msg);
                        settle();
                    }
                    "h2d" => {
                        let cmd = &msg["command"];
                        let (reply_dir, reply) = lines.get(i).cloned().unwrap_or_default();
                        assert_eq!(reply_dir, "d2h", "{name}: every command is answered");
                        i += 1;
                        let accepted = reply["accepted"].as_bool() == Some(true);
                        if let Some(state) = reply.pointer("/event/state").and_then(Value::as_str) {
                            last_state = Some(state.to_string());
                        }
                        let link = band.link.lock().unwrap().as_ref().map(|l| (l.device_id.clone(), l.connection_id.clone(), l.next_seq));
                        let fresh_id = is_id(&cmd["request_id"]) && seen_ids.insert(cmd["request_id"].to_string());
                        let conforming = cmd.is_object()
                            && cmd["contract"] == CONTRACT
                            && link.as_ref().is_some_and(|(dev, conn, seq)| {
                                cmd["device_id"] == dev.as_str() && cmd["connection_id"] == conn.as_str() && cmd["seq"].as_u64() == Some(*seq)
                            })
                            && fresh_id
                            && cmd["op"].is_string()
                            && (cmd["session_id"].is_null() || is_id(&cmd["session_id"]));
                        if !conforming {
                            // A host bug the Band must refuse. Nothing is waiting; nothing moves.
                            assert!(!accepted, "{name}: a non-conforming command was accepted: {cmd}");
                            assert!(reply.get("request_id").is_none(), "{name}: denials carry no request_id");
                            let before = link.map(|l| l.2);
                            feed(&reply);
                            settle();
                            let after = band.link.lock().unwrap().as_ref().map(|l| l.next_seq);
                            assert_eq!(before, after, "{name}: a denial consumed a sequence number");
                            continue;
                        }
                        let (op, session, body) =
                            (cmd["op"].as_str().unwrap().to_string(), cmd["session_id"].as_str().map(str::to_string), cmd["body"].clone());
                        let b = band.clone();
                        let host = thread::spawn(move || b.command(&op, session.as_deref(), body));
                        let ours: Value = serde_json::from_str(&sent.recv_timeout(Duration::from_secs(2)).expect("command sent")).unwrap();
                        let ours = &ours["command"];
                        for k in ["contract", "device_id", "connection_id", "seq", "session_id", "op", "body"] {
                            assert_eq!(ours[k], cmd[k], "{name}: envelope field {k}");
                        }
                        let mut reply = reply.clone();
                        if reply.get("request_id").is_some() {
                            reply["request_id"] = ours["request_id"].clone();
                        }
                        feed(&reply);
                        let result = host.join().unwrap().unwrap_or_else(|e| panic!("{name}: {e:#}"));
                        match (&result, accepted) {
                            (Reply::Accepted(_), true) => {}
                            (Reply::Denied(code), false) => assert_eq!(Some(code.as_str()), reply["code"].as_str(), "{name}"),
                            _ => panic!("{name}: host saw {result:?}, transcript says {reply}"),
                        }
                    }
                    _ => {} // sim: physical stimuli have no wire message
                }
            }
            drop(in_tx);
            server.join().unwrap().unwrap();
            let got: Vec<Event> = got.try_iter().collect();
            if let Some(state) = last_state {
                assert_eq!(band.view().unwrap().state, state, "{name}: final state");
            }
            let count = |kind: &str| {
                lines.iter().filter(|(d, m)| d == "d2h" && m.pointer("/event/kind").and_then(Value::as_str) == Some(kind)).count()
            };
            let flags = got.iter().filter(|e| matches!(e, Event::Flag { .. })).count();
            let keys = got.iter().filter(|e| matches!(e, Event::Key(..))).count();
            let asks = got.iter().filter(|e| matches!(e, Event::Ask { .. })).count();
            assert_eq!((flags, keys, asks), (count("flag"), count("key"), count("ask")), "{name}: gesture events");
        }
    }
}
