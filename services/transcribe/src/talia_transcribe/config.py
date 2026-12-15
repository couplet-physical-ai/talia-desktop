from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path


class ConfigError(Exception):
    pass


@dataclass(frozen=True)
class Settings:
    api_token: str
    backend: str = "mock"
    max_upload_bytes: int = 500 * 1024 * 1024
    save_dir: Path | None = None
    preload: bool = False

    def __repr__(self) -> str:  # keep the token out of logs and tracebacks
        return (
            f"Settings(backend={self.backend!r}, max_upload_bytes={self.max_upload_bytes}, "
            f"save_dir={self.save_dir!r}, preload={self.preload})"
        )

    @classmethod
    def from_env(cls, env: dict[str, str] | None = None) -> Settings:
        env = os.environ if env is None else env
        token = env.get("TALIA_API_TOKEN", "").strip()
        if not token:
            raise ConfigError(
                "TALIA_API_TOKEN is not set. The service refuses to start without an API token; "
                "set TALIA_API_TOKEN to a long random secret (e.g. `openssl rand -hex 32`)."
            )
        try:
            max_mb = float(env.get("TALIA_MAX_UPLOAD_MB", "500"))
        except ValueError as e:
            raise ConfigError("TALIA_MAX_UPLOAD_MB must be a number") from e
        if max_mb <= 0:
            raise ConfigError("TALIA_MAX_UPLOAD_MB must be positive")
        save_dir = env.get("TALIA_SAVE_DIR", "").strip()
        return cls(
            api_token=token,
            backend=env.get("TALIA_BACKEND", "mock").strip().lower() or "mock",
            max_upload_bytes=int(max_mb * 1024 * 1024),
            save_dir=Path(save_dir) if save_dir else None,
            preload=env.get("TALIA_PRELOAD", "").strip().lower() in {"1", "true", "yes"},
        )
