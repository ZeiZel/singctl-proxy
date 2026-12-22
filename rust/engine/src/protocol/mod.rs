pub mod anytls;
pub mod hysteria;
pub mod hysteria2;
pub mod shadowsocks;
pub mod trojan;
pub mod tuic;
pub mod vless;
pub mod vmess;
pub mod wireguard;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::stream::Stream;

/// Create a bidirectional stream whose download side starts with `prefix`
/// bytes (commonly a protocol response header) that were already read from a
/// stream, without losing reads that happened concurrently.
pub struct PrefixedReader<S> {
    prefix: Vec<u8>,
    off: usize,
    inner: S,
}

impl<S> PrefixedReader<S> {
    pub fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            off: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedReader<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.off < self.prefix.len() {
            let remaining = &self.prefix[self.off..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.off += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedReader<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Bridge a split stream into a full-duplex `Stream` while running a response
/// header reader on the download side first.
pub fn spawn_bridge<ReadTask, ReadFut>(
    inner: Box<dyn Stream>,
    read_task: ReadTask,
) -> Box<dyn Stream>
where
    ReadTask: FnOnce(
            tokio::io::ReadHalf<Box<dyn Stream>>,
            tokio::io::DuplexStream,
            crate::transport::pipe::SharedError,
        ) -> ReadFut
        + Send
        + 'static,
    ReadFut: Future<Output = ()> + Send + 'static,
{
    use crate::transport::pipe::pipe_pair;
    let (read_half, mut write_half) = tokio::io::split(inner);
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(256 * 1024);
    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_half.shutdown().await;
                    break;
                }
                Ok(n) => {
                    if let Err(e) = write_half.write_all(&buf[..n]).await {
                        upload_err.set(&e);
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });
    let read_err = err.clone();
    tokio::spawn(async move {
        read_task(read_half, download_tx, read_err).await;
    });
    Box::new(io_pipe)
}

/// Async helper: read exactly N bytes from a stream.
pub async fn read_exact_n(stream: &mut dyn Stream, n: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    stream.read_exact(&mut v).await?;
    Ok(v)
}

/// Async helper: read a single byte.
pub async fn read_u8(stream: &mut dyn Stream) -> io::Result<u8> {
    let mut b = [0u8; 1];
    stream.read_exact(&mut b).await?;
    Ok(b[0])
}
