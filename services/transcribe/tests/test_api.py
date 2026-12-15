from __future__ import annotations

import json

import pytest
from fastapi.testclient import TestClient

from talia_transcribe.app import create_app
from talia_transcribe.config import ConfigError, Settings

from .conftest import TOKEN, make_wav


def post(client, headers=None, wav=None, **fields):
    files = {"file": ("meeting.wav", wav if wav is not None else make_wav(1.0, 16_000, 1), "audio/wav")}
    data = {k: str(v) for k, v in fields.items()}
    return client.post("/v1/transcriptions", headers=headers or {}, files=files, data=data)


def test_healthz_needs_no_auth(client):
    r = client.get("/healthz")
    assert r.status_code == 200
    assert r.json() == {"ok": True, "backend": "mock"}


@pytest.mark.parametrize(
    "headers",
    [
        {},
        {"Authorization": "Bearer wrong"},
        {"Authorization": f"Basic {TOKEN}"},
        {"Authorization": TOKEN},
        {"Authorization": f"Bearer {TOKEN}x"},
    ],
)
def test_rejects_missing_or_wrong_token(client, headers):
    r = post(client, headers)
    assert r.status_code == 401
    assert r.headers["www-authenticate"] == "Bearer"
    assert TOKEN not in r.text


def test_accepts_right_token(client, auth):
    assert post(client, auth).status_code == 200


def test_mock_stereo_44k(client, auth):
    r = post(client, auth, wav=make_wav(12.0, 44_100, 2), num_speakers=2, language="en")
    assert r.status_code == 200
    body = r.json()
    assert set(body) == {"id", "backend", "duration_s", "language", "speakers", "segments", "text"}
    assert body["backend"] == "mock"
    assert body["duration_s"] == pytest.approx(12.0, abs=1e-3)
    assert body["language"] == "en"
    assert body["speakers"] == ["SPEAKER_0", "SPEAKER_1"]
    assert [(s["start"], s["end"], s["speaker"]) for s in body["segments"]] == [
        (0.0, 5.0, "SPEAKER_0"),
        (5.0, 10.0, "SPEAKER_1"),
        (10.0, 12.0, "SPEAKER_0"),
    ]
    lines = body["text"].splitlines()
    assert len(lines) == 3 and lines[0].startswith("SPEAKER_0: ") and lines[1].startswith("SPEAKER_1: ")
    assert body["text"].endswith("\n")


def test_mock_mono_16k_single_speaker(client, auth):
    r = post(client, auth, wav=make_wav(7.5, 16_000, 1))
    assert r.status_code == 200
    body = r.json()
    assert body["duration_s"] == pytest.approx(7.5)
    assert body["language"] is None
    assert body["speakers"] == ["SPEAKER_0"]
    assert len(body["segments"]) == 2
    assert "SPEAKER_" not in body["text"]
    assert body["text"] == " ".join(s["text"] for s in body["segments"])


def test_mock_is_deterministic(client, auth):
    wav = make_wav(9.0, 22_050, 2)
    a, b = post(client, auth, wav=wav, num_speakers=3).json(), post(client, auth, wav=wav, num_speakers=3).json()
    assert a["id"] != b["id"]
    assert a["segments"] == b["segments"] and a["text"] == b["text"]


@pytest.mark.parametrize("payload", [b"", b"not a wav file at all" * 100, b"RIFF\x00\x00\x00\x00WAVEjunk"])
def test_garbage_audio_is_400(client, auth, payload):
    r = post(client, auth, wav=payload)
    assert r.status_code == 400


def test_missing_file_is_400(client, auth):
    r = client.post("/v1/transcriptions", headers=auth, data={"num_speakers": "2"})
    assert r.status_code == 400


@pytest.mark.parametrize("value", ["0", "5", "two", "1.5"])
def test_bad_num_speakers_is_400(client, auth, value):
    assert post(client, auth, num_speakers=value).status_code == 400


def test_auth_checked_before_size(auth):
    app = create_app(Settings(api_token=TOKEN, max_upload_bytes=1000))
    with TestClient(app) as c:
        assert post(c, {}, wav=make_wav(1.0, 16_000, 1)).status_code == 401


def test_too_large_is_413(auth):
    app = create_app(Settings(api_token=TOKEN, max_upload_bytes=1000))
    with TestClient(app) as c:
        assert post(c, auth, wav=make_wav(1.0, 16_000, 1)).status_code == 413


def test_too_large_without_content_length_is_413(auth):
    app = create_app(Settings(api_token=TOKEN, max_upload_bytes=1000))
    body = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n"
    body += make_wav(1.0, 16_000, 1) + b"\r\n--b--\r\n"

    def chunks():
        for i in range(0, len(body), 512):
            yield body[i : i + 512]

    with TestClient(app) as c:
        r = c.post(
            "/v1/transcriptions",
            headers={**auth, "Content-Type": "multipart/form-data; boundary=b"},
            content=chunks(),
        )
    assert r.status_code == 413


def test_save_dir_persists_upload_and_transcript(tmp_path, auth):
    app = create_app(Settings(api_token=TOKEN, save_dir=tmp_path / "saved"))
    wav = make_wav(2.0, 16_000, 1)
    with TestClient(app) as c:
        body = post(c, auth, wav=wav).json()
    assert (tmp_path / "saved" / f"{body['id']}.wav").read_bytes() == wav
    assert json.loads((tmp_path / "saved" / f"{body['id']}.json").read_text()) == body


def test_nothing_saved_by_default(client, auth, tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    post(client, auth)
    assert list(tmp_path.iterdir()) == []


def test_settings_require_token():
    with pytest.raises(ConfigError, match="TALIA_API_TOKEN"):
        Settings.from_env({})
    with pytest.raises(ConfigError):
        Settings.from_env({"TALIA_API_TOKEN": "   "})
    s = Settings.from_env({"TALIA_API_TOKEN": "secret-value", "TALIA_MAX_UPLOAD_MB": "2"})
    assert s.max_upload_bytes == 2 * 1024 * 1024 and s.backend == "mock" and s.save_dir is None
    assert "secret-value" not in repr(s)


def test_unknown_backend_is_config_error():
    with pytest.raises(ConfigError, match="unknown TALIA_BACKEND"):
        create_app(Settings(api_token=TOKEN, backend="nope"))


def test_cli_refuses_to_start_without_token(monkeypatch):
    from talia_transcribe import cli

    monkeypatch.delenv("TALIA_API_TOKEN", raising=False)
    with pytest.raises(SystemExit) as exc:
        cli.main([])
    assert "TALIA_API_TOKEN" in str(exc.value)
