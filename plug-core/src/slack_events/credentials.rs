//! Workspace/app-bound signing credentials. No environment or file fallback.
use crate::keychain;
use crate::types::SecretString;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CredentialError {
    #[error("invalid Slack workspace/app identity")]
    InvalidIdentity,
    #[error("Slack signing secret must contain exactly 32 hexadecimal characters")]
    InvalidSecret,
    #[error("Slack event signing secret is missing; use plug auth slack-events set")]
    Missing,
    #[error("OS credential store unavailable; no signing credential fallback was used")]
    Unavailable,
}

pub struct SigningCredential {
    account: String,
}
impl SigningCredential {
    pub fn new(team_id: &str, app_id: &str) -> Result<Self, CredentialError> {
        if !crate::config::is_valid_slack_id(team_id, 'T')
            || !crate::config::is_valid_slack_id(app_id, 'A')
        {
            return Err(CredentialError::InvalidIdentity);
        }
        Ok(Self {
            account: format!("slack-events-signing:{team_id}:{app_id}"),
        })
    }
    pub fn validate_secret(secret: &SecretString) -> Result<(), CredentialError> {
        if secret.as_str().len() != 32 || !secret.as_str().bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CredentialError::InvalidSecret);
        }
        Ok(())
    }
    pub fn load(&self) -> Result<SecretString, CredentialError> {
        let secret = keychain::get(&self.account)
            .map_err(|_| CredentialError::Unavailable)?
            .ok_or(CredentialError::Missing)?;
        Self::validate_secret(&secret)?;
        Ok(secret)
    }
    pub fn save(&self, secret: &SecretString) -> Result<(), CredentialError> {
        Self::validate_secret(secret)?;
        keychain::set(&self.account, secret.as_str()).map_err(|_| CredentialError::Unavailable)
    }
    pub fn remove(&self) -> Result<(), CredentialError> {
        keychain::remove(&self.account).map_err(|_| CredentialError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_credential_round_trip_is_bound_to_workspace_and_app() {
        let credential = SigningCredential::new("TROUND", "A123").unwrap();
        let secret: SecretString = "0123456789abcdef0123456789abcdef".to_owned().into();
        assert_eq!(credential.load().unwrap_err(), CredentialError::Missing);
        credential.save(&secret).unwrap();
        assert_eq!(credential.load().unwrap(), secret);
        for (team, app) in [("TOTHER", "A123"), ("TROUND", "A999")] {
            assert_eq!(
                SigningCredential::new(team, app)
                    .unwrap()
                    .load()
                    .unwrap_err(),
                CredentialError::Missing
            );
        }
        credential.remove().unwrap();
        credential.remove().unwrap();
        assert_eq!(credential.load().unwrap_err(), CredentialError::Missing);
    }
    #[test]
    fn signing_credential_rejects_bad_input_and_corrupt_store_without_fallback() {
        let credential = SigningCredential::new("TBAD", "A123").unwrap();
        for value in [
            "",
            "too-short",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef0123456789abcdef\n",
        ] {
            assert_eq!(
                credential.save(&value.to_owned().into()),
                Err(CredentialError::InvalidSecret)
            );
        }
        assert_eq!(credential.load().unwrap_err(), CredentialError::Missing);
        keychain::set(&credential.account, "corrupt").unwrap();
        assert_eq!(
            credential.load().unwrap_err(),
            CredentialError::InvalidSecret
        );
        for (team, app) in [
            ("T123/../../", "A123"),
            ("T123", "A123:other"),
            ("t123", "A123"),
            ("T123", "U123"),
        ] {
            assert!(matches!(
                SigningCredential::new(team, app),
                Err(CredentialError::InvalidIdentity)
            ));
        }
        let unavailable = SigningCredential::new("TLOCKED", "A123").unwrap();
        keychain::memory::lock(&unavailable.account, true);
        assert_eq!(
            unavailable.load().unwrap_err(),
            CredentialError::Unavailable
        );
        assert_eq!(
            unavailable.save(&"0123456789abcdef0123456789abcdef".to_owned().into()),
            Err(CredentialError::Unavailable)
        );
        assert!(!format!("{:?}", CredentialError::Unavailable).contains("012345"));
    }
}
