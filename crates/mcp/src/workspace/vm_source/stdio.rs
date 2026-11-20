//! Use reactor-backed streams for SSH. A pending read or write on Tokio's
//! global stdin/stdout can keep a process alive after its lease is cancelled.
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::pin::Pin;
use std::task::{Context, Poll};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::time::{Duration, Instant, Sleep};

pub(super) struct Stdio {
    pub input: Box<dyn AsyncRead + Unpin + Send>,
    pub output: Box<dyn AsyncWrite + Unpin + Send>,
    _modes: [Option<RestoreMode>; 2],
}

struct RestoreMode(OwnedFd);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        if let Ok(flags) = fcntl_getfl(&self.0) {
            let _ = fcntl_setfl(&self.0, flags - OFlags::NONBLOCK);
        }
    }
}

enum Channel {
    Pipe(File),
    Socket(tokio::net::UnixStream),
    File(tokio::fs::File),
    Terminal(Terminal),
}

impl Channel {
    fn open(descriptor: impl AsFd) -> io::Result<(Self, Option<RestoreMode>)> {
        let fd = descriptor.as_fd();
        let file = File::from(fd.try_clone_to_owned()?);
        let meta = file.metadata()?;
        if meta.is_file()
            || (meta.file_type().is_char_device()
                && meta.rdev() == std::fs::metadata("/dev/null")?.rdev())
        {
            return Ok((Self::File(tokio::fs::File::from_std(file)), None));
        }
        let flags = fcntl_getfl(fd)?;
        let mode = if flags.contains(OFlags::NONBLOCK) {
            None
        } else {
            let mode = RestoreMode(fd.try_clone_to_owned()?);
            fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
            Some(mode)
        };
        let channel = if meta.file_type().is_fifo() {
            Self::Pipe(file)
        } else if meta.file_type().is_socket() {
            Self::Socket(tokio::net::UnixStream::from_std(
                OwnedFd::from(file).into(),
            )?)
        } else if file.is_terminal() {
            Self::Terminal(Terminal {
                file,
                retry: Box::pin(tokio::time::sleep(Duration::ZERO)),
            })
        } else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        Ok((channel, mode))
    }
}

impl Stdio {
    pub(super) fn open() -> io::Result<Self> {
        let (input, read_mode) = Channel::open(io::stdin())?;
        let (output, write_mode) = Channel::open(io::stdout())?;
        Ok(Self {
            input: match input {
                Channel::Pipe(f) => Box::new(Receiver::from_file(f)?),
                Channel::Socket(s) => Box::new(s),
                Channel::File(f) => Box::new(f),
                Channel::Terminal(t) => Box::new(t),
            },
            output: match output {
                Channel::Pipe(f) => Box::new(Sender::from_file(f)?),
                Channel::Socket(s) => Box::new(s),
                Channel::File(f) => Box::new(f),
                Channel::Terminal(t) => Box::new(t),
            },
            _modes: [read_mode, write_mode],
        })
    }
}

// A human may run the private protocol from a terminal. Poll that nonblocking
// device on a short timer; normal pipe and socket traffic uses OS readiness.
struct Terminal {
    file: File,
    retry: Pin<Box<Sleep>>,
}

impl Terminal {
    fn poll<T>(
        &mut self,
        cx: &mut Context<'_>,
        op: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> Poll<io::Result<T>> {
        match op(&mut self.file) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.retry
                    .as_mut()
                    .reset(Instant::now() + Duration::from_millis(20));
                if self.retry.as_mut().poll(cx).is_ready() {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }
            result => Poll::Ready(result),
        }
    }
}

impl AsyncRead for Terminal {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll(cx, |file| {
            let n = file.read(buf.initialize_unfilled())?;
            buf.advance(n);
            Ok(())
        })
    }
}

impl AsyncWrite for Terminal {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll(cx, |file| file.write(bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
