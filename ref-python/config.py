"""Runtime settings, read once from the environment."""
from __future__ import annotations

import os
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]  # .../projects/lorelei


def _env(name: str, default: str = "") -> str:
    return os.environ.get(name, default).strip()


@dataclass(frozen=True)
class Settings:
    data_dir: Path = field(default_factory=lambda: Path(_env("LORELEI_DATA", str(ROOT / "data"))))
    web_dir: Path = field(default_factory=lambda: Path(_env("LORELEI_WEB", str(ROOT / "web"))))
    fish_key: str = field(default_factory=lambda: _env("FISH_API_KEY"))
    fish_base: str = field(default_factory=lambda: _env("FISH_BASE_URL", "https://api.fish.audio").rstrip("/"))
    # Free models only. The first one that answers wins; a 402/404 moves to the next and is remembered.
    free_models: tuple[str, ...] = ("s2.1-pro-free", "s3-pro-free")
    default_voice: str = field(default_factory=lambda: _env("LORELEI_VOICE", "933563129e564b19a115bedd57b7406a"))  # Fish "Sarah"
    workers: int = field(default_factory=lambda: int(_env("LORELEI_WORKERS", "3")))  # Fish free plan allows 5 concurrent
    # Any OpenAI-compatible chat endpoint (OpenAI, OpenRouter, Groq, DeepSeek, a local Ollama/llama.cpp...).
    # Optional: without a key, the language-model features (conversations, Ask, Character Voices,
    # translation, soundscape moods, narrator design) report that they are off; reading aloud works.
    llm_base: str = field(default_factory=lambda: _env("LORELEI_LLM_BASE", "https://api.openai.com/v1").rstrip("/"))
    llm_key: str = field(default_factory=lambda: _env("LORELEI_LLM_KEY"))
    llm_model: str = field(default_factory=lambda: _env("LORELEI_LLM_MODEL", "gpt-4o-mini"))
    # The address people open Lorelei at (used by the Android app, the browser extension and share links).
    public_url: str = field(default_factory=lambda: _env("LORELEI_PUBLIC_URL").rstrip("/"))
    android_package: str = field(default_factory=lambda: _env("LORELEI_ANDROID_PACKAGE", "app.lorelei.reader"))
    segment_chars: int = 420  # target upper bound per synthesis request; keeps first audio fast

    @property
    def db_path(self) -> Path:
        return self.data_dir / "lorelei.db"

    @property
    def docs_dir(self) -> Path:
        return self.data_dir / "docs"

    @property
    def audio_dir(self) -> Path:
        return self.data_dir / "audio"

    @property
    def exports_dir(self) -> Path:
        return self.data_dir / "exports"

    @property
    def downloads_dir(self) -> Path:
        return self.data_dir / "downloads"

    def ensure(self) -> None:
        for d in (self.data_dir, self.docs_dir, self.audio_dir, self.exports_dir, self.downloads_dir):
            d.mkdir(parents=True, exist_ok=True)


settings = Settings()
