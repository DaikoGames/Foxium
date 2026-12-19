//! The download worker: one thread per download, one message stream per job.
//!
//! Servo 0.8 exposes no download API to an embedder, so the browser fetches the
//! file itself with `ureq` and `rustls`. The worker is deliberately dumb: it
//! knows a URL, a target path and a cancel flag, and it reports what really
//! happened. The UI owns the record, the progress bar and the record file; this
//! module owns the bytes on disk.
//!
//! A download that fails or is cancelled leaves **no file**. A half file with
//! the final name would look complete to the user and to the next download of
//! the same name.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_channel::Sender;
use url::Url;

/// Read size. 64 KiB keeps the progress stream lively without flooding it.
const CHUNK: usize = 64 * 1024;

/// One step of a download, tagged with the record id by [`start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// The size from `Content-Length`, once. `None` means the server did not
    /// say, so the UI must not invent a percentage.
    Total(Option<u64>),
    /// Absolute bytes written so far.
    Received(u64),
    Done,
    Cancelled,
    /// A sentence for the user, never a silent stop.
    Failed(String),
}

/// Only `http` and `https` can be downloaded.
pub fn check_url(url: &str) -> Result<(), String> {
    let parsed = Url::parse(url.trim()).map_err(|_| "that is not a valid address".to_string())?;
    match parsed.scheme() {
        "http" | "https" if parsed.host_str().is_some_and(|host| !host.is_empty()) => Ok(()),
        "http" | "https" => Err("that address has no host".to_string()),
        _ => Err("only http and https downloads are supported".to_string()),
    }
}

/// Downloads `url` into `path` on a worker thread.
///
/// `cancel` is polled between chunks. Progress goes to `sender` tagged with
/// `id`; if the receiver is gone the worker stops quietly. This function never
/// panics: every failure becomes a [`Progress::Failed`] message.
pub fn start(
    id: u64,
    url: String,
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    sender: Sender<(u64, Progress)>,
) {
    let worker_sender = sender.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("foxium-download-{id}"))
        .spawn(move || run(id, &url, &path, &cancel, &worker_sender));

    if let Err(error) = spawned {
        let _ = sender.send_blocking((
            id,
            Progress::Failed(format!("the download thread did not start: {error}")),
        ));
    }
}

fn run(id: u64, url: &str, path: &PathBuf, cancel: &Arc<AtomicBool>, sender: &Sender<(u64, Progress)>) {
    let send = |progress: Progress| sender.send_blocking((id, progress)).is_ok();

    if let Err(reason) = check_url(url) {
        send(Progress::Failed(reason));
        return;
    }

    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            send(Progress::Failed(format!(
                "cannot create the download folder: {error}"
            )));
            return;
        }
    }

    let mut file = match std::fs::File::create(path) {
        Ok(file) => file,
        Err(error) => {
            send(Progress::Failed(format!(
                "cannot write to {}: {error}",
                path.display()
            )));
            return;
        }
    };

    let mut response = match ureq::get(url).call() {
        Ok(response) => response,
        Err(error) => {
            let _ = std::fs::remove_file(path);
            send(Progress::Failed(describe(error)));
            return;
        }
    };

    let status = response.status().as_u16();
    if status != 200 && status != 206 {
        let _ = std::fs::remove_file(path);
        send(Progress::Failed(format!(
            "HTTP {status} {}",
            reason_phrase(status)
        )));
        return;
    }

    let total = response.body().content_length();
    if !send(Progress::Total(total)) {
        // Nobody is listening any more: do not keep a file behind.
        let _ = std::fs::remove_file(path);
        return;
    }

    let mut reader = response.body_mut().as_reader();
    let mut buffer = vec![0u8; CHUNK];
    let mut received: u64 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(path);
            send(Progress::Cancelled);
            return;
        }

        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if let Err(error) = file.write_all(&buffer[..count]) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    send(Progress::Failed(format!("cannot write the file: {error}")));
                    return;
                }
                received += count as u64;
                if !send(Progress::Received(received)) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return;
                }
            }
            Err(error) => {
                drop(file);
                let _ = std::fs::remove_file(path);
                send(Progress::Failed(format!("the connection broke: {error}")));
                return;
            }
        }
    }

    if let Err(error) = file.flush().and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        send(Progress::Failed(format!("cannot finish the file: {error}")));
        return;
    }

    if let Some(total) = total {
        if received != total {
            drop(file);
            let _ = std::fs::remove_file(path);
            send(Progress::Failed(format!(
                "the server sent {received} of {total} bytes"
            )));
            return;
        }
    }

    send(Progress::Done);
}

