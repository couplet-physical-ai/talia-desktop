mod backend;
mod band;
mod config;
mod device;
mod files;
mod opus;
mod recorder;
mod secrets;
mod store;
mod tones;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use tauri::image::Image;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewWindowBuilder, Wry};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use backend::{ServiceError, Submitted};
use band::{BandView, TaliaBand};
use config::{BandPairing, BandTransport, Config, HotkeyMode, SettingsView, TokenEdits};
use recorder::{ActiveRecording, Source};
use store::{AskMark, BandMeta, FlagMark, Recording, Status, Store};

const STATUS_EVENT: &str = "talia://status";
const RECORDINGS_EVENT: &str = "talia://recordings";
/// Toggle presses closer together than this are treated as key bounce or auto-repeat.
const DEBOUNCE: Duration = Duration::from_millis(300);
const TALIA_BAND: &str = "TALIA Band";
/// The user-visible product name. Config paths and the binary name remain stable across releases.
const PRODUCT: &str = "TALIA";
/// How long the Band may take to confirm recording or finalization before TALIA reports unresolved.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

struct Active {
    id: String,
    started_at: String,
    recording: ActiveRecording,
    /// When the session began; carried across segment cuts so the timer counts the whole meeting.
    session_start: Instant,
    /// Set for a TALIA Band segment: its session, flags and ask marks (saved in the metadata).
    band: Option<BandMeta>,
}

struct State {
    config: Config,
    config_path: PathBuf,
    store: Store,
    active: Option<Active>,
    last_press: Option<Instant>,
    error: Option<String>,
    /// Rolling a long recording into its next segment: no chimes, the session carries on.
    rotating: bool,
    /// Start of the session being rolled into a new segment.
    carry_session_start: Option<Instant>,
    band: Option<BandView>,
    /// A TALIA Band condition the owner must see (unresolved upload, reconciliation, faults).
    band_note: Option<String>,
    /// Flags (double presses) in the current or last Band session.
    band_flags: u32,
    /// The Band session's upload failed or can't happen; its audio is kept and it isn't finalized.
    band_unresolved: bool,
    /// Rate-limited uploads (429) are held until the service's `Retry-After`.
    retry_not_before: HashMap<String, Instant>,
}

/// Long recordings are cut into segments this long (2 h is ~230 MB at 16 kHz mono 16-bit), so each
/// stays well under the 500 MB upload limit; an 8-hour meeting becomes four uploads.
/// `TALIA_SEGMENT_SECONDS` shortens it for tests.
fn segment_length() -> Duration {
    std::env::var("TALIA_SEGMENT_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(Duration::from_secs(2 * 3600), Duration::from_secs)
}

/// Rolls the active recording into a new segment without interrupting a Band session.
fn rotate_recording(app: &AppHandle) {
    let band = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        state.rotating = true;
        state.carry_session_start = state.active.as_ref().map(|a| a.session_start);
        // A Band session carries on into the next segment, which starts with no flags of its own.
        state.active.as_ref().and_then(|a| a.band.as_ref()).map(|b| BandMeta {
            session_id: b.session_id.clone(),
            device_id: b.device_id.clone(),
            ..BandMeta::default()
        })
    };
    let result = stop_recording(app).and_then(|()| start_recording(app, band));
    app.state::<Mutex<State>>().lock().unwrap().rotating = false;
    if let Err(err) = result {
        set_error(app, Some(format!("{err:#}")));
    }
}

struct Tray {
    icon: TrayIcon<Wry>,
    /// The start/stop item of the current menu; the menu is rebuilt when recordings change.
    toggle: Mutex<MenuItem<Wry>>,
}

#[derive(Serialize, Clone)]
struct StatusPayload {
    recording: bool,
    id: Option<String>,
    elapsed_s: f64,
    level: f32,
    hotkey: String,
    mode: HotkeyMode,
    error: Option<String>,
    recordings_dir: String,
    transcription_enabled: bool,
    /// Microphone in use while recording, else the one that will be used.
    mic: String,
    band: Option<BandView>,
    band_note: Option<String>,
    band_flags: u32,
    band_unresolved: bool,
    band_transport: BandTransport,
    /// Whether this build includes Bluetooth (cargo feature `ble`).
    band_ble: bool,
    /// The paired Band's `device_id`. A connected Band with another id is shown but inert.
    band_paired: Option<String>,
}

fn status_of(state: &State) -> StatusPayload {
    StatusPayload {
        recording: state.active.is_some(),
        id: state.active.as_ref().map(|a| a.id.clone()),
        elapsed_s: state
            .active
            .as_ref()
            .map_or(0.0, |a| a.session_start.elapsed().as_secs_f64()),
        level: state.active.as_ref().map_or(0.0, |a| a.recording.level()),
        hotkey: state.config.hotkey.clone(),
        mode: state.config.mode,
        error: state.error.clone(),
        recordings_dir: state.store.dir().display().to_string(),
        transcription_enabled: state.config.transcription_enabled(),
        mic: match (&state.active, &state.config.input_device) {
            (Some(active), _) => active.recording.device().to_string(),
            (None, Some(name)) => name.clone(),
            (None, None) if band_paired(state) => TALIA_BAND.into(),
            (None, None) => "Default microphone".into(),
        },
        band: state.band.clone(),
        band_note: state.band_note.clone(),
        band_flags: state.band_flags,
        band_unresolved: state.band_unresolved,
        band_transport: state.config.band_transport,
        band_ble: band::BLE_AVAILABLE,
        band_paired: state.config.band_pairing.as_ref().map(|p| p.device_id.clone()),
    }
}

fn preferred_input(state: &State) -> Option<String> {
    state.config.input_device.clone()
}

// --- TALIA Band ---------------------------------------------------------------------------------
//
// TALIA only requests; the Band's own reports decide when TALIA's
// recording starts and stops. Unlike the key, the Band sends its audio over the link, and a session
// only ends (`stopped`) once TALIA confirms the transcription service accepted the upload (`finalized`).

fn band_transport(config: &Config) -> band::Transport {
    match config.band_transport {
        BandTransport::Off => band::Transport::Off,
        BandTransport::Tcp => band::Transport::Tcp(config.band_address()),
        BandTransport::Ble => band::Transport::Ble,
    }
}

/// The connected Band, paired or not. Only for showing it, buzzing it and pairing it.
fn connected_band(app: &AppHandle) -> Option<Arc<TaliaBand>> {
    let band = app.try_state::<Arc<TaliaBand>>()?.inner().clone();
    band.view().is_some().then_some(band)
}

/// The connected Band if it is the paired one: the only Band whose presses, reports and audio
/// start, stop, flag or upload anything.
fn talia_band(app: &AppHandle) -> Option<Arc<TaliaBand>> {
    let band = connected_band(app)?;
    let device_id = band.view()?.device_id;
    app.state::<Mutex<State>>().lock().unwrap().config.band_is_paired(&device_id).then_some(band)
}

fn band_pin(pairing: Option<&BandPairing>) -> Option<band::Pin> {
    pairing.map(|p| band::Pin { device_id: p.device_id.clone(), peripheral_id: p.peripheral_id.clone() })
}

/// Whether the Band in `state` is the paired one.
fn band_paired(state: &State) -> bool {
    state.band.as_ref().is_some_and(|v| state.config.band_is_paired(&v.device_id))
}

fn unpaired_note(device_id: &str) -> String {
    format!("A TALIA Band ({device_id}) is connected but not paired, so {PRODUCT} ignores it. Pair it in Settings to record with it.")
}

