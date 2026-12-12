//! A tiny loopback file server for audio.
//!
//! Why this exists: WebKitGTK's media pipeline deadlocks reading MP3s from a custom
//! `asset://` scheme (the element stays in `loading` and the web process stops answering).
//! GStreamer speaks HTTP natively, so the app serves its own audio from `127.0.0.1` on a
//! random port, behind a random path token. Nothing leaves the machine: the listener binds
//! loopback only, and the token keeps other local processes from guessing the URLs.
//!
//! Covers and exported MP3s still go through the asset protocol; only playback needs this.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_CONNS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

pub struct MediaServer {
    /// `http://127.0.0.1:<port>/a/<token>`
    pub base: String,
}

/// The secret path segment. Must be unguessable on every platform: an all-zero token (what
/// a failed /dev/urandom read used to give on Windows) would let any local process fetch audio.
fn token() -> String {
    let mut buf = [0u8; 12];
    crate::store::getrandom(&mut buf);
    hex::encode(buf)
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "mp3" => "audio/mpeg",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// A feature plugin's folder name: lower-case letters, digits, `_` and `-`, at most 32 chars.
pub fn safe_feature(name: &str) -> Option<&str> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    ok.then_some(name)
}

/// Reject anything that is not a plain file name in the folder we meant to serve.
fn safe_name(name: &str) -> Option<&str> {
    if name.is_empty() || name.len() > 128 {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.starts_with('.') {
        return None;
    }
    Some(name)
}

impl MediaServer {
    /// Start serving `audio_dir` on a random loopback port.
    pub fn start(audio_dir: PathBuf) -> std::io::Result<MediaServer> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let token = token();
        let base = format!("http://127.0.0.1:{port}/a/{token}");
        let prefix = format!("/a/{token}/");
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new()
            .name("lorelei-media".into())
            .spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    if active.load(Ordering::Relaxed) >= MAX_CONNS {
                        let _ = respond(&mut stream, 503, "text/plain", b"busy", None);
                        continue;
                    }
                    let dir = audio_dir.clone();
                    let prefix = prefix.clone();
                    let conn_active = Arc::clone(&active);
                    active.fetch_add(1, Ordering::Relaxed);
                    let res = std::thread::Builder::new()
                        .name("lorelei-media-conn".into())
                        .spawn(move || {
                            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                            let _ = serve(stream, &dir, &prefix);
                            conn_active.fetch_sub(1, Ordering::Relaxed);
                        });
                    if res.is_err() {
                        active.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            })?;
        Ok(MediaServer { base })
    }
}

