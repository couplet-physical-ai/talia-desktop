from __future__ import annotations

import io

import numpy as np
import pytest

from talia_transcribe.audio import AudioDecodeError, decode, resample, resample_numpy

from .conftest import make_wav


def peak_hz(x: np.ndarray, sr: int) -> float:
    spectrum = np.abs(np.fft.rfft(x * np.hanning(x.size)))
    return np.fft.rfftfreq(x.size, 1 / sr)[spectrum.argmax()]


@pytest.mark.parametrize("sr,channels", [(44_100, 2), (48_000, 1), (16_000, 1), (8_000, 2)])
def test_decode_to_16k_mono(sr, channels):
    audio = decode(io.BytesIO(make_wav(2.0, sr, channels, freq=1000.0)))
    assert audio.sample_rate == 16_000
    assert audio.source_sample_rate == sr and audio.source_channels == channels
    assert audio.samples.dtype == np.float32 and audio.samples.ndim == 1
    assert audio.duration_s == pytest.approx(2.0)
    assert audio.samples.size == pytest.approx(32_000, abs=2)
    assert peak_hz(audio.samples, 16_000) == pytest.approx(1000.0, abs=5)


def test_decode_garbage():
    with pytest.raises(AudioDecodeError):
        decode(io.BytesIO(b"definitely not audio"))


@pytest.mark.parametrize("impl", [resample, resample_numpy])
def test_resample_preserves_tone_and_rejects_alias(impl):
    sr = 44_100
    t = np.arange(sr * 2) / sr
    passband = impl(np.sin(2 * np.pi * 3000 * t).astype(np.float32), sr, 16_000)
    assert peak_hz(passband, 16_000) == pytest.approx(3000, abs=5)
    assert np.sqrt(np.mean(passband[1000:-1000] ** 2)) == pytest.approx(np.sqrt(0.5), rel=0.05)
    # 12 kHz is above the new Nyquist; without filtering it would alias to 4 kHz at full level.
    alias = impl(np.sin(2 * np.pi * 12_000 * t).astype(np.float32), sr, 16_000)
    assert np.sqrt(np.mean(alias[1000:-1000] ** 2)) < 0.01
