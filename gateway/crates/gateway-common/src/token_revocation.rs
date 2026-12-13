//! Shared classification and wire contract for single-token revocation.
//!
//! Profile-service stores each API token's SHA-256 digest as canonical unpadded
//! base64url (`43` characters), while tunnel registrations and proxy sessions
//! key devservers by the lowercase hex spelling (`64` characters). Sharing the
//! conversion and cut classification here keeps profile's durable outbox and
//! identity's live data-plane teardown aligned on the exact revocation scope.

use std::fmt::Write;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// API token scope that binds a PAT to a devserver tunnel registration.
pub const TUNNEL_SCOPE: &str = "tunnel";

/// Derive the 64-character lowercase hex devserver id from a stored API token
/// hash (the canonical 43-character unpadded base64url SHA-256 digest of the
/// raw PAT).
///
/// Returns `None` for any malformed, padded, wrong-length, or non-canonical
/// base64url input.
pub fn devserver_id_from_token_hash(token_hash: &str) -> Option<String> {
    if token_hash.len() != 43 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(token_hash).ok()?;
    if bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&bytes) != token_hash {
        return None;
    }
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

/// Returned when a tunnel-scoped API token's stored hash cannot be decoded into
/// a canonical 32-byte SHA-256 digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("api token hash is not a canonical 32-byte base64url digest")]
pub struct InvalidTokenHash;

/// Narrowest live data-plane cut required when revoking one API token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum TokenRevocationCut {
    /// Pure tunnel token: evict only this devserver's tunnel and its tenant
    /// sessions so unrelated desktop or browser sessions survive.
    Devserver { devserver_id: String },
    /// Non-tunnel sign-in token, undecodable-hash fallback, or legacy empty
    /// `202 Accepted` response: evict the token owner's tunnels and revoke
    /// their subject sessions.
    #[default]
    Subject,
    /// Mixed token carrying both `"tunnel"` and at least one non-tunnel scope:
    /// cut both the tunnel devserver and the owner's subject sessions.
    SubjectAndDevserver { devserver_id: String },
}

/// Revocation scope metadata returned by profile-service on single-token
/// revocation so identity-service can issue the matching live data-plane cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRevocation {
    pub owner_user_id: Option<Uuid>,
    #[serde(default)]
    pub cut: TokenRevocationCut,
}

impl TokenRevocation {
    /// Fallback representation when an older profile-service responds with an
    /// empty `202 Accepted` body.
    pub fn legacy_subject() -> Self {
        Self {
            owner_user_id: None,
            cut: TokenRevocationCut::Subject,
        }
    }
}

