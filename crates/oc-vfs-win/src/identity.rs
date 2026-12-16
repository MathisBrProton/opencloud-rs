use std::fmt;

const MAGIC: &[u8; 4] = b"OCRS";
const VERSION: u8 = 1;
const MAX_IDENTITY_BYTES: usize = 4096;

/// Compact binary identity stored inside Windows Cloud Filter placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub space_id: String,
    pub remote_id: String,
    pub rel_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityDecodeError(&'static str);

impl fmt::Display for IdentityDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for IdentityDecodeError {}

impl FileIdentity {
    pub fn encode(&self) -> Result<Vec<u8>, IdentityDecodeError> {
        let mut buf = Vec::with_capacity(
            4 + 1 + 2 + self.space_id.len() + 2 + self.remote_id.len() + 2 + self.rel_path.len(),
        );
        buf.extend_from_slice(MAGIC);
        buf.push(VERSION);
        push_str(&mut buf, &self.space_id)?;
        push_str(&mut buf, &self.remote_id)?;
        push_str(&mut buf, &self.rel_path)?;
        if buf.len() > MAX_IDENTITY_BYTES {
            return Err(IdentityDecodeError("file identity exceeds 4096-byte CFAPI limit"));
        }
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, IdentityDecodeError> {
        if bytes.len() < 5 || &bytes[..4] != MAGIC {
            return Err(IdentityDecodeError("invalid file identity magic"));
        }
        if bytes[4] != VERSION {
            return Err(IdentityDecodeError("unsupported file identity version"));
        }
        let mut cursor = 5;
        let space_id = read_str(bytes, &mut cursor)?;
        let remote_id = read_str(bytes, &mut cursor)?;
        let rel_path = read_str(bytes, &mut cursor)?;
        Ok(Self {
            space_id,
            remote_id,
            rel_path,
        })
    }
}

fn push_str(buf: &mut Vec<u8>, s: &str) -> Result<(), IdentityDecodeError> {
    let len = u16::try_from(s.len()).map_err(|_| IdentityDecodeError("field too long"))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_str(bytes: &[u8], cursor: &mut usize) -> Result<String, IdentityDecodeError> {
    if *cursor + 2 > bytes.len() {
        return Err(IdentityDecodeError("truncated identity length"));
    }
    let len = u16::from_le_bytes([bytes[*cursor], bytes[*cursor + 1]]) as usize;
    *cursor += 2;
    if *cursor + len > bytes.len() {
        return Err(IdentityDecodeError("truncated identity string"));
    }
    let s = std::str::from_utf8(&bytes[*cursor..*cursor + len])
        .map_err(|_| IdentityDecodeError("non-utf8 identity string"))?
        .to_string();
    *cursor += len;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_file_identity() {
        let id = FileIdentity {
            space_id: "76fa24c2$cfa566b6".into(),
            remote_id: "file-42".into(),
            rel_path: "Projets/notes #1.md".into(),
        };
        let encoded = id.encode().unwrap();
        let decoded = FileIdentity::decode(&encoded).unwrap();
        assert_eq!(decoded, id);
    }

    #[test]
    fn rejects_corrupt_identity() {
        assert!(FileIdentity::decode(b"BAD!").is_err());
        assert!(FileIdentity::decode(b"OCRS\x02\x00\x00").is_err());
        assert!(FileIdentity::decode(b"OCRS\x01\x05\x00ab").is_err());
    }
}
