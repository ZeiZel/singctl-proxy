use std::io;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::pipe::pipe_pair;
use crate::parse::TransportParams;
use crate::stream::Stream;

pub async fn connect_ws(
    inner: Box<dyn Stream>,
    transport: &TransportParams,
    server_host: &str,
    server_port: u16,
) -> io::Result<Box<dyn Stream>> {
    let path = if transport.path.is_empty() {
        "/".to_string()
    } else if transport.path.starts_with('/') {
        transport.path.clone()
    } else {
        format!("/{}", transport.path)
    };
    let host_header = transport
        .host
        .first()
        .cloned()
        .unwrap_or_else(|| crate::parse::format_host_port(server_host, server_port));
    let uri = format!("ws://{host_header}{path}");
    let mut request = tokio_tungstenite::tungstenite::http::Uri::try_from(uri.as_str())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("ws uri: {e}")))?
        .into_client_request()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("ws request: {e}")))?;
    request.headers_mut().insert(
        "User-Agent",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
            .parse()
            .unwrap(),
    );
    request
        .headers_mut()
        .insert("Origin", format!("https://{host_header}").parse().unwrap());

    let (ws, _resp) = tokio_tungstenite::client_async(request, inner)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("ws handshake: {e}")))?;
    let (mut sink, mut reader) = ws.split();
    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(256 * 1024);

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = sink
                        .send(Message::Binary(bytes::Bytes::copy_from_slice(&buf[..n])))
                        .await
                    {
                        upload_err.set(&io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("ws write: {e}"),
                        ));
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
        // Closing the upload direction does not close the read direction.
        let _ = sink.close().await;
    });

    let download_err = err.clone();
    tokio::spawn(async move {
        loop {
            match reader.next().await {
                Some(Ok(Message::Binary(data))) => {
                    if let Err(e) = download_tx.write_all(&data).await {
                        download_err.set(&e);
                        break;
                    }
                }
                Some(Ok(Message::Text(_))) => {}
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Frame(_))) => {}
                Some(Err(e)) => {
                    download_err.set(&io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("ws read: {e}"),
                    ));
                    break;
                }
                None => break,
            }
        }
        let _ = download_tx.shutdown().await;
    });

    Ok(Box::new(io_pipe))
}
