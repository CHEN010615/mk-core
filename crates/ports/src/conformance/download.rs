use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::{CancelToken, Downloader, PortError};

use super::{require, SuiteError, SuiteResult};

const BLOCK_LEN: usize = 2 * 1024 * 1024;
const RESUME_PREFIX: &[u8] = b"already on disk";
const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Runs the download contract against a local HTTP fixture. The factory receives
/// the fixture's base URL, and each download gets a complete URL under it.
/// In-memory implementations can script the same routes without using sockets.
pub fn downloader_suite(make: impl FnOnce(&str) -> Box<dyn Downloader>) -> SuiteResult {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(fixture_io)?;
    let base_url = format!("http://{}", listener.local_addr().map_err(fixture_io)?);
    listener.set_nonblocking(true).map_err(fixture_io)?;
    let body: Vec<u8> = (*b"abc")
        .into_iter()
        .flat_map(|byte| std::iter::repeat_n(byte, BLOCK_LEN))
        .collect();
    let resume_offset = AtomicUsize::new(0);

    thread::scope(|scope| {
        let (running, stop) = mpsc::channel();
        let worker = scope.spawn(|| serve(listener, stop, &body, &resume_offset));
        let result = exercise(&*make(&base_url), &base_url, &body, &resume_offset);
        drop(running);
        let server_result = worker
            .join()
            .expect("download fixture worker must not panic")
            .map_err(fixture_io);
        result.and(server_result)
    })
}

fn exercise(
    downloader: &dyn Downloader,
    base_url: &str,
    body: &[u8],
    resume_offset: &AtomicUsize,
) -> SuiteResult {
    let dir = tempfile::tempdir().map_err(fixture_io)?;
    let dest = dir.path().join("model");
    let total = Some(body.len() as u64);
    let complete = |case: &str| {
        let mut progress = Vec::new();
        downloader.download(
            &format!("{base_url}/{case}"),
            &dest,
            &mut |written, total| progress.push((written, total)),
            &CancelToken::new(),
        )?;
        Ok::<_, PortError>(progress)
    };
    let read = || fs::read(&dest).map_err(fixture_io);

    let progress = complete("complete")?;
    require(read()? == body, "full download writes the entire response")?;
    check_progress(&progress, 0, body.len(), total)?;

    fs::remove_file(&dest).map_err(fixture_io)?;
    let progress = complete("unknown")?;
    require(
        read()? == body,
        "download without a length writes the full body",
    )?;
    check_progress(&progress, 0, body.len(), None)?;

    fs::write(&dest, RESUME_PREFIX).map_err(fixture_io)?;
    let progress = complete("resume")?;
    let resumed = read()?;
    require(
        resumed.len() == body.len()
            && resumed.starts_with(RESUME_PREFIX)
            && resumed[RESUME_PREFIX.len()..] == body[RESUME_PREFIX.len()..],
        "206 preserves the existing file prefix and appends the suffix",
    )?;
    check_progress(&progress, RESUME_PREFIX.len(), body.len(), total)?;

    fs::write(&dest, vec![b'x'; body.len() + 1]).map_err(fixture_io)?;
    let progress = complete("restart")?;
    require(
        read()? == body,
        "200 in response to Range truncates the old file",
    )?;
    check_progress(&progress, 0, body.len(), total)?;

    fs::write(&dest, RESUME_PREFIX).map_err(fixture_io)?;
    require(
        complete("missing") == Err(PortError::ModelDownloadFailed),
        "404 returns ModelDownloadFailed",
    )?;
    require(
        read()? == RESUME_PREFIX,
        "HTTP failure preserves the existing file",
    )?;

    fs::remove_file(&dest).map_err(fixture_io)?;
    let cancel = CancelToken::new();
    let mut progress = Vec::new();
    let result = downloader.download(
        &format!("{base_url}/cancel"),
        &dest,
        &mut |written, reported_total| {
            progress.push((written, reported_total));
            if written > 0 && written < body.len() as u64 {
                cancel.cancel();
            }
        },
        &cancel,
    );
    require(
        result == Err(PortError::Cancelled),
        "in-progress download returns Cancelled",
    )?;
    let partial = read()?;
    require(
        !partial.is_empty() && partial.len() < body.len() && body.starts_with(&partial),
        "cancellation preserves a non-empty partial file",
    )?;
    check_progress(&progress, 0, partial.len(), total)?;

    resume_offset.store(partial.len(), Ordering::Relaxed);
    let progress = complete("cancel")?;
    require(
        read()? == body,
        "resuming a cancelled download completes the file",
    )?;
    check_progress(&progress, partial.len(), body.len(), total)
}