fn set_band_note(app: &AppHandle, note: Option<String>) {
    if let Some(note) = &note {
        log::warn!("TALIA Band: {note}");
    }
    app.state::<Mutex<State>>().lock().unwrap().band_note = note;
    emit_status(app);
}

/// Plain-language reason for a command the Band refused (codes shared with talia-band/0.1).
fn band_denial_text(action: &str, code: &str) -> String {
    match code {
        "not_owner" => "This TALIA Band no longer accepts commands from you. Pair it again to use it.".into(),
        "stale_connection" | "stale_sequence" => {
            format!("The TALIA Band's connection changed while {PRODUCT} tried to {action}. It reconnects on its own; try again.")
        }
        "invalid_state" | "stale_session" => format!("The TALIA Band isn't in a state where it can {action} right now."),
        "unsupported" => format!("The TALIA Band can't {action}."),
        other => format!("The TALIA Band refused to {action} ({other})."),
    }
}

fn band_fault_text(code: &str) -> String {
    let reason = match code {
        "connection_lost" | "link_lost" => "the link to the Band dropped",
        "indicator_lost" | "indicator_unavailable" => "the Band's REC light failed",
        "mic_dead" | "mic_unavailable" => "the Band's microphone stopped",
        "confirmation_timeout" => "the Band timed out waiting for a confirmation",
        other => other,
    };
    format!("TALIA Band stopped capturing: {reason}. The audio received so far is saved. The session is unresolved; press Stop to reconcile it.")
}

/// Raw Band gestures, handled in order off the link's thread (a press waits on device round trips).
struct BandGestures(Mutex<std::sync::mpsc::Sender<band::Gesture>>);

fn spawn_band_gesture_worker(app: AppHandle) -> BandGestures {
    let (tx, rx) = std::sync::mpsc::channel::<band::Gesture>();
    std::thread::Builder::new()
        .name("talia-band-gestures".into())
        .spawn(move || {
            for gesture in rx {
                // Double press and hold arrive as their own `flag` and `ask` events; a hold of 3 s
                // turns the Band off, which it reports itself.
                if gesture == band::Gesture::Press {
                    if let Some(band) = talia_band(&app) {
                        let result = band_toggle(&app, &band, true);
                        set_error(&app, result.err().map(|e| format!("{e:#}")));
                    }
                }
            }
        })
        .expect("spawning Band gesture worker");
    BandGestures(Mutex::new(tx))
}

/// One record action for the Band (its button when `from_band`, else F9 or the window).
fn band_toggle(app: &AppHandle, band: &TaliaBand, from_band: bool) -> Result<()> {
    let view = band.view().ok_or_else(|| anyhow!("TALIA Band is not connected"))?;
    match view.state.as_str() {
        // The Band ignores its own press in these states; so does TALIA. A fault is reconciled
        // with Stop session in the window, and an `off` Band reports a new boot when it wakes.
        "fault" if from_band => Ok(()),
        "off" => Ok(()),
        // A press on an idle Band arms it: that is only a request, and TALIA answers it.
        "idle" | "armed" | "stopped" => band_start(app, band),
        // Finalizing: nothing new starts until the upload is confirmed.
        "stopping" => {
            if let Some(session) = view.session_id {
                let _ = try_finalize(app, &session);
            }
            Ok(())
        }
        _ => band_stop(app, band, &view),
    }
}

fn band_start(app: &AppHandle, band: &TaliaBand) -> Result<()> {
    // A Band streaming audio TALIA can't decode is not recorded (protocol §5); nothing is sent to it.
    if let Some(codec) = band.view().map(|v| v.codec).filter(|c| !band::codec_supported(*c)) {
        return Err(anyhow!(
            "This TALIA Band streams audio codec {codec}, which this version of TALIA can't decode, so it won't record from it. Update TALIA."
        ));
    }
    let session = TaliaBand::new_session_id();
    if let band::Reply::Denied(code) = band.consent(&session)? {
        return Err(anyhow!(band_denial_text("start recording", &code)));
    }
    let view = match band.start(&session)? {
        band::Reply::Denied(code) => return Err(anyhow!(band_denial_text("start recording", &code))),
        band::Reply::Accepted(view) => *view,
    };
    {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        state.band_flags = 0;
        state.band_unresolved = false;
    }
    set_band_note(app, None);
    on_band_view(app, view);
    watch_band(app.clone(), session, "connecting", "did not confirm recording");
    Ok(())
}

fn band_stop(app: &AppHandle, band: &TaliaBand, view: &BandView) -> Result<()> {
    let session = view.session_id.clone().ok_or_else(|| anyhow!("no TALIA Band session to stop"))?;
    match band.stop(&session)? {
        band::Reply::Accepted(view) => {
            let stopping = view.state == "stopping";
            on_band_view(app, *view);
            // Leaving a fault (or stopping after the audio was already uploaded) only needs the
            // `finalized`; otherwise the upload that follows sends it.
            if stopping {
                let _ = try_finalize(app, &session);
            }
            Ok(())
        }
        band::Reply::Denied(code) => {
            // A press on the Band stops capture by itself (local escape). If it already has, that
            // is the stop; the Band's status says so, not the denial.
            if let Ok(band::Reply::Accepted(now)) = band.status() {
                let stopped = !now.capture_active
                    && now.session_id.as_deref() == Some(session.as_str())
                    && matches!(now.state.as_str(), "stopping" | "stopped");
                on_band_view(app, (*now).clone());
                if stopped {
                    return Ok(());
                }
            }
            Err(anyhow!(band_denial_text("stop", &code)))
        }
    }
}

/// After CONFIRM_TIMEOUT, if the Band is still in `state` for `session`, say so. Never a success.
fn watch_band(app: AppHandle, session: String, state: &'static str, what: &'static str) {
    std::thread::spawn(move || {
        std::thread::sleep(CONFIRM_TIMEOUT);
        let stuck = app
            .state::<Mutex<State>>()
            .lock()
            .unwrap()
            .band
            .as_ref()
            .is_some_and(|v| v.state == state && v.session_id.as_deref() == Some(session.as_str()));
        if stuck {
            set_band_note(&app, Some(format!("TALIA Band {what}; the session is unresolved.")));
        }
    });
}

/// Follows the Band's reported capture state: TALIA records from the moment the Band confirms REC
/// (microphone up and REC light read back) and stops the moment it reports capture off.
fn on_band_view(app: &AppHandle, view: BandView) {
    let (any_active, band_active) = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        // Command replies and unsolicited events reach here on different threads. A snapshot older
        // than the one already applied (a `start` reply handled after the Band's own `recording`
        // event) must not roll the session back and stop the recording.
        if state.band.as_ref().is_some_and(|current| is_older(&view, current)) {
            return;
        }
        state.band = Some(view.clone());
        let band_active = state.active.as_ref().is_some_and(|a| a.band.is_some());
        (state.active.is_some(), band_active)
    };
    if view.is_recording() && !any_active {
        let meta = BandMeta {
            session_id: view.session_id.clone().unwrap_or_default(),
            device_id: view.device_id.clone(),
            ..BandMeta::default()
        };
        if let Err(err) = start_recording(app, Some(meta)) {
            set_error(app, Some(format!("{err:#}")));
        }
    } else if !view.capture_active && band_active {
        if let Err(err) = stop_recording(app) {
            set_error(app, Some(format!("{err:#}")));
        }
    }
    let note = match view.state.as_str() {
        "fault" => Some(band_fault_text(view.fault.as_deref().unwrap_or("fault"))),
        "stopped" if view.remote_finalized => None,
        "armed" | "consented" | "connecting" | "recording" | "asking" => None,
        "off" => Some("TALIA Band switched off (held for 3 s). Press it to wake it.".into()),
        _ => app.state::<Mutex<State>>().lock().unwrap().band_note.clone(),
    };
    set_band_note(app, note);
}

