from __future__ import annotations

import math

from ..audio import Audio
from ..transcript import Segment, Transcript, speaker_label
from .base import Backend

SEGMENT_S = 5.0


class MockBackend(Backend):
    """Deterministic fake transcript: one segment per ~5 s, speakers in rotation."""

    name = "mock"

    def transcribe(
        self, audio: Audio, *, num_speakers: int | None = None, language: str | None = None
    ) -> Transcript:
        n_speakers = num_speakers or 1
        duration = audio.duration_s
        segments = []
        for i in range(max(1, math.ceil(duration / SEGMENT_S))):
            start = i * SEGMENT_S
            end = min(start + SEGMENT_S, duration)
            segments.append(
                Segment(
                    start=round(start, 3),
                    end=round(end, 3),
                    speaker=speaker_label(i % n_speakers),
                    text=f"Mock segment {i + 1} from {start:.1f}s to {end:.1f}s.",
                )
            )
        return Transcript(segments=segments, language=language)
