//! Short start/stop chimes, so people nearby hear that recording began or ended.

use std::thread;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[derive(Debug, Clone, Copy)]
pub enum Tone {
    Start,
    Stop,
}

/// Plays the chime on the default output without blocking. Missing audio output is not an error.
pub fn play(tone: Tone) {
    thread::spawn(move || {
        if let Err(err) = play_blocking(tone) {
            log::debug!("chime skipped: {err}");
        }
    });
}

fn play_blocking(tone: Tone) -> anyhow::Result<()> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no audio output"))?;
    let config: cpal::StreamConfig = device.default_output_config()?.into();
    let rate = config.sample_rate.0 as f32;
    let channels = config.channels as usize;
    let samples = chime(tone, rate);
    let total = samples.len();
    let mut pos = 0usize;
    let stream = device.build_output_stream(
        &config,
        move |out: &mut [f32], _| {
            for frame in out.chunks_mut(channels) {
                let s = samples.get(pos).copied().unwrap_or(0.0);
                pos += 1;
                frame.fill(s);
            }
        },
        |err| log::debug!("chime stream: {err}"),
        None,
    )?;
    stream.play()?;
    thread::sleep(Duration::from_secs_f32(total as f32 / rate + 0.05));
    Ok(())
}

/// Two soft notes: rising for start, falling for stop.
fn chime(tone: Tone, rate: f32) -> Vec<f32> {
    let notes = match tone {
        Tone::Start => [659.25, 987.77],
        Tone::Stop => [987.77, 659.25],
    };
    let note_len = (rate * 0.09) as usize;
    let mut out = Vec::with_capacity(note_len * 2);
    for freq in notes {
        for i in 0..note_len {
            let t = i as f32 / rate;
            // Quick attack, smooth decay: audible but not startling.
            let env = (i as f32 / (rate * 0.005)).min(1.0) * (1.0 - i as f32 / note_len as f32).powi(2);
            out.push(0.18 * env * (t * freq * std::f32::consts::TAU).sin());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_short_quiet_and_silent_at_the_ends() {
        let s = chime(Tone::Start, 48_000.0);
        assert!(s.len() < 48_000 / 4, "under a quarter second");
        assert!(s.iter().all(|x| x.abs() <= 0.18));
        assert!(s[0].abs() < 1e-3 && s.last().unwrap().abs() < 1e-3);
    }
}