fn on_band_event(app: &AppHandle, event: band::Event) {
    let paired = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        match &event {
            band::Event::Connected(view) | band::Event::State(view) => state.config.band_is_paired(&view.device_id),
            _ => band_paired(&state),
        }
    };
    if !paired {
        on_unpaired_band_event(app, event);
        return;
    }
    match event {
        band::Event::Connected(view) => {
            // After a (re)connect nothing resumes. A leftover session is reconciled first: one
            // waiting on its upload is finalized if TALIA has it, anything else needs Stop.
            log::info!("TALIA Band {} connected over {} ({})", view.device_id, view.link, view.state);
            let note = match view.state.as_str() {
                "idle" | "stopped" | "armed" | "stopping" => None,
                _ => Some("TALIA Band reconnected with an unfinished session. Press Stop to reconcile it before recording again.".into()),
            };
            app.state::<Mutex<State>>().lock().unwrap().band = Some(view.clone());
            set_band_note(app, note);
            if let ("stopping", Some(session)) = (view.state.as_str(), view.session_id.as_deref()) {
                let _ = try_finalize(app, session);
            }
        }
        band::Event::State(view) => on_band_view(app, view),
        band::Event::Key(gesture, _) => {
            if let Some(worker) = app.try_state::<BandGestures>() {
                let _ = worker.0.lock().unwrap().send(gesture);
            }
        }
        band::Event::Flag { session_id, t_ms } => band_flag(app, session_id, t_ms),
        band::Event::Ask { session_id, phase, t_ms } => band_ask(app, session_id, phase, t_ms),
        band::Event::Audio(audio) => band_audio(app, audio),
        band::Event::Disconnected => {
            let band_active = {
                let state = app.state::<Mutex<State>>();
                let mut state = state.lock().unwrap();
                state.band = None;
                state.active.as_ref().is_some_and(|a| a.band.is_some())
            };
            let note = band_active.then(|| {
                let _ = stop_recording(app);
                "TALIA Band disconnected while recording. The audio received so far is saved; the session is unresolved until the Band reconnects and you press Stop.".to_string()
            });
            set_band_note(app, note);
        }
    }
}

/// An unpaired Band is shown (so it can be paired, or buzzed to find it) and nothing else: its
/// presses, flags, asks, audio and reported states start, stop and upload nothing.
fn on_unpaired_band_event(app: &AppHandle, event: band::Event) {
    match event {
        band::Event::Connected(view) => {
            log::info!("TALIA Band {} connected over {} ({}, not paired)", view.device_id, view.link, view.state);
            let note = unpaired_note(&view.device_id);
            app.state::<Mutex<State>>().lock().unwrap().band = Some(view);
            set_band_note(app, Some(note));
        }
        band::Event::State(view) => {
            {
                let state = app.state::<Mutex<State>>();
                let mut state = state.lock().unwrap();
                if !state.band.as_ref().is_some_and(|current| is_older(&view, current)) {
                    state.band = Some(view);
                }
            }
            emit_status(app);
        }
        band::Event::Key(gesture, _) => {
            if gesture == band::Gesture::Press {
                log::info!("TALIA Band press ignored: the Band is not paired");
            }
        }
        band::Event::Disconnected => {
            app.state::<Mutex<State>>().lock().unwrap().band = None;
            set_band_note(app, None);
        }
        band::Event::Flag { .. } | band::Event::Ask { .. } | band::Event::Audio(_) => {}
    }
}

/// Whether `view` is an older report from the same Band boot than `current`.
fn is_older(view: &BandView, current: &BandView) -> bool {
    view.device_id == current.device_id && view.boot_id == current.boot_id && view.event_seq < current.event_seq
}

/// Whether a Band event for `session` (if it names one) belongs to the segment being recorded.
fn same_session(event: Option<&str>, meta: &BandMeta) -> bool {
    event.is_none_or(|s| s == meta.session_id)
}

/// A double press while recording: a pain point for engineering, kept with its timestamps.
fn band_flag(app: &AppHandle, session_id: Option<String>, t_ms: Option<u64>) {
    let flagged = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        let state = &mut *state;
        let mark = state.active.as_mut().and_then(|active| {
            let at_s = active.recording.elapsed().as_secs_f64();
            let meta = active.band.as_mut().filter(|m| same_session(session_id.as_deref(), m))?;
            meta.flags.push(FlagMark {
                at_s,
                t_ms,
                wall_time: chrono::Local::now().to_rfc3339(),
                pre_roll_s: 60,
                post_roll_s: 30,
            });
            Some(at_s)
        });
        if mark.is_some() {
            state.band_flags += 1;
        }
        mark
    };
    match flagged {
        Some(at_s) => log::info!("TALIA Band flag at {at_s:.1} s"),
        None => log::info!("TALIA Band flag outside a recording; ignored"),
    }
    emit_status(app);
}

/// Hold-to-ask. Marked in the metadata; asking an agent is not wired up yet (`ask_agent`).
fn band_ask(app: &AppHandle, session_id: Option<String>, phase: String, t_ms: Option<u64>) {
    let session = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        let session = state.active.as_mut().and_then(|active| {
            let at_s = active.recording.elapsed().as_secs_f64();
            let meta = active.band.as_mut().filter(|m| same_session(session_id.as_deref(), m))?;
            meta.asks.push(AskMark { phase: phase.clone(), at_s, t_ms, wall_time: chrono::Local::now().to_rfc3339() });
            Some(meta.session_id.clone())
        });
        // An ask is marked once, where it starts.
        session
    };
    if let Some(session) = session {
        ask_agent(app, &session, &phase);
    }
}

/// TODO(ask): hand the ask (its `stream: "ask"` audio plus session context) to an agent and, when
/// the answer is ready, buzz the Band with `haptic answer_ready`. No bot is called yet; the ask
/// marks are saved with the recording so this can be added without changing the device flow.
fn ask_agent(_app: &AppHandle, session: &str, phase: &str) {
    log::info!("TALIA Band ask {phase} in {session}: agent hook not wired up yet");
}

/// Session audio from the Band goes into the segment being recorded for that session. Ask audio is
/// kept out of the meeting recording (TODO(ask): route it to `ask_agent`).
fn band_audio(app: &AppHandle, audio: band::Audio) {
    if audio.stream == band::Stream::Ask {
        return;
    }
    let state = app.state::<Mutex<State>>();
    let state = state.lock().unwrap();
    if let Some(active) = state.active.as_ref() {
        if active.band.as_ref().is_some_and(|m| same_session(audio.session_id.as_deref(), m)) {
            active.recording.push_pcm16(&audio.samples);
        }
    }
}

/// One `finalized` at a time, so two segments finishing together don't both send it.
static FINALIZING: Mutex<()> = Mutex::new(());