/// Classify the live data-plane revocation cut for one API token from its
/// granted scopes and stored base64url SHA-256 hash.
///
/// Non-tunnel tokens never carry a devserver binding, so `token_hash` is not
/// inspected when `"tunnel"` is absent. Any token carrying `"tunnel"` must
/// decode to a canonical 32-byte digest so callers can derive the exact
/// devserver id.
pub fn classify_token_revocation(
    scopes: &[String],
    token_hash: &str,
) -> Result<TokenRevocationCut, InvalidTokenHash> {
    let has_tunnel = scopes.iter().any(|s| s == TUNNEL_SCOPE);
    let only_tunnel = !scopes.is_empty() && scopes.iter().all(|s| s == TUNNEL_SCOPE);
    if !has_tunnel {
        return Ok(TokenRevocationCut::Subject);
    }
    let devserver_id = devserver_id_from_token_hash(token_hash).ok_or(InvalidTokenHash)?;
    if only_tunnel {
        Ok(TokenRevocationCut::Devserver { devserver_id })
    } else {
        Ok(TokenRevocationCut::SubjectAndDevserver { devserver_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA256_B64URL: &str = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0";
    const ABC_SHA256_HEX: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn scopes(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn devserver_id_matches_tunnel_proto_for_known_sha256_vector() {
        let from_hash = devserver_id_from_token_hash(ABC_SHA256_B64URL)
            .expect("canonical base64url SHA-256 decodes");
        let from_token = chan_tunnel_proto::gateway_assertion::devserver_id_from_token("abc");
        assert_eq!(from_hash, ABC_SHA256_HEX);
        assert_eq!(from_hash, from_token);
    }

    #[test]
    fn devserver_id_rejects_malformed_padded_wrong_length_and_noncanonical_hashes() {
        let short_31 = URL_SAFE_NO_PAD.encode([0x11u8; 31]);
        let long_33 = URL_SAFE_NO_PAD.encode([0x22u8; 33]);
        let padded = format!("{ABC_SHA256_B64URL}=");
        let standard_b64 = ABC_SHA256_B64URL.replace('-', "+").replace('_', "/");
        let noncanonical_abc = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa1";
        let noncanonical_zeros = format!("{}B", "A".repeat(42));
        let synthetic_short = "hash-abc123";
        let synthetic_43 = "hash-0123456789abcdef0123456789abcdef01234!";

        for bad in [
            "",
            short_31.as_str(),
            long_33.as_str(),
            padded.as_str(),
            standard_b64.as_str(),
            noncanonical_abc,
            noncanonical_zeros.as_str(),
            synthetic_short,
            synthetic_43,
        ] {
            assert_eq!(
                devserver_id_from_token_hash(bad),
                None,
                "expected rejection for {bad:?}"
            );
        }

        let canonical_zeros = "A".repeat(43);
        assert_eq!(
            devserver_id_from_token_hash(&canonical_zeros),
            Some("0".repeat(64))
        );
    }

    #[test]
    fn classify_token_revocation_covers_tunnel_nontunnel_mixed_and_synthetic_hashes() {
        let expected_id = ABC_SHA256_HEX.to_string();

        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::Devserver {
                devserver_id: expected_id.clone(),
            })
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel", "tunnel"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::Devserver {
                devserver_id: expected_id.clone(),
            })
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["desktop.account"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::Subject)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["mobile.account"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::Subject)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&[]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::Subject)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel", "desktop.connect"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::SubjectAndDevserver {
                devserver_id: expected_id.clone(),
            })
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel", "desktop.account"]), ABC_SHA256_B64URL),
            Ok(TokenRevocationCut::SubjectAndDevserver {
                devserver_id: expected_id,
            })
        );

        assert_eq!(
            classify_token_revocation(&scopes(&["desktop.account"]), "hash-synthetic"),
            Ok(TokenRevocationCut::Subject)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&[]), "hash-synthetic"),
            Ok(TokenRevocationCut::Subject)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel"]), "hash-synthetic"),
            Err(InvalidTokenHash)
        );
        assert_eq!(
            classify_token_revocation(&scopes(&["tunnel", "desktop.connect"]), "hash-synthetic"),
            Err(InvalidTokenHash)
        );
    }

    #[test]
    fn token_revocation_serde_round_trips_all_cuts_and_defaults_missing_cut() {
        let owner_user_id = Some(Uuid::new_v4());
        let cases = [
            (
                TokenRevocation {
                    owner_user_id,
                    cut: TokenRevocationCut::Devserver {
                        devserver_id: ABC_SHA256_HEX.to_string(),
                    },
                },
                "devserver",
            ),
            (
                TokenRevocation {
                    owner_user_id,
                    cut: TokenRevocationCut::Subject,
                },
                "subject",
            ),
            (
                TokenRevocation {
                    owner_user_id,
                    cut: TokenRevocationCut::SubjectAndDevserver {
                        devserver_id: ABC_SHA256_HEX.to_string(),
                    },
                },
                "subject_and_devserver",
            ),
        ];

        for (revocation, expected_scope) in cases {
            let value = serde_json::to_value(&revocation).unwrap();
            assert_eq!(value["cut"]["scope"], expected_scope);
            let round_trip: TokenRevocation = serde_json::from_value(value).unwrap();
            assert_eq!(round_trip, revocation);
        }

        let owner_only = serde_json::json!({ "owner_user_id": owner_user_id });
        let decoded: TokenRevocation = serde_json::from_value(owner_only).unwrap();
        assert_eq!(
            decoded,
            TokenRevocation {
                owner_user_id,
                cut: TokenRevocationCut::Subject,
            }
        );

        let empty_object: TokenRevocation = serde_json::from_str("{}").unwrap();
        assert_eq!(empty_object, TokenRevocation::legacy_subject());
    }
}
