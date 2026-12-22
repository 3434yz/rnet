use bytes::{Buf, BufMut, Bytes, BytesMut};
use std::any::Any;
use std::io;

pub trait Codec: Send {
    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Box<dyn Any + Send>>>;
    fn encode(&mut self, msg: Box<dyn Any + Send>, dst: &mut BytesMut) -> io::Result<()>;
}

fn downcast_bytes(msg: Box<dyn Any + Send>) -> io::Result<Bytes> {
    let msg = match msg.downcast::<Bytes>() {
        Ok(b) => return Ok(*b),
        Err(m) => m,
    };
    let msg = match msg.downcast::<BytesMut>() {
        Ok(b) => return Ok(b.freeze()),
        Err(m) => m,
    };
    let msg = match msg.downcast::<Vec<u8>>() {
        Ok(v) => return Ok(Bytes::from(*v)),
        Err(m) => m,
    };
    let msg = match msg.downcast::<String>() {
        Ok(s) => return Ok(Bytes::from(*s)),
        Err(m) => m,
    };
    let _ = msg;
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported message type; expected Bytes, BytesMut, Vec<u8>, or String",
    ))
}

#[derive(Clone, Debug, Default)]
pub struct RawCodec;

impl Codec for RawCodec {
    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Box<dyn Any + Send>>> {
        if src.is_empty() {
            return Ok(None);
        }
        let len = src.len();
        Ok(Some(Box::new(src.split_to(len))))
    }

    fn encode(&mut self, msg: Box<dyn Any + Send>, dst: &mut BytesMut) -> io::Result<()> {
        let bytes = downcast_bytes(msg)?;
        dst.extend_from_slice(&bytes);
        Ok(())
    }
}

/// Delimiter-based framing codec (e.g., `\n` or `\r\n` line framing).
#[derive(Clone, Debug)]
pub struct DelimiterCodec {
    delimiter: Vec<u8>,
    max_frame_length: usize,
    strip_delimiter: bool,
}

impl DelimiterCodec {
    pub fn new(delimiter: impl Into<Vec<u8>>, max_frame_length: usize) -> Self {
        Self {
            delimiter: delimiter.into(),
            max_frame_length,
            strip_delimiter: true,
        }
    }

    pub fn line(max_frame_length: usize) -> Self {
        Self::new(b"\n".to_vec(), max_frame_length)
    }

    pub fn crlf(max_frame_length: usize) -> Self {
        Self::new(b"\r\n".to_vec(), max_frame_length)
    }

    pub fn strip_delimiter(mut self, strip: bool) -> Self {
        self.strip_delimiter = strip;
        self
    }
}

impl Codec for DelimiterCodec {
    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Box<dyn Any + Send>>> {
        if self.delimiter.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "delimiter cannot be empty",
            ));
        }

        let delim = &self.delimiter;
        let search_limit = src.len().min(self.max_frame_length + delim.len());
        let found = src[..search_limit]
            .windows(delim.len())
            .position(|w| w == delim.as_slice());

        if let Some(pos) = found {
            if pos > self.max_frame_length {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds max_frame_length",
                ));
            }
            let mut frame = src.split_to(pos + delim.len());
            if self.strip_delimiter {
                frame.truncate(pos);
            }
            return Ok(Some(Box::new(frame)));
        }

        if src.len() > self.max_frame_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame exceeds max_frame_length without delimiter",
            ));
        }

        Ok(None)
    }

    fn encode(&mut self, msg: Box<dyn Any + Send>, dst: &mut BytesMut) -> io::Result<()> {
        let bytes = downcast_bytes(msg)?;
        if bytes.len() > self.max_frame_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame exceeds max_frame_length",
            ));
        }
        dst.reserve(bytes.len() + self.delimiter.len());
        dst.extend_from_slice(&bytes);
        dst.extend_from_slice(&self.delimiter);
        Ok(())
    }
}

/// Fixed-length framing codec.
#[derive(Clone, Debug)]
pub struct FixedLengthFrameCodec {
    frame_length: usize,
}

impl FixedLengthFrameCodec {
    pub fn new(frame_length: usize) -> Self {
        Self { frame_length }
    }
}

impl Codec for FixedLengthFrameCodec {
    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Box<dyn Any + Send>>> {
        if self.frame_length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame_length must be > 0",
            ));
        }
        if src.len() < self.frame_length {
            return Ok(None);
        }
        Ok(Some(Box::new(src.split_to(self.frame_length))))
    }

    fn encode(&mut self, msg: Box<dyn Any + Send>, dst: &mut BytesMut) -> io::Result<()> {
        let bytes = downcast_bytes(msg)?;
        if bytes.len() != self.frame_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "expected frame of length {}, got {}",
                    self.frame_length,
                    bytes.len()
                ),
            ));
        }
        dst.extend_from_slice(&bytes);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteOrder {
    BigEndian,
    LittleEndian,
}

/// Length-prefixed binary framing codec (supports 1, 2, 4, or 8 byte headers).
#[derive(Clone, Debug)]
pub struct LengthFieldBasedFrameCodec {
    header_size: usize,
    byte_order: ByteOrder,
    max_frame_length: usize,
    strip_header: bool,
}

impl LengthFieldBasedFrameCodec {
    pub fn new(header_size: usize, max_frame_length: usize) -> Self {
        assert!(
            matches!(header_size, 1 | 2 | 4 | 8),
            "header_size must be 1, 2, 4, or 8"
        );
        Self {
            header_size,
            byte_order: ByteOrder::BigEndian,
            max_frame_length,
            strip_header: true,
        }
    }

    pub fn u32_be(max_frame_length: usize) -> Self {
        Self::new(4, max_frame_length)
    }