/// Sends `finalized` for a Band session waiting in `stopping`, once every one of its segments has
/// been accepted by the transcription service. The id is the first segment's service identifier. Returns whether
/// the session still waits on an upload (nothing was sent because one isn't accepted yet).
fn try_finalize(app: &AppHandle, session: &str) -> bool {
    let _one = FINALIZING.lock().unwrap();
    let Some(band) = talia_band(app) else { return false };
    let Some(view) = band.view() else { return false };
    if view.state != "stopping" || view.session_id.as_deref() != Some(session) {
        return false;
    }
    let segments = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        if state.active.as_ref().and_then(|a| a.band.as_ref()).is_some_and(|b| b.session_id == session) {
            return true;
        }
        let mut segments: Vec<Recording> = state
            .store
            .list()
            .into_iter()
            .filter(|r| r.band.as_ref().is_some_and(|b| b.session_id == session))
            .collect();
        segments.sort_by(|a, b| a.id.cmp(&b.id));
        segments
    };
    let Some(recording_id) = finalizable(&segments) else { return true };
    match band.finalized(session, &recording_id) {
        Ok(band::Reply::Accepted(view)) => {
            for seg in &segments {
                let _ = update_recording(app, &seg.id, |rec| {
                    if let Some(meta) = rec.band.as_mut() {
                        meta.finalized = Some(recording_id.clone());
                    }
                });
            }
            app.state::<Mutex<State>>().lock().unwrap().band_unresolved = false;
            log::info!("TALIA Band session {session} finalized as {recording_id}");
            on_band_view(app, *view);
            set_band_note(app, None);
            recordings_changed(app);
        }
        Ok(band::Reply::Denied(code)) => set_band_note(
            app,
            Some(format!("{} The session is unresolved; its audio is kept.", band_denial_text("finalize the session", &code))),
        ),
        Err(err) => set_band_note(app, Some(format!("{err:#}"))),
    }
    false
}

/// The id to finalize a session with, once all of its segments are uploaded.
fn finalizable(segments: &[Recording]) -> Option<String> {
    if segments.is_empty() || segments.iter().any(|r| r.transcription_id.is_none()) {
        return None;
    }
    segments[0].transcription_id.clone()
}

fn emit_status(app: &AppHandle) {
    let status = status_of(&app.state::<Mutex<State>>().lock().unwrap());
    if let Some(tray) = app.try_state::<Tray>() {
        let label = if status.recording {
            format!("Stop Recording  ({})", status.hotkey)
        } else {
            format!("Start Recording  ({})", status.hotkey)
        };
        let _ = tray.toggle.lock().unwrap().set_text(label);
        let _ = tray.icon.set_icon(Some(tray_image(status.recording)));
        let _ = tray.icon.set_icon_as_template(!status.recording);
        let _ = tray.icon.set_tooltip(Some(if status.recording {
            format!("{PRODUCT}: recording")
        } else {
            PRODUCT.to_string()
        }));
    }
    let _ = app.emit(STATUS_EVENT, status);
}

fn set_error(app: &AppHandle, err: Option<String>) {
    if let Some(msg) = &err {
        log::error!("{msg}");
    }
    app.state::<Mutex<State>>().lock().unwrap().error = err;
    emit_status(app);
}

/// Starts TALIA's own recording: from the microphone, or (with `band`) from audio the TALIA Band
/// sends over its link.
fn start_recording(app: &AppHandle, band: Option<BandMeta>) -> Result<()> {
    let state = app.state::<Mutex<State>>();
    let mut state = state.lock().unwrap();
    if state.active.is_some() {
        return Ok(());
    }
    let id = Store::new_id();
    let source = match band {
        Some(_) => Source::External(TALIA_BAND.into()),
        None => Source::microphone(preferred_input(&state)),
    };
    let recording = recorder::start(state.store.wav_path(&id), source, None)?;
    log::info!("recording {id} started from {}", recording.device());
    let started_at = chrono::Local::now().to_rfc3339();
    // List the recording from the start, so audio is never orphaned if the final save fails (disk
    // full) or the app dies mid-recording; `stop_recording` replaces this entry.
    let placeholder = Recording {
        id: id.clone(),
        started_at: started_at.clone(),
        duration_s: 0.0,
        sample_rate: recorder::TARGET_RATE,
        device: recording.device().to_string(),
        status: Status::Recorded,
        error: Some("Interrupted before it was saved; the audio file is in the recordings folder.".into()),
        speakers: vec![],
        preview: None,
        transcription_id: None,
        missing_s: None,
        band: band.clone(),
    };
    if let Err(err) = state.store.save(&placeholder) {
        let _ = recording.stop();
        return Err(err.context("can't save to the recordings folder"));
    }
    // The Band signals recording start with its own buzz.
    let chime = state.config.sounds && band.is_none() && !state.rotating;
    state.active = Some(Active {
        id: id.clone(),
        started_at,
        recording,
        session_start: state.carry_session_start.take().unwrap_or_else(Instant::now),
        band,
    });
    state.error = None;
    drop(state);
    recordings_changed(app);
    if chime {
        tones::play(tones::Tone::Start);
    }
    spawn_meter(app.clone(), id);
    Ok(())
}

/// Streams the timer and level meter to an open window for as long as this recording runs.
/// Nothing ticks while idle.
fn spawn_meter(app: AppHandle, id: String) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(100));
        let (status, failed, due) = {
            let state = app.state::<Mutex<State>>();
            let state = state.lock().unwrap();
            let active = state.active.as_ref();
            (
                status_of(&state),
                active.and_then(|a| a.recording.failure()),
                active.is_some_and(|a| a.recording.elapsed() >= segment_length()),
            )
        };
        if status.id.as_deref() != Some(id.as_str()) {
            break;
        }
        if app.get_webview_window("main").is_some() {
            let _ = app.emit(STATUS_EVENT, status);
        }
        if failed.is_some() {
            end_failed_recording(&app);
            break;
        }
        if due {
            // The new segment gets its own meter thread.
            rotate_recording(&app);
            break;
        }
    });
}

/// Writing failed mid-recording (usually a full disk): capture has already stopped, so end the
/// session now rather than keep showing REC. Its capture-off event then saves the partial
/// recording, which `stop_recording` reports.
fn end_failed_recording(app: &AppHandle) {
    let band_segment = app.state::<Mutex<State>>().lock().unwrap().active.as_ref().is_some_and(|a| a.band.is_some());
    if band_segment {
        // Ask the Band to stop too; its capture-off report then saves the partial recording.
        let stopped = match talia_band(app).and_then(|band| band.view().map(|view| (band, view))) {
            Some((band, view)) => band_stop(app, &band, &view),
            None => Ok(()),
        };
        if let Err(err) = stopped.and_then(|()| stop_recording(app)) {
            set_error(app, Some(format!("{err:#}")));
        }
    } else if let Err(err) = stop_recording(app) {
        set_error(app, Some(format!("{err:#}")));
    }
}

fn stop_recording(app: &AppHandle) -> Result<()> {
    // Take the recording out first so the lock is not held while the writer thread finishes.
    let Some(active) = app.state::<Mutex<State>>().lock().unwrap().active.take() else {
        return Ok(());
    };
    let chime = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        state.config.sounds && active.band.is_none() && !state.rotating
    };
    if chime {
        tones::play(tones::Tone::Stop);
    }
    emit_status(app);
    let finished = active.recording.stop()?;
    log::info!("recording {} stopped after {:.1}s", active.id, finished.duration_s);

    let early = finished.error.clone().map(|err| {
        format!("Recording stopped early: {err}. The {:.0} s before that were saved.", finished.duration_s)
    });
    let rec = Recording {
        id: active.id.clone(),
        started_at: active.started_at,
        duration_s: finished.duration_s,
        sample_rate: finished.sample_rate,
        device: finished.device,
        status: Status::Recorded,
        error: early.clone(),
        speakers: vec![],
        preview: None,
        transcription_id: None,
        missing_s: finished.missing_s,
        band: active.band.clone(),
    };
    let band_session = active.band.as_ref().map(|b| b.session_id.clone());
    let auto = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        if let Err(err) = state.store.save(&rec) {
            // The entry written at start stays listed and points at the audio file.
            drop(state);
            recordings_changed(app);
            return Err(match early {
                Some(msg) => anyhow!(msg),
                None => anyhow!("Could not finish saving the recording ({err:#}); the audio is in the recordings folder."),
            });
        }
        // A Band session is only finished once the transcription service accepts its audio (protocol §4),
        // so its segments are uploaded whether or not uploads are automatic for the microphone.
        match band_session {
            Some(_) => state.config.transcription_enabled(),
            None => state.config.auto_transcribe && state.config.transcription_enabled(),
        }
    };
    recordings_changed(app);
    if auto {
        spawn_transcription(app.clone(), active.id);
    } else if band_session.is_some() {
        app.state::<Mutex<State>>().lock().unwrap().band_unresolved = true;
        set_band_note(
            app,
            Some("Configure the transcription service in Settings to finish this TALIA Band session. The audio is saved on this computer; the session stays unresolved until it is uploaded.".into()),
        );
    }
    match early {
        Some(msg) => Err(anyhow!(msg)),
        None => Ok(()),
    }
}

