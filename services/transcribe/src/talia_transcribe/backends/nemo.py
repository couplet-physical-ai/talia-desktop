"""NVIDIA NeMo backend: Sortformer diarization + Parakeet TDT ASR with word timestamps.

UNTESTED against real models (written from the NeMo model cards; no GPU on the dev host).
The parsing helpers and the word/speaker merge are pure and unit tested.
"""

from __future__ import annotations

import logging
import os
import tempfile
from collections.abc import Iterable
from pathlib import Path
from typing import Any

from ..audio import Audio, write_wav
from ..merge import Turn, Word, limit_speakers, merge_words
from ..transcript import Transcript
from .base import ModelBackend

log = logging.getLogger(__name__)

DEFAULT_ASR = "nvidia/parakeet-tdt-0.6b-v2"
DEFAULT_DIAR = "nvidia/diar_streaming_sortformer_4spk-v2"
# FastConformer: 10 ms features, 8x subsampling. Only used if NeMo returns frame offsets.
FRAME_S = 0.08
# "Very high latency" streaming config from the diar_streaming_sortformer_4spk-v2 card
# (units: 80 ms frames). Best accuracy; we diarize whole files, so latency is irrelevant.
STREAMING_PARAMS = {
    "chunk_len": 340,
    "chunk_right_context": 40,
    "fifo_len": 40,
    "spkcache_update_period": 300,
    "spkcache_len": 188,
}


class NemoBackend(ModelBackend):
    name = "nemo"
    extra = "nemo"
    required_modules = ("nemo", "torch")

    def __init__(self) -> None:
        super().__init__()
        self.asr_name = os.environ.get("TALIA_NEMO_ASR_MODEL", DEFAULT_ASR)
        self.diar_name = os.environ.get("TALIA_NEMO_DIAR_MODEL", DEFAULT_DIAR)
        self.device = os.environ.get("TALIA_NEMO_DEVICE", "")
        # Full attention is O(T^2) in memory; switch Parakeet to local attention for long files.
        self.local_attention_after_s = float(os.environ.get("TALIA_NEMO_LOCAL_ATTENTION_AFTER_S", "600"))
        self._asr: Any = None
        self._diar: Any = None
        self._local_attention = False

    def _load(self) -> None:
        import torch
        from nemo.collections.asr.models import ASRModel, SortformerEncLabelModel

        device = torch.device(self.device or ("cuda" if torch.cuda.is_available() else "cpu"))
        log.info("loading %s and %s on %s", self.asr_name, self.diar_name, device)
        self._asr = ASRModel.from_pretrained(model_name=self.asr_name, map_location=device)
        self._asr.eval()
        self._diar = SortformerEncLabelModel.from_pretrained(self.diar_name, map_location=device)
        self._diar.eval()
        if "streaming" in self.diar_name:
            mods = self._diar.sortformer_modules
            for key, value in STREAMING_PARAMS.items():
                setattr(mods, key, value)
            if hasattr(mods, "_check_streaming_parameters"):
                mods._check_streaming_parameters()

    def _transcribe(
        self, audio: Audio, *, num_speakers: int | None, language: str | None
    ) -> Transcript:
        import torch

        # Both models take file paths on every NeMo version; numpy input support varies.
        with tempfile.TemporaryDirectory(prefix="talia-") as tmp, torch.inference_mode():
            path = str(Path(tmp) / "audio.wav")
            write_wav(path, audio.samples, audio.sample_rate)
            words = self._words(path, audio.duration_s)
            turns = [] if num_speakers == 1 else self._turns(path)
        if num_speakers:
            turns = limit_speakers(turns, num_speakers)
        segments = merge_words(words, turns)
        if "parakeet-tdt-0.6b-v2" in self.asr_name:
            language = "en"  # English-only model
        return Transcript(segments=segments, language=language)

    def _words(self, path: str, duration_s: float) -> list[Word]:
        self._set_local_attention(duration_s > self.local_attention_after_s)
        out = self._asr.transcribe([path], batch_size=1, timestamps=True)
        if isinstance(out, tuple):  # some versions return (best_hyps, all_hyps)
            out = out[0]
        hyp = out[0]
        stamps = getattr(hyp, "timestamp", None) or getattr(hyp, "timestep", None) or {}
        return parse_words(stamps.get("word", []))

    def _turns(self, path: str) -> list[Turn]:
        out = self._diar.diarize(audio=[path], batch_size=1)
        if isinstance(out, tuple):  # (segments, probs) when tensor outputs are requested
            out = out[0]
        return [parse_turn(s) for s in out[0]]

    def _set_local_attention(self, enabled: bool) -> None:
        if enabled == self._local_attention:
            return
        if enabled:
            log.info("long audio: switching ASR to local attention")
            self._asr.change_attention_model(
                self_attention_model="rel_pos_local_attn", att_context_size=[256, 256]
            )
            self._asr.change_subsampling_conv_chunking_factor(1)  # 1 = auto
        else:
            self._asr.change_attention_model(self_attention_model="rel_pos", att_context_size=[-1, -1])
        self._local_attention = enabled


def parse_words(entries: Iterable[dict], frame_s: float = FRAME_S) -> list[Word]:
    """NeMo word timestamps -> Words. Accepts seconds ('start'/'end') or frame offsets."""
    words = []
    for e in entries:
        text = str(e.get("word") or e.get("text") or "").strip()
        if not text:
            continue
        if "start" in e and "end" in e:
            start, end = float(e["start"]), float(e["end"])
        else:
            start, end = float(e["start_offset"]) * frame_s, float(e["end_offset"]) * frame_s
        words.append(Word(start, max(start, end), text))
    return words


def parse_turn(item: Any) -> Turn:
    """Sortformer emits 'begin_seconds end_seconds speaker_index' (string or sequence)."""
    parts = item.replace(",", " ").split() if isinstance(item, str) else list(item)
    if len(parts) < 3:
        raise ValueError(f"unexpected diarization segment: {item!r}")
    start, end, speaker = float(parts[0]), float(parts[1]), str(parts[2]).strip()
    if speaker.isdigit():
        speaker = f"speaker_{speaker}"
    return Turn(start, end, speaker)
