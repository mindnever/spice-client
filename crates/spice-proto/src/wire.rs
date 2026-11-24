//! Little-endian readers/writers with SPICE pointer semantics.

use crate::{ProtoError, Result};

/// Cursor over a message body. Pointers inside SPICE messages are `u32`
/// offsets from the *start of the message*, so the reader keeps the whole
/// message around and can jump to any offset with [`Reader::at`].
#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    msg: &'a [u8],
    pos: usize,
}

macro_rules! read_le {
    ($($name:ident: $ty:ty),* $(,)?) => {$(
        #[inline]
        pub fn $name(&mut self) -> Result<$ty> {
            const N: usize = std::mem::size_of::<$ty>();
            let bytes = self.bytes(N)?;
            Ok(<$ty>::from_le_bytes(bytes.try_into().expect("length checked")))
        }
    )*};
}

impl<'a> Reader<'a> {
    pub fn new(msg: &'a [u8]) -> Self {
        Self { msg, pos: 0 }
    }

    read_le!(u8: u8, u16: u16, u32: u32, u64: u64, i16: i16, i32: i32, i64: i64);

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(ProtoError::Truncated)?;
        let out = self.msg.get(self.pos..end).ok_or(ProtoError::Truncated)?;
        self.pos = end;
        Ok(out)
    }

    /// Everything from the current position to the end of the message.
    pub fn rest(&mut self) -> &'a [u8] {
        let out = &self.msg[self.pos.min(self.msg.len())..];
        self.pos = self.msg.len();
        out
    }

    pub fn remaining(&self) -> usize {
        self.msg.len().saturating_sub(self.pos)
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    /// A reader positioned at absolute `offset` within the same message.
    pub fn at(&self, offset: u32) -> Result<Self> {
        if offset as usize > self.msg.len() {
            return Err(ProtoError::BadPointer(offset));
        }
        Ok(Self { msg: self.msg, pos: offset as usize })
    }

    /// Reads a `u32` pointer; `None` for a null (zero) pointer.
    pub fn ptr(&mut self) -> Result<Option<Self>> {
        match self.u32()? {
            0 => Ok(None),
            off => self.at(off).map(Some),
        }
    }

    /// Reads `count` elements with `f`, guarding against absurd counts.
    pub fn array<T>(
        &mut self,
        count: usize,
        elem_size: usize,
        mut f: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        if count.saturating_mul(elem_size) > self.remaining() {
            return Err(ProtoError::Truncated);
        }
        (0..count).map(|_| f(self)).collect()
    }
}

/// Growable little-endian writer.
#[derive(Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

macro_rules! write_le {
    ($($name:ident: $ty:ty),* $(,)?) => {$(
        #[inline]
        pub fn $name(&mut self, v: $ty) -> &mut Self {
            self.buf.extend_from_slice(&v.to_le_bytes());
            self
        }
    )*};
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(n: usize) -> Self {
        Self { buf: Vec::with_capacity(n) }
    }

    write_le!(u8: u8, u16: u16, u32: u32, u64: u64, i16: i16, i32: i32, i64: i64);

    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Overwrites a previously written `u32` (e.g. to patch a pointer).
    pub fn patch_u32(&mut self, at: usize, v: u32) {
        self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_pointers() {
        let mut w = Writer::new();
        w.u32(8).u16(0xbeef).u16(0).u32(0xdead_beef);
        let buf = w.into_inner();
        let mut r = Reader::new(&buf);
        let mut target = r.ptr().unwrap().unwrap();
        assert_eq!(r.u16().unwrap(), 0xbeef);
        assert_eq!(target.u32().unwrap(), 0xdead_beef);
        assert!(target.u8().is_err());
        assert!(Reader::new(&[0xff, 0, 0, 0]).ptr().is_err());
        assert!(Reader::new(&[0, 0, 0, 0]).ptr().unwrap().is_none());
    }
}
