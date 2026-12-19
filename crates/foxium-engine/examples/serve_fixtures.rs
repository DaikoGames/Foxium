//! Serves a fixture directory over HTTP for manual checks, with byte ranges so
//! that media playback can seek.
//!
//! ```text
//! cargo run -p foxium-engine --example serve_fixtures -- \
//!     crates/foxium-engine/tests/fixtures/g4-3 8770
//! ```
//!
//! The automated tests use the same server from `tests/support/mod.rs`. This
//! example exists so the same files can be opened in the running application
//! (`G4.3`).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let port: u16 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8770);
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the port");
    println!(
        "serving {} at http://127.0.0.1:{port}/",
        root.display()
    );
    for stream in listener.incoming().flatten() {
        serve(stream, &root);
    }
}

fn serve(mut stream: TcpStream, root: &PathBuf) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut request = String::new();
    if reader.read_line(&mut request).is_err() {
        return;
    }
    let mut range_header = None;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: ") {
                    range_header = Some(value.trim().to_string());
                }
            }
            Err(_) => return,
        }
    }

    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
    let name = path.trim_start_matches('/').split('?').next().unwrap_or("");
    let name = if name.is_empty() { "index.html" } else { name };
    let file = root.join(name);
    let (status, body, content_type, extra) = match std::fs::read(&file) {
        Ok(body) => {
            let content_type = content_type(name);
            match range_header.and_then(|value| parse_range(&value, body.len())) {
                Some((start, end)) => (
                    "206 Partial Content".to_string(),
                    body[start..=end].to_vec(),
                    content_type,
                    format!(
                        "Accept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{}\r\n",
                        body.len()
                    ),
                ),
                None => (
                    "200 OK".to_string(),
                    body,
                    content_type,
                    "Accept-Ranges: bytes\r\n".to_string(),
                ),
            }
        }
        Err(_) => (
            "404 Not Found".to_string(),
            b"missing file".to_vec(),
            "text/plain",
            String::new(),
        ),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn parse_range(value: &str, length: usize) -> Option<(usize, usize)> {
    let rest = value.strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    let start: usize = start.trim().parse().ok()?;
    let end = if end.trim().is_empty() {
        length.saturating_sub(1)
    } else {
        end.trim().parse::<usize>().ok()?.min(length.saturating_sub(1))
    };
    if start > end || start >= length {
        return None;
    }
    Some((start, end))
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" => "text/javascript",
        "woff2" => "font/woff2",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}
