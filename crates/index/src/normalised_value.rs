//! `NormalisedValue` — the 16-byte order-preserving value prefix in term
//! dictionary keys (INDEX-DESIGN§4.2).

use mimisbrunnr_types::Value;

/// Length in bytes of a [`NormalisedValue`].
pub const NORMALISED_VALUE_LEN: usize = 16;

/// Bytes of a text or blob value a [`NormalisedValue`] holds.
const PREFIX_LEN: usize = 14;

/// Order-preserving 16-byte encoding of a [`Value`]: comparing two as byte
/// strings orders the values of one type they encode, up to texts and blobs
/// sharing their first 14 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NormalisedValue(pub [u8; NORMALISED_VALUE_LEN]);

impl NormalisedValue {
    /// The encoding of `value` and whether it holds the whole value (`EXACT`).
    pub fn of(value: &Value) -> (Self, bool) {
        let mut out = [0u8; NORMALISED_VALUE_LEN];
        let exact = match value {
            Value::Int(number) | Value::Timestamp(number) => {
                out[..8].copy_from_slice(&((*number as u64) ^ (1 << 63)).to_be_bytes());
                true
            }
            Value::Float(number) => {
                // `-0.0` and `0.0` are one value (INDEX-DESIGN§1.1).
                let bits = if *number == 0.0 { 0 } else { number.to_bits() };
                let ordered = if bits >> 63 == 0 { bits ^ (1 << 63) } else { !bits };
                out[..8].copy_from_slice(&ordered.to_be_bytes());
                true
            }
            Value::Text(text) => prefix_of(text.as_bytes(), &mut out),
            Value::Blob(bytes) => prefix_of(bytes, &mut out),
        };
        (Self(out), exact)
    }

    /// The smallest encoding sharing this one's first 14 bytes: where a scan
    /// starts so that it meets every value with that prefix.
    pub fn prefix_floor(mut self) -> Self {
        self.0[PREFIX_LEN..].fill(0);
        self
    }

    /// The largest encoding sharing this one's first 14 bytes.
    pub fn prefix_ceiling(mut self) -> Self {
        self.0[PREFIX_LEN..].fill(0xFF);
        self
    }

    /// The bounds of every text starting with `prefix`, inclusive.
    pub fn text_prefix_bounds(prefix: &str) -> (Self, Self) {
        let bytes = prefix.as_bytes();
        let taken = bytes.len().min(PREFIX_LEN);
        let mut floor = [0u8; NORMALISED_VALUE_LEN];
        floor[..taken].copy_from_slice(&bytes[..taken]);
        let mut ceiling = [0xFFu8; NORMALISED_VALUE_LEN];
        ceiling[..taken].copy_from_slice(&bytes[..taken]);
        (Self(floor), Self(ceiling))
    }
}

/// First 14 bytes, then `min(length, 255)`, then `1` if longer than 14.
fn prefix_of(bytes: &[u8], out: &mut [u8; NORMALISED_VALUE_LEN]) -> bool {
    let taken = bytes.len().min(PREFIX_LEN);
    out[..taken].copy_from_slice(&bytes[..taken]);
    out[PREFIX_LEN] = bytes.len().min(255) as u8;
    let exact = bytes.len() <= PREFIX_LEN;
    out[PREFIX_LEN + 1] = u8::from(!exact);
    exact
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalised(value: Value) -> NormalisedValue {
        NormalisedValue::of(&value).0
    }

    #[test]
    fn encodings_match_the_spec() {
        let mut expected = [0u8; 16];
        expected[..8].copy_from_slice(&[0x80, 0, 0, 0, 0, 0, 0, 5]);
        assert_eq!(normalised(Value::Int(5)).0, expected);
        assert_eq!(normalised(Value::Timestamp(5)).0, expected);

        let mut expected = [0u8; 16];
        expected[..8].copy_from_slice(&(1.0f64.to_bits() ^ (1 << 63)).to_be_bytes());
        assert_eq!(normalised(Value::Float(1.0)).0, expected);

        let mut expected = [0u8; 16];
        expected[..3].copy_from_slice(b"abc");
        expected[14] = 3;
        assert_eq!(NormalisedValue::of(&Value::Text("abc".into())), (NormalisedValue(expected), true));

        let long = "abcdefghijklmnopq";
        let mut expected = [0u8; 16];
        expected[..14].copy_from_slice(&long.as_bytes()[..14]);
        expected[14] = 17;
        expected[15] = 1;
        assert_eq!(NormalisedValue::of(&Value::Text(long.into())), (NormalisedValue(expected), false));
        assert!(!NormalisedValue::of(&Value::Blob(vec![7; 15])).1);
        assert!(NormalisedValue::of(&Value::Blob(vec![7; 14])).1);
    }

    #[test]
    fn byte_order_is_value_order() {
        let ints = [i64::MIN, -5, 0, 5, i64::MAX].map(|n| normalised(Value::Int(n)));
        assert!(ints.windows(2).all(|pair| pair[0] < pair[1]));
        let floats = [f64::NEG_INFINITY, -2.5, -1.0, 0.0, 1.0, 2.5, f64::INFINITY]
            .map(|n| normalised(Value::Float(n)));
        assert!(floats.windows(2).all(|pair| pair[0] < pair[1]));
        let texts = ["", "a", "ab", "b", "bcdefghijklmnopq"].map(|t| normalised(Value::Text(t.into())));
        assert!(texts.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn negative_zero_is_zero() {
        assert_eq!(normalised(Value::Float(-0.0)), normalised(Value::Float(0.0)));
    }
}
