"""Decode uploads to 16 kHz mono float32, the input format every backend expects."""

from __future__ import annotations

from dataclasses import dataclass
from math import gcd
from typing import BinaryIO

import numpy as np
import soundfile as sf

TARGET_SR = 16_000
_BLOCK = 1 << 18


class AudioDecodeError(ValueError):
    pass


@dataclass(frozen=True)
class Audio:
    samples: np.ndarray  # float32, mono, TARGET_SR
    sample_rate: int
    source_sample_rate: int
    source_channels: int
    duration_s: float


def decode(file: BinaryIO | str, target_sr: int = TARGET_SR) -> Audio:
    try:
        with sf.SoundFile(file) as snd:
            sr, channels = snd.samplerate, snd.channels
            # Downmix block by block so a long stereo recording never sits in memory twice.
            parts = [
                block.mean(axis=1, dtype=np.float32)
                for block in snd.blocks(blocksize=_BLOCK, dtype="float32", always_2d=True)
            ]
    except (RuntimeError, ValueError, TypeError) as e:
        reason = getattr(e, "error_string", None) or str(e)  # libsndfile's message, minus the file repr
        raise AudioDecodeError(f"could not decode audio: {reason}") from e
    mono = np.concatenate(parts) if parts else np.zeros(0, dtype=np.float32)
    if mono.size == 0 or sr <= 0:
        raise AudioDecodeError("audio contains no samples")
    return Audio(
        samples=resample(mono, sr, target_sr),
        sample_rate=target_sr,
        source_sample_rate=sr,
        source_channels=channels,
        duration_s=mono.size / sr,
    )


def resample(x: np.ndarray, sr_in: int, sr_out: int) -> np.ndarray:
    """Resample a 1-D signal. Uses scipy's polyphase filter when installed, numpy otherwise."""
    x = np.asarray(x, dtype=np.float32)
    if sr_in == sr_out:
        return x
    try:
        from scipy.signal import resample_poly
    except ImportError:
        return resample_numpy(x, sr_in, sr_out)
    g = gcd(sr_in, sr_out)
    return resample_poly(x, sr_out // g, sr_in // g).astype(np.float32)


def resample_numpy(x: np.ndarray, sr_in: int, sr_out: int) -> np.ndarray:
    """Anti-alias low-pass (windowed sinc, FFT overlap-add) then linear interpolation."""
    x = np.asarray(x, dtype=np.float32)
    if sr_out < sr_in:
        x = _fir_filter(x, _lowpass(0.45 * sr_out / sr_in))
    n_out = int(round(x.size * sr_out / sr_in))
    out = np.empty(n_out, dtype=np.float32)
    ratio = sr_in / sr_out
    last = x.size - 1
    for start in range(0, n_out, _BLOCK):
        pos = np.arange(start, min(start + _BLOCK, n_out), dtype=np.float64) * ratio
        i0 = np.minimum(pos.astype(np.int64), last)
        i1 = np.minimum(i0 + 1, last)
        frac = (pos - i0).astype(np.float32)
        out[start : start + pos.size] = x[i0] * (1 - frac) + x[i1] * frac
    return out


def _lowpass(cutoff: float, taps: int = 161, beta: float = 8.0) -> np.ndarray:
    """cutoff is a fraction of the input sample rate (0..0.5)."""
    n = np.arange(taps) - (taps - 1) / 2
    h = 2 * cutoff * np.sinc(2 * cutoff * n) * np.kaiser(taps, beta)
    return (h / h.sum()).astype(np.float32)


def _fir_filter(x: np.ndarray, h: np.ndarray) -> np.ndarray:
    """Zero-phase ("same" length) FIR filtering via FFT overlap-add."""
    n = h.size
    nfft = 1 << int(np.ceil(np.log2(_BLOCK + n - 1)))
    hf = np.fft.rfft(h, nfft)
    out = np.zeros(x.size + n - 1, dtype=np.float32)
    for start in range(0, x.size, _BLOCK):
        seg = x[start : start + _BLOCK]
        y = np.fft.irfft(np.fft.rfft(seg, nfft) * hf, nfft)[: seg.size + n - 1]
        out[start : start + y.size] += y
    delay = (n - 1) // 2
    return out[delay : delay + x.size]


def write_wav(path, samples: np.ndarray, sample_rate: int = TARGET_SR) -> None:
    sf.write(str(path), samples, sample_rate, subtype="PCM_16")