/// Turns a ureq error into a sentence, and never a bare "error".
fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!("HTTP {code} {}", reason_phrase(code)),
        ureq::Error::HostNotFound => "the host was not found".to_string(),
        ureq::Error::BadUri(reason) => format!("that address cannot be fetched: {reason}"),
        ureq::Error::Io(error) => format!("the connection failed: {error}"),
        ureq::Error::Timeout(kind) => format!("the download timed out ({kind:?})"),
        ureq::Error::Tls(reason) => format!("the secure connection failed: {reason}"),
        ureq::Error::ConnectionFailed => "the connection failed".to_string(),
        ureq::Error::TooManyRedirects => "too many redirects".to_string(),
        other => format!("the download failed: {other}"),
    }
}

/// HTTP reason phrases for the status codes a user can meet.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        410 => "Gone",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    /// How long a test may wait for a message.
    const WAIT: Duration = Duration::from_secs(10);

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "foxium-download-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    /// A server that answers one request. `body` is written in `slow` chunks
    /// when `slow` is set, so a test can cancel in the middle.
    fn serve(response_head: &'static str, body: Vec<u8>, slow: bool) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let url = format!("http://127.0.0.1:{port}/file.bin");

        let handle = std::thread::spawn(move || {
            let (stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            // Read the request head so the client has finished sending.
            while reader.read_line(&mut line).is_ok() && !line.ends_with("\r\n\r\n") {
                if line.trim().is_empty() {
                    break;
                }
                line.clear();
            }
            let mut stream = stream;
            let _ = stream.write_all(response_head.as_bytes());
            if slow {
                for chunk in body.chunks(4096) {
                    if stream.write_all(chunk).is_err() {
                        return;
                    }
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                let _ = stream.write_all(&body);
            }
            let _ = stream.flush();
        });

        (url, handle)
    }

    /// Waits for the next message for `id`, and fails instead of hanging.
    fn next(receiver: &async_channel::Receiver<(u64, Progress)>, id: u64) -> Progress {
        let deadline = Instant::now() + WAIT;
        loop {
            match receiver.try_recv() {
                Ok((tag, progress)) => {
                    assert_eq!(tag, id, "a message for another download arrived");
                    return progress;
                }
                Err(async_channel::TryRecvError::Empty) => {
                    if Instant::now() > deadline {
                        panic!("no message within {WAIT:?}");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(async_channel::TryRecvError::Closed) => {
                    panic!("the worker closed the channel without a result")
                }
            }
        }
    }

    /// Reads messages until the download stops.
    fn until_final(receiver: &async_channel::Receiver<(u64, Progress)>, id: u64) -> Vec<Progress> {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            let progress = next(receiver, id);
            let finished = matches!(
                progress,
                Progress::Done | Progress::Failed(_) | Progress::Cancelled
            );
            seen.push(progress);
            if finished {
                return seen;
            }
        }
        panic!("the download did not finish within {WAIT:?}: {seen:?}");
    }

    #[test]
    fn a_plain_download_writes_exactly_the_bytes_it_received() {
        let body = b"foxium download body".to_vec();
        let (url, server) = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n",
            body.clone(),
            false,
        );

        let root = scratch("plain");
        std::fs::create_dir_all(&root).expect("dir");
        let path = root.join("file.bin");

        let (sender, receiver) = async_channel::bounded(64);
        start(7, url, path.clone(), Arc::new(AtomicBool::new(false)), sender);

        let messages = until_final(&receiver, 7);
        assert_eq!(messages.first(), Some(&Progress::Total(Some(20))));
        assert!(
            messages
                .iter()
                .any(|progress| matches!(progress, Progress::Received(count) if *count == 20)),
            "progress reached the full size: {messages:?}"
        );
        assert_eq!(messages.last(), Some(&Progress::Done));
        assert_eq!(std::fs::read(&path).expect("file reads"), body);

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_file_reports_the_status_and_leaves_nothing() {
        let (url, server) = serve(
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            Vec::new(),
            false,
        );

        let root = scratch("missing");
        let path = root.join("file.bin");
        let (sender, receiver) = async_channel::bounded(64);
        start(8, url, path.clone(), Arc::new(AtomicBool::new(false)), sender);

        let messages = until_final(&receiver, 8);
        match messages.last() {
            Some(Progress::Failed(reason)) => {
                assert!(reason.contains("404"), "the reason names the status: {reason}");
                assert!(reason.contains("Not Found"), "the reason names the cause: {reason}");
            }
            other => panic!("expected a failure, got {other:?}"),
        }
        assert!(!path.exists(), "a failed download leaves no file");

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelling_stops_the_transfer_and_removes_the_partial_file() {
        let body = vec![7u8; 400_000];
        let (url, server) = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 400000\r\nConnection: close\r\n\r\n",
            body,
            true,
        );

        let root = scratch("cancel");
        let path = root.join("file.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = async_channel::bounded(64);
        start(
            9,
            url,
            path.clone(),
            Arc::clone(&cancel),
            sender,
        );

        // Wait for the first bytes, then cancel.
        loop {
            match next(&receiver, 9) {
                Progress::Received(count) if count > 0 => break,
                Progress::Total(_) => continue,
                other => panic!("unexpected message before cancelling: {other:?}"),
            }
        }
        cancel.store(true, Ordering::Relaxed);

        let deadline = Instant::now() + WAIT;
        let mut last = None;
        while Instant::now() < deadline {
            let progress = next(&receiver, 9);
            let finished = matches!(progress, Progress::Cancelled | Progress::Done | Progress::Failed(_));
            last = Some(progress);
            if finished {
                break;
            }
        }
        assert_eq!(last, Some(Progress::Cancelled), "the worker reports the cancellation");
        assert!(!path.exists(), "the partial file is removed");

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_receiver_that_went_away_does_not_keep_a_file() {
        let body = b"small".to_vec();
        let (url, server) = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n",
            body,
            false,
        );

        let root = scratch("gone");
        let path = root.join("file.bin");
        let (sender, receiver) = async_channel::bounded(1);
        drop(receiver);
        start(10, url, path.clone(), Arc::new(AtomicBool::new(false)), sender);

        // The worker must finish on its own; nothing may be left behind.
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline && path.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!path.exists(), "no listener means no file");

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_web_addresses_are_accepted() {
        assert!(check_url("https://servo.org/file.zip").is_ok());
        assert!(check_url("http://127.0.0.1:8080/a.bin").is_ok());
        assert!(check_url("http://127.0.0.1:8080/a.bin").is_ok());

        for bad in ["ftp://example.org/a", "file:///etc/passwd", "not a url", ""] {
            let error = check_url(bad).expect_err("must be refused");
            assert!(!error.is_empty(), "{bad} gives a reason");
        }
        assert!(
            check_url("ftp://example.org/a")
                .expect_err("refused")
                .contains("http and https")
        );
    }

    #[test]
    fn a_download_without_a_length_still_finishes() {
        let body = b"no length here".to_vec();
        let (url, server) = serve(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            body.clone(),
            false,
        );

        let root = scratch("no-length");
        let path = root.join("file.bin");
        let (sender, receiver) = async_channel::bounded(64);
        start(11, url, path.clone(), Arc::new(AtomicBool::new(false)), sender);

        let messages = until_final(&receiver, 11);
        assert_eq!(messages.first(), Some(&Progress::Total(None)));
        assert_eq!(messages.last(), Some(&Progress::Done));
        assert_eq!(std::fs::read(&path).expect("file reads"), body);

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }
}
