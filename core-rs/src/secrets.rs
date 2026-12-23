//! Home Assistant token storage helpers.
//!
//! Tokens entered in the web UI are sealed with AES-256-GCM (via `ring`) under a
//! 32-byte master key kept outside the SQLite database (an environment
//! variable or a 0600 key file beside the database). The ciphertext is bound to
//! the site id as associated data, so copying a sealed token to another site
//! row fails authentication. Plaintext tokens are never logged or returned by
//! the API.
//! Source-available, All Rights Reserved (see LICENSE).

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

use crate::config::Config;
use crate::error::AppError;

/// Database sentinel stored in the legacy `token_env` column for sites whose
/// token lives in `token_ciphertext`. It is not a valid env-var name, so it can
/// never collide with a real allowlisted variable.
pub const STORED_TOKEN_ENV_SENTINEL: &str = "stored-in-db";

const CIPHER_PREFIX: &str = "v1";

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(raw: &str) -> Result<Vec<u8>, String> {
    let bytes = raw.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("hex string has an odd length".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// Parse a 32-byte master key from 64 hex characters.
pub fn parse_master_key_hex(raw: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let trimmed = raw.trim();
    let decoded = from_hex(trimmed).map_err(|_| {
        "CASTELLAN_SECRET_KEY must be 64 hexadecimal characters (32 bytes)".to_string()
    })?;
    if decoded.len() != 32 {
        return Err(
            "CASTELLAN_SECRET_KEY must be 64 hexadecimal characters (32 bytes)".to_string(),
        );
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    Ok(Zeroizing::new(key))
}

/// Generate a fresh random 32-byte master key.
pub fn generate_master_key() -> Zeroizing<[u8; 32]> {
    let rng = SystemRandom::new();
    let mut key = [0u8; 32];
    rng.fill(&mut key)
        .expect("system random source must be available for token key generation");
    Zeroizing::new(key)
}

fn sealing_key(key: &[u8; 32]) -> Result<LessSafeKey, String> {
    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| "invalid token encryption key".to_string())?;
    Ok(LessSafeKey::new(unbound))
}

/// Encrypt a Home Assistant token for storage in a site row. The returned
/// string is self-describing (`v1:<nonce>:<ciphertext+tag>` hex).
pub fn encrypt_token(key: &[u8; 32], site_id: &str, token: &str) -> Result<String, String> {
    let sealing = sealing_key(key)?;
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| "could not generate token nonce".to_string())?;
    let mut in_out = token.as_bytes().to_vec();
    sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(site_id.as_bytes()),
            &mut in_out,
        )
        .map_err(|_| "could not encrypt token".to_string())?;
    Ok(format!(
        "{CIPHER_PREFIX}:{}:{}",
        to_hex(&nonce_bytes),
        to_hex(&in_out)
    ))
}

/// Decrypt a stored token. Any parse/authentication failure yields a generic
/// error so corrupted rows or a wrong key never echo ciphertext material.
pub fn decrypt_token(
    key: &[u8; 32],
    site_id: &str,
    stored: &str,
) -> Result<Zeroizing<String>, String> {
    let mut parts = stored.splitn(3, ':');
    let version = parts.next().unwrap_or_default();
    let nonce_hex = parts.next().unwrap_or_default();
    let body_hex = parts.next().unwrap_or_default();
    if version != CIPHER_PREFIX || nonce_hex.len() != NONCE_LEN * 2 || body_hex.is_empty() {
        return Err("stored token has an unrecognized format".to_string());
    }
    let nonce_vec = from_hex(nonce_hex).map_err(|_| "stored token is malformed".to_string())?;
    if nonce_vec.len() != NONCE_LEN {
        return Err("stored token is malformed".to_string());
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&nonce_vec);
    let mut body = from_hex(body_hex).map_err(|_| "stored token is malformed".to_string())?;
    let opening = sealing_key(key)?;
    let plaintext = opening
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(site_id.as_bytes()),
            &mut body,
        )
        .map_err(|_| {
            "stored token could not be decrypted (wrong CASTELLAN_SECRET_KEY or damaged key)"
                .to_string()
        })?;
    let text = String::from_utf8(plaintext.to_vec())
        .map_err(|_| "stored token is not valid text".to_string())?;
    Ok(Zeroizing::new(text))
}

/// Encode a master key as 64 lowercase hex characters (zeroized string).
pub fn master_key_hex(key: &[u8; 32]) -> Zeroizing<String> {
    Zeroizing::new(to_hex(key))
}

/// Validate a token submitted from the UI. Home Assistant long-lived tokens
/// are opaque printable strings; whitespace or control characters are rejected
/// so a pasted line break cannot silently corrupt the credential.
pub fn validate_ha_token(raw: &str) -> Result<String, AppError> {
    let token = raw.trim();
    if token.is_empty() || token.chars().count() > 4096 {
        return Err(AppError::Unprocessable(
            "token must be 1-4096 characters".to_string(),
        ));
    }
    if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppError::Unprocessable(
            "token must not contain whitespace or control characters".to_string(),
        ));
    }
    Ok(token.to_string())
}

/// Resolve the usable HA token for a site: a stored encrypted token first,
/// otherwise the legacy allowlisted environment variable. Errors are safe to
/// surface in site status (never include token material).
pub fn resolve_site_token(
    config: &Config,
    site_id: &str,
    token_env: Option<&str>,
    token_ciphertext: Option<&str>,
) -> Result<Zeroizing<String>, String> {
    if let Some(stored) = token_ciphertext {
        let token = decrypt_token(&config.token_key, site_id, stored)?;
        if token.is_empty() {
            return Err("stored token is empty; set a new token in the UI".to_string());
        }
        return Ok(token);
    }
    let env_name = token_env.unwrap_or_default();
    if !config
        .allowed_token_envs
        .iter()
        .any(|allowed| allowed == env_name)
    {
        return Err(
            "token_env is not in the operator allowlist (CASTELLAN_TOKEN_ENVS)".to_string(),
        );
    }
    match std::env::var(env_name) {
        Ok(value) if !value.is_empty() => Ok(Zeroizing::new(value)),
        _ => Err(format!("environment variable {env_name} is not set")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_roundtrip_binds_site_id_and_hides_plaintext() {
        let key = generate_master_key();
        let token = "ha-mock-secret-token-9d2f";
        let sealed = encrypt_token(&key, "site-a", token).unwrap();
        assert!(!sealed.contains(token));
        let opened = decrypt_token(&key, "site-a", &sealed).unwrap();
        assert_eq!(opened.as_str(), token);
        assert!(decrypt_token(&key, "site-b", &sealed).is_err());
        let other = generate_master_key();
        assert!(decrypt_token(&other, "site-a", &sealed).is_err());
        assert!(decrypt_token(&key, "site-a", "v1:zz:00").is_err());
    }

    #[test]
    fn master_key_hex_is_strict() {
        let key = generate_master_key();
        let hex = to_hex(key.as_ref());
        let parsed = parse_master_key_hex(&hex).unwrap();
        assert_eq!(parsed.as_ref(), key.as_ref());
        assert!(parse_master_key_hex("abc").is_err());
        assert!(parse_master_key_hex(&"g".repeat(64)).is_err());
        assert!(parse_master_key_hex(&"00".repeat(31)).is_err());
    }

    #[test]
    fn token_validation_rejects_whitespace() {
        assert_eq!(validate_ha_token("  abc.def-123  ").unwrap(), "abc.def-123");
        assert!(validate_ha_token("").is_err());
        assert!(validate_ha_token("has space").is_err());
        assert!(validate_ha_token("line\nbreak").is_err());
    }
}
