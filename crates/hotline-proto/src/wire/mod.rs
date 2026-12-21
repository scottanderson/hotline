//! Readers and writers of wire buffers.
//!
//! [`ArrayWriter`] writes a `[u8; N]` on the stack when the size is known
//! at compile time, and [`VecWriter`], a `Vec<u8>` with the [`Writer`]
//! methods, when it is not. A [`Writer`] chain on a `&mut Vec<u8>` appends
//! to it, and [`Writer::finish`] takes a new buffer out of its chain.
//!
//! [`Writer::put`] and [`ArrayWriter::put`] write a [`FixedEncode`] value.
//!
//! [`TextWriter::pstring`] and [`TextWriter::try_put`] exist only after
//! [`Writer::with_encoding`], so a text without an encoding does not
//! compile.
//!
//! [`ArrayReader`] reads an `N`-byte array. [`SliceReader`] reads a
//! borrowed buffer of unknown length, such as one that [`VecWriter`] wrote.
//!
//! [`SliceReader::get`] reads a [`Decode`](crate::Decode) value, and
//! [`ArrayReader::get`] reads a [`FixedDecode`] value. A value with text
//! needs [`SliceReader::with_encoding`] first.

mod array_reader;
mod array_writer;
mod fixed_decode;
mod fixed_encode;
mod no_encoding;
mod placeholder;
mod slice_reader;
mod text_writer;
mod with_encoding;
mod writer;

pub use array_reader::ArrayReader;
pub use array_writer::ArrayWriter;
pub use fixed_decode::FixedDecode;
pub use fixed_encode::FixedEncode;
pub use no_encoding::NoEncoding;
pub(crate) use placeholder::Placeholder;
pub use slice_reader::SliceReader;
pub use text_writer::TextWriter;
pub use with_encoding::WithEncoding;
pub use writer::{VecWriter, Writer};
