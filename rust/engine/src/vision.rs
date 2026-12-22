//! XTLS Vision (VLESS `flow=xtls-rprx-vision`) padding wrapper.
//!
//! Wire contract follows Xray's Vision padding frames:
//! `[uuid:16]? | command:u8 | content_len:u16be | padding_len:u16be | content | zero padding`.
//! The first frame in each direction carries the 16-byte user UUID. Frames with
//! `command=continue` keep padding active; `end` and `direct` switch that
//! direction to raw pass-through after the declared content/padding.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use rand::RngCore;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const UUID_LEN: usize = 16;
const PADDING_HEADER_LEN: usize = UUID_LEN + 1 + 2 + 2;
const COMMAND_PADDING_CONTINUE: u8 = 0x00;
const COMMAND_PADDING_END: u8 = 0x01;
const COMMAND_PADDING_DIRECT: u8 = 0x02;
const TLS_HANDSHAKE: u8 = 0x16;
const TLS_APPLICATION_DATA: u8 = 0x17;
const TLS_MAJOR: u8 = 0x03;
const TLS_CLIENT_HELLO: u8 = 0x01;
const TLS_SERVER_HELLO: u8 = 0x02;
const TLS13_SUPPORTED_VERSIONS_EXT: [u8; 6] = [0x00, 0x2b, 0x00, 0x02, 0x03, 0x04];
const TLS13_CIPHER_SUITES: [u16; 4] = [0x1301, 0x1302, 0x1303, 0x1304];
const TLS_FILTER_PACKETS: usize = 8;
const XRAY_BUFFER_SIZE: usize = 8192;
const XRAY_PADDING_CONTENT_CAP: usize = XRAY_BUFFER_SIZE - PADDING_HEADER_LEN;
const PADDING_SCRATCH_LEN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaddingCommand {
    Continue,
    End,
    Direct,
}

