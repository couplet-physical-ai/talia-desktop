# TALIA Transcribe

A self-hosted transcription service for TALIA Desktop and other clients. It accepts an audio file and returns a speaker-labelled transcript. The default `mock` backend is deterministic and needs no model downloads; optional Whisper and NeMo backends provide local inference.

## Run locally

```sh
uv sync
export TALIA_API_TOKEN="$(openssl rand -hex 32)"
uv run talia-transcribe
```

The service listens at `http://127.0.0.1:8787`. It refuses to start without `TALIA_API_TOKEN`.

```sh
curl -s http://127.0.0.1:8787/healthz
curl -s http://127.0.0.1:8787/v1/transcriptions \
  -H "Authorization: Bearer $TALIA_API_TOKEN" \
  -F file=@meeting.wav -F num_speakers=2 -F language=en
```

Run the tests with `uv run --locked pytest -q`. Interactive API docs are available at `/docs`.

## Backends

| `TALIA_BACKEND` | Description | Speakers | Install |
| --- | --- | --- | --- |
| `mock` (default) | Deterministic synthetic segments for development and tests. | 1–4 | core |
| `whisper` | [faster-whisper](https://github.com/SYSTRAN/faster-whisper), CPU int8 by default. | 1 | `uv sync --extra whisper` |
| `nemo` | NVIDIA NeMo: Sortformer diarization plus Parakeet TDT ASR. | up to 4 | `uv sync --extra nemo` (GPU recommended) |

The Whisper path is single-speaker and downloads model weights from Hugging Face on first use. The NeMo path is intended for an NVIDIA GPU with about 12 GB of memory. Its NeMo model-loading and inference path should be validated on the target GPU before relying on it; parsing and merge behavior are unit-tested with synthetic inputs.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `TALIA_API_TOKEN` | required | Bearer token required by clients; compared in constant time and never logged. |
| `TALIA_BACKEND` | `mock` | `mock`, `whisper` or `nemo`. |
| `TALIA_MAX_UPLOAD_MB` | `500` | Larger uploads receive HTTP 413. |
| `TALIA_SAVE_DIR` | unset | Optional directory for uploaded audio and JSON transcripts; nothing is stored otherwise. |
| `TALIA_PRELOAD` | unset | Set to `1` to load models at startup. |
| `TALIA_HOST`, `TALIA_PORT`, `TALIA_LOG_LEVEL` | `127.0.0.1`, `8787`, `info` | Listener and logging settings. |
| `TALIA_WHISPER_MODEL` | `base.en` | faster-whisper model name or path. |
| `TALIA_WHISPER_DEVICE`, `TALIA_WHISPER_COMPUTE_TYPE` | `cpu`, `int8` | Whisper execution settings. |
| `TALIA_NEMO_ASR_MODEL` | `nvidia/parakeet-tdt-0.6b-v2` | Parakeet ASR model. |
| `TALIA_NEMO_DIAR_MODEL` | `nvidia/diar_streaming_sortformer_4spk-v2` | Sortformer diarization model. |
| `TALIA_NEMO_DEVICE` | automatic | Device for NeMo inference. |
| `TALIA_NEMO_LOCAL_ATTENTION_AFTER_S` | `600` | Switch Parakeet to local attention for longer audio. |

## Model and dependency licenses

- NVIDIA **Parakeet TDT 0.6B v2** model weights are published under **CC-BY-4.0**. Follow attribution requirements when redistributing outputs or weights.
- NVIDIA **Streaming Sortformer v2** weights use the **NVIDIA Open Model License**. Review that license before redistribution or commercial use.
- The Whisper model weights are published under the **MIT License**; the faster-whisper implementation is a separate project with its own license.
- Installing the `nemo` extra can pull NVIDIA NeMo and CUDA-related packages. Their software and runtime components are subject to their respective NVIDIA license terms; review those terms and the model licenses before use.
- The `whisper` extra and the Docker image use PyAV/FFmpeg components distributed under LGPL terms. See the dependency notices and applicable LGPL terms when redistributing a build.

## API

### `GET /healthz`

Unauthenticated health check, returning a JSON object such as `{"ok": true, "backend": "mock"}`.

### `POST /v1/transcriptions`

Send `multipart/form-data` with `Authorization: Bearer <token>`.

| Field | Description |
| --- | --- |
| `file` | Audio accepted by libsndfile, including WAV, FLAC and OGG. |
| `num_speakers` | Optional integer from 1 to 4. One skips diarization; otherwise this is an upper bound. |
| `language` | Optional language hint, such as `en`. |

A successful response contains an identifier, backend, duration, language, speakers, segments and formatted text. Errors use `{"detail": "..."}` with `401` for a missing or incorrect token, `400` for invalid input, and `413` for an oversized upload.

## Docker

The image supports the mock and Whisper backends; it runs as a non-root user and binds to `0.0.0.0:8787` inside the container.

```sh
docker build -t talia-transcribe .
docker build -t talia-transcribe --build-arg EXTRAS=whisper .
docker run --rm -p 8787:8787 -e TALIA_API_TOKEN=... -e TALIA_BACKEND=whisper talia-transcribe
```

Use HTTPS and a suitable access boundary before making the service reachable outside a trusted local network.