    pub fn u16_be(max_frame_length: usize) -> Self {
        Self::new(2, max_frame_length)
    }

    pub fn byte_order(mut self, order: ByteOrder) -> Self {
        self.byte_order = order;
        self
    }

    pub fn strip_header(mut self, strip: bool) -> Self {
        self.strip_header = strip;
        self
    }

    fn read_length(&self, header: &[u8]) -> usize {
        match (self.header_size, self.byte_order) {
            (1, _) => header[0] as usize,
            (2, ByteOrder::BigEndian) => u16::from_be_bytes([header[0], header[1]]) as usize,
            (2, ByteOrder::LittleEndian) => u16::from_le_bytes([header[0], header[1]]) as usize,
            (4, ByteOrder::BigEndian) => {
                u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize
            }
            (4, ByteOrder::LittleEndian) => {
                u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize
            }
            (8, ByteOrder::BigEndian) => u64::from_be_bytes([
                header[0], header[1], header[2], header[3], header[4], header[5], header[6],
                header[7],
            ]) as usize,
            (8, ByteOrder::LittleEndian) => u64::from_le_bytes([
                header[0], header[1], header[2], header[3], header[4], header[5], header[6],
                header[7],
            ]) as usize,
            _ => unreachable!(),
        }
    }

    fn write_length(&self, len: usize, dst: &mut BytesMut) -> io::Result<()> {
        match (self.header_size, self.byte_order) {
            (1, _) => {
                let v = u8::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "frame length overflows u8")
                })?;
                dst.put_u8(v);
            }
            (2, ByteOrder::BigEndian) => {
                let v = u16::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "frame length overflows u16")
                })?;
                dst.put_u16(v);
            }
            (2, ByteOrder::LittleEndian) => {
                let v = u16::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "frame length overflows u16")
                })?;
                dst.put_u16_le(v);
            }
            (4, ByteOrder::BigEndian) => {
                let v = u32::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "frame length overflows u32")
                })?;
                dst.put_u32(v);
            }
            (4, ByteOrder::LittleEndian) => {
                let v = u32::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "frame length overflows u32")
                })?;
                dst.put_u32_le(v);
            }
            (8, ByteOrder::BigEndian) => dst.put_u64(len as u64),
            (8, ByteOrder::LittleEndian) => dst.put_u64_le(len as u64),
            _ => unreachable!(),
        }
        Ok(())
    }
}

impl Codec for LengthFieldBasedFrameCodec {
    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Box<dyn Any + Send>>> {
        if src.len() < self.header_size {
            return Ok(None);
        }

        let body_len = self.read_length(&src[..self.header_size]);
        if body_len > self.max_frame_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "frame length {} exceeds max_frame_length {}",
                    body_len, self.max_frame_length
                ),
            ));
        }

        let total = self.header_size + body_len;
        if src.len() < total {
            return Ok(None);
        }

        let frame = if self.strip_header {
            src.advance(self.header_size);
            src.split_to(body_len)
        } else {
            src.split_to(total)
        };

        Ok(Some(Box::new(frame)))
    }

    fn encode(&mut self, msg: Box<dyn Any + Send>, dst: &mut BytesMut) -> io::Result<()> {
        let bytes = downcast_bytes(msg)?;
        if bytes.len() > self.max_frame_length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame length exceeds max_frame_length",
            ));
        }
        dst.reserve(self.header_size + bytes.len());
        self.write_length(bytes.len(), dst)?;
        dst.extend_from_slice(&bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_delimiter_codec() {
        let mut codec = DelimiterCodec::crlf(16);
        let mut buf = BytesMut::new();
        codec
            .encode(Box::new(String::from("hello")), &mut buf)
            .unwrap();
        assert_eq!(&buf[..], b"hello\r\n");

        let mut partial = BytesMut::from(&b"hel"[..]);
        assert!(codec.decode(&mut partial).unwrap().is_none());
        partial.extend_from_slice(b"lo\r\nworld\r\n");

        let f1 = codec
            .decode(&mut partial)
            .unwrap()
            .unwrap()
            .downcast::<BytesMut>()
            .unwrap();
        assert_eq!(&f1[..], b"hello");

        let f2 = codec
            .decode(&mut partial)
            .unwrap()
            .unwrap()
            .downcast::<BytesMut>()
            .unwrap();
        assert_eq!(&f2[..], b"world");
        assert!(partial.is_empty());
    }

    #[test]
    fn test_fixed_length_codec() {
        let mut codec = FixedLengthFrameCodec::new(4);
        let mut buf = BytesMut::from(&b"abcdef"[..]);
        let f1 = codec
            .decode(&mut buf)
            .unwrap()
            .unwrap()
            .downcast::<BytesMut>()
            .unwrap();
        assert_eq!(&f1[..], b"abcd");
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"gh");
        let f2 = codec
            .decode(&mut buf)
            .unwrap()
            .unwrap()
            .downcast::<BytesMut>()
            .unwrap();
        assert_eq!(&f2[..], b"efgh");
    }

    #[test]
    fn test_length_field_codec() {
        let mut codec = LengthFieldBasedFrameCodec::u32_be(1024);
        let mut buf = BytesMut::new();
        codec
            .encode(Box::new(Bytes::from_static(b"rnet-v2")), &mut buf)
            .unwrap();
        assert_eq!(buf.len(), 4 + 7);

        let decoded = codec
            .decode(&mut buf)
            .unwrap()
            .unwrap()
            .downcast::<BytesMut>()
            .unwrap();
        assert_eq!(&decoded[..], b"rnet-v2");
        assert!(buf.is_empty());

        // Oversized frame error
        let mut bad = BytesMut::new();
        bad.put_u32(2048);
        assert!(codec.decode(&mut bad).is_err());
    }
}
