# hotline-proto

The wire format of the [Hotline] protocol (`TRTP`). It encodes and
decodes transactions, fields, the handshakes, and the `HTXF` file
transfer framing. It has no I/O and no async, so you can use it in a
dissector, a fuzzer, or a synchronous program.

This crate is unstable. Each 0.x minor release can break its API.

[Hotline]: https://en.wikipedia.org/wiki/Hotline_Communications

## Example

```rust
use anyhow::Context;
use hotline_proto::{
    text_encoding, Field, FieldId, Incoming, Opcode, TransCounter, Transaction, TryEncode,
};

fn main() -> anyhow::Result<()> {
    let encoding = text_encoding::DEFAULT;
    let mut ids = TransCounter::new();
    let request = Transaction::request(
        Opcode::ChatSend,
        vec![Field::string(FieldId::Data, "Hello")],
    )
    .with_next_id(&mut ids);
    let bytes = request.try_encode(encoding)?;

    let received = Incoming::decode(&bytes, encoding)?;
    let text = received.field(FieldId::Data).context("no Data field")?.as_string();
    assert_eq!(text, "Hello");
    Ok(())
}
```

## Design

- `Opcode` and `FieldId` each cover both directions. Their variants
  use the names of the `myTran_*` and `myField_*` constants in the
  protocol reference, and `Debug` prints those names.
- `Transaction` does not store the two length fields or the field
  count. `try_encode` calculates them. `TransactionHeader` is the
  20-byte prefix, which a streaming decoder reads before the body.
- A `Transaction` has a kind, which gives its direction and its type.
  `IncomingRequest` and `IncomingReply` were read off the wire.
  `OutgoingRequest`, `StampedRequest` and `OutgoingReply` are to send.
  A `StampedRequest` has its ID. `Incoming` and `Outgoing` hold a
  request or a reply.
- The `TryEncode` trait writes a value that can fail to encode, such as
  a `Field`, a `Fields`, an `HlPath`, a `StampedRequest` or an
  `OutgoingReply`. No other kind of transaction encodes. The `Encode`
  trait writes a value that always encodes, such as a `FieldValue` or a
  `FileNameWithInfo`. Each `Encode` value is also a `TryEncode` value.
- Each type has one path. The core types, such as `Transaction`, `Field`
  and `Opcode`, are at the crate root. The other types are in their
  modules: `consts`, `htxf`, `text_encoding`, `types` and `wire`. An
  item that only this crate uses is `pub(crate)`.
- Every text conversion takes the connection's `Encoding`.
  The default is Mac OS Roman.

## The other crates

This crate is part of [hotline-rs]. [`hotline-codec`] frames
transactions on a Tokio stream. [`hotline-client`] and
[`hotline-server`] are async sessions on top of it.

[hotline-rs]: https://github.com/scottanderson/hotline
[`hotline-codec`]: https://crates.io/crates/hotline-codec
[`hotline-client`]: https://crates.io/crates/hotline-client
[`hotline-server`]: https://crates.io/crates/hotline-server

## License

MIT or Apache-2.0, at your option.
