//! Where audit lines go: a writer thread behind a bounded queue.
//!
//! The router emits on its hot path, so a line is never written inline: a
//! stalled disk, NFS mount or pipe would stall routing. `send` is a
//! non-blocking hand-off; when the queue is full the line is dropped and the
//! caller counts it.
//!
//! A file is opened in append mode and created `0600` whatever the umask
//! (it names identities and client addresses). It is reopened when the path
//! stops pointing at the open file, so `logrotate` can move it away.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Lines buffered while the writer catches up.
const QUEUE: usize = 8192;
/// How often an open file is checked for rotation.
const ROTATION_CHECK: Duration = Duration::from_secs(1);

/// `--audit-log`: where lines are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Stderr,
    Stdout,
    /// Count events, write no lines.
    Off,
    /// Append to this file.
    File(PathBuf),
}

impl FromStr for Destination {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "" => Err("audit log destination is empty".into()),
            "stderr" => Ok(Destination::Stderr),
            "stdout" => Ok(Destination::Stdout),
            "off" => Ok(Destination::Off),
            path => Ok(Destination::File(PathBuf::from(path))),
        }
    }
}

enum Msg {
    Line(String),
    /// Acknowledge once everything queued before this has been written.
    Flush(SyncSender<()>),
}

pub(super) struct Sink {
    tx: SyncSender<Msg>,
    write_errors: Arc<AtomicU64>,
}

impl Sink {
    /// `Ok(None)` for [`Destination::Off`]. A file is opened here, so an
    /// unwritable path fails at startup.
    pub(super) fn open(dest: &Destination) -> io::Result<Option<Self>> {
        let mut out = match dest {
            Destination::Off => return Ok(None),
            Destination::Stderr => Out::Stderr,
            Destination::Stdout => Out::Stdout,
            Destination::File(path) => Out::File(Rotating::open(path)?),
        };
        let (tx, rx) = mpsc::sync_channel::<Msg>(QUEUE);
        let write_errors = Arc::new(AtomicU64::new(0));
        let errors = write_errors.clone();
        std::thread::Builder::new()
            .name("audit-log".into())
            .spawn(move || {
                // Ends when every sender is gone (the process is exiting).
                while let Ok(msg) = rx.recv() {
                    match msg {
                        Msg::Line(line) => {
                            if out.write_line(&line).is_err() {
                                errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Msg::Flush(done) => {
                            let _ = out.flush();
                            let _ = done.try_send(());
                        }
                    }
                }
            })?;
        Ok(Some(Self { tx, write_errors }))
    }

    /// Hand one line to the writer. False when the queue is full.
    pub(super) fn send(&self, line: String) -> bool {
        match self.tx.try_send(Msg::Line(line)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
        }
    }

    pub(super) fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let mut msg = Msg::Flush(done_tx);
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    msg = back;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        match done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => true,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => false,
        }
    }

    pub(super) fn write_errors(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }
}

enum Out {
    Stderr,
    Stdout,
    File(Rotating),
}

impl Out {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        match self {
            // One locked write per line, so lines never interleave with the
            // process's other output.
            Out::Stderr => writeln!(io::stderr().lock(), "{line}"),
            Out::Stdout => writeln!(io::stdout().lock(), "{line}"),
            Out::File(file) => file.write_line(line),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Out::Stderr => io::stderr().flush(),
            Out::Stdout => io::stdout().flush(),
            Out::File(file) => file.file.flush(),
        }
    }
}

/// An append-only file that follows its path across rotation.
struct Rotating {
    path: PathBuf,
    file: File,
    checked: Instant,
}

impl Rotating {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            file: open_private(path)?,
            checked: Instant::now(),
        })
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if self.checked.elapsed() >= ROTATION_CHECK {
            self.checked = Instant::now();
            if !same_file(&self.file, &self.path) {
                self.file = open_private(&self.path)?;
            }
        }
        // One write call per line: appends from one process don't interleave.
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        self.file.write_all(buf.as_bytes())
    }
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    // `mode` only applies when the file is created, and the umask can only
    // narrow it. An existing file keeps the mode its owner gave it.
    Ok(file)
}

/// Does `path` still name the open `file`? False once it was moved or removed.
#[cfg(unix)]
fn same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_file: &File, path: &Path) -> bool {
    // No inode to compare: keep the open handle while the path exists.
    path.exists()
}
