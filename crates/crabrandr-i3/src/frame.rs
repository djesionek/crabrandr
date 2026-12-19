//! Message framing: `"i3-ipc"`, payload length and message type (both `u32`, native
//! byte order), then the payload.

use std::io::{Read, Write};

use crate::error::{Error, Result};

const MAGIC: &[u8; 6] = b"i3-ipc";
/// Replies are bounded so a broken peer cannot make us allocate without limit.
const MAX_PAYLOAD: u32 = 256 * 1024 * 1024;

/// Writes one message.
pub fn write_message(w: &mut impl Write, kind: u32, payload: &[u8]) -> Result<()> {
    let len =
        u32::try_from(payload.len()).map_err(|_| Error::Protocol("payload too large".into()))?;
    let mut buf = Vec::with_capacity(14 + payload.len());
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(&kind.to_ne_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

/// Reads one message and returns its type and payload. EOF yields `Error::Io`.
pub fn read_message(r: &mut impl Read) -> Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 14];
    r.read_exact(&mut header)?;
    if &header[..6] != MAGIC {
        return Err(Error::Protocol("bad magic string".into()));
    }
    let len = u32::from_ne_bytes([header[6], header[7], header[8], header[9]]);
    let kind = u32::from_ne_bytes([header[10], header[11], header[12], header[13]]);
    if len > MAX_PAYLOAD {
        return Err(Error::Protocol(format!(
            "payload of {len} bytes is too large"
        )));
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    Ok((kind, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut buf = Vec::new();
        write_message(&mut buf, 4, b"{}").unwrap();
        assert_eq!(&buf[..6], b"i3-ipc");
        assert_eq!(buf.len(), 16);
        let (kind, payload) = read_message(&mut buf.as_slice()).unwrap();
        assert_eq!((kind, payload.as_slice()), (4, &b"{}"[..]));
    }

    #[test]
    fn rejects_bad_magic() {
        let mut data = vec![0u8; 14];
        data[..6].copy_from_slice(b"i4-ipc");
        assert!(matches!(
            read_message(&mut data.as_slice()),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn truncated_message_is_io_error() {
        let mut buf = Vec::new();
        write_message(&mut buf, 0, b"abcdef").unwrap();
        buf.truncate(buf.len() - 2);
        assert!(matches!(
            read_message(&mut buf.as_slice()),
            Err(Error::Io(_))
        ));
    }
}