fn serve(mut stream: TcpStream, dir: &Path, prefix: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut range: Option<(u64, Option<u64>)> = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if lower.starts_with("range:") {
            let value = header[6..].trim();
            if let Some(spec) = value.strip_prefix("bytes=") {
                let spec = spec.split(',').next().unwrap_or("");
                let mut it = spec.splitn(2, '-');
                let start = it.next().unwrap_or("").trim().parse::<u64>().ok();
                let end = it.next().unwrap_or("").trim().parse::<u64>().ok();
                if let Some(start) = start {
                    range = Some((start, end));
                }
            }
        }
    }

    if method != "GET" && method != "HEAD" {
        return respond(&mut stream, 405, "text/plain", b"method not allowed", Some("Allow: GET, HEAD\r\n"));
    }

    let path_part = target.split('?').next().unwrap_or("");
    #[cfg(debug_assertions)]
    eprintln!("media: {method} {path_part} range={range:?}");
    let Some(rest) = path_part.strip_prefix(prefix) else {
        return respond(&mut stream, 404, "text/plain", b"not found", None);
    };
    // `<name>` is the book audio in `dir`; `f/<feature>/<name>` is a feature plugin's own
    // audio in `<data>/features/<feature>/` (dir's parent is the data dir).
    let (folder, raw_name) = match rest.strip_prefix("f/").and_then(|r| r.split_once('/')) {
        Some((feature, name)) => match (safe_feature(feature), dir.parent()) {
            (Some(feature), Some(data)) => (data.join("features").join(feature), name),
            _ => return respond(&mut stream, 404, "text/plain", b"not found", None),
        },
        None => (dir.to_path_buf(), rest),
    };
    let Some(name) = safe_name(raw_name) else {
        return respond(&mut stream, 404, "text/plain", b"not found", None);
    };
    let path = folder.join(name);
    let (Ok(canon_folder), Ok(canon_path)) = (folder.canonicalize(), path.canonicalize()) else {
        return respond(&mut stream, 404, "text/plain", b"not found", None);
    };
    if !canon_path.starts_with(&canon_folder) || !canon_path.is_file() {
        return respond(&mut stream, 404, "text/plain", b"not found", None);
    }
    let Ok(mut file) = File::open(&canon_path) else {
        return respond(&mut stream, 404, "text/plain", b"not found", None);
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);

    if method == "HEAD" {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nCache-Control: public, max-age=31536000, immutable\r\nConnection: close\r\n\r\n",
            content_type(name)
        );
        return stream.write_all(head.as_bytes());
    }

    if let Some((start, end)) = range {
        let end = end.unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1));
        if start >= len || start > end {
            let head = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return stream.write_all(head.as_bytes());
        }
        let count = end - start + 1;
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nContent-Length: {count}\r\nContent-Range: bytes {start}-{end}/{len}\r\nAccept-Ranges: bytes\r\nCache-Control: public, max-age=31536000, immutable\r\nConnection: close\r\n\r\n",
            content_type(name)
        );
        stream.write_all(head.as_bytes())?;
        file.seek(SeekFrom::Start(start))?;
        let mut body = file.take(count);
        std::io::copy(&mut body, &mut stream)?;
        return Ok(());
    }

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nCache-Control: public, max-age=31536000, immutable\r\nConnection: close\r\n\r\n",
        content_type(name)
    );
    stream.write_all(head.as_bytes())?;
    std::io::copy(&mut file, &mut stream)?;
    Ok(())
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &[u8], extra: Option<&str>) -> std::io::Result<()> {
    let reason = match status {
        404 => "Not Found",
        400 => "Bad Request",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
        body.len(),
        extra.unwrap_or("")
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn get(base: &str, path: &str, range: Option<&str>) -> (u16, Vec<u8>) {
        let url = format!("{base}{path}");
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).unwrap();
        let mut req = format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        if let Some(r) = range {
            req.push_str(&format!("Range: {r}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&buf[..split]).to_string();
        let status = head.split_whitespace().nth(1).unwrap_or("0").parse().unwrap();
        (status, buf[split..].to_vec())
    }

    #[test]
    fn serves_a_file_and_a_byte_range() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.mp3"), b"0123456789").unwrap();
        let server = MediaServer::start(dir.path().to_path_buf()).unwrap();
        let (status, body) = get(&server.base, "/a.mp3", None);
        assert_eq!(status, 200);
        assert_eq!(body, b"0123456789");
        let (status, body) = get(&server.base, "/a.mp3", Some("bytes=2-4"));
        assert_eq!(status, 206);
        assert_eq!(body, b"234");
        // a name that tries to leave the folder is not served
        let (status, _) = get(&server.base, "/..%2fetc/passwd", None);
        assert_eq!(status, 404);
        let (status, _) = get(&server.base, "/missing.mp3", None);
        assert_eq!(status, 404);
    }

    #[test]
    fn feature_files_are_served_from_their_own_folder_only() {
        // data/audio is the served folder; data/features/<name>/ holds plugin files.
        let data = tempfile::TempDir::new().unwrap();
        let audio = data.path().join("audio");
        std::fs::create_dir(&audio).unwrap();
        std::fs::create_dir_all(data.path().join("features/ask")).unwrap();
        std::fs::write(data.path().join("features/ask/answer.mp3"), b"spoken").unwrap();
        std::fs::write(data.path().join("secrets.json"), b"SECRET-KEY").unwrap();
        std::fs::write(data.path().join("lorelei.db"), b"SECRET-DB").unwrap();
        let server = MediaServer::start(audio).unwrap();

        let (status, body) = get(&server.base, "/f/ask/answer.mp3", None);
        assert_eq!((status, body.as_slice()), (200, b"spoken".as_slice()));
        let attempts = [
            "/f/../secrets.json", "/f/ask/../../secrets.json", "/f/ask/..%2f..%2fsecrets.json", "/f/..%2f/lorelei.db",
            "/f/ASK/answer.mp3", "/f/a.b/answer.mp3", "/f//answer.mp3", "/f/ask", "/f/ask/", "/f/ask/.hidden",
            "/f/x/../../lorelei.db", "/f/features/ask/answer.mp3", "/f/ask/sub/answer.mp3",
        ];
        for path in attempts {
            let (status, body) = get(&server.base, path, None);
            assert_ne!(status, 200, "{path} answered 200");
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("SECRET"), "{path} leaked a file outside the feature folder");
        }
    }

    #[test]
    fn tokens_are_random_and_never_blank() {
        let tokens: std::collections::HashSet<String> = (0..64).map(|_| token()).collect();
        assert_eq!(tokens.len(), 64, "tokens repeat");
        assert!(tokens.iter().all(|t| t.len() == 24 && t != &"0".repeat(24)), "a blank or short token");
    }

    #[test]
    fn nothing_outside_the_folder_or_without_the_token_is_ever_served() {
        // A secret file next to the served folder: no request shape may reach it.
        let root = tempfile::TempDir::new().unwrap();
        let audio = root.path().join("audio");
        std::fs::create_dir(&audio).unwrap();
        std::fs::write(audio.join("ok.mp3"), b"fine").unwrap();
        std::fs::write(root.path().join("secrets.json"), b"SECRET-KEY").unwrap();
        let server = MediaServer::start(audio).unwrap();
        let attempts = [
            "/../secrets.json", "/..%2fsecrets.json", "/%2e%2e/secrets.json", "/..\\secrets.json",
            "//secrets.json", "/.secrets.json", "/sub/../../secrets.json", "/....//secrets.json",
            "/%2e%2e%2fsecrets.json", "/ok.mp3/../../secrets.json",
        ];
        for path in attempts {
            let (status, body) = get(&server.base, path, None);
            assert_ne!(status, 200, "{path} answered 200");
            assert!(!String::from_utf8_lossy(&body).contains("SECRET"), "{path} leaked the file");
        }
        // Without the random token the server answers nothing, even for a real file.
        let port_only = server.base.rsplit_once("/a/").unwrap().0.to_string();
        for path in ["/a/ok.mp3", "/ok.mp3", "/a/wrongtoken/ok.mp3"] {
            let (status, _) = get(&port_only, path, None);
            assert_eq!(status, 404, "{path} without the token");
        }
        // The real file still works, so the test is not passing by refusing everything.
        let (status, body) = get(&server.base, "/ok.mp3", None);
        assert_eq!((status, body.as_slice()), (200, b"fine".as_slice()));
    }
}
