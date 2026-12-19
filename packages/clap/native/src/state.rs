//! The format of the state the default `Plugin.save` writes: a magic, a format version and a
//! length-prefixed payload (real-time design 9.2), so that a state of another plugin, of a later
//! format or a truncated one is refused instead of read as parameter values.
//!
//! ```text
//! offset  size  field
//! 0       4     magic "CLBS" (Colibri state)
//! 4       4     format version, little-endian (1)
//! 8       4     payload length in bytes, little-endian
//! 12      n     payload: u32 parameter count, then one little-endian f64 per parameter
//! ```

/// The first four bytes of a state.
pub const MAGIC: [u8; 4] = *b"CLBS";
/// The version of the format this code writes and reads.
pub const VERSION: u32 = 1;
/// The size of the header: magic, version, payload length.
pub const HEADER: usize = 12;

/// The state of `values`, in the format above.
pub fn encode(values: &[f64]) -> Vec<u8> {
    let payload = 4 + values.len() * 8;
    let mut out = Vec::with_capacity(HEADER + payload);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(payload as u32).to_le_bytes());
    out.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// The parameter values of a state, or why it is not one this version reads.
pub fn decode(data: &[u8]) -> Result<Vec<f64>, String> {
    if data.len() < HEADER {
        return Err(format!(
            "the state is {} bytes, shorter than its header of {HEADER}",
            data.len()
        ));
    }
    if data[..4] != MAGIC {
        return Err("the data is not a state of this kind (wrong magic)".to_string());
    }
    let word = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    let version = word(4);
    if version != VERSION {
        return Err(format!(
            "the state is of format {version}, this plugin reads format {VERSION}"
        ));
    }
    let len = word(8) as usize;
    if data.len() - HEADER != len {
        return Err(format!(
            "the state says its payload is {len} bytes, and {} follow the header",
            data.len() - HEADER
        ));
    }
    if len < 4 {
        return Err("the state's payload has no parameter count".to_string());
    }
    let count = word(HEADER) as usize;
    if count.checked_mul(8).and_then(|n| n.checked_add(4)) != Some(len) {
        return Err(format!(
            "the state holds {count} parameters, which do not fit its payload of {len} bytes"
        ));
    }
    Ok((0..count)
        .map(|i| {
            let at = HEADER + 4 + i * 8;
            let mut b = [0u8; 8];
            b.copy_from_slice(&data[at..at + 8]);
            f64::from_le_bytes(b)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_round_trips() {
        let values = [0.0, -6.5, 1e300, f64::MIN_POSITIVE, -0.0];
        let data = encode(&values);
        assert_eq!(&data[..4], b"CLBS");
        assert_eq!(data.len(), HEADER + 4 + 5 * 8);
        let back = decode(&data).unwrap();
        assert_eq!(back.len(), values.len());
        for (a, b) in back.iter().zip(values) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert_eq!(decode(&encode(&[])).unwrap(), Vec::<f64>::new());
    }

    #[test]
    fn a_damaged_state_is_refused_with_a_reason() {
        let good = encode(&[1.0, 2.0]);
        assert!(decode(&good[..5]).unwrap_err().contains("shorter"));
        let mut bad = good.clone();
        bad[0] = b'X';
        assert!(decode(&bad).unwrap_err().contains("magic"));
        let mut later = good.clone();
        later[4] = 2;
        assert!(decode(&later).unwrap_err().contains("format 2"));
        assert!(
            decode(&good[..good.len() - 1])
                .unwrap_err()
                .contains("payload")
        );
        let mut count = good.clone();
        count[HEADER] = 9;
        assert!(decode(&count).unwrap_err().contains("do not fit"));
        // A length that overflows the arithmetic is refused, not wrapped.
        let mut huge = encode(&[]);
        huge[HEADER..HEADER + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&huge).is_err());
    }
}