impl TryFrom<u8> for PaddingCommand {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            COMMAND_PADDING_CONTINUE => Ok(Self::Continue),
            COMMAND_PADDING_END => Ok(Self::End),
            COMMAND_PADDING_DIRECT => Ok(Self::Direct),
            other => Err(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaddingFrameHeader {
    uuid: Option<[u8; UUID_LEN]>,
    command: PaddingCommand,
    content_len: usize,
    padding_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaddingReadPhase {
    Header {
        need_uuid: bool,
    },
    Content {
        command: PaddingCommand,
        remaining_content: usize,
        remaining_padding: usize,
    },
    Padding {
        command: PaddingCommand,
        remaining_padding: usize,
    },
    Through,
    Eof,
}

struct PaddingReader {
    header: [u8; PADDING_HEADER_LEN],
    header_filled: usize,
    phase: PaddingReadPhase,
}

impl PaddingReader {
    fn new() -> Self {
        Self {
            header: [0; PADDING_HEADER_LEN],
            header_filled: 0,
            phase: PaddingReadPhase::Header { need_uuid: true },
        }
    }

    fn phase(&self) -> PaddingReadPhase {
        self.phase
    }

    fn set_eof(&mut self) {
        self.phase = PaddingReadPhase::Eof;
    }

    fn header_need(need_uuid: bool) -> usize {
        if need_uuid {
            PADDING_HEADER_LEN
        } else {
            PADDING_HEADER_LEN - UUID_LEN
        }
    }

    fn header_write_buf(&mut self) -> &mut [u8] {
        let PaddingReadPhase::Header { need_uuid } = self.phase else {
            return &mut [];
        };
        let need = Self::header_need(need_uuid);
        &mut self.header[self.header_filled..need]
    }

    fn note_header_bytes(&mut self, n: usize) {
        self.header_filled += n;
    }

    fn header_complete(&self) -> bool {
        match self.phase {
            PaddingReadPhase::Header { need_uuid } => {
                self.header_filled == Self::header_need(need_uuid)
            }
            _ => false,
        }
    }

    fn finish_header(&mut self) -> Result<PaddingFrameHeader, u8> {
        let PaddingReadPhase::Header { need_uuid } = self.phase else {
            return Err(0xff);
        };
        let (uuid, offset) = if need_uuid {
            let mut uuid = [0u8; UUID_LEN];
            uuid.copy_from_slice(&self.header[..UUID_LEN]);
            (Some(uuid), UUID_LEN)
        } else {
            (None, 0)
        };
        let command = PaddingCommand::try_from(self.header[offset])?;
        let content_len =
            u16::from_be_bytes([self.header[offset + 1], self.header[offset + 2]]) as usize;
        let padding_len =
            u16::from_be_bytes([self.header[offset + 3], self.header[offset + 4]]) as usize;
        self.header_filled = 0;
        self.phase = if content_len == 0 {
            PaddingReadPhase::Padding {
                command,
                remaining_padding: padding_len,
            }
        } else {
            PaddingReadPhase::Content {
                command,
                remaining_content: content_len,
                remaining_padding: padding_len,
            }
        };
        Ok(PaddingFrameHeader {
            uuid,
            command,
            content_len,
            padding_len,
        })
    }

    fn consume_content(&mut self, n: usize) {
        let PaddingReadPhase::Content {
            command,
            remaining_content,
            remaining_padding,
        } = self.phase
        else {
            return;
        };
        let remaining_content = remaining_content.saturating_sub(n);
        self.phase = if remaining_content == 0 {
            PaddingReadPhase::Padding {
                command,
                remaining_padding,
            }
        } else {
            PaddingReadPhase::Content {
                command,
                remaining_content,
                remaining_padding,
            }
        };
    }

    fn consume_padding(&mut self, n: usize) {
        let PaddingReadPhase::Padding {
            command,
            remaining_padding,
        } = self.phase
        else {
            return;
        };
        self.phase = PaddingReadPhase::Padding {
            command,
            remaining_padding: remaining_padding.saturating_sub(n),
        };
    }

    fn complete_frame(&mut self, command: PaddingCommand) {
        self.phase = match command {
            PaddingCommand::Continue => PaddingReadPhase::Header { need_uuid: false },
            PaddingCommand::End | PaddingCommand::Direct => PaddingReadPhase::Through,
        };
    }
}

fn generated_padding_len(content_len: usize, long_padding: bool) -> usize {
    if content_len >= 900 {
        return 0;
    }
    let mut rng = rand::thread_rng();
    if long_padding {
        (rng.next_u32() as usize % 500) + 900 - content_len
    } else {
        rng.next_u32() as usize % 256
    }
}

fn capped_padding_len(content_len: usize, long_padding: bool) -> usize {
    generated_padding_len(content_len, long_padding)
        .min(XRAY_PADDING_CONTENT_CAP.saturating_sub(content_len))
}

fn build_padding_frame(
    command: u8,
    user_uuid: Option<&[u8; UUID_LEN]>,
    content: &[u8],
    padding_tls: bool,
) -> Vec<u8> {
    let padding_len = capped_padding_len(content.len(), padding_tls);
    let header_len = if user_uuid.is_some() {
        PADDING_HEADER_LEN
    } else {
        PADDING_HEADER_LEN - UUID_LEN
    };
    let mut frame = Vec::with_capacity(header_len + content.len() + padding_len);
    if let Some(uuid) = user_uuid {
        frame.extend_from_slice(uuid);
    }
    frame.push(command);
    frame.extend_from_slice(&(content.len() as u16).to_be_bytes());
    frame.extend_from_slice(&(padding_len as u16).to_be_bytes());
    frame.extend_from_slice(content);
    frame.resize(frame.len() + padding_len, 0);
    frame
}

fn contains_tls_client_hello(buf: &[u8]) -> bool {
    buf.windows(6)
        .any(|w| w[0] == TLS_HANDSHAKE && w[1] == TLS_MAJOR && w[5] == TLS_CLIENT_HELLO)
}

struct ServerHelloFilter {
    packets_left: usize,
    expected_len: Option<usize>,
    buffer: Vec<u8>,
    done: bool,
}

impl ServerHelloFilter {
    fn new() -> Self {
        Self {
            packets_left: TLS_FILTER_PACKETS,
            expected_len: None,
            buffer: Vec::new(),
            done: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) -> bool {
        if self.done || self.packets_left == 0 || chunk.is_empty() {
            return false;
        }
        self.packets_left -= 1;

        if self.expected_len.is_none() {
            self.buffer.extend_from_slice(chunk);
            let Some(pos) = self.buffer.windows(6).position(|w| {
                w[0] == TLS_HANDSHAKE
                    && w[1] == TLS_MAJOR
                    && w[2] == TLS_MAJOR
                    && w[5] == TLS_SERVER_HELLO
            }) else {
                return false;
            };
            if pos > 0 {
                self.buffer.drain(..pos);
            }
            if self.buffer.len() < 5 {
                return false;
            }
            let record_len = u16::from_be_bytes([self.buffer[3], self.buffer[4]]) as usize;
            self.expected_len = Some(5 + record_len);
        } else {
            self.buffer.extend_from_slice(chunk);
        }

        let expected_len = self.expected_len.unwrap_or(self.buffer.len());
        if self.buffer.len() < expected_len {
            return false;
        }
        self.done = true;
        let hello = &self.buffer[..expected_len];
        let Some(cipher) = tls_server_hello_cipher_suite(hello) else {
            return false;
        };
        TLS13_CIPHER_SUITES.contains(&cipher)
            && hello
                .windows(TLS13_SUPPORTED_VERSIONS_EXT.len())
                .any(|w| w == TLS13_SUPPORTED_VERSIONS_EXT)
    }
}

fn tls_server_hello_cipher_suite(record: &[u8]) -> Option<u16> {
    if record.len() < 46
        || !(record[0] == TLS_HANDSHAKE
            && record[1] == TLS_MAJOR
            && record[2] == TLS_MAJOR
            && record[5] == TLS_SERVER_HELLO)
    {
        return None;
    }
    let session_id_len = *record.get(43)? as usize;
    let cipher_offset = 44 + session_id_len;
    let bytes = record.get(cipher_offset..cipher_offset + 2)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Streaming Vision reader/unpadder with shared direct-write observation.
pub(crate) struct VisionReader<R> {
    inner: R,
    user_uuid: [u8; UUID_LEN],
    reader: PaddingReader,
    padding_scratch: [u8; PADDING_SCRATCH_LEN],
    direct_write: Arc<AtomicBool>,
    read_tls_filter: ServerHelloFilter,
}

impl<R> VisionReader<R> {
    pub(crate) fn new(inner: R, user_uuid: [u8; UUID_LEN], direct_write: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            user_uuid,
            reader: PaddingReader::new(),
            padding_scratch: [0; PADDING_SCRATCH_LEN],
            direct_write,
            read_tls_filter: ServerHelloFilter::new(),
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for VisionReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match this.reader.phase() {
                PaddingReadPhase::Eof => return Poll::Ready(Ok(())),
                PaddingReadPhase::Through => return Pin::new(&mut this.inner).poll_read(cx, buf),
                PaddingReadPhase::Header { need_uuid } => {
                    while !this.reader.header_complete() {
                        let n = {
                            let mut rb = ReadBuf::new(this.reader.header_write_buf());
                            match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                                Poll::Pending => return Poll::Pending,
                                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                                Poll::Ready(Ok(())) => rb.filled().len(),
                            }
                        };
                        if n == 0 {
                            if need_uuid && this.reader.header_filled > 0 {
                                // A partial frame at EOF is a clean close in Vision.
                            }
                            this.reader.set_eof();
                            return Poll::Ready(Ok(()));
                        }
                        this.reader.note_header_bytes(n);
                    }
                    let header = match this.reader.finish_header() {
                        Ok(header) => header,
                        Err(other) => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("vision: unknown padding command {other}"),
                            )));
                        }
                    };
                    if let Some(uuid) = header.uuid
                        && uuid != this.user_uuid
                    {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "vision: server responded with unknown UUID",
                        )));
                    }
                }
                PaddingReadPhase::Content {
                    remaining_content, ..
                } => {
                    if buf.remaining() == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    let want = remaining_content.min(buf.remaining());
                    let filled_len = {
                        let dst = buf.initialize_unfilled_to(want);
                        let mut rb = ReadBuf::new(dst);
                        match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => rb.filled().len(),
                        }
                    };
                    if filled_len == 0 {
                        this.reader.set_eof();
                        return Poll::Ready(Ok(()));
                    }
                    let start = buf.filled().len();
                    buf.advance(filled_len);
                    this.reader.consume_content(filled_len);
                    if this
                        .read_tls_filter
                        .observe(&buf.filled()[start..start + filled_len])
                    {
                        this.direct_write.store(true, Ordering::Release);
                    }
                    return Poll::Ready(Ok(()));
                }
                PaddingReadPhase::Padding {
                    command,
                    mut remaining_padding,
                } => {
                    while remaining_padding > 0 {
                        let want = remaining_padding.min(this.padding_scratch.len());
                        let mut rb = ReadBuf::new(&mut this.padding_scratch[..want]);
                        match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => {
                                let n = rb.filled().len();
                                if n == 0 {
                                    this.reader.set_eof();
                                    return Poll::Ready(Ok(()));
                                }
                                this.reader.consume_padding(n);
                                remaining_padding -= n;
                            }
                        }
                    }
                    this.reader.complete_frame(command);
                }
            }
        }
    }
}

