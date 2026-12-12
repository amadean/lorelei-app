//! Jobs: a tiny persisted job runner, and the MP3 export (whole document or one chapter).
//!
//! Export synthesizes every segment (three at a time) and joins the MP3 files byte-wise:
//! MP3 frames concatenate without ffmpeg, so the app never needs an external encoder.
//! Only the first file keeps its ID3v2 tag; the rest have it stripped so the tag does not
//! land in the middle of the stream.
//!
//! Port of `ref-python/server.py`'s export job (`_export_job`), with byte-wise joining.

use crate::engine::{Engine, SegmentEntry};
use crate::segment::Body;
use crate::store::{DocMeta, JobRow, Store};
use futures::StreamExt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const CONCURRENCY: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Working,
    Done,
    Error,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Working => "working",
            JobStatus::Done => "done",
            JobStatus::Error => "error",
        }
    }
}

pub struct Jobs {
    pub store: Arc<Store>,
    pub engine: Arc<Engine>,
}

impl Jobs {
    pub fn new(store: Arc<Store>, engine: Arc<Engine>) -> Arc<Jobs> {
        Arc::new(Jobs { store, engine })
    }

    pub fn job(&self, job_id: &str) -> Option<JobRow> {
        self.store.job(job_id).ok().flatten()
    }

    /// Queue an export and return the job id immediately; the work runs in the background.
    pub fn start_export(self: &Arc<Self>, doc_id: &str, chapter: Option<usize>, voice: Option<String>) -> String {
        let job_id = format!("exp-{}", token_hex(4));
        let _ = self.store.put_job(&job_id, Some(doc_id), "export", JobStatus::Queued.as_str(), "Queued", 0.02, "");
        let me = Arc::clone(self);
        let id = job_id.clone();
        let doc = doc_id.to_string();
        tauri_runtime::spawn(async move {
            let _ = me.run_export(&id, &doc, chapter, voice).await;
        });
        job_id
    }

    /// The whole export: voice every segment in range, then join the files.
    pub async fn run_export(&self, job_id: &str, doc_id: &str, chapter: Option<usize>, voice: Option<String>) -> Result<String, String> {
        let result = self.export_inner(job_id, doc_id, chapter, voice).await;
        if let Err(e) = &result {
            let _ = self.store.put_job(job_id, Some(doc_id), "export", JobStatus::Error.as_str(), &e.chars().take(300).collect::<String>(), 1.0, "");
        }
        result
    }

