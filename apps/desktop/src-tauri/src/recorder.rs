//! Microphone capture to a 16-bit mono WAV.
//!
//! cpal streams are not `Send` on every platform, so each recording owns a
//! dedicated thread that builds the stream, writes samples as they arrive and
//! finalizes the file when told to stop.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

/// Speech models work at 16 kHz; recording at that rate keeps an hour near 115 MB.
pub const TARGET_RATE: u32 = 16_000;

/// Gets a copy of the audio as it is written: 16 kHz mono PCM16, the same samples as the WAV (a
/// microphone slower than 16 kHz is upsampled for the tap only). Runs on the recorder thread, so it
/// must return at once (a nonblocking audio consumer hands it to a bounded buffer).
pub type Tap = Arc<dyn Fn(&[i16]) + Send + Sync>;

enum Msg {
    Samples(Vec<f32>),
    Stop,
}

#[derive(Debug, Clone)]
pub struct Finished {
    pub duration_s: f64,
    pub sample_rate: u32,
    pub device: String,
    /// Why writing stopped early (e.g. the disk filled up); the audio before that is kept.
    pub error: Option<String>,
    /// Seconds of wall-clock time with no audio (computer asleep or stalled), if noticeable.
    pub missing_s: Option<f64>,
}

/// Audio missing from a recording: wall-clock time minus audio written. Wall time is used because
/// monotonic clocks stop while a laptop sleeps. Small differences (buffering) are ignored.
pub fn missing_audio(wall_s: f64, audio_s: f64) -> Option<f64> {
    let missing = wall_s - audio_s;
    (missing > 3.0).then_some(missing)
}

pub struct ActiveRecording {
    tx: Sender<Msg>,
    handle: JoinHandle<Result<Finished>>,
    started: Instant,
    level: Arc<AtomicU32>,
    device: String,
    failure: Arc<Mutex<Option<String>>>,
}

impl ActiveRecording {
    /// Set as soon as writing fails mid-recording (disk full, folder removed); capture has stopped.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    /// Name of the input being recorded.
    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Feeds 16 kHz mono PCM16 from a device link (TALIA Band) into an `External` recording.
    pub fn push_pcm16(&self, samples: &[i16]) {
        let samples: Vec<f32> = samples.iter().map(|s| *s as f32 / 32768.0).collect();
        self.level.store(peak(&samples).to_bits(), Ordering::Relaxed);
        let _ = self.tx.send(Msg::Samples(samples));
    }

    /// Peak amplitude (0..1) of the most recent audio chunk.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn stop(self) -> Result<Finished> {
        let _ = self.tx.send(Msg::Stop);
        self.handle
            .join()
            .map_err(|_| anyhow!("recorder thread panicked"))?
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The input whose name contains this text (case-insensitive), else the system default.
    Microphone(Option<String>),
    /// A generated test tone, for machines without audio hardware (TALIA_FAKE_INPUT=sine).
    Sine,
    /// 16 kHz mono PCM16 pushed with `ActiveRecording::push_pcm16`, named for the device sending it.
    External(String),
}

impl Source {
    pub fn microphone(preferred: Option<String>) -> Self {
        match std::env::var("TALIA_FAKE_INPUT").as_deref() {
            Ok("sine") => Source::Sine,
            _ => Source::Microphone(preferred),
        }
    }
}

/// Names of the available input devices, default first.
pub fn input_names() -> Vec<String> {
    let host = cpal::default_host();
    #[allow(deprecated)]
    let default = host.default_input_device().and_then(|d| d.name().ok());
    #[allow(deprecated)]
    let mut names: Vec<String> = host
        .input_devices()
        .map(|devices| devices.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default();
    names.dedup();
    if let Some(default) = default {
        names.retain(|n| n != &default);
        names.insert(0, default);
    }
    names
}

fn pick_input(host: &cpal::Host, preferred: Option<&str>) -> Option<cpal::Device> {
    if let Some(wanted) = preferred.map(str::to_lowercase) {
        #[allow(deprecated)]
        let found = host.input_devices().ok().and_then(|mut devices| {
            devices.find(|d| d.name().is_ok_and(|n| n.to_lowercase().contains(&wanted)))
        });
        if found.is_some() {
            return found;
        }
        log::warn!("input {wanted:?} not found; using the default microphone");
    }
    host.default_input_device()
}

pub fn start(path: PathBuf, source: Source, tap: Option<Tap>) -> Result<ActiveRecording> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, String)>>();
    let level = Arc::new(AtomicU32::new(0));
    let failure: Arc<Mutex<Option<String>>> = Arc::default();
    let thread_failure = failure.clone();
    let thread_tx = tx.clone();
    let thread_level = level.clone();

    let handle = thread::Builder::new()
        .name("talia-recorder".into())
        .spawn(move || {
            let opened = match source {
                Source::Microphone(preferred) => open_microphone(preferred.as_deref(), thread_tx, thread_level),
                Source::Sine => open_sine(thread_tx, thread_level),
                Source::External(name) => Ok((Input::External, TARGET_RATE, name)),
            };
            let (input, rate, device) = match opened {
                Ok(opened) => opened,
                Err(err) => {
                    let msg = format!("{err:#}");
                    let _ = ready_tx.send(Err(err));
                    return Err(anyhow!(msg));
                }
            };
            let _ = ready_tx.send(Ok((rate, device.clone())));
            write_until_stopped(rx, input, path, rate, device, thread_failure, tap)
        })
        .context("spawning recorder thread")?;

    match ready_rx.recv() {
        Ok(Ok((_, device))) => Ok(ActiveRecording {
            tx,
            handle,
            started: Instant::now(),
            level,
            device,
            failure,
        }),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => Err(anyhow!("recorder thread exited before starting")),
    }
}

