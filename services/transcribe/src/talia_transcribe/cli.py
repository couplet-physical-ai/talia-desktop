from __future__ import annotations

import argparse
import logging
import os
import sys

import uvicorn

from .app import create_app
from .config import ConfigError, Settings


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(prog="talia-transcribe", description="Run the TALIA transcription service.")
    parser.add_argument("--host", default=os.environ.get("TALIA_HOST", "127.0.0.1"))
    parser.add_argument("--port", type=int, default=int(os.environ.get("TALIA_PORT", "8787")))
    parser.add_argument("--log-level", default=os.environ.get("TALIA_LOG_LEVEL", "info"))
    args = parser.parse_args(argv)

    logging.basicConfig(level=args.log_level.upper(), format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    try:
        settings = Settings.from_env()
        app = create_app(settings)
    except ConfigError as e:
        sys.exit(f"talia-transcribe: {e}")
    logging.getLogger("talia_transcribe").info("starting with %r", settings)
    uvicorn.run(app, host=args.host, port=args.port, log_level=args.log_level.lower())


if __name__ == "__main__":
    main()
