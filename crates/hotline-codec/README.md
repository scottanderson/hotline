# hotline-codec

A [`tokio_util`] codec that frames [Hotline] transactions.
`TransactionCodec` implements `Decoder` and `Encoder` for the
`Transaction` type of [`hotline-proto`]. Wrap a socket in
`tokio_util::codec::Framed` to get a `Stream` of transactions and a
`Sink` for them. The codec handles TCP fragmentation.

This crate is unstable. Each 0.x minor release can break its API.

[`tokio_util`]: https://docs.rs/tokio-util
[Hotline]: https://en.wikipedia.org/wiki/Hotline_Communications
[`hotline-proto`]: https://crates.io/crates/hotline-proto

## Example

```rust
use anyhow::Context;
use bytes::BytesMut;
use hotline_codec::{RequestSink, TransactionCodec};
use hotline_proto::{Field, FieldId, Opcode, Transaction};
use tokio_util::codec::{Decoder, FramedWrite};

fn main() -> anyhow::Result<()> {
    let client = TransactionCodec::for_client(Default::default());
    let mut server = TransactionCodec::for_server(Default::default());

    let mut sink = FramedWrite::new(Vec::new(), client);
    let request = Transaction::request(
        Opcode::ChatSend,
        vec![Field::string(FieldId::Data, "Hello")],
    );
    let id = futures::executor::block_on(sink.send_request(request))?;
    assert_eq!(id, 1);

    let mut buf = BytesMut::from(&sink.get_ref()[..]);
    let received = server.decode(&mut buf)?.context("no whole transaction")?;
    let text = received.field(FieldId::Data).context("no Data field")?.as_string();
    assert_eq!(text, "Hello");
    Ok(())
}
```

Each codec reads its text encoding from an `EncodingHandle`. A
change to the handle applies to the next transaction.

Each request, from either end, gets the next ID of its connection. The
IDs start at 1 and skip 0. A reply keeps the ID of its request.

A codec has a role. A client codec, from `TransactionCodec::for_client`,
encodes only a request with its ID. `RequestSink::feed_request` and
`send_request` give a request its ID on a client codec's sink and return
the ID. A server codec, from `TransactionCodec::for_server`, encodes
requests and replies. It gives each request its ID when it encodes it.

## The other crates

This crate is part of [hotline-rs]. [`hotline-client`] and
[`hotline-server`] use it for their connections.

[hotline-rs]: https://github.com/scottanderson/hotline
[`hotline-client`]: https://crates.io/crates/hotline-client
[`hotline-server`]: https://crates.io/crates/hotline-server

## License

MIT or Apache-2.0, at your option.
