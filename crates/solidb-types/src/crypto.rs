use subtle::ConstantTimeEq;

/// Constant-time byte-slice comparison for secrets, HMAC signatures, and API keys.
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).unwrap_u8() == 1
}
