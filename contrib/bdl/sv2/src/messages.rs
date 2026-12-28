//! The few messages of the Stratum V2 mining protocol that a miner needs.
//! <https://github.com/stratum-mining/sv2-spec/blob/main/05-Mining-Protocol.md>

pub const SETUP: u8 = 0x00;
pub const SETUP_OK: u8 = 0x01;
pub const SETUP_ERROR: u8 = 0x02;
pub const OPEN_STANDARD: u8 = 0x10;
pub const OPEN_STANDARD_OK: u8 = 0x11;
pub const OPEN_ERROR: u8 = 0x12;
pub const OPEN_EXTENDED: u8 = 0x13;
pub const OPEN_EXTENDED_OK: u8 = 0x14;
pub const NEW_JOB: u8 = 0x15;
pub const UPDATE_CHANNEL: u8 = 0x16;
pub const CLOSE_CHANNEL: u8 = 0x18;
pub const SUBMIT_STANDARD: u8 = 0x1a;
pub const SUBMIT_EXTENDED: u8 = 0x1b;
pub const SUBMIT_OK: u8 = 0x1c;
pub const SUBMIT_ERROR: u8 = 0x1d;
pub const NEW_EXTENDED_JOB: u8 = 0x1f;
pub const NEW_PREV_HASH: u8 = 0x20;
pub const SET_TARGET: u8 = 0x21;

pub const HEADER: usize = 6;
const CHANNEL: u16 = 0x8000;

/// Type and length of a frame.
pub fn header(raw: &[u8]) -> (u8, usize) {
    (raw[2], u32::from_le_bytes([raw[3], raw[4], raw[5], 0]) as usize)
}

/// Writes a message.
#[derive(Default)]
pub struct Out(Vec<u8>);

impl Out {
    pub fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    pub fn u16(mut self, v: u16) -> Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    pub fn raw(mut self, v: &[u8]) -> Self {
        self.0.extend(v);
        self
    }
    /// Up to 255 bytes, after their length.
    pub fn short(self, v: &[u8]) -> Self {
        let v = &v[..v.len().min(255)];
        self.u8(v.len() as u8).raw(v)
    }
    /// Up to 65,535 bytes, after their length.
    pub fn long(self, v: &[u8]) -> Self {
        assert!(v.len() <= u16::MAX as usize);
        self.u16(v.len() as u16).raw(v)
    }
    pub fn frame(self, kind: u8) -> Vec<u8> {
        let on_channel = matches!(
            kind,
            NEW_JOB
                | NEW_EXTENDED_JOB
                | NEW_PREV_HASH
                | SET_TARGET
                | SUBMIT_OK
                | SUBMIT_ERROR
                | SUBMIT_STANDARD
                | SUBMIT_EXTENDED
        );
        let mut out = if on_channel { CHANNEL } else { 0 }.to_le_bytes().to_vec();
        out.push(kind);
        out.extend(&(self.0.len() as u32).to_le_bytes()[..3]);
        out.extend(self.0);
        out
    }
}

/// Reads a message. `None`: it is too short.
pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    pub fn raw(&mut self, size: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(size)?;
        self.0 = tail;
        Some(head)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.raw(1)?[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.raw(2)?.try_into().ok()?))
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.raw(4)?.try_into().ok()?))
    }
    pub fn u256(&mut self) -> Option<[u8; 32]> {
        self.raw(32)?.try_into().ok()
    }
    pub fn short(&mut self) -> Option<&'a [u8]> {
        let size = self.u8()?;
        self.raw(size.into())
    }
    pub fn long(&mut self) -> Option<&'a [u8]> {
        let size = self.u16()?;
        self.raw(size.into())
    }
}