fn toggle_recording(app: &AppHandle) {
    let recording = app.state::<Mutex<State>>().lock().unwrap().active.is_some();
    let result = if let Some(band) = talia_band(app).filter(|_| !recording) {
        band_toggle(app, &band, false)
    } else if recording {
        stop_recording(app)
    } else {
        start_recording(app, None)
    };
    set_error(app, result.err().map(|e| format!("{e:#}")));
}

/// Shortcut presses, handled in arrival order on a worker rather than the main thread.
struct Presses(Mutex<std::sync::mpsc::Sender<(bool, Instant)>>);

fn queue_press(app: &AppHandle, pressed: bool, at: Instant) {
    if let Some(presses) = app.try_state::<Presses>() {
        let _ = presses.0.lock().unwrap().send((pressed, at));
    }
}

fn spawn_press_worker(app: AppHandle) -> Presses {
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Instant)>();
    std::thread::Builder::new()
        .name("talia-presses".into())
        .spawn(move || {
            for (pressed, at) in rx {
                on_hotkey(&app, pressed, at);
            }
        })
        .expect("spawning press worker");
    Presses(Mutex::new(tx))
}

/// Whether a press `at` follows the previous accepted press too closely (key bounce, auto-repeat or
/// a double tap). Measured between arrival times, so a press that queued behind slow device
/// commands is still recognised as part of the same tap.
fn is_bounce(last: Option<Instant>, at: Instant) -> bool {
    last.is_some_and(|t| at.saturating_duration_since(t) < DEBOUNCE)
}

fn on_hotkey(app: &AppHandle, pressed: bool, at: Instant) {
    let (mode, recording, bounced) = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        let bounced = pressed && is_bounce(state.last_press, at);
        if pressed && !bounced {
            state.last_press = Some(at);
        }
        (state.config.mode, state.active.is_some(), bounced)
    };
    match (mode, pressed) {
        (HotkeyMode::Toggle, true) if !bounced => toggle_recording(app),
        (HotkeyMode::Hold, true) if !recording => toggle_recording(app),
        (HotkeyMode::Hold, false) if recording => toggle_recording(app),
        _ => {}
    }
}

fn spawn_transcription(app: AppHandle, id: String) {
    tauri::async_runtime::spawn(async move {
        if let Err(err) = transcribe_recording(&app, &id).await {
            log::error!("transcribing {id}: {err:#}");
            notify(&app, &format!("{PRODUCT} couldn’t process a recording"), &format!("{err:#}"));
        }
        recordings_changed(&app);
    });
}

fn update_recording(app: &AppHandle, id: &str, change: impl FnOnce(&mut Recording)) -> Result<Recording> {
    let state = app.state::<Mutex<State>>();
    let state = state.lock().unwrap();
    let mut rec = state.store.get(id)?;
    change(&mut rec);
    state.store.save(&rec)?;
    Ok(rec)
}

fn fail_recording(app: &AppHandle, id: &str, err: &anyhow::Error) {
    let _ = update_recording(app, id, |rec| {
        rec.status = Status::Failed;
        rec.error = Some(format!("{err:#}"));
    });
}

/// How much longer a rate-limited recording must wait before it may be uploaded again, if at all.
fn retry_wait(not_before: Option<Instant>, now: Instant) -> Option<Duration> {
    not_before
        .and_then(|t| t.checked_duration_since(now))
        .filter(|d| !d.is_zero())
}

/// Honours a 429's `Retry-After`: nothing is sent for this recording before then, and it is uploaded
/// once more when it passes (unless a Retry already did, or a later 429 moved the time).
fn schedule_retry(app: &AppHandle, id: &str, wait: Duration) {
    let wait = wait.max(Duration::from_secs(1));
    app.state::<Mutex<State>>()
        .lock()
        .unwrap()
        .retry_not_before
        .insert(id.to_string(), Instant::now() + wait);
    let (app, id) = (app.clone(), id.to_string());
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(wait).await;
        let due = {
            let state = app.state::<Mutex<State>>();
            let state = state.lock().unwrap();
            let pending = state.retry_not_before.get(&id).copied();
            pending.is_some()
                && retry_wait(pending, Instant::now()).is_none()
                && state.store.get(&id).is_ok_and(|rec| rec.status == Status::Failed)
        };
        if due {
            spawn_transcription(app, id);
        }
    });
}

/// Uploads a recording to the configured self-hosted transcription service.
async fn transcribe_recording(app: &AppHandle, id: &str) -> Result<()> {
    let (config, wav, wait) = {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        if !state.config.transcription_enabled() {
            return Err(anyhow!("configure a transcription service in Settings first"));
        }
        let wait = retry_wait(state.retry_not_before.get(id).copied(), Instant::now());
        if wait.is_none() {
            state.retry_not_before.remove(id);
        }
        (state.config.clone(), state.store.wav_path(id), wait)
    };
    if let Some(wait) = wait {
        // Still inside the service's Retry-After: say how long is left and send nothing.
        let err = anyhow::Error::new(ServiceError::RateLimited { retry_after: Some(wait) });
        fail_recording(app, id, &err);
        return Err(err);
    }
    let rec = update_recording(app, id, |rec| {
        rec.status = Status::Uploading;
        rec.error = None;
    })?;
    recordings_changed(app);

    let band_session = rec.band.as_ref().map(|b| b.session_id.clone());
    let source = if band_session.is_some() { TALIA_BAND } else { "TALIA recording" };
    let title = format!("{source} · {}", recent_label(&rec));
    // Band flags and asks remain in local metadata; the transcription API does not accept marks.
    let submitted = match backend::submit(&config, &wav, &title, &rec.started_at).await {
        Ok(submitted) => submitted,
        Err(err) => {
            fail_recording(app, id, &err);
            if let Some(ServiceError::RateLimited { retry_after: Some(wait) }) = err.downcast_ref() {
                schedule_retry(app, id, *wait);
            }
            if band_session.is_some() {
                app.state::<Mutex<State>>().lock().unwrap().band_unresolved = true;
                set_band_note(
                    app,
                    Some(format!("Transcription upload failed ({err:#}). The TALIA Band session is unresolved; its audio is kept on this computer. Use Retry under Recent.")),
                );
            }
            return Err(err);
        }
    };
    let Submitted::Transcript { id: service_id, raw } = submitted;
    {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        let mut rec = state.store.get(id)?;
        rec.transcription_id = Some(service_id);
        if let Err(err) = state.store.save_transcript(&mut rec, &raw) {
            drop(state);
            fail_recording(app, id, &err);
            return Err(err);
        }
    }
    recordings_changed(app);
    if let Some(session) = band_session {
        // The inline transcription response is final; acknowledge the completed Band session.
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = try_finalize(&app, &session);
        });
    }
    notify(app, "Transcript ready", &format!("Open it from Recent in the {PRODUCT} menu."));
    Ok(())
}