fn check_progress(
    progress: &[(u64, Option<u64>)],
    start: usize,
    written: usize,
    total: Option<u64>,
) -> SuiteResult {
    require(
        progress
            .last()
            .is_some_and(|&(count, _)| count > start as u64)
            && progress.iter().all(|&(count, size)| {
                (start as u64..=written as u64).contains(&count) && size == total
            })
            && progress.windows(2).all(|pair| pair[0].0 <= pair[1].0),
        "progress is cumulative and reports the full length when known",
    )
}

fn serve(
    listener: TcpListener,
    stop: Receiver<()>,
    body: &[u8],
    resume_offset: &AtomicUsize,
) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => serve_request(stream, body, resume_offset)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if stop.recv_timeout(Duration::from_millis(2)) != Err(RecvTimeoutError::Timeout) {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn serve_request(
    mut stream: TcpStream,
    body: &[u8],
    resume_offset: &AtomicUsize,
) -> io::Result<()> {
    // Accepted sockets can inherit the listener's nonblocking mode.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut reader = BufReader::new(&mut stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let path = request.split_whitespace().nth(1).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing download request path")
    })?;
    let mut range = None;
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("Range") {
                range = Some(value.trim().to_owned());
            }
        }
    }
    let has_range = |offset: usize| range.as_deref() == Some(format!("bytes={offset}-").as_str());
    let offset = resume_offset.load(Ordering::Relaxed);
    let length = format!("Content-Length: {}\r\n", body.len());

    match path {
        "/complete" => respond(&mut stream, "200 OK", &length, body),
        "/unknown" => respond(&mut stream, "200 OK", "", body),
        "/resume" if has_range(RESUME_PREFIX.len()) => {
            partial(&mut stream, body, RESUME_PREFIX.len())
        }
        "/restart" if has_range(body.len() + 1) => respond(&mut stream, "200 OK", &length, body),
        "/cancel" if offset != 0 && has_range(offset) => partial(&mut stream, body, offset),
        "/cancel" if offset == 0 && range.is_none() => {
            send_until_cancelled(&mut stream, &length, body)
        }
        "/resume" | "/restart" | "/cancel" => respond(
            &mut stream,
            "416 Range Not Satisfiable",
            "Content-Length: 0\r\n",
            b"",
        ),
        _ => respond(&mut stream, "404 Not Found", "Content-Length: 0\r\n", b""),
    }
}

fn partial(stream: &mut TcpStream, body: &[u8], offset: usize) -> io::Result<()> {
    let headers = format!(
        "Content-Length: {}\r\nContent-Range: bytes {offset}-{}/{}\r\n",
        body.len() - offset,
        body.len() - 1,
        body.len(),
    );
    respond(stream, "206 Partial Content", &headers, &body[offset..])
}

fn send_until_cancelled(stream: &mut TcpStream, length: &str, body: &[u8]) -> io::Result<()> {
    // Keep the response open while the callback cancels after the first writes.
    // A finite wait also lets a client without incremental progress finish and fail the suite.
    let sending = respond(stream, "200 OK", length, &body[..BLOCK_LEN]);
    match sending.and_then(|()| stream.read(&mut [0])) {
        Ok(0) => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected data on download connection",
        )),
        Err(error) => match error.kind() {
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => Ok(()),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                stream.write_all(&body[BLOCK_LEN..])
            }
            _ => Err(error),
        },
    }
}

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n"
    )?;
    stream.write_all(body)
}

fn fixture_io(error: io::Error) -> SuiteError {
    SuiteError::FixtureIo(error.kind())
}
