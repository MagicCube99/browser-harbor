//! Compile-time-only public verification key for the application self-update.
//!
//! Only a public Ed25519 verification key may be embedded here. It is read from an optional
//! compile-time environment variable with `option_env!`; runtime environment variables,
//! command-line arguments and configuration files are never consulted. A missing, malformed
//! or weak key disables app updates by returning `None`.

use ed25519_dalek::VerifyingKey;

use super::protocol::UpdateKeys;

/// Returns the embedded product verification key, or `None` when it is not provisioned.
pub(crate) fn product_keys() -> Option<UpdateKeys> {
    key_from_public_hex(option_env!("BROWSER_HARBOR_APP_UPDATE_PUBLIC_KEY"))
}

/// Parses one explicit hex-encoded public key. It must be a 32-byte valid, non-weak Ed25519 key.
pub(crate) fn key_from_public_hex(public_hex: Option<&str>) -> Option<UpdateKeys> {
    let bytes: [u8; 32] = hex::decode(public_hex?).ok()?.try_into().ok()?;
    let key = VerifyingKey::from_bytes(&bytes).ok()?;
    UpdateKeys::new(key).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8032 test-vector public key. Public test input only; never used in release builds.
    const PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

    #[test]
    fn explicit_valid_public_key_is_accepted() {
        assert!(key_from_public_hex(Some(PUBLIC)).is_some());
    }

    #[test]
    fn absent_malformed_and_weak_keys_disable_updates() {
        assert!(key_from_public_hex(None).is_none());
        assert!(key_from_public_hex(Some("")).is_none());
        assert!(key_from_public_hex(Some("not-hex")).is_none());
        assert!(key_from_public_hex(Some(&PUBLIC[..62])).is_none());
        assert!(
            key_from_public_hex(Some(
                "0000000000000000000000000000000000000000000000000000000000000000"
            ))
            .is_none()
        );
        assert!(key_from_public_hex(Some(&format!(" {PUBLIC}"))).is_none());
    }
}
