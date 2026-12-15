# CPU image for the mock and whisper backends. The nemo backend needs a CUDA base image.
FROM python:3.12-slim

COPY --from=ghcr.io/astral-sh/uv:0.8 /uv /usr/local/bin/uv

# EXTRAS="" (mock only) or "whisper"
ARG EXTRAS=""
ENV UV_COMPILE_BYTECODE=1 \
    UV_LINK_MODE=copy \
    UV_PYTHON_DOWNLOADS=never \
    PATH="/app/.venv/bin:$PATH" \
    TALIA_HOST=0.0.0.0 \
    TALIA_PORT=8787 \
    HF_HOME=/home/talia/.cache/huggingface

WORKDIR /app
COPY pyproject.toml uv.lock README.md ./
RUN uv sync --locked --no-dev --no-install-project ${EXTRAS:+--extra $EXTRAS}
COPY src ./src
RUN uv sync --locked --no-dev ${EXTRAS:+--extra $EXTRAS}

RUN useradd --create-home --uid 10001 talia
USER talia

EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD python -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8787/healthz', timeout=4)"
CMD ["talia-transcribe"]
