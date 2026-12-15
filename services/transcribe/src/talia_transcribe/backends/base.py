from __future__ import annotations

import importlib.util
import threading
from abc import ABC, abstractmethod

from ..audio import Audio
from ..config import ConfigError
from ..transcript import Transcript


class Backend(ABC):
    name: str

    @abstractmethod
    def transcribe(
        self, audio: Audio, *, num_speakers: int | None = None, language: str | None = None
    ) -> Transcript: ...

    def load(self) -> None:
        """Load models ahead of the first request. No-op for backends without models."""


class ModelBackend(Backend):
    """Loads its models once, lazily, and runs one inference at a time."""

    extra: str
    required_modules: tuple[str, ...] = ()

    def __init__(self) -> None:
        missing = [m for m in self.required_modules if importlib.util.find_spec(m) is None]
        if missing:
            raise ConfigError(
                f"TALIA_BACKEND={self.name} needs {', '.join(missing)}; "
                f"install with `uv sync --extra {self.extra}`"
            )
        self._load_lock = threading.Lock()
        self._run_lock = threading.Lock()
        self._loaded = False

    def load(self) -> None:
        with self._load_lock:
            if not self._loaded:
                self._load()
                self._loaded = True

    def transcribe(
        self, audio: Audio, *, num_speakers: int | None = None, language: str | None = None
    ) -> Transcript:
        self.load()
        with self._run_lock:
            return self._transcribe(audio, num_speakers=num_speakers, language=language)

    @abstractmethod
    def _load(self) -> None: ...

    @abstractmethod
    def _transcribe(
        self, audio: Audio, *, num_speakers: int | None, language: str | None
    ) -> Transcript: ...
