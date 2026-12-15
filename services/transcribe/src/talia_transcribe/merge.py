"""Combine ASR word timestamps with diarization turns into speaker-attributed segments.

Pure functions with no ML dependencies, so the logic is unit tested even where the
models that produce the inputs cannot run.
"""

from __future__ import annotations

from bisect import bisect_left
from dataclasses import dataclass

from .transcript import Segment, speaker_label


@dataclass(frozen=True)
class Word:
    start: float
    end: float
    text: str


@dataclass(frozen=True)
class Turn:
    start: float
    end: float
    speaker: str


def limit_speakers(turns: list[Turn], max_speakers: int) -> list[Turn]:
    """Keep only the ``max_speakers`` speakers with the most speaking time.

    Words that fell in a dropped speaker's turns are then attributed to the nearest kept turn.
    """
    totals: dict[str, float] = {}
    for t in turns:
        totals[t.speaker] = totals.get(t.speaker, 0.0) + (t.end - t.start)
    if len(totals) <= max_speakers:
        return list(turns)
    keep = set(sorted(totals, key=lambda s: (-totals[s], s))[:max_speakers])
    return [t for t in turns if t.speaker in keep]


def assign_speakers(words: list[Word], turns: list[Turn]) -> list[str | None]:
    """Speaker for each word: the turn with the most time overlap, else the nearest turn.

    Overlapping turns (crosstalk) are allowed; ties go to the turn that started first.
    Returns None for every word when there are no turns.
    """
    if not turns:
        return [None] * len(words)
    turns = sorted(turns, key=lambda t: (t.start, t.end))
    starts = [t.start for t in turns]
    longest = max(t.end - t.start for t in turns)
    out: list[str | None] = []
    for w in words:
        best, best_overlap = None, 0.0
        # Only turns starting before the word ends, and not so early they must have ended.
        for i in range(bisect_left(starts, w.end) - 1, -1, -1):
            t = turns[i]
            if t.start + longest < w.start:
                break
            overlap = min(w.end, t.end) - max(w.start, t.start)
            if overlap > 0 and overlap >= best_overlap:  # scanning backwards, so >= favours earlier
                best, best_overlap = t, overlap
        if best is None:  # word falls in a diarization gap (or is zero-length)
            mid = (w.start + w.end) / 2
            best = min(turns, key=lambda t: (max(t.start - mid, mid - t.end, 0.0), t.start))
        out.append(best.speaker)
    return out


def merge_words(
    words: list[Word],
    turns: list[Turn],
    *,
    max_gap: float = 1.5,
    max_segment_s: float = 30.0,
) -> list[Segment]:
    """Group consecutive same-speaker words into segments.

    A new segment starts on a speaker change, a pause longer than ``max_gap`` seconds,
    or once a segment reaches ``max_segment_s``. Speakers are relabelled SPEAKER_0..n
    in order of first appearance in the output.
    """
    words = sorted((w for w in words if w.text.strip()), key=lambda w: (w.start, w.end))
    raw = assign_speakers(words, turns)
    labels: dict[str | None, str] = {}
    segments: list[Segment] = []
    cur: list[Word] = []
    cur_spk: str | None = None

    def flush() -> None:
        if cur:
            spk = labels.setdefault(cur_spk, speaker_label(len(labels)))
            text = " ".join(w.text.strip() for w in cur)
            segments.append(Segment(round(cur[0].start, 3), round(cur[-1].end, 3), spk, text))

    for w, spk in zip(words, raw):
        if cur and (
            spk != cur_spk
            or w.start - cur[-1].end > max_gap
            or w.end - cur[0].start > max_segment_s
        ):
            flush()
            cur = []
        if not cur:
            cur_spk = spk
        cur.append(w)
    flush()
    return segments