/// Keeps the audio source alive; dropping it stops capture.
#[allow(dead_code)]
enum Input {
    Stream(cpal::Stream),
    Generator(Sender<()>),
    /// Samples arrive through `ActiveRecording::push_pcm16`.
    External,
}

fn open_microphone(
    preferred: Option<&str>,
    tx: Sender<Msg>,
    level: Arc<AtomicU32>,
) -> Result<(Input, u32, String)> {
    let host = cpal::default_host();
    let device = pick_input(&host, preferred).ok_or_else(|| anyhow!("no microphone found"))?;
    #[allow(deprecated)]
    let name = device.name().unwrap_or_else(|_| "default input".into());
    let supported = device
        .default_input_config()
        .context("reading microphone format")?;
    let rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.clone().into();

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &config, channels, tx, level)?,
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &config, channels, tx, level)?,
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &config, channels, tx, level)?,
        cpal::SampleFormat::I32 => build_stream::<i32>(&device, &config, channels, tx, level)?,
        other => return Err(anyhow!("unsupported microphone sample format {other:?}")),
    };
    stream.play().context("starting microphone")?;
    Ok((Input::Stream(stream), rate, name))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    tx: Sender<Msg>,
    level: Arc<AtomicU32>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mono = downmix(data, channels);
            level.store(peak(&mono).to_bits(), Ordering::Relaxed);
            let _ = tx.send(Msg::Samples(mono));
        },
        |err| log::error!("microphone stream error: {err}"),
        None,
    )?;
    Ok(stream)
}

fn open_sine(tx: Sender<Msg>, level: Arc<AtomicU32>) -> Result<(Input, u32, String)> {
    const RATE: u32 = 48_000;
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("talia-sine".into())
        .spawn(move || {
            let chunk = (RATE / 50) as usize;
            let mut n: u64 = 0;
            while stop_rx.recv_timeout(Duration::from_millis(20)) == Err(RecvTimeoutError::Timeout) {
                let samples: Vec<f32> = (0..chunk)
                    .map(|_| {
                        let t = n as f32 / RATE as f32;
                        n += 1;
                        // A 220 Hz tone that swells like syllables, loud enough to see on the meter.
                        let envelope = 0.5 + 0.5 * (t * std::f32::consts::TAU * 2.0).sin();
                        0.4 * envelope * (t * std::f32::consts::TAU * 220.0).sin()
                    })
                    .collect();
                level.store(peak(&samples).to_bits(), Ordering::Relaxed);
                if tx.send(Msg::Samples(samples)).is_err() {
                    break;
                }
            }
        })?;
    Ok((Input::Generator(stop_tx), RATE, "test tone".into()))
}

