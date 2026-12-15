from __future__ import annotations

import logging
import os

from ..audio import Audio
from ..transcript import Segment, Transcript, speaker_label
from .base import ModelBackend

log = logging.getLogger(__name__)


class WhisperBackend(ModelBackend):
    """faster-whisper, single speaker. Good enough on CPU for development and small hosts."""

    name = "whisper"
    extra = "whisper"
    required_modules = ("faster_whisper",)

    def __init__(self) -> None:
        super().__init__()
        self.model_size = os.environ.get("TALIA_WHISPER_MODEL", "base.en")
        self.device = os.environ.get("TALIA_WHISPER_DEVICE", "cpu")
        self.compute_type = os.environ.get("TALIA_WHISPER_COMPUTE_TYPE", "int8")
        self._model = None

    def _load(self) -> None:
        from faster_whisper import WhisperModel

        log.info("loading faster-whisper %s on %s (%s)", self.model_size, self.device, self.compute_type)
        self._model = WhisperModel(self.model_size, device=self.device, compute_type=self.compute_type)

    def _transcribe(
        self, audio: Audio, *, num_speakers: int | None, language: str | None
    ) -> Transcript:
        if self.model_size.endswith(".en"):
            language = "en"
        parts, info = self._model.transcribe(
            audio.samples, language=language, beam_size=5, vad_filter=True
        )
        speaker = speaker_label(0)
        segments = [
            Segment(round(p.start, 3), round(p.end, 3), speaker, p.text.strip())
            for p in parts  # a generator: decoding happens here
            if p.text.strip()
        ]
        return Transcript(segments=segments, language=info.language)
