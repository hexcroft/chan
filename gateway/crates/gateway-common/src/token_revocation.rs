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

/// Opt in to receiving token-scoped revocation metadata from profile.
pub const TOKEN_CUT_HEADER: &str = "x-chan-token-cut";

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

/// Returned when an API token's stored hash cannot be decoded into
/// a canonical 32-byte SHA-256 digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("api token hash is not a canonical 32-byte base64url digest")]
pub struct InvalidTokenHash;

/// Narrowest live data-plane cut required when revoking one API token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum TokenRevocationCut {
    /// Revoke sessions opened by this sign-in token across all owners.
    /// A token with tunnel authority also needs a devserver cut.
    Token {
        token_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        devserver_id: Option<String>,
    },
    /// Pure tunnel token: evict only this devserver's tunnel and its tenant
    /// sessions so unrelated desktop or browser sessions survive.
    Devserver { devserver_id: String },
    /// Unknown scopes, undecodable-hash fallback, or legacy empty
    /// `202 Accepted` response: evict the token owner's tunnels and revoke
    /// their subject sessions.
    #[default]
    Subject,
    /// Token carrying both `"tunnel"` and an unrecognized scope:
    /// cut both the tunnel devserver and the owner's subject sessions.
    SubjectAndDevserver { devserver_id: String },
}

impl TokenRevocationCut {
    /// Preserve the response understood by callers without token selectors.
    /// Only the response is projected. Durable jobs retain their exact scope.
    pub fn into_legacy(self) -> Self {
        match self {
            Self::Token {
                devserver_id: Some(devserver_id),
                ..
            } => Self::SubjectAndDevserver { devserver_id },
            Self::Token {
                devserver_id: None, ..
            } => Self::Subject,
            other => other,
        }
    }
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
/// Only known native sign-in scopes can narrow a subject cut. Callers
/// normalize null scope entries to empty strings and fall back to a subject
/// cut if the stored digest is corrupt.
pub fn classify_token_revocation(
    token_id: Uuid,
    scopes: &[String],
    token_hash: &str,
) -> Result<TokenRevocationCut, InvalidTokenHash> {
    let mut tunnel = false;
    let mut sign_in = false;
    let mut unknown = false;
    for scope in scopes {
        match scope.as_str() {
            TUNNEL_SCOPE => tunnel = true,
            "desktop.account" | "desktop.connect" | "mobile.account" => sign_in = true,
            _ => unknown = true,
        }
    }
    let devserver_id = devserver_id_from_token_hash(token_hash).ok_or(InvalidTokenHash)?;
    if sign_in && !unknown && !token_id.is_nil() {
        Ok(TokenRevocationCut::Token {
            token_id,
            devserver_id: tunnel.then_some(devserver_id),
        })
    } else if !tunnel {
        Ok(TokenRevocationCut::Subject)
    } else if !sign_in && !unknown {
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
    fn only_known_sign_in_scopes_select_the_token() {
        let token_id = Uuid::new_v4();
        for account in [
            vec!["desktop.account"],
            vec!["desktop.connect"],
            vec!["mobile.account"],
            vec!["desktop.account", "mobile.account"],
        ] {
            let mut grants = scopes(&account);
            let cut = classify_token_revocation(token_id, &grants, ABC_SHA256_B64URL).unwrap();
            assert_eq!(
                cut,
                TokenRevocationCut::Token {
                    token_id,
                    devserver_id: None
                }
            );
            assert_eq!(cut.into_legacy(), TokenRevocationCut::Subject);
            grants.push("tunnel".into());
            let mixed = classify_token_revocation(token_id, &grants, ABC_SHA256_B64URL).unwrap();
            assert_eq!(
                mixed,
                TokenRevocationCut::Token {
                    token_id,
                    devserver_id: Some(ABC_SHA256_HEX.into()),
                }
            );
            assert_eq!(
                mixed.into_legacy(),
                TokenRevocationCut::SubjectAndDevserver {
                    devserver_id: ABC_SHA256_HEX.into(),
                }
            );
        }
        for items in [vec!["tunnel"], vec!["tunnel", "tunnel"]] {
            assert_eq!(
                classify_token_revocation(token_id, &scopes(&items), ABC_SHA256_B64URL),
                Ok(TokenRevocationCut::Devserver {
                    devserver_id: ABC_SHA256_HEX.into()
                }),
            );
        }
    }

    #[test]
    fn empty_unknown_and_corrupt_authority_never_selects_a_token() {
        let token_id = Uuid::new_v4();
        let classify =
            |items: &[&str]| classify_token_revocation(token_id, &scopes(items), ABC_SHA256_B64URL);
        assert_eq!(classify(&[]), Ok(TokenRevocationCut::Subject));
        for unknown in [
            "",
            " ",
            " desktop.account",
            "mobile.account ",
            "tunnel.public",
            "other",
        ] {
            for mut items in [vec![unknown], vec!["mobile.account", unknown]] {
                assert_eq!(classify(&items), Ok(TokenRevocationCut::Subject));
                items.push("tunnel");
                assert_eq!(
                    classify(&items),
                    Ok(TokenRevocationCut::SubjectAndDevserver {
                        devserver_id: ABC_SHA256_HEX.into(),
                    })
                );
            }
        }
        assert_eq!(
            classify_token_revocation(
                Uuid::nil(),
                &scopes(&["desktop.account"]),
                ABC_SHA256_B64URL
            ),
            Ok(TokenRevocationCut::Subject)
        );
        for items in [
            vec!["desktop.account"],
            vec!["tunnel"],
            vec!["tunnel", "desktop.connect"],
        ] {
            assert_eq!(
                classify_token_revocation(token_id, &scopes(&items), "hash-synthetic"),
                Err(InvalidTokenHash)
            );
        }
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