fn recordings_changed(app: &AppHandle) {
    let _ = app.emit(RECORDINGS_EVENT, ());
    if let Err(err) = rebuild_tray_menu(app) {
        log::warn!("tray menu: {err:#}");
    }
}

fn notify(app: &AppHandle, title: &str, body: &str) {
    if let Err(err) = app.notification().builder().title(title).body(body).show() {
        log::warn!("notification: {err}");
    }
}

fn register_hotkey(app: &AppHandle, hotkey: &str) -> Result<()> {
    let shortcut: Shortcut = hotkey
        .parse()
        .map_err(|e| anyhow!("\"{hotkey}\" is not a valid shortcut: {e}"))?;
    let gs = app.global_shortcut();
    gs.unregister_all()?;
    gs.register(shortcut)
        .with_context(|| format!("could not register {hotkey}; another app may own it"))?;
    log::info!("listening on {hotkey}");
    Ok(())
}

fn default_recordings_dir(app: &AppHandle) -> PathBuf {
    if let Some(dir) = std::env::var_os("TALIA_RECORDINGS_DIR") {
        return dir.into();
    }
    app.path()
        .audio_dir()
        .or_else(|_| app.path().document_dir())
        .or_else(|_| app.path().home_dir())
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("TALIA")
}

/// A 32px dot: a hollow ring when idle, solid red while recording.
/// On macOS the idle ring is a template image, so the menu bar tints it for light and dark mode.
fn tray_image(recording: bool) -> Image<'static> {
    const SIZE: u32 = 32;
    let (r, g, b) = if recording { (0xD9, 0x2D, 0x20) } else { (0x8A, 0x8A, 0x8E) };
    let center = (SIZE as f32 - 1.0) / 2.0;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = ((x as f32 - center).powi(2) + (y as f32 - center).powi(2)).sqrt();
            let outer = (12.5 - d).clamp(0.0, 1.0);
            let inner = if recording { 0.0 } else { (8.5 - d).clamp(0.0, 1.0) };
            let alpha = ((outer - inner).max(0.0) * 255.0) as u8;
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    Image::new_owned(rgba, SIZE, SIZE)
}

/// Opens the window, creating it on demand. Closing it destroys the webview, so an idle
/// TALIA is just the tray icon and a key listener.
fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main").cloned() else {
        return;
    };
    match WebviewWindowBuilder::from_config(app, &config).and_then(|b| b.build()) {
        Ok(window) => {
            let _ = window.set_focus();
        }
        Err(err) => log::error!("opening window: {err}"),
    }
}

fn open_dir(app: &AppHandle) -> Result<()> {
    let dir = app.state::<Mutex<State>>().lock().unwrap().store.dir().to_path_buf();
    app.opener()
        .open_path(dir.display().to_string(), None::<&str>)
        .map_err(|e| anyhow!("{e}"))
}

/// Opens the local transcript, or the audio when no transcript is available.
fn open_recording_file(app: &AppHandle, id: &str) -> Result<()> {
    let state = app.state::<Mutex<State>>();
    let state = state.lock().unwrap();
    state.store.get(id)?;
    let md = state.store.markdown_path(id);
    let path = if md.exists() { md } else { state.store.wav_path(id) };
    app.opener().open_path(path.display().to_string(), None::<&str>).map_err(|e| anyhow!("{e}"))
}

fn recent_label(rec: &Recording) -> String {
    let when = chrono::DateTime::parse_from_rfc3339(&rec.started_at)
        .map(|t| t.with_timezone(&chrono::Local).format("%a %-I:%M %p").to_string())
        .unwrap_or_else(|_| rec.id.clone());
    let minutes = (rec.duration_s / 60.0).round().max(1.0) as u64;
    let state = match rec.status {
        Status::Recorded | Status::Ready => "",
        Status::Uploading => " · uploading",
        Status::Processing => " · processing",
        Status::Failed => " · failed",
    };
    format!("{when} · {minutes} min{state}")
}

fn build_menu(app: &AppHandle) -> Result<(Menu<Wry>, MenuItem<Wry>)> {
    let (hotkey, recording, recent) = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        let mut recent = visible_recordings(state.store.list(), state.active.as_ref().map(|a| a.id.as_str()));
        recent.truncate(5);
        (state.config.hotkey.clone(), state.active.is_some(), recent)
    };
    let verb = if recording { "Stop Recording" } else { "Start Recording" };
    let toggle = MenuItem::with_id(app, "toggle", format!("{verb}  ({hotkey})"), true, None::<&str>)?;

    let recent_items = recent
        .iter()
        .map(|rec| MenuItem::with_id(app, format!("recent:{}", rec.id), recent_label(rec), true, None::<&str>))
        .collect::<tauri::Result<Vec<_>>>()?;
    let recent_refs: Vec<&dyn IsMenuItem<Wry>> = recent_items.iter().map(|i| i as &dyn IsMenuItem<Wry>).collect();
    let recent_menu = Submenu::with_items(app, "Recent", !recent_items.is_empty(), &recent_refs)?;

    let menu = Menu::with_items(
        app,
        &[
            &toggle,
            &PredefinedMenuItem::separator(app)?,
            &recent_menu,
            &MenuItem::with_id(app, "open", format!("Open {PRODUCT}…"), true, None::<&str>)?,
            &MenuItem::with_id(app, "folder", "Show Recordings Folder", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", format!("Quit {PRODUCT}"), true, None::<&str>)?,
        ],
    )?;
    Ok((menu, toggle))
}

fn rebuild_tray_menu(app: &AppHandle) -> Result<()> {
    let Some(tray) = app.try_state::<Tray>() else {
        return Ok(());
    };
    let (menu, toggle) = build_menu(app)?;
    tray.icon.set_menu(Some(menu))?;
    *tray.toggle.lock().unwrap() = toggle;
    Ok(())
}

fn build_tray(app: &AppHandle) -> Result<Tray> {
    let (menu, toggle) = build_menu(app)?;
    let icon = TrayIconBuilder::with_id("talia")
        .icon(tray_image(false))
        .icon_as_template(true)
        .tooltip(PRODUCT)
        .menu(&menu)
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| {
            let id = event.id.as_ref();
            let result = match id {
                "toggle" => {
                    toggle_recording(app);
                    Ok(())
                }
                "open" => {
                    show_window(app);
                    Ok(())
                }
                "folder" => open_dir(app),
                "quit" => {
                    let _ = stop_recording(app);
                    app.exit(0);
                    Ok(())
                }
                _ => match id.strip_prefix("recent:") {
                    Some(rec) => open_recording(app.clone(), rec.to_string()).map_err(|e| anyhow!(e)),
                    None => Ok(()),
                },
            };
            if let Err(err) = result {
                set_error(app, Some(format!("{err:#}")));
            }
        })
        .on_tray_icon_event(|tray, event| {
            // macOS shows the menu on click; elsewhere a left click opens the window.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                if !cfg!(target_os = "macos") {
                    show_window(tray.app_handle());
                }
            }
        })
        .build(app)?;
    Ok(Tray {
        icon,
        toggle: Mutex::new(toggle),
    })
}

type CmdResult<T> = std::result::Result<T, String>;

fn err_string(e: anyhow::Error) -> String {
    format!("{e:#}")
}