struct PendingWrite {
    frame: Vec<u8>,
    pos: usize,
    end_padding_after_drain: bool,
}

/// Streaming Vision writer/padder. When `DIRECT` is selected after the inner
/// TLS 1.3 ServerHello was observed, padding ends and subsequent writes go
/// straight to the underlying stream (raw pass-through at this stream layer).
pub(crate) struct VisionWriter<W> {
    inner: W,
    user_uuid: [u8; UUID_LEN],
    direct_write: Arc<AtomicBool>,
    write_padding: bool,
    write_sent_uuid: bool,
    write_seen_tls: bool,
    pending: Option<PendingWrite>,
    claimed: Option<usize>,
}

impl<W> VisionWriter<W> {
    pub(crate) fn new(inner: W, user_uuid: [u8; UUID_LEN], direct_write: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            user_uuid,
            direct_write,
            write_padding: true,
            write_sent_uuid: false,
            write_seen_tls: false,
            pending: None,
            claimed: None,
        }
    }

    fn drain_pending_write(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(pending) = &mut self.pending else {
            return Poll::Ready(Ok(()));
        };
        while pending.pos < pending.frame.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &pending.frame[pending.pos..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "vision: zero write during frame drain",
                    )));
                }
                Poll::Ready(Ok(n)) => pending.pos += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            }
        }
        let pending = self.pending.take().expect("pending checked above");
        if pending.end_padding_after_drain {
            self.write_padding = false;
        }
        Poll::Ready(Ok(()))
    }

    fn build_write_frame(&mut self, buf: &[u8]) {
        let contains_tls_handshake = contains_tls_client_hello(buf);
        let starts_tls_app_data =
            buf.len() >= 3 && buf[0] == TLS_APPLICATION_DATA && buf[1] == TLS_MAJOR;
        if contains_tls_handshake {
            self.write_seen_tls = true;
        }
        let padding_tls = self.write_seen_tls;
        let mut command = COMMAND_PADDING_CONTINUE;
        let mut end_after_drain = false;
        if starts_tls_app_data && self.write_seen_tls {
            command = if self.direct_write.load(Ordering::Acquire) {
                COMMAND_PADDING_DIRECT
            } else {
                COMMAND_PADDING_END
            };
            end_after_drain = true;
        } else if !self.write_seen_tls && !contains_tls_handshake {
            command = COMMAND_PADDING_END;
            end_after_drain = true;
        }
        let frame = build_padding_frame(
            command,
            (!self.write_sent_uuid).then_some(&self.user_uuid),
            buf,
            padding_tls,
        );
        self.write_sent_uuid = true;
        self.pending = Some(PendingWrite {
            frame,
            pos: 0,
            end_padding_after_drain: end_after_drain,
        });
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for VisionWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(claimed_len) = this.claimed {
            std::task::ready!(this.drain_pending_write(cx))?;
            this.claimed = None;
            return Poll::Ready(Ok(claimed_len));
        }
        std::task::ready!(this.drain_pending_write(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if !this.write_padding {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        let chunk_len = buf.len().min(16 * 1024);
        this.build_write_frame(&buf[..chunk_len]);
        this.claimed = Some(chunk_len);
        match this.drain_pending_write(cx) {
            Poll::Ready(Ok(())) => {
                this.claimed = None;
                Poll::Ready(Ok(chunk_len))
            }
            Poll::Ready(Err(e)) => {
                this.claimed = None;
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain_pending_write(cx))?;
        if this.claimed.take().is_some() {
            // A pending write completed; its claimed len is no longer relevant
            // once the caller is flushing.
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain_pending_write(cx))?;
        let _ = this.claimed.take();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}