    async fn export_inner(&self, job_id: &str, doc_id: &str, chapter: Option<usize>, voice: Option<String>) -> Result<String, String> {
        let Some(row) = self.store.doc_row(doc_id).map_err(|e| e.to_string())? else {
            return Err("No such document.".to_string());
        };
        let meta = DocMeta {
            title: row["title"].as_str().unwrap_or("Lorelei").to_string(),
            author: row["author"].as_str().unwrap_or("").to_string(),
            kind: row["kind"].as_str().unwrap_or("").to_string(),
            voice: row["voice"].as_str().unwrap_or("").to_string(),
            ..Default::default()
        };
        let body: Body = self.store.load_body(doc_id).map_err(|e| e.to_string())?.ok_or("No such document.")?;
        let v = voice
            .filter(|v| !v.is_empty())
            .or_else(|| Some(meta.voice.clone()).filter(|v| !v.is_empty()))
            .or_else(|| {
                self.store
                    .settings()
                    .ok()
                    .and_then(|m| m.get("voice").and_then(|v| v.as_str()).map(str::to_string))
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_else(|| crate::store::DEFAULT_VOICE.to_string());
        let speakers = crate::commands::speakers_for_row(&self.store, &row);

        let (lo, hi, label) = match chapter {
            Some(ch) if ch < body.chapters.len() => {
                let lo = body.chapters[ch].seg;
                let hi = if ch + 1 < body.chapters.len() { body.chapters[ch + 1].seg } else { body.segments.len() };
                (lo, hi, format!("{} - {}", meta.title, body.chapters[ch].title))
            }
            _ => (0, body.segments.len(), meta.title.clone()),
        };
        let total = hi.saturating_sub(lo);
        self.store
            .put_job(job_id, Some(doc_id), "export", JobStatus::Working.as_str(), &format!("0 of {total} passages"), 0.05, "")
            .map_err(|e| e.to_string())?;

        let done = std::sync::atomic::AtomicUsize::new(0);
        let store = Arc::clone(&self.store);
        let engine = Arc::clone(&self.engine);
        let body_ref = &body;
        let voice_ref = v.clone();
        let speakers_ref = speakers.as_deref();
        let job = job_id.to_string();
        let doc = doc_id.to_string();
        let entries: Vec<SegmentEntry> = futures::stream::iter(lo..hi)
            .map(|j| {
                let store = Arc::clone(&store);
                let engine = Arc::clone(&engine);
                let job = job.clone();
                let doc = doc.clone();
                let voice = voice_ref.clone();
                let done = &done;
                async move {
                    let e = engine.segment_audio(body_ref, j, &voice, speakers_ref).await;
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let entry = match e {
                        Ok(entry) => entry,
                        Err(err) => SegmentEntry::Error { i: j, status: "error", error: err.message.chars().take(240).collect(), http: err.status },
                    };
                    let _ = store.put_job(
                        &job,
                        Some(&doc),
                        "export",
                        JobStatus::Working.as_str(),
                        &format!("{n} of {total} passages"),
                        0.05 + 0.85 * n as f64 / total.max(1) as f64,
                        "",
                    );
                    entry
                }
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;

        let bad: Vec<&SegmentEntry> = entries.iter().filter(|e| !e.is_ready()).collect();
        if let Some(first) = bad.first() {
            let msg = match first {
                SegmentEntry::Error { error, .. } => error.chars().take(120).collect::<String>(),
                _ => String::new(),
            };
            return Err(format!("{} passages failed: {msg}", bad.len()));
        }
        let files: Vec<PathBuf> = entries.iter().filter_map(|e| e.url()).map(|u| self.store.audio_dir().join(Path::new(u).file_name().unwrap_or_default())).collect();

        self.store
            .put_job(job_id, Some(doc_id), "export", JobStatus::Working.as_str(), "Joining audio", 0.93, "")
            .map_err(|e| e.to_string())?;

        let safe = safe_name(&label);
        let out = self.store.exports_dir().join(format!("{safe}-{}.mp3", &job_id[job_id.len().saturating_sub(6)..]));
        concat_mp3(&files, &out).map_err(|e| format!("Joining audio failed: {e}"))?;
        let result = format!("/exports/{}", out.file_name().unwrap_or_default().to_string_lossy());
        self.store
            .put_job(job_id, Some(doc_id), "export", JobStatus::Done.as_str(), "Ready", 1.0, &result)
            .map_err(|e| e.to_string())?;
        Ok(result)
    }
}

/// `re.sub(r"[^\w\- ]+", "", label)[:80].strip().replace(" ", "_") or "lorelei"`
pub fn safe_name(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == ' ')
        .take(80)
        .collect();
    let cleaned = cleaned.trim().replace(' ', "_");
    if cleaned.is_empty() {
        "lorelei".to_string()
    } else {
        cleaned
    }
}

/// The size in bytes of an ID3v2 tag at the head of `data`, or 0 when there is none.
pub fn id3v2_len(data: &[u8]) -> usize {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return 0;
    }
    let flags = data[5];
    // syncsafe integer: 28 bits in four bytes, high bit of each byte clear
    let size = ((data[6] as usize & 0x7f) << 21)
        | ((data[7] as usize & 0x7f) << 14)
        | ((data[8] as usize & 0x7f) << 7)
        | (data[9] as usize & 0x7f);
    let footer = if flags & 0x10 != 0 { 10 } else { 0 };
    10 + size + footer
}

/// Join MP3 files byte-wise. Frames concatenate, so the result plays as one file; only the
/// first file keeps its ID3v2 tag.
pub fn concat_mp3(files: &[PathBuf], out: &Path) -> std::io::Result<usize> {
    let total_est: usize = files.iter().filter_map(|f| fs::metadata(f).ok().map(|m| m.len() as usize)).sum();
    let mut joined: Vec<u8> = Vec::with_capacity(total_est);
    for (i, f) in files.iter().enumerate() {
        let data = fs::read(f)?;
        let skip = if i == 0 { 0 } else { id3v2_len(&data).min(data.len()) };
        joined.extend_from_slice(&data[skip..]);
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(out, &joined)?;
    Ok(joined.len())
}

fn token_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    crate::store::getrandom(&mut buf);
    hex::encode(buf)
}

/// Spawn a background task. Tokio is always present; Tauri's runtime is used when the app is
/// running, otherwise a current-thread runtime is created for the work.
mod tauri_runtime {
    pub fn spawn<F>(fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(fut);
            return;
        }
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                rt.block_on(fut);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn have(bin: &str) -> bool {
        Command::new(bin).arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
    }

    fn tone(seconds: f64, path: &Path) -> Vec<u8> {
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={seconds}"))
            .args(["-c:a", "libmp3lame", "-b:a", "64k"])
            .arg(path)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        std::fs::read(path).unwrap()
    }

    fn duration(path: &Path) -> f64 {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
            .arg(path)
            .output()
            .expect("ffprobe");
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }

    #[test]
    fn id3v2_header_size_is_read_syncsafe() {
        assert_eq!(id3v2_len(b"not an mp3"), 0);
        let mut tag = vec![b'I', b'D', b'3', 4, 0, 0, 0, 0, 0x02, 0x00];
        tag.extend(std::iter::repeat(0u8).take(256));
        assert_eq!(id3v2_len(&tag), 266);
    }

    #[test]
    fn export_concatenates_mp3_and_durations_add_up() {
        if !have("ffmpeg") || !have("ffprobe") {
            panic!("this test needs ffmpeg and ffprobe (they are installed on the build host)");
        }
        let dir = TempDir::new().unwrap();
        let parts: Vec<PathBuf> = (0..3).map(|i| dir.path().join(format!("p{i}.mp3"))).collect();
        for p in &parts {
            tone(1.0, p);
        }
        let out = dir.path().join("joined.mp3");
        concat_mp3(&parts, &out).unwrap();
        let d = duration(&out);
        assert!((d - 3.0).abs() < 0.25, "joined duration {d}");
    }

    #[test]
    fn export_strips_id3_tags_from_all_but_the_first_file() {
        if !have("ffmpeg") {
            panic!("this test needs ffmpeg");
        }
        let dir = TempDir::new().unwrap();
        let parts: Vec<PathBuf> = (0..3).map(|i| dir.path().join(format!("t{i}.mp3"))).collect();
        for (i, p) in parts.iter().enumerate() {
            let audio = tone(0.5, &dir.path().join(format!("raw{i}.mp3")));
            let mut data = Vec::new();
            if i > 0 {
                // a 64-byte ID3v2.4 tag with a marker we can look for
                let mut tag = vec![b'I', b'D', b'3', 4, 0, 0, 0, 0, 0, 54];
                tag.extend_from_slice(b"TIT2MARKER");
                tag.resize(64, 0);
                data.extend_from_slice(&tag);
            }
            data.extend_from_slice(&audio);
            fs::write(p, data).unwrap();
        }
        let out = dir.path().join("joined.mp3");
        concat_mp3(&parts, &out).unwrap();
        let joined = fs::read(&out).unwrap();
        assert_eq!(&joined[..3], b"ID3"); // the first file's tag survives
        assert_eq!(joined.windows(11).filter(|w| *w == b"TIT2MARKER").count(), 0);
    }

    #[test]
    fn safe_names_are_filesystem_friendly() {
        assert_eq!(safe_name("The Time Machine - Ch 1!"), "The_Time_Machine_-_Ch_1");
        assert_eq!(safe_name("!!!"), "lorelei");
    }
}
