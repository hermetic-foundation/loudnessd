// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use loudnessd::{ipc, status::DaemonStatus};

use super::graph::Graph;

const GRAPH_INTERVAL: Duration = Duration::from_secs(1);
const GRAPH_TIMEOUT: Duration = Duration::from_millis(1500);
const GRAPH_BYTES: usize = 16 * 1024 * 1024;
const STATUS_INTERVAL: Duration = Duration::from_millis(200);
const STATUS_TIMEOUT: Duration = Duration::from_millis(175);
const STATUS_BYTES: usize = 4 * 1024 * 1024;
const RETRY: Duration = Duration::from_millis(5);

#[derive(Clone, Default)]
pub(super) struct GraphUpdate {
    pub graph: Option<Arc<Graph>>,
    pub error: Option<String>,
    pub time: Duration,
}

pub(super) struct StatusPoll {
    pub time: Duration,
    pub graph: Option<Arc<Graph>>,
    pub result: Result<DaemonStatus, String>,
}

pub(super) struct Polls {
    graph: Arc<Mutex<GraphUpdate>>,
    pub status: Receiver<StatusPoll>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Polls {
    pub(super) fn start(origin: Instant) -> io::Result<Self> {
        let (tx, status) = sync_channel(16);
        let mut polls = Self {
            graph: Arc::default(),
            status,
            stop: Arc::default(),
            workers: Vec::new(),
        };
        let graph = Arc::clone(&polls.graph);
        let stop = Arc::clone(&polls.stop);
        polls.workers.push(
            thread::Builder::new()
                .name("inspect-pw-dump".to_owned())
                .spawn(move || {
                    poll_every(&stop, GRAPH_INTERVAL, || {
                        let time = origin.elapsed();
                        let result = snapshot(&stop);
                        let mut update = graph.lock().expect("graph update lock");
                        update.time = time;
                        match result {
                            Ok(new) => {
                                update.graph = Some(Arc::new(new));
                                update.error = None;
                            }
                            Err(error) => update.error = Some(error.to_string()),
                        }
                    });
                })?,
        );
        let graph = Arc::clone(&polls.graph);
        let stop = Arc::clone(&polls.stop);
        polls.workers.push(
            thread::Builder::new()
                .name("inspect-status".to_owned())
                .spawn(move || {
                    let socket = ipc::default_socket_path();
                    poll_every(&stop, STATUS_INTERVAL, || {
                        let time = origin.elapsed();
                        let snapshot = graph.lock().expect("graph update lock").clone();
                        let graph = if snapshot.error.is_none()
                            && time.saturating_sub(snapshot.time) < GRAPH_INTERVAL + GRAPH_TIMEOUT
                        {
                            snapshot.graph
                        } else {
                            None
                        };
                        let result = socket
                            .as_deref()
                            .map_err(|error| (*error).to_owned())
                            .and_then(|path| {
                                status_json(path, &stop).map_err(|error| error.to_string())
                            });
                        let _ = tx.try_send(StatusPoll {
                            time,
                            graph,
                            result,
                        });
                    });
                })?,
        );
        Ok(polls)
    }

    pub(super) fn graph(&self) -> GraphUpdate {
        self.graph.lock().expect("graph update lock").clone()
    }
}

impl Drop for Polls {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in &self.workers {
            worker.thread().unpark();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn poll_every(stop: &AtomicBool, interval: Duration, mut poll: impl FnMut()) {
    while !stop.load(Ordering::Relaxed) {
        let next = Instant::now() + interval;
        poll();
        while !stop.load(Ordering::Relaxed) {
            let Some(remaining) = next.checked_duration_since(Instant::now()) else {
                break;
            };
            thread::park_timeout(remaining);
        }
    }
}

struct DumpChild(Child);

impl Drop for DumpChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn snapshot(stop: &AtomicBool) -> io::Result<Graph> {
    let deadline = Instant::now() + GRAPH_TIMEOUT;
    let program = option_env!("LOUDNESSD_PW_DUMP").unwrap_or("pw-dump");
    let mut child = DumpChild(
        Command::new(program)
            .arg("--no-colors")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("pw-dump: {error}")))?,
    );
    let mut stdout = child.0.stdout.take().expect("piped stdout");
    let fd = stdout.as_raw_fd();
    // SAFETY: `stdout` owns this live descriptor and the commands take no pointer arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Same live descriptor. Preserve its existing flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let bytes = read_bounded(&mut stdout, deadline, GRAPH_BYTES, stop)
        .map_err(|error| io::Error::new(error.kind(), format!("pw-dump: {error}")))?;
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        check_deadline(deadline, stop)?;
        thread::park_timeout(RETRY);
    };
    if !status.success() {
        return Err(io::Error::other(format!("pw-dump: {status}")));
    }
    Graph::parse(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn status_json(path: &Path, stop: &AtomicBool) -> io::Result<DaemonStatus> {
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let mut stream = connect_status(path)?;
    stream.write_all(b"status-json")?;
    stream.shutdown(Shutdown::Write)?;
    let bytes = read_bounded(&mut stream, deadline, STATUS_BYTES, stop)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn connect_status(path: &Path) -> io::Result<UnixStream> {
    let path = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` consists of integer fields and may be zero-initialized.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= address.sun_path.len() || path.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid daemon socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, &byte) in address.sun_path.iter_mut().zip(path) {
        *target = byte as libc::c_char;
    }
    // SAFETY: `socket` has no pointer arguments and returns a new descriptor on success.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful `socket` returned a fresh descriptor owned by this function.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let size = std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1;
    // SAFETY: The address is initialized and `size` covers the family and NUL-terminated path.
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            size as libc::socklen_t,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(fd))
}

fn read_bounded(
    reader: &mut impl Read,
    deadline: Instant,
    max: usize,
    stop: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        check_deadline(deadline, stop)?;
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(read) if bytes.len() + read <= max => bytes.extend_from_slice(&chunk[..read]),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "response exceeds size limit",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::park_timeout(RETRY),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn check_deadline(deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_status_hits_total_read_deadline() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.write_all(b"{\"enabled\":").unwrap();
        let error = read_bounded(
            &mut reader,
            Instant::now() + Duration::from_millis(25),
            STATUS_BYTES,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn oversize_response_is_rejected() {
        let error = read_bounded(
            &mut b"invalid response".as_slice(),
            Instant::now() + Duration::from_secs(1),
            4,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
