# Lorelei

**Your books, read aloud in natural voices, with every word highlighted as it's spoken.**

Lorelei is a free app for Android, Windows, Mac and Linux. Add a book, an article or a PDF, press play, and follow along as it reads to you. You can keep listening with the screen off.

## Get it

1. Open the [**latest release**](../../releases/latest) and download the file for your device:
   - **Android:** `…android-arm64.apk`
   - **Windows:** `…x64-setup.exe`
   - **Mac:** `…aarch64.dmg` (Apple chip) or `…x64.dmg` (Intel)
   - **Linux:** `…amd64.AppImage`
2. Open it. Lorelei asks for a free code from Fish Audio, the company whose voices it uses. The app walks you through getting it. It takes about a minute, and there's nothing else to set up.

Your device may warn you the first time, because Lorelei isn't paid into the app stores' signing programs:

- **Android:** allow installing from your browser or Files app.
- **Windows:** More info → Run anyway.
- **Mac:** System Settings → Privacy & Security → Open Anyway.

## What it does

- Reads EPUB books, PDFs, Word files, text and web articles, and printed pages you photograph. You can also paste text.
- Highlights each word as it's spoken. Tap any word to jump there.
- Lets you pick from hundreds of natural voices, at any speed from 0.25× to 4×.
- Keeps reading with the screen off. Next and back on the lock screen move by paragraph.
- Includes a sleep timer, bookmarks, and resumes where you stopped.
- Works offline once a book has been listened to, and can save any book as an MP3.
- Has thousands of free classic books from Project Gutenberg and Standard Ebooks, plus LibriVox audiobooks read by people.
- Highlights and notes, collections, listening stats, an Up next queue, pronunciation fixes and soundscapes.
- With an optional AI key: Ask the book, Character Voices, listening in another language, and two-host conversations.

Your books, progress and code stay on your device. Lorelei only uses Fish Audio's free voices, so it never costs you anything.

## For developers

Lorelei is built with [Tauri 2](https://tauri.app): a Rust core (storage, importers, Fish Audio client, word alignment) with a web interface. Android uses a native Media3 player so reading continues in the background.

```bash
pnpm install
pnpm tauri dev                                   # desktop
pnpm tauri android build --apk --target aarch64  # Android
cd src-tauri && cargo test                       # tests
```

Releases are built by GitHub Actions (`.github/workflows/release.yml`) when a `v*` tag is pushed.

MIT licence. Voices by [Fish Audio](https://fish.audio). Books from [Project Gutenberg](https://www.gutenberg.org). Not affiliated with ElevenLabs or Fish Audio.