#[tauri::command]
fn get_status(state: tauri::State<'_, Mutex<State>>) -> StatusPayload {
    status_of(&state.lock().unwrap())
}

/// The settings for the window. Tokens never reach the webview: it gets a masked hint instead.
#[tauri::command]
fn get_config(state: tauri::State<'_, Mutex<State>>) -> SettingsView {
    state.lock().unwrap().config.for_window()
}

/// Saves settings from the window. Tokens change only through `tokens` (see `TokenEdits`); the
/// tokens themselves go to the OS credential store.
#[tauri::command]
fn save_config(app: AppHandle, config: Config, tokens: TokenEdits) -> CmdResult<StatusPayload> {
    let old = app.state::<Mutex<State>>().lock().unwrap().config.clone();
    let mut config = old.with_settings(config, tokens).map_err(err_string)?;
    if config.hotkey != old.hotkey {
        if let Err(err) = register_hotkey(&app, &config.hotkey) {
            let _ = register_hotkey(&app, &old.hotkey);
            return Err(err_string(err));
        }
    }
    {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        if config.recordings_dir != old.recordings_dir {
            let dir = config.recordings_dir.clone().unwrap_or_else(|| default_recordings_dir(&app));
            state.store = Store::new(dir).map_err(err_string)?;
        }
        config.save(&state.config_path, &secrets::Keyring).map_err(err_string)?;
        state.config = config;
    }
    if let Some(band) = app.try_state::<Arc<TaliaBand>>() {
        band.set_transport(band_transport(&app.state::<Mutex<State>>().lock().unwrap().config));
    }
    emit_status(&app);
    recordings_changed(&app);
    Ok(get_status(app.state()))
}

#[tauri::command]
fn toggle(app: AppHandle) -> StatusPayload {
    toggle_recording(&app);
    get_status(app.state())
}

#[tauri::command]
fn list_recordings(state: tauri::State<'_, Mutex<State>>) -> Vec<Recording> {
    let state = state.lock().unwrap();
    visible_recordings(state.store.list(), state.active.as_ref().map(|a| a.id.as_str()))
}

/// The recording in progress has only its start-time placeholder on disk; it is listed once saved.
/// (A placeholder with no active recording means an interrupted one, and is listed as such.)
fn visible_recordings(mut all: Vec<Recording>, active: Option<&str>) -> Vec<Recording> {
    all.retain(|r| Some(r.id.as_str()) != active);
    all
}

#[tauri::command]
fn get_transcript(state: tauri::State<'_, Mutex<State>>, id: String) -> CmdResult<String> {
    state.lock().unwrap().store.read_markdown(&id).map_err(err_string)
}

#[tauri::command]
async fn transcribe(app: AppHandle, id: String) -> CmdResult<()> {
    let result = transcribe_recording(&app, &id).await;
    recordings_changed(&app);
    result.map_err(err_string)
}

#[tauri::command]
fn open_recordings_dir(app: AppHandle) -> CmdResult<()> {
    open_dir(&app).map_err(err_string)
}

/// Tests the settings in the window. The URL is checked like a save (https, and a saved token is
/// only sent to the server it was saved for; a new server needs the token entered again).
#[tauri::command]
async fn test_connection(app: AppHandle, config: Config, tokens: TokenEdits) -> CmdResult<String> {
    let saved = app.state::<Mutex<State>>().lock().unwrap().config.clone();
    let config = saved.with_settings(config, tokens).map_err(err_string)?;
    backend::test(&config).await.map_err(err_string)
}

/// "Buzz to find": a short haptic on the Band.
#[tauri::command(async)]
fn band_buzz(app: AppHandle) -> CmdResult<StatusPayload> {
    // Unpaired too: buzzing is how you check which Band you are about to pair.
    let band = connected_band(&app).ok_or("TALIA Band is not connected")?;
    match band.haptic("ack").map_err(err_string)? {
        band::Reply::Accepted(view) => on_band_event(&app, band::Event::State(*view)),
        band::Reply::Denied(code) => return Err(band_denial_text("buzz", &code)),
    }
    Ok(get_status(app.state()))
}

/// Pairs TALIA with the connected Band: from now on only it may connect (its `device_id`, and over
/// Bluetooth its peripheral), and only it can start sessions and upload.
#[tauri::command(async)]
fn band_pair(app: AppHandle) -> CmdResult<StatusPayload> {
    let band = connected_band(&app).ok_or("Connect a TALIA Band first")?;
    let view = band.view().ok_or("Connect a TALIA Band first")?;
    if view.device_id.is_empty() {
        return Err("This TALIA Band didn't say which Band it is, so it can't be paired.".into());
    }
    let pairing = BandPairing {
        device_id: view.device_id.clone(),
        peripheral_id: band.peripheral_id(),
        paired_at: chrono::Local::now().to_rfc3339(),
    };
    {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        let mut config = state.config.clone();
        config.band_pairing = Some(pairing.clone());
        config.save(&state.config_path, &secrets::Keyring).map_err(err_string)?;
        state.config = config;
    }
    band.set_pin(band_pin(Some(&pairing)));
    log::info!("paired with TALIA Band {} over {}", pairing.device_id, view.link);
    // Pick up where the Band is now, as a paired Band.
    on_band_event(&app, band::Event::Connected(view));
    Ok(get_status(app.state()))
}

/// Forgets the paired Band. It stays connected but inert until it (or another Band) is paired.
#[tauri::command(async)]
fn band_forget(app: AppHandle) -> CmdResult<StatusPayload> {
    {
        let state = app.state::<Mutex<State>>();
        let mut state = state.lock().unwrap();
        if state.active.as_ref().is_some_and(|a| a.band.is_some()) {
            return Err("Stop the TALIA Band session before forgetting the Band.".into());
        }
        let mut config = state.config.clone();
        config.band_pairing = None;
        config.save(&state.config_path, &secrets::Keyring).map_err(err_string)?;
        state.config = config;
    }
    if let Some(band) = app.try_state::<Arc<TaliaBand>>() {
        band.set_pin(None);
    }
    let note = app.state::<Mutex<State>>().lock().unwrap().band.as_ref().map(|v| unpaired_note(&v.device_id));
    set_band_note(&app, note);
    log::info!("forgot the paired TALIA Band");
    Ok(get_status(app.state()))
}

/// Stops (or reconciles) the Band's current session. One waiting on its upload is finalized if
/// the upload has been accepted since.
#[tauri::command(async)]
fn band_stop_session(app: AppHandle) -> CmdResult<StatusPayload> {
    let band = talia_band(&app).ok_or("No paired TALIA Band is connected")?;
    let view = band.view().ok_or("TALIA Band is not connected")?;
    if view.state == "stopping" {
        let waiting = view.session_id.as_deref().is_some_and(|session| try_finalize(&app, session));
        if waiting {
            return Err("The transcription service hasn't accepted this session's audio yet, so the Band can't be told it is finished. Use Retry under Recent; TALIA finishes the session once the upload succeeds.".into());
        }
    } else {
        band_stop(&app, &band, &view).map_err(err_string)?;
    }
    Ok(get_status(app.state()))
}

#[tauri::command]
fn delete_recording(app: AppHandle, id: String) -> CmdResult<()> {
    let result = {
        let state = app.state::<Mutex<State>>();
        let state = state.lock().unwrap();
        if state.active.as_ref().is_some_and(|a| a.id == id) {
            return Err("stop the recording first".into());
        }
        state.store.delete(&id)
    };
    recordings_changed(&app);
    result.map_err(err_string)
}

#[tauri::command]
async fn list_inputs() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(recorder::input_names)
        .await
        .unwrap_or_default()
}

