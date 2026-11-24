//! Cursor channel messages.

use crate::{Reader, Result};

/// `cursor_flags`.
pub mod flags {
    pub const NONE: u16 = 1 << 0;
    pub const CACHE_ME: u16 = 1 << 1;
    pub const FROM_CACHE: u16 = 1 << 2;
}

/// `cursor_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorType {
    Alpha,
    Mono,
    Color4,
    Color8,
    Color16,
    Color24,
    Color32,
    Unknown(u8),
}

impl CursorType {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Alpha,
            1 => Self::Mono,
            2 => Self::Color4,
            3 => Self::Color8,
            4 => Self::Color16,
            5 => Self::Color24,
            6 => Self::Color32,
            v => Self::Unknown(v),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorHeader {
    pub unique: u64,
    pub cursor_type: CursorType,
    pub width: u16,
    pub height: u16,
    pub hot_spot_x: u16,
    pub hot_spot_y: u16,
}

/// A cursor shape description (`SpiceCursor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor<'a> {
    pub flags: u16,
    /// Absent when `flags` contains [`flags::NONE`].
    pub header: Option<CursorHeader>,
    pub data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn read(r: &mut Reader<'a>) -> Result<Self> {
        let flags = r.u16()?;
        let header = if flags & flags::NONE == 0 {
            Some(CursorHeader {
                unique: r.u64()?,
                cursor_type: CursorType::from_u8(r.u8()?),
                width: r.u16()?,
                height: r.u16()?,
                hot_spot_x: r.u16()?,
                hot_spot_y: r.u16()?,
            })
        } else {
            None
        };
        Ok(Self { flags, header, data: r.rest() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg<'a> {
    Init { x: i16, y: i16, visible: bool, cursor: Cursor<'a> },
    Reset,
    Set { x: i16, y: i16, visible: bool, cursor: Cursor<'a> },
    Move { x: i16, y: i16 },
    Hide,
    Trail,
    InvalOne(u64),
    InvalAll,
    Other(u16),
}

impl<'a> ServerMsg<'a> {
    pub fn decode(ty: u16, body: &'a [u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        Ok(match ty {
            101 => {
                let (x, y) = (r.i16()?, r.i16()?);
                let _trail_length = r.u16()?;
                let _trail_frequency = r.u16()?;
                let visible = r.u8()? != 0;
                Self::Init { x, y, visible, cursor: Cursor::read(&mut r)? }
            }
            102 => Self::Reset,
            103 => {
                let (x, y) = (r.i16()?, r.i16()?);
                let visible = r.u8()? != 0;
                Self::Set { x, y, visible, cursor: Cursor::read(&mut r)? }
            }
            104 => Self::Move { x: r.i16()?, y: r.i16()? },
            105 => Self::Hide,
            106 => Self::Trail,
            107 => Self::InvalOne(r.u64()?),
            108 => Self::InvalAll,
            other => Self::Other(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Writer;

    #[test]
    fn set_with_alpha_cursor() {
        let mut w = Writer::new();
        w.i16(10).i16(-2).u8(1);
        w.u16(flags::CACHE_ME).u64(77).u8(0).u16(1).u16(1).u16(0).u16(0);
        w.u32(0xff11_2233);
        let body = w.into_inner();
        let ServerMsg::Set { x, y, visible, cursor } = ServerMsg::decode(103, &body).unwrap() else { panic!() };
        assert_eq!((x, y, visible), (10, -2, true));
        let h = cursor.header.unwrap();
        assert_eq!((h.unique, h.cursor_type, h.width), (77, CursorType::Alpha, 1));
        assert_eq!(cursor.data, &[0x33, 0x22, 0x11, 0xff]);
    }
}
