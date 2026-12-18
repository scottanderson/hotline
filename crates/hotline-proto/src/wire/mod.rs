//! Readers and writers of wire buffers.
//!
//! [`ArrayWriter`] writes a `[u8; N]` on the stack when the size is known
//! at compile time, and [`VecWriter`], a `Vec<u8>` with the [`Writer`]
//! methods, when it is not. A [`Writer`] chain on a `&mut Vec<u8>` appends
//! to it, and [`Writer::finish`] takes a new buffer out of its chain.
//!
//! [`TextWriter::pstring`] exists only after [`Writer::with_encoding`], so a
//! `pstring` without an encoding does not compile.
//!
//! [`ArrayReader`] reads an `N`-byte array. [`SliceReader`] reads a
//! borrowed buffer of unknown length, such as one that [`VecWriter`] wrote.

mod array_reader;
mod fixed;
mod no_encoding;
mod placeholder;
mod slice_reader;
mod storage;
mod text_writer;
mod with_encoding;
mod writer;

pub use array_reader::ArrayReader;
pub use fixed::Fixed;
pub use no_encoding::NoEncoding;
pub(crate) use placeholder::Placeholder;
pub use slice_reader::SliceReader;
pub use storage::Storage;
pub use text_writer::TextWriter;
pub use with_encoding::WithEncoding;
pub use writer::{ArrayWriter, VecWriter, Writer};
