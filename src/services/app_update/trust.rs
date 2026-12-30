//! Compile-time-only public verification keys for the application self-update.
//!
//! Only public Ed25519 verification keys may be embedded here. They are read from optional
//! compile-time environment variables with `option_env!`; runtime environment variables,
//! command-line arguments and configuration files are never consulted. A missing, malformed,
//! weak or duplicate key disables app updates by returning `None`.

use ed25519_dalek::VerifyingKey;

use super::protocol::UpdateKeys;

/// Returns the embedded product verification keys, or `None` when they are not provisioned.
pub(crate) fn product_keys() -> Option<UpdateKeys> {
    keys_from_public_hex(
        option_env!("BROWSER_HARBOR_APP_UPDATE_AUTHORIZATION_PUBLIC_KEY"),
        option_env!("BROWSER_HARBOR_APP_UPDATE_LEASE_PUBLIC_KEY"),
    )
}

/// Parses two explicit hex-encoded public keys. Both must be 32-byte valid, non-weak and
/// distinct Ed25519 verifying keys.
pub(crate) fn keys_from_public_hex(
    authorization_hex: Option<&str>,
    lease_hex: Option<&str>,
) -> Option<UpdateKeys> {
    let authorization = parse_public_key(authorization_hex?)?;
    let lease = parse_public_key(lease_hex?)?;
    UpdateKeys::new(authorization, lease).ok()
}

fn parse_public_key(text: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = hex::decode(text).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8032 test-vector public keys. Public test inputs only; never used in release builds.
    const AUTH: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const LEASE: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";

    #[test]
    fn explicit_valid_distinct_public_keys_are_accepted() {
        assert!(keys_from_public_hex(Some(AUTH), Some(LEASE)).is_some());
    }

    #[test]
    fn absent_malformed_or_duplicate_keys_disable_updates() {
        assert!(keys_from_public_hex(None, Some(LEASE)).is_none());
        assert!(keys_from_public_hex(Some(AUTH), None).is_none());
        assert!(keys_from_public_hex(None, None).is_none());
        assert!(keys_from_public_hex(Some(""), Some(LEASE)).is_none());
        assert!(keys_from_public_hex(Some("not-hex"), Some(LEASE)).is_none());
        assert!(keys_from_public_hex(Some(&AUTH[..62]), Some(LEASE)).is_none());
        assert!(keys_from_public_hex(Some(AUTH), Some(AUTH)).is_none());
        assert!(
            keys_from_public_hex(
                Some("0000000000000000000000000000000000000000000000000000000000000000"),
                Some(LEASE)
            )
            .is_none()
        );
        // Whitespace is not accepted as a canonical hex encoding.
        assert!(keys_from_public_hex(Some(&format!(" {AUTH}")), Some(LEASE)).is_none());
    }
}
