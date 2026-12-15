from __future__ import annotations

import hmac
import json
import logging
import re
import shutil
import time
import uuid
from collections.abc import Awaitable, Callable
from contextlib import asynccontextmanager
from pathlib import Path

from fastapi import FastAPI, HTTPException, Request
from fastapi.concurrency import run_in_threadpool
from pydantic import BaseModel
from starlette.datastructures import UploadFile

from . import __version__
from .audio import AudioDecodeError, decode
from .backends import Backend, get_backend
from .config import Settings
from .transcript import format_text

log = logging.getLogger("talia_transcribe")

MAX_SPEAKERS = 4


class SegmentOut(BaseModel):
    start: float
    end: float
    speaker: str
    text: str


class TranscriptionOut(BaseModel):
    id: str
    backend: str
    duration_s: float
    language: str | None
    speakers: list[str]
    segments: list[SegmentOut]
    text: str


class _BodyTooLarge(Exception):
    pass


def _limit_body(receive: Callable[[], Awaitable[dict]], limit: int) -> Callable[[], Awaitable[dict]]:
    """Wrap an ASGI receive so a body without (or lying about) Content-Length is still capped."""
    seen = 0

    async def wrapped() -> dict:
        nonlocal seen
        message = await receive()
        if message["type"] == "http.request":
            seen += len(message.get("body", b""))
            if seen > limit:
                raise _BodyTooLarge
        return message

    return wrapped


_UPLOAD_SCHEMA = {
    "requestBody": {
        "required": True,
        "content": {
            "multipart/form-data": {
                "schema": {
                    "type": "object",
                    "required": ["file"],
                    "properties": {
                        "file": {"type": "string", "format": "binary"},
                        "num_speakers": {"type": "integer", "minimum": 1, "maximum": MAX_SPEAKERS},
                        "language": {"type": "string"},
                    },
                }
            }
        },
    }
}


def create_app(settings: Settings | None = None, backend: Backend | None = None) -> FastAPI:
    settings = settings or Settings.from_env()
    backend = backend or get_backend(settings.backend)
    token = settings.api_token.encode()

    @asynccontextmanager
    async def lifespan(_: FastAPI):
        if settings.preload:
            await run_in_threadpool(backend.load)
        yield

    app = FastAPI(title="TALIA Transcribe", version=__version__, lifespan=lifespan)

    def require_token(request: Request) -> None:
        scheme, _, given = request.headers.get("authorization", "").partition(" ")
        if scheme.lower() != "bearer" or not hmac.compare_digest(given.strip().encode(), token):
            raise HTTPException(401, "missing or invalid bearer token", headers={"WWW-Authenticate": "Bearer"})

    @app.get("/healthz")
    def healthz() -> dict:
        return {"ok": True, "backend": backend.name}

    @app.post("/v1/transcriptions", response_model=TranscriptionOut, openapi_extra=_UPLOAD_SCHEMA)
    async def create_transcription(request: Request) -> TranscriptionOut:
        # Parse the body by hand so auth and the size cap run before a large upload is read.
        require_token(request)
        too_large = HTTPException(413, f"upload exceeds {settings.max_upload_bytes} bytes")
        declared = request.headers.get("content-length", "")
        if declared.isdigit() and int(declared) > settings.max_upload_bytes:
            raise too_large
        limited = Request(request.scope, _limit_body(request.receive, settings.max_upload_bytes))
        try:
            form = await limited.form(max_files=1, max_fields=16)
        except _BodyTooLarge:
            raise too_large from None
        try:
            upload = form.get("file")
            if not isinstance(upload, UploadFile):
                raise HTTPException(400, "multipart field 'file' is required")
            num_speakers = _parse_num_speakers(form.get("num_speakers"))
            language = _parse_language(form.get("language"))

            started = time.monotonic()
            try:
                audio = await run_in_threadpool(decode, upload.file)
            except AudioDecodeError as e:
                raise HTTPException(400, str(e)) from None
            transcript = await run_in_threadpool(
                backend.transcribe, audio, num_speakers=num_speakers, language=language
            )
            result = TranscriptionOut(
                id=uuid.uuid4().hex,
                backend=backend.name,
                duration_s=round(audio.duration_s, 3),
                language=transcript.language,
                speakers=transcript.speakers,
                segments=[SegmentOut(**vars(s)) for s in transcript.segments],
                text=format_text(transcript.segments, transcript.speakers),
            )
            log.info(
                "transcription %s: %.1fs audio, %d speakers, %d segments in %.2fs",
                result.id, result.duration_s, len(result.speakers), len(result.segments),
                time.monotonic() - started,
            )
            if settings.save_dir:
                await run_in_threadpool(_save, settings.save_dir, upload, result)
            return result
        finally:
            await form.close()

    return app


def _parse_num_speakers(value: object) -> int | None:
    if value is None or (isinstance(value, str) and not value.strip()):
        return None
    try:
        n = int(str(value).strip())
    except ValueError:
        n = 0
    if not 1 <= n <= MAX_SPEAKERS:
        raise HTTPException(400, f"num_speakers must be an integer from 1 to {MAX_SPEAKERS}")
    return n


def _parse_language(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    return value.strip() or None


def _save(save_dir: Path, upload: UploadFile, result: TranscriptionOut) -> None:
    save_dir.mkdir(parents=True, exist_ok=True)
    suffix = Path(upload.filename or "").suffix.lower()
    if not re.fullmatch(r"\.[a-z0-9]{1,8}", suffix):
        suffix = ".wav"
    upload.file.seek(0)
    with open(save_dir / f"{result.id}{suffix}", "wb") as f:
        shutil.copyfileobj(upload.file, f)
    (save_dir / f"{result.id}.json").write_text(json.dumps(result.model_dump(), indent=2))
