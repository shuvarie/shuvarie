//! Content addressing: the one sha256 helper every layer keys blobs with.

/// The lowercase hex SHA-256 of `content`: the key of the attachment blob
/// table and every [`Attachment`](crate::Attachment)'s `sha256` field.
pub fn sha256_hex(content: &[u8]) -> String {
    use sha2::Digest;

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha2::Sha256::digest(content);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_the_known_vector_to_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn empty_input_hashes_to_the_empty_digest() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn a_changed_byte_changes_the_digest() {
        assert_ne!(sha256_hex(b"a"), sha256_hex(b"b"));
    }
}
