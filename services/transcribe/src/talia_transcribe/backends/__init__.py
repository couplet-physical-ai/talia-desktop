from __future__ import annotations

from ..config import ConfigError
from .base import Backend

BACKENDS = ("mock", "whisper", "nemo")


def get_backend(name: str) -> Backend:
    if name == "mock":
        from .mock import MockBackend

        return MockBackend()
    if name == "whisper":
        from .whisper import WhisperBackend

        return WhisperBackend()
    if name == "nemo":
        from .nemo import NemoBackend

        return NemoBackend()
    raise ConfigError(f"unknown TALIA_BACKEND {name!r}; expected one of {', '.join(BACKENDS)}")


__all__ = ["BACKENDS", "Backend", "get_backend"]
