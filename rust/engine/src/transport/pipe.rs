use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

#[derive(Clone, Default)]
pub struct SharedError {
    inner: Arc<Mutex<Option<(io::ErrorKind, String)>>>,
}

impl SharedError {
    pub fn set(&self, err: &io::Error) {
        if let Ok(mut slot) = self.inner.lock()
            && slot.is_none()
        {
            *slot = Some((err.kind(), err.to_string()));
        }
    }

    pub fn set_message(&self, kind: io::ErrorKind, msg: impl Into<String>) {
        if let Ok(mut slot) = self.inner.lock()
            && slot.is_none()
        {
            *slot = Some((kind, msg.into()));
        }
    }

    pub fn take(&self) -> Option<io::Error> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .map(|(kind, msg)| io::Error::new(kind, msg))
    }
}

/// Full-duplex in-memory adapter: reads come from the download pipe and writes
/// go to the upload pipe of a background transport task.
pub struct PipeIo {
    read: DuplexStream,
    write: DuplexStream,
    err: SharedError,
}

impl PipeIo {
    pub fn new(read: DuplexStream, write: DuplexStream, err: SharedError) -> Self {
        Self { read, write, err }
    }
}

impl AsyncRead for PipeIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.read).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() == before {
                    // EOF: surface a background error if one was recorded.
                    if let Some(e) = self.err.take() {
                        return Poll::Ready(Err(e));
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for PipeIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.write).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => Poll::Ready(Ok(n)),
            Poll::Ready(Err(e)) => {
                if let Some(real) = self.err.take() {
                    Poll::Ready(Err(real))
                } else {
                    Poll::Ready(Err(e))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

/// Create a `PipeIo` plus the upload reader and download writer for a
/// background task.
pub fn pipe_pair(buf_size: usize) -> (PipeIo, DuplexStream, DuplexStream, SharedError) {
    let (upload_tx, upload_rx) = tokio::io::duplex(buf_size);
    let (download_tx, download_rx) = tokio::io::duplex(buf_size);
    let err = SharedError::default();
    (
        PipeIo::new(download_rx, upload_tx, err.clone()),
        upload_rx,
        download_tx,
        err,
    )
}
