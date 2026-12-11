pub use ::proto::*;

use async_tungstenite::tungstenite::Message as WebSocketMessage;
use futures::{SinkExt as _, StreamExt as _};
use std::time::Instant;
use std::{
    fmt::Debug,
    io::{self, Read as _},
};

const KIB: usize = 1024;
const MIB: usize = KIB * 1024;
const MAX_BUFFER_LEN: usize = MIB;
const MAX_DECOMPRESSED_MESSAGE_LEN: usize = 32 * MIB;
const MAX_ZSTD_WINDOW_LOG: u32 = 21;

fn decompress_message(bytes: &[u8], buffer: &mut Vec<u8>, max_len: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        bytes.starts_with(&zstd::zstd_safe::MAGICNUMBER.to_le_bytes()),
        "invalid RPC zstd frame"
    );
    
    buffer.clear();
    
    let mut decoder = zstd::stream::read::Decoder::with_buffer(bytes)?.single_frame();
    decoder.window_log_max(MAX_ZSTD_WINDOW_LOG)?;
    decoder.by_ref().take(max_len as u64).read_to_end(buffer)?;
    
    anyhow::ensure!(
        decoder.read(&mut [0])? == 0,
        "decompressed RPC message exceeds size limit"
    );

    anyhow::ensure!(
        decoder.finish().is_empty(),
        "trailing data after RPC zstd frame"
    );
    
    Ok(())
}

/// A stream of protobuf messages.
pub struct MessageStream<S> {
    stream: S,
    encoding_buffer: Vec<u8>,
}

#[derive(Debug)]
pub enum Message {
    Envelope(Envelope),
    Ping,
    Pong,
}

impl<S> MessageStream<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            encoding_buffer: Vec::new(),
        }
    }
}

impl<S> MessageStream<S>
where
    S: futures::Sink<WebSocketMessage, Error = anyhow::Error> + Unpin,
{
    pub async fn write(&mut self, message: Message) -> anyhow::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        const COMPRESSION_LEVEL: i32 = -7;

        #[cfg(not(any(test, feature = "test-support")))]
        const COMPRESSION_LEVEL: i32 = 4;

        match message {
            Message::Envelope(message) => {
                self.encoding_buffer.reserve(message.encoded_size());
                message
                    .encode_to_buffer(&mut self.encoding_buffer)
                    .map_err(io::Error::from)?;
                let buffer =
                    zstd::stream::encode_all(self.encoding_buffer.as_slice(), COMPRESSION_LEVEL)
                        .unwrap();

                self.encoding_buffer.clear();
                self.encoding_buffer.shrink_to(MAX_BUFFER_LEN);
                self.stream
                    .send(WebSocketMessage::Binary(buffer.into()))
                    .await?;
            }
            Message::Ping => {
                self.stream
                    .send(WebSocketMessage::Ping(Default::default()))
                    .await?;
            }
            Message::Pong => {
                self.stream
                    .send(WebSocketMessage::Pong(Default::default()))
                    .await?;
            }
        }

        Ok(())
    }
}

impl<S> MessageStream<S>
where
    S: futures::Stream<Item = anyhow::Result<WebSocketMessage>> + Unpin,
{
    pub async fn read(&mut self) -> anyhow::Result<(Message, Instant)> {
        while let Some(bytes) = self.stream.next().await {
            let received_at = Instant::now();
            match bytes? {
                WebSocketMessage::Binary(bytes) => {
                    let envelope = decompress_message(
                        bytes.as_ref(),
                        &mut self.encoding_buffer,
                        MAX_DECOMPRESSED_MESSAGE_LEN,
                    )
                    .and_then(|()| {
                        Envelope::decode_from_slice(self.encoding_buffer.as_slice())
                            .map_err(|error| io::Error::from(error).into())
                    });

                    self.encoding_buffer.clear();
                    self.encoding_buffer.shrink_to(MAX_BUFFER_LEN);
                    return Ok((Message::Envelope(envelope?), received_at));
                }
                WebSocketMessage::Ping(_) => return Ok((Message::Ping, received_at)),
                WebSocketMessage::Pong(_) => return Ok((Message::Pong, received_at)),
                WebSocketMessage::Close(_) => break,
                _ => {}
            }
        }
        anyhow::bail!("connection closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decompressed_message_size_limit() -> anyhow::Result<()> {
        let payload = b"example payload";
        let compressed = zstd::stream::encode_all(payload.as_slice(), 4)?;
        let mut buffer = Vec::new();

        decompress_message(&compressed, &mut buffer, payload.len())?;
        assert_eq!(buffer, payload);

        let error = decompress_message(&compressed, &mut buffer, payload.len() - 2)
            .expect_err("oversized message should be rejected");
        assert_eq!(
            error.to_string(),
            "decompressed RPC message exceeds size limit"
        );
        assert_eq!(buffer.len(), payload.len() - 2);

        let concatenated = [compressed.as_slice(), compressed.as_slice()].concat();
        let error = decompress_message(&concatenated, &mut buffer, 2 * payload.len())
            .expect_err("RPC should reject multiple frames");
        assert_eq!(error.to_string(), "trailing data after RPC zstd frame");
        Ok(())
    }

    #[gpui::test]
    async fn test_buffer_cleanup_after_rejected_message() {
        let payload = vec![0; MAX_BUFFER_LEN + 1];
        let compressed = zstd::stream::encode_all(payload.as_slice(), 4).unwrap();
        let concatenated = [compressed.as_slice(), compressed.as_slice()].concat();
        let mut stream = MessageStream::new(futures::stream::iter([
            Ok(WebSocketMessage::Binary(concatenated.into())),
            Ok(WebSocketMessage::Ping(Default::default())),
        ]));

        assert!(stream.read().await.is_err());
        assert!(stream.encoding_buffer.is_empty());
        assert!(stream.encoding_buffer.capacity() <= MAX_BUFFER_LEN);
        assert!(matches!(stream.read().await.unwrap().0, Message::Ping));
    }

    #[gpui::test]
    async fn test_buffer_size() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut sink = MessageStream::new(tx.sink_map_err(|_| anyhow::anyhow!("")));
        sink.write(Message::Envelope(Envelope {
            payload: Some(envelope::Payload::UpdateWorktree(UpdateWorktree {
                root_name: "abcdefg".repeat(10),
                ..Default::default()
            })),
            ..Default::default()
        }))
        .await
        .unwrap();
        assert!(sink.encoding_buffer.capacity() <= MAX_BUFFER_LEN);
        sink.write(Message::Envelope(Envelope {
            payload: Some(envelope::Payload::UpdateWorktree(UpdateWorktree {
                root_name: "abcdefg".repeat(1000000),
                ..Default::default()
            })),
            ..Default::default()
        }))
        .await
        .unwrap();
        assert!(sink.encoding_buffer.capacity() <= MAX_BUFFER_LEN);

        let mut stream = MessageStream::new(rx.map(anyhow::Ok));
        stream.read().await.unwrap();
        assert!(stream.encoding_buffer.capacity() <= MAX_BUFFER_LEN);
        stream.read().await.unwrap();
        assert!(stream.encoding_buffer.capacity() <= MAX_BUFFER_LEN);
    }
}
