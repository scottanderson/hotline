//! Sending a request on a client codec's sink.

use std::future::Future;

use futures::SinkExt;
use hotline_proto::transaction::Request;
use hotline_proto::{Built, Transaction};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, FramedWrite};

use super::{Client, CodecError, TransactionCodec};

/// A sink that gives each request the next `id` of its connection.
pub trait RequestSink {
    /// Buffers `request` with its `id`, and returns the `id`.
    fn feed_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> impl Future<Output = Result<u32, CodecError>> + Send;

    /// Writes `request` with its `id`, and returns the `id`.
    fn send_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> impl Future<Output = Result<u32, CodecError>> + Send;
}

impl<W: AsyncWrite + Unpin + Send> RequestSink for FramedWrite<W, TransactionCodec<Client>> {
    async fn feed_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> Result<u32, CodecError> {
        let request = request.with_next_id(&mut self.encoder_mut().next_id);
        let id = request.id();
        self.feed(request).await?;
        Ok(id)
    }

    async fn send_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> Result<u32, CodecError> {
        let id = self.feed_request(request).await?;
        self.flush().await?;
        Ok(id)
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> RequestSink for Framed<T, TransactionCodec<Client>> {
    async fn feed_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> Result<u32, CodecError> {
        let request = request.with_next_id(&mut self.codec_mut().next_id);
        let id = request.id();
        self.feed(request).await?;
        Ok(id)
    }

    async fn send_request(
        &mut self,
        request: Transaction<Built<'_>, Request>,
    ) -> Result<u32, CodecError> {
        let id = self.feed_request(request).await?;
        self.flush().await?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use hotline_proto::Opcode;

    use super::*;

    #[tokio::test]
    async fn feed_request_and_send_request_return_each_next_id() {
        let codec = TransactionCodec::for_client(Default::default());
        let mut sink = FramedWrite::new(Vec::new(), codec);
        let request = || Transaction::request(Opcode::ChatSend, vec![]);

        assert_eq!(sink.feed_request(request()).await.unwrap(), 1);
        assert_eq!(sink.send_request(request()).await.unwrap(), 2);
    }
}