fn write_until_stopped(
    rx: Receiver<Msg>,
    input: Input,
    path: PathBuf,
    input_rate: u32,
    device: String,
    failure: Arc<Mutex<Option<String>>>,
    tap: Option<Tap>,
) -> Result<Finished> {
    let wall_start = std::time::SystemTime::now();
    let out_rate = input_rate.min(TARGET_RATE);
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: out_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    // Created 0600: meeting audio is only readable by this user.
    let file = crate::files::create_private(&path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = hound::WavWriter::new(std::io::BufWriter::new(file), spec)
        .with_context(|| format!("creating {}", path.display()))?;
    let mut resampler = Downsampler::new(input_rate, out_rate);
    let mut written: u64 = 0;
    let mut last_flush = Instant::now();
    let mut out = Vec::new();
    let mut pcm: Vec<i16> = Vec::new();
    let mut upsampler = Upsampler::new(out_rate, TARGET_RATE);
    let mut tapped: Vec<i16> = Vec::new();

    let mut write = |samples: &[f32], writer: &mut hound::WavWriter<_>| -> Result<()> {
        out.clear();
        resampler.process(samples, &mut out);
        pcm.clear();
        pcm.extend(out.iter().map(|s| to_i16(*s)));
        for s in &pcm {
            writer.write_sample(*s)?;
        }
        written += pcm.len() as u64;
        if let Some(tap) = &tap {
            if out_rate == TARGET_RATE {
                tap(&pcm);
            } else {
                tapped.clear();
                upsampler.process(&pcm, &mut tapped);
                tap(&tapped);
            }
        }
        Ok(())
    };

    // A write error (usually a full disk) ends capture at once and is reported while the app still
    // shows REC; the audio already flushed stays playable and is returned rather than discarded.
    let mut error: Option<String> = None;
    loop {
        let step = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Msg::Samples(samples)) => write(&samples, &mut writer),
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => Ok(()),
        };
        // Rewriting the header periodically keeps the file playable if the app dies mid-recording.
        let step = step.and_then(|()| {
            if last_flush.elapsed() > Duration::from_secs(2) {
                writer.flush()?;
                last_flush = Instant::now();
            }
            Ok(())
        });
        if let Err(err) = step {
            let msg = format!("{err:#}");
            *failure.lock().unwrap() = Some(msg.clone());
            error = Some(msg);
            break;
        }
    }

    drop(input);
    if error.is_none() {
        while let Ok(Msg::Samples(samples)) = rx.try_recv() {
            if let Err(err) = write(&samples, &mut writer) {
                error = Some(format!("{err:#}"));
                break;
            }
        }
    }
    if let Err(err) = writer.finalize() {
        error.get_or_insert_with(|| format!("{err:#}"));
    }
    // Wait for the stop request so callers see the same end-to-end flow either way.
    if error.is_some() {
        while !matches!(rx.recv(), Ok(Msg::Stop) | Err(_)) {}
    }

    let duration_s = written as f64 / out_rate as f64;
    let wall_s = wall_start.elapsed().map_or(duration_s, |d| d.as_secs_f64());
    Ok(Finished {
        duration_s,
        sample_rate: out_rate,
        device,
        error,
        missing_s: missing_audio(wall_s, duration_s),
    })
}

fn downmix<T>(data: &[T], channels: usize) -> Vec<f32>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    data.chunks(channels)
        .map(|frame| frame.iter().map(|s| f32::from_sample_(*s)).sum::<f32>() / frame.len() as f32)
        .collect()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs())).min(1.0)
}

fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

/// Streaming box-filter decimator for any input rate at or above the output rate.
///
/// Each output sample is the mean of the input samples that fall inside its
/// period, which doubles as a cheap anti-aliasing filter. Plenty for speech.
pub struct Downsampler {
    step: f64,
    pos: f64,
    sum: f64,
    count: u32,
}

impl Downsampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        Self {
            step: input_rate as f64 / output_rate as f64,
            pos: 0.0,
            sum: 0.0,
            count: 0,
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.step <= 1.0 {
            out.extend_from_slice(input);
            return;
        }
        for &s in input {
            self.sum += s as f64;
            self.count += 1;
            self.pos += 1.0;
            if self.pos >= self.step {
                out.push((self.sum / self.count as f64) as f32);
                self.pos -= self.step;
                self.sum = 0.0;
                self.count = 0;
            }
        }
    }
}

/// Linear-interpolating upsampler for the tap, for the rare microphone below 16 kHz (the WAV keeps
/// the microphone's own rate, as before).
pub struct Upsampler {
    /// Input samples per output sample (< 1).
    step: f64,
    /// Position of the next output between `prev` (0.0) and the next input (1.0).
    pos: f64,
    prev: Option<i16>,
}

