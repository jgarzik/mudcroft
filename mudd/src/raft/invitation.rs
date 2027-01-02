//! Invitations: all that a new server needs to join a cluster, in one word.
//!
//! An invitation holds the cluster's secret and its servers' addresses, so it
//! is to be kept like a password.

use std::str::FromStr;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

/// What a cluster's servers know and nobody else: it makes their key and lets
/// them in with each other
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClusterSecret([u8; 32]);

impl ClusterSecret {
    pub fn random() -> Self {
        Self(rand::random())
    }

    pub(super) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for ClusterSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClusterSecret(..)")
    }
}

/// An invitation to a cluster
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitation {
    pub secret: ClusterSecret,
    /// Where its servers are (`host:port`)
    pub addresses: Vec<String>,
}

const PREFIX: &str = "mud1-";
const CHECK_BYTES: usize = 4;

fn check(content: &[u8]) -> [u8; CHECK_BYTES] {
    let digest = Sha256::digest(content);
    std::array::from_fn(|i| digest[i])
}

impl std::fmt::Display for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addresses = self.addresses.join(",");
        let content = [&self.secret.0[..], addresses.as_bytes()].concat();
        let all = [&check(&content)[..], &content].concat();
        write!(f, "{}{}", PREFIX, URL_SAFE_NO_PAD.encode(all))
    }
}

impl Invitation {
    /// Whether this is meant to be one
    pub fn looks_like(text: &str) -> bool {
        text.starts_with(PREFIX)
    }
}

impl FromStr for Invitation {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let damaged = || "the invitation is damaged or incomplete: copy all of it".to_string();
        let encoded = text
            .trim()
            .strip_prefix(PREFIX)
            .ok_or("not an invitation")?;
        let all = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| damaged())?;
        let (sum, content) = all.split_at_checked(CHECK_BYTES).ok_or_else(damaged)?;
        if sum != check(content) {
            return Err(damaged());
        }
        let (secret, addresses) = content.split_first_chunk::<32>().ok_or_else(damaged)?;
        let addresses = std::str::from_utf8(addresses).map_err(|_| damaged())?;
        Ok(Self {
            secret: ClusterSecret(*secret),
            addresses: addresses.split(',').map(str::to_string).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invitation_round_trip() {
        let invitation = Invitation {
            secret: ClusterSecret::random(),
            addresses: vec!["10.0.0.1:7420".into(), "mud.example.org:7420".into()],
        };
        let text = invitation.to_string();
        assert!(Invitation::looks_like(&text));
        assert_eq!(text.parse(), Ok(invitation.clone()));
        assert_eq!(format!(" {text}\n").parse(), Ok(invitation));

        // Cut off, or with a letter changed
        for damaged in [&text[..text.len() - 3], &text.replacen('-', "-A", 1)] {
            let refused = damaged.parse::<Invitation>().unwrap_err();
            assert!(refused.contains("copy all of it"), "{}", refused);
        }
    }
}
