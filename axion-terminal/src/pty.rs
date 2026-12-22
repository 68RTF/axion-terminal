use parking_lot::Mutex;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

const MAX_WRITER_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_WRITER_QUEUE_SLOTS: usize = 64;

pub struct PtyChild {
    pub master: OwnedFd,
    child: Mutex<Child>,
    writer: Mutex<Option<Writer>>,
}

// The uncontended path writes directly. After the first short write a single
// owner drains the suffix and subsequent requests in FIFO order.
struct Writer {
    tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    queued_bytes: Arc<AtomicUsize>,
    handle: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Writer {
    fn finish(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.tx.take();
        if let Some(h) = self.handle.take() {
            h.join()
                .map_err(|_| io::Error::other("writer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("PTY writer: {e}");
        }
    }
}

fn write_some(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    loop {
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            return Ok(n as usize);
        }
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(0),
            _ => return Err(e),
        }
    }
}

impl PtyChild {
    pub fn spawn(
        argv: &[String],
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
    ) -> io::Result<Self> {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        unsafe {
            let flags = libc::fcntl(master_fd, libc::F_GETFL);
            if flags < 0
                || libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                || libc::fcntl(slave_fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                || libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let mut cmd = Command::new(argv.first().ok_or(io::ErrorKind::InvalidInput)?);
        cmd.args(&argv[1..])
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "AxionTerm")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // Rust prepares argv, environment and stdio before entering the hook.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self {
            master,
            child: Mutex::new(cmd.spawn()?),
            writer: Mutex::new(None),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    pub fn resize(&self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    pub fn read_nonblock(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            let n = unsafe {
                libc::read(
                    self.master.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => return Ok(None),
                    Some(libc::EIO) => return Ok(Some(0)),
                    _ => return Err(err),
                }
            } else {
                return Ok(Some(n as usize));
            }
        }
    }

    pub fn write_all_nonblock(&self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_WRITER_QUEUE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PTY request too large",
            ));
        }
        let mut writer = self.writer.lock();
        if let Some(w) = writer.as_ref() {
            let len = data.len();
            w.queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    cur.checked_add(len).filter(|&n| n <= MAX_WRITER_QUEUE_BYTES)
                })
                .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
            return w
                .tx
                .as_ref()
                .unwrap()
                .try_send(data.to_vec())
                .map_err(|e| {
                    w.queued_bytes.fetch_sub(len, Ordering::AcqRel);
                    match e {
                        std::sync::mpsc::TrySendError::Full(_) => io::ErrorKind::WouldBlock.into(),
                        std::sync::mpsc::TrySendError::Disconnected(_) => {
                            io::ErrorKind::BrokenPipe.into()
                        }
                    }
                });
        }
        let n = write_some(self.raw_fd(), data)?;
        if n == data.len() {
            return Ok(());
        }
        let fd = self.master.try_clone()?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(MAX_WRITER_QUEUE_SLOTS);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let mut current = data[n..].to_vec();
        let queued_bytes = Arc::new(AtomicUsize::new(current.len()));
        let queued_worker = queued_bytes.clone();
        let handle = std::thread::Builder::new()
            .name("axion-pty-writer".into())
            .spawn(move || loop {
                let cur_len = current.len();
                let mut pending = current.as_slice();
                while !pending.is_empty() {
                    if stopped.load(Ordering::Acquire) {
                        queued_worker.fetch_sub(cur_len, Ordering::AcqRel);
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                    let n = match write_some(fd.as_raw_fd(), pending) {
                        Ok(n) => n,
                        Err(e) => {
                            queued_worker.fetch_sub(cur_len, Ordering::AcqRel);
                            return Err(e);
                        }
                    };
                    pending = &pending[n..];
                    if n == 0 {
                        let mut p = libc::pollfd {
                            fd: fd.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        if unsafe { libc::poll(&mut p, 1, 25) } < 0 {
                            let e = io::Error::last_os_error();
                            if e.kind() != io::ErrorKind::Interrupted {
                                queued_worker.fetch_sub(cur_len, Ordering::AcqRel);
                                return Err(e);
                            }
                        }
                    }
                }
                queued_worker.fetch_sub(cur_len, Ordering::AcqRel);
                match rx.recv() {
                    Ok(next) => current = next,
                    Err(_) => return Ok(()),
                }
            })?;
        *writer = Some(Writer {
            tx: Some(tx),
            stop,
            queued_bytes,
            handle: Some(handle),
        });
        Ok(())
    }

    pub fn finish_writer(&self) -> io::Result<()> {
        if let Some(mut writer) = self.writer.lock().take() {
            writer.finish()?;
        }
        Ok(())
    }

    pub fn try_wait(&self) -> Option<i32> {
        self.child
            .lock()
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.code().unwrap_or(-1))
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        drop(self.writer.get_mut().take());
        let child = self.child.get_mut();
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGHUP);
        }
        for _ in 0..20 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