impl Upsampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        Self { step: f64::from(input_rate.max(1)) / f64::from(output_rate.max(1)), pos: 0.0, prev: None }
    }

    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &s in input {
            let Some(prev) = self.prev else {
                self.prev = Some(s);
                out.push(s);
                self.pos = self.step;
                continue;
            };
            while self.pos <= 1.0 {
                out.push((f64::from(prev) + (f64::from(s) - f64::from(prev)) * self.pos).round() as i16);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = Some(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsampler_hits_target_rate() {
        for input_rate in [16_000u32, 44_100, 48_000, 96_000] {
            let mut ds = Downsampler::new(input_rate, TARGET_RATE);
            let mut out = Vec::new();
            // Feed one second in uneven chunks, like a real audio callback would.
            let second = vec![0.25f32; input_rate as usize];
            for chunk in second.chunks(441) {
                ds.process(chunk, &mut out);
            }
            let diff = (out.len() as i64 - TARGET_RATE as i64).abs();
            assert!(diff <= 1, "{input_rate} Hz produced {} samples", out.len());
            assert!(out.iter().all(|s| (s - 0.25).abs() < 1e-6));
        }
    }

    #[test]
    fn gaps_count_only_when_noticeable() {
        assert_eq!(missing_audio(22.0, 5.9).map(|m| m.round()), Some(16.0));
        assert_eq!(missing_audio(10.4, 10.0), None, "buffering slack is not a gap");
        assert_eq!(missing_audio(5.0, 6.0), None);
    }

    #[test]
    fn downmix_averages_channels() {
        let stereo = [1.0f32, 0.0, -0.5, -0.5];
        assert_eq!(downmix(&stereo, 2), vec![0.5, -0.5]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_full_disk_is_reported_while_recording_and_stop_still_returns() {
        // /dev/full accepts the file but fails every write with "no space left on device".
        let rec = start(PathBuf::from("/dev/full"), Source::Sine, None).unwrap();
        thread::sleep(Duration::from_millis(2600));
        let failure = rec.failure().expect("a full disk is reported while still recording");
        assert!(failure.contains("No space left"), "{failure}");
        let done = rec.stop().expect("stop still returns what was recorded");
        assert!(done.error.is_some_and(|e| e.contains("No space left")));
    }

    #[test]
    fn pushed_pcm16_is_written_at_16_khz() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("band.wav");
        let tapped: Arc<Mutex<Vec<i16>>> = Arc::default();
        let sink = tapped.clone();
        let tap: Tap = Arc::new(move |s: &[i16]| sink.lock().unwrap().extend_from_slice(s));
        let rec = start(path.clone(), Source::External("TALIA Band".into()), Some(tap)).unwrap();
        assert_eq!(rec.device(), "TALIA Band");
        for _ in 0..50 {
            rec.push_pcm16(&[8000i16; 320]); // 50 x 20 ms
        }
        assert!(rec.level() > 0.2);
        let done = rec.stop().unwrap();
        assert_eq!(done.sample_rate, TARGET_RATE);
        assert!((done.duration_s - 1.0).abs() < 1e-6, "{} s", done.duration_s);
        let mut reader = hound::WavReader::open(&path).unwrap();
        assert_eq!(reader.len(), 16_000);
        let wav: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
        assert!((wav[0] - 8000).abs() <= 1, "{}", wav[0]);
        assert_eq!(*tapped.lock().unwrap(), wav, "the tap gets exactly what the WAV holds");
    }

    #[test]
    fn the_tap_of_a_sine_matches_the_wav_at_16_khz() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        let tapped: Arc<Mutex<Vec<i16>>> = Arc::default();
        let sink = tapped.clone();
        let rec = start(path.clone(), Source::Sine, Some(Arc::new(move |s: &[i16]| sink.lock().unwrap().extend_from_slice(s)))).unwrap();
        thread::sleep(Duration::from_millis(300));
        rec.stop().unwrap();
        let wav: Vec<i16> = hound::WavReader::open(&path).unwrap().samples::<i16>().map(Result::unwrap).collect();
        assert!(!wav.is_empty());
        assert_eq!(*tapped.lock().unwrap(), wav, "48 kHz input, downsampled once for both");
    }

    #[test]
    fn a_slow_microphone_is_upsampled_for_the_tap() {
        let mut up = Upsampler::new(8_000, TARGET_RATE);
        let mut out = Vec::new();
        let second: Vec<i16> = (0..8_000).map(|i| (i % 100) as i16 * 100).collect();
        for chunk in second.chunks(333) {
            up.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 2, "{}", out.len());
        assert_eq!(&out[..5], &[0, 50, 100, 150, 200], "halfway values between 8 kHz samples");
        let mut same = Upsampler::new(16_000, 16_000);
        let mut copy = Vec::new();
        same.process(&[1, 2, 3], &mut copy);
        assert_eq!(copy, [1, 2, 3]);
    }

    #[test]
    fn sine_source_writes_a_playable_wav() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        let rec = start(path.clone(), Source::Sine, None).unwrap();
        thread::sleep(Duration::from_millis(600));
        assert!(rec.level() > 0.0);
        let done = rec.stop().unwrap();
        assert_eq!(done.sample_rate, TARGET_RATE);
        assert!(done.duration_s > 0.3, "only {} s recorded", done.duration_s);

        let reader = hound::WavReader::open(&path).unwrap();
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.spec().sample_rate, TARGET_RATE);
        assert!(reader.len() > 0);
    }
}
