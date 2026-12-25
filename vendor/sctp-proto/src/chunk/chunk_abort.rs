use super::{chunk_header::*, chunk_type::*, *};
use crate::util::{PADDING_MULTIPLE, get_padding_size};

use alloc::string::ToString;

///Abort represents an SCTP Chunk of type ABORT
///
///The ABORT chunk is sent to the peer of an association to close the
///association.  The ABORT chunk may contain Cause Parameters to inform
///the receiver about the reason of the abort.  DATA chunks MUST NOT be
///bundled with ABORT.  Control chunks (except for INIT, INIT ACK, and
///SHUTDOWN COMPLETE) MAY be bundled with an ABORT, but they MUST be
///placed before the ABORT in the SCTP packet or they will be ignored by
///the receiver.
///
/// 0                   1                   2                   3
/// 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
///+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///|   Type = 6    |Reserved     |T|           Length              |
///+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///|                                                               |
///|                   zero or more Error Causes                   |
///|                                                               |
///+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
#[derive(Default, Debug, Clone)]
pub(crate) struct ChunkAbort {
    pub(crate) error_causes: Vec<ErrorCause>,
}

/// String makes chunkAbort printable
impl fmt::Display for ChunkAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut res = vec![self.header().to_string()];

        for cause in &self.error_causes {
            res.push(format!(" - {}", cause));
        }

        write!(f, "{}", res.join("\n"))
    }
}

impl Chunk for ChunkAbort {
    fn header(&self) -> ChunkHeader {
        ChunkHeader {
            typ: CT_ABORT,
            flags: 0,
            value_length: self.value_length() as u16,
        }
    }

    fn unmarshal(raw: &Bytes) -> Result<Self> {
        let header = ChunkHeader::unmarshal(raw)?;

        if header.typ != CT_ABORT {
            return Err(Error::ErrChunkTypeNotAbort);
        }

        let value_end = CHUNK_HEADER_SIZE + header.value_length();
        let mut error_causes = vec![];
        let mut offset = CHUNK_HEADER_SIZE;
        while offset < value_end {
            if offset + ERROR_CAUSE_HEADER_LENGTH > value_end {
                return Err(Error::ErrInvalidChunkSize);
            }
            let e = ErrorCause::unmarshal(&raw.slice(offset..value_end))?;
            let e_len = e.length();
            offset += e_len;
            error_causes.push(e);
            if offset < value_end {
                let pad = get_padding_size(e_len);
                if offset + pad >= value_end {
                    return Err(Error::ErrInvalidChunkSize);
                }
                offset += pad;
            }
        }

        Ok(ChunkAbort { error_causes })
    }

    fn marshal_to(&self, buf: &mut BytesMut) -> Result<usize> {
        self.header().marshal_to(buf)?;
        for (idx, ec) in self.error_causes.iter().enumerate() {
            let raw = ec.marshal();
            let len = raw.len();
            buf.extend(raw);
            if idx + 1 < self.error_causes.len() {
                let pad = get_padding_size(len);
                if pad != 0 {
                    buf.extend_from_slice(&[0u8; PADDING_MULTIPLE][..pad]);
                }
            }
        }
        Ok(buf.len())
    }

    fn check(&self) -> Result<()> {
        Ok(())
    }

    fn value_length(&self) -> usize {
        let mut l = 0;
        for (idx, ec) in self.error_causes.iter().enumerate() {
            let len = ec.length();
            l += len;
            if idx + 1 < self.error_causes.len() {
                l += get_padding_size(len);
            }
        }
        l
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}
