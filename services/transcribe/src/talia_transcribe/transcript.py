from __future__ import annotations

from dataclasses import dataclass, field


@dataclass(frozen=True)
class Segment:
    start: float
    end: float
    speaker: str
    text: str


@dataclass
class Transcript:
    segments: list[Segment]
    language: str | None = None
    speakers: list[str] = field(default_factory=list)

    def __post_init__(self) -> None:
        if not self.speakers:
            self.speakers = speakers_in_order(self.segments)


def speaker_label(index: int) -> str:
    return f"SPEAKER_{index}"


def speakers_in_order(segments: list[Segment]) -> list[str]:
    return list(dict.fromkeys(s.speaker for s in segments))


def format_text(segments: list[Segment], speakers: list[str]) -> str:
    """Readable transcript: "SPEAKER_n: ..." lines for multi-speaker audio, plain text otherwise."""
    texts = [s for s in segments if s.text.strip()]
    if len(speakers) <= 1:
        return " ".join(s.text.strip() for s in texts)
    lines: list[tuple[str, list[str]]] = []
    for s in texts:
        if lines and lines[-1][0] == s.speaker:
            lines[-1][1].append(s.text.strip())
        else:
            lines.append((s.speaker, [s.text.strip()]))
    return "".join(f"{spk}: {' '.join(parts)}\n" for spk, parts in lines)