#[tauri::command]
fn open_recording(app: AppHandle, id: String) -> CmdResult<()> {
    open_recording_file(&app, &id).map_err(err_string)
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> CmdResult<()> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("only web links can be opened".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    queue_press(app, event.state() == ShortcutState::Pressed, Instant::now());
                })
                .build(),
        )
        .setup(|app| {
            // A menu bar app: no Dock icon or app switcher entry.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            // TALIA_CONFIG_DIR keeps a test's settings apart (the macOS smoke tests; elsewhere XDG_CONFIG_HOME).
            let config_dir = match std::env::var_os("TALIA_CONFIG_DIR") {
                Some(dir) => PathBuf::from(dir),
                None => app.path().app_config_dir()?,
            };
            let config_path = config_dir.join("config.json");
            let first_run = !config_path.exists();
            // Moves any plaintext token from an older version into the OS credential store.
            let config = Config::load(&config_path, &secrets::Keyring);
            let dir = config
                .recordings_dir
                .clone()
                .unwrap_or_else(|| default_recordings_dir(&handle));
            let hotkey = config.hotkey.clone();
            let transport = band_transport(&config);
            let pin = band_pin(config.band_pairing.as_ref());
            app.manage(Mutex::new(State {
                config,
                config_path,
                store: Store::new(dir)?,
                active: None,
                last_press: None,
                error: None,
                rotating: false,
                carry_session_start: None,
                band: None,
                band_note: None,
                band_flags: 0,
                band_unresolved: false,
                retry_not_before: HashMap::new(),
            }));
            app.manage(spawn_press_worker(handle.clone()));
            app.manage(spawn_band_gesture_worker(handle.clone()));
            let band_app = handle.clone();
            let talia = band::spawn(band::Transport::Off, move |event| on_band_event(&band_app, event));
            // Pin before the first connection, so an unpaired Band never gets a link.
            talia.set_pin(pin);
            talia.set_transport(transport);
            app.manage(talia);

            let has_tray = match build_tray(&handle) {
                Ok(tray) => {
                    app.manage(tray);
                    true
                }
                Err(err) => {
                    log::warn!("no tray icon: {err:#}");
                    false
                }
            };
            if let Err(err) = register_hotkey(&handle, &hotkey) {
                set_error(&handle, Some(format!("{err:#}")));
            }
            if first_run || !has_tray || std::env::var_os("TALIA_OPEN_WINDOW").is_some() {
                show_window(&handle);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            get_config,
            save_config,
            toggle,
            list_recordings,
            get_transcript,
            transcribe,
            open_recordings_dir,
            open_recording,
            delete_recording,
            band_buzz,
            band_pair,
            band_forget,
            band_stop_session,
            list_inputs,
            open_url,
            test_connection,
        ])
        .build(tauri::generate_context!())
        .expect("error while starting TALIA");

    app.run(|_app, event| {
        // Closing the window keeps TALIA listening; only Quit (an explicit exit code) ends it.
        if let RunEvent::ExitRequested { api, code: None, .. } = event {
            api.prevent_exit();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str) -> Recording {
        serde_json::from_value(serde_json::json!({
            "id": id, "started_at": "", "duration_s": 0.0, "sample_rate": 16000, "device": "x", "status": "recorded"
        }))
        .unwrap()
    }

    #[test]
    fn a_rate_limited_recording_waits_out_retry_after() {
        let now = Instant::now();
        assert_eq!(retry_wait(None, now), None, "never rate-limited");
        assert_eq!(retry_wait(Some(now + Duration::from_secs(600)), now), Some(Duration::from_secs(600)));
        assert_eq!(retry_wait(Some(now), now), None, "due exactly at Retry-After");
        assert_eq!(retry_wait(Some(now), now + Duration::from_secs(1)), None, "past due");
        let left = ServiceError::RateLimited { retry_after: retry_wait(Some(now + Duration::from_secs(290)), now) };
        assert_eq!(left.to_string(), "upload limit reached; try again in 5 minutes");
    }

    #[test]
    fn the_recording_in_progress_is_not_listed_as_interrupted() {
        let all = vec![rec("b"), rec("a")];
        let ids = |v: Vec<Recording>| v.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(visible_recordings(all.clone(), Some("b"))), ["a"]);
        assert_eq!(ids(visible_recordings(all, None)), ["b", "a"], "after a crash it is listed");
    }

    #[test]
    fn a_band_session_finalizes_only_when_every_segment_is_uploaded() {
        let seg = |id: &str, transcription: Option<&str>| {
            let mut r = rec(id);
            r.transcription_id = transcription.map(str::to_string);
            r
        };
        assert_eq!(finalizable(&[]), None);
        assert_eq!(finalizable(&[seg("a", Some("m1")), seg("b", None)]), None, "a segment is still uploading");
        assert_eq!(finalizable(&[seg("a", Some("m1")), seg("b", Some("m2"))]), Some("m1".into()));
    }

    #[test]
    fn band_events_only_land_in_their_own_session() {
        let meta = BandMeta { session_id: "session-1".into(), ..BandMeta::default() };
        assert!(same_session(Some("session-1"), &meta));
        assert!(same_session(None, &meta), "an event without a session belongs to the current one");
        assert!(!same_session(Some("session-0"), &meta));
    }

    #[test]
    fn an_older_band_snapshot_never_replaces_a_newer_one() {
        let view = |seq: u64, boot: &str| BandView {
            device_id: "band-3f9a1c".into(),
            boot_id: boot.into(),
            event_seq: seq,
            ..BandView::default()
        };
        // The `start` reply (seq 4, connecting) handled after the `recording` event (seq 5).
        assert!(is_older(&view(4, "boot-1"), &view(5, "boot-1")));
        assert!(!is_older(&view(5, "boot-1"), &view(5, "boot-1")));
        assert!(!is_older(&view(1, "boot-2"), &view(9, "boot-1")), "a new boot starts over");
    }

    #[test]
    fn only_the_paired_band_counts() {
        let pairing = BandPairing { device_id: "band-3f9a1c".into(), peripheral_id: Some("AA:02".into()), paired_at: "t".into() };
        let config = Config { band_pairing: Some(pairing.clone()), ..Config::default() };
        assert!(config.band_is_paired("band-3f9a1c"));
        assert!(!config.band_is_paired("band-000000") && !config.band_is_paired(""));
        assert!(!Config::default().band_is_paired("band-3f9a1c"), "nothing is paired until the user pairs");
        let pin = band_pin(Some(&pairing)).unwrap();
        assert_eq!((pin.device_id.as_str(), pin.peripheral_id.as_deref()), ("band-3f9a1c", Some("AA:02")));
        assert!(unpaired_note("band-x").contains("not paired"));
    }

    #[test]
    fn band_texts_are_plain_and_never_claim_success() {
        assert!(band_fault_text("connection_lost").contains("unresolved"));
        assert!(band_denial_text("stop", "not_owner").contains("Pair it again"));
        assert!(band_denial_text("buzz", "mystery").contains("(mystery)"));
    }

    #[test]
    fn bounce_is_measured_between_arrivals_not_handling() {
        let first = Instant::now();
        let second = first + Duration::from_millis(100);
        // The second tap of a double tap is a bounce even if it is handled 600 ms later.
        assert!(is_bounce(Some(first), second));
        assert!(!is_bounce(Some(first), first + DEBOUNCE));
        assert!(!is_bounce(None, second));
        // A press stamped before the last accepted one (clock order) never panics and counts as a bounce.
        assert!(is_bounce(Some(second), first));
    }
}
