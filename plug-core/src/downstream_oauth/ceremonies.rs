//! Owner enrollment and one-time approval of downstream authorization requests.
use passkey_auth::{AuthenticationResponse, RegistrationResponse};

use super::owner::{
    self, OwnerApprovalChallenge, OwnerAuthenticationCeremony, OwnerBootstrap, OwnerCredential,
    OwnerCredentialSummary, OwnerRegistrationCeremony, OwnerRegistrationChallenge,
};
use super::{
    AUTH_CODE_LIFETIME_SECS, AuthorizationRedirect, CompletedConsent, DownstreamOauthError,
    DownstreamOauthManager, DownstreamOauthState, MAX_PENDING_CONSENTS, PendingAuthorizationCode,
    PendingConsent, REGISTRATION_LIFETIME_SECS, RemoveOwnerCredentialOutcome,
    ValidatedAuthorizationCallback, epoch_secs, opaque_value, redirect_with_params,
};

const APPROVE: &str = "approve";

fn bootstrap_hash(secret: &str) -> String {
    owner::owner_binding_hash(&[b"owner-bootstrap", secret.as_bytes()])
}

impl DownstreamOauthManager {
    fn issuer_hash(&self) -> String {
        owner::owner_binding_hash(&[self.base_url().as_bytes()])
    }

    fn approval_binding(
        &self,
        consent_id: &str,
        consent: &PendingConsent,
    ) -> Result<String, DownstreamOauthError> {
        let bytes = serde_json::to_vec(consent)
            .map_err(|error| DownstreamOauthError::Persistence(error.to_string()))?;
        Ok(owner::owner_binding_hash(&[
            self.base_url().as_bytes(),
            APPROVE.as_bytes(),
            consent_id.as_bytes(),
            &bytes,
        ]))
    }

    pub async fn create_owner_bootstrap(&self) -> Result<String, DownstreamOauthError> {
        self.ensure_durable()?;
        let secret = opaque_value();
        let secret_hash = bootstrap_hash(&secret);
        let mut guard = self.state.lock().await;
        let mut next = guard.clone();
        next.evict_expired_owner_records(epoch_secs());
        next.owner_bootstraps.clear();
        next.owner_bootstraps.insert(
            secret_hash.clone(),
            OwnerBootstrap {
                secret_hash,
                expires_at: epoch_secs() + owner::OWNER_CEREMONY_LIFETIME_SECS,
            },
        );
        self.commit_state(&mut guard, next)?;
        Ok(secret)
    }

    pub async fn start_owner_registration(
        &self,
        bootstrap: &str,
    ) -> Result<OwnerRegistrationChallenge, DownstreamOauthError> {
        self.ensure_durable()?;
        let now = epoch_secs();
        let bootstrap_hash = bootstrap_hash(bootstrap);
        let issuer_hash = self.issuer_hash();
        let mut guard = self.state.lock().await;
        let mut next = guard.clone();
        next.evict_expired_owner_records(now);
        let valid_bootstrap = next.owner_bootstraps.values().any(|record| {
            record.expires_at > now
                && crate::auth::verify_auth_token(&bootstrap_hash, &record.secret_hash)
        });
        if !valid_bootstrap {
            return Err(DownstreamOauthError::InvalidOwnerBootstrap);
        }
        if next.owner_credentials.len() >= owner::MAX_OWNER_CREDENTIALS {
            return Err(DownstreamOauthError::OwnerCredentialLimit);
        }
        // Enrollment uses a locally authorized, single-use bootstrap. Public
        // approval traffic must never consume its ceremony capacity.
        if next.owner_registration_ceremonies.len() >= owner::MAX_OWNER_CHALLENGES {
            return Err(DownstreamOauthError::RateLimited);
        }
        let excluded = next
            .owner_credentials
            .values()
            .map(|credential| credential.passkey.id.clone())
            .collect::<Vec<_>>();
        let user_id = owner::owner_user_id(self.base_url());
        let (public_key, registration_state) = self.owner_security.webauthn.start_registration(
            &user_id,
            "plug-owner",
            "Plug owner",
            &excluded,
        );
        let ceremony_id = opaque_value();
        next.owner_bootstraps.clear();
        next.owner_registration_ceremonies.insert(
            ceremony_id.clone(),
            OwnerRegistrationCeremony {
                id: ceremony_id.clone(),
                bootstrap_hash,
                issuer_hash,
                state: registration_state,
                expires_at: now + owner::OWNER_CEREMONY_LIFETIME_SECS,
            },
        );
        self.commit_state(&mut guard, next)?;
        Ok(OwnerRegistrationChallenge {
            ceremony_id,
            public_key,
        })
    }

    pub async fn finish_owner_registration(
        &self,
        ceremony_id: &str,
        response: RegistrationResponse,
    ) -> Result<OwnerCredentialSummary, DownstreamOauthError> {
        self.ensure_durable()?;
        let now = epoch_secs();
        let issuer_hash = self.issuer_hash();
        let mut guard = self.state.lock().await;
        let ceremony = guard
            .owner_registration_ceremonies
            .get(ceremony_id)
            .cloned()
            .ok_or(DownstreamOauthError::InvalidOwnerAssertion)?;
        let mut next = guard.clone();
        next.owner_registration_ceremonies.remove(ceremony_id);
        if ceremony.expires_at <= now {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::OwnerChallengeExpired);
        }
        if !crate::auth::verify_auth_token(&issuer_hash, &ceremony.issuer_hash) {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::InvalidOwnerAssertion);
        }
        let passkey = match self
            .owner_security
            .webauthn
            .finish_registration(&ceremony.state, &response)
        {
            Ok(passkey) => passkey,
            Err(_) => {
                self.commit_state(&mut guard, next)?;
                return Err(DownstreamOauthError::InvalidOwnerAssertion);
            }
        };
        let credential_id = passkey.id.to_b64url();
        if next.owner_credentials.contains_key(&credential_id) {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::InvalidOwnerAssertion);
        }
        if next.owner_credentials.len() >= owner::MAX_OWNER_CREDENTIALS {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::OwnerCredentialLimit);
        }
        let credential = OwnerCredential {
            id: credential_id.clone(),
            label: format!("Passkey {}", next.owner_credentials.len() + 1),
            passkey,
            created_at: now,
            last_used_at: None,
        };
        let summary = OwnerCredentialSummary::from(&credential);
        next.owner_credentials.insert(credential_id, credential);
        self.commit_state(&mut guard, next)?;
        Ok(summary)
    }

    pub async fn start_owner_approval(
        &self,
        consent_id: &str,
    ) -> Result<OwnerApprovalChallenge, DownstreamOauthError> {
        self.ensure_durable()?;
        let now = epoch_secs();
        let mut guard = self.state.lock().await;
        let mut next = guard.clone();
        next.evict_expired_owner_records(now);
        if next.owner_credentials.is_empty() {
            return Err(DownstreamOauthError::OwnerNotEnrolled);
        }
        let consent = next
            .pending_consents
            .get(consent_id)
            .cloned()
            .ok_or(DownstreamOauthError::InvalidAuthorizationRequest)?;
        if consent.expires_at <= now {
            let expired = expire_consent(&mut next, consent_id, &consent);
            self.commit_state(&mut guard, next)?;
            return Err(expired);
        }
        // One consent owns at most one live challenge. Repeated public calls
        // replace only that consent's challenge; another public caller can
        // never evict an owner's in-progress ceremony.
        next.owner_authentication_ceremonies
            .retain(|_, ceremony| ceremony.consent_id != consent_id);
        debug_assert!(next.owner_authentication_ceremonies.len() < MAX_PENDING_CONSENTS);
        let credentials = next
            .owner_credentials
            .values()
            .map(|credential| credential.passkey.clone())
            .collect::<Vec<_>>();
        let credential_ids = next.owner_credentials.keys().cloned().collect::<Vec<_>>();
        let user_id = owner::owner_user_id(self.base_url());
        let (public_key, authentication_state) = self
            .owner_security
            .webauthn
            .start_authentication_with_creds_for_user(&user_id, &credentials);
        let issuer_hash = self.issuer_hash();
        let consent_binding = self.approval_binding(consent_id, &consent)?;
        let ceremony_id = opaque_value();
        next.owner_authentication_ceremonies.insert(
            ceremony_id.clone(),
            OwnerAuthenticationCeremony {
                id: ceremony_id.clone(),
                consent_id: consent_id.to_string(),
                issuer_hash,
                consent_binding,
                decision: APPROVE.to_string(),
                credential_ids,
                state: authentication_state,
                expires_at: now + owner::OWNER_CEREMONY_LIFETIME_SECS,
            },
        );
        self.commit_state(&mut guard, next)?;
        Ok(OwnerApprovalChallenge {
            ceremony_id,
            public_key,
        })
    }

    pub async fn finish_owner_approval(
        &self,
        ceremony_id: &str,
        response: AuthenticationResponse,
    ) -> Result<AuthorizationRedirect, DownstreamOauthError> {
        self.ensure_durable()?;
        let now = epoch_secs();
        let mut guard = self.state.lock().await;
        let Some(ceremony) = guard
            .owner_authentication_ceremonies
            .get(ceremony_id)
            .cloned()
        else {
            return guard
                .completed_consents
                .values()
                .find(|completed| {
                    completed.expires_at > now
                        && completed
                            .approval_ceremony_ids
                            .iter()
                            .any(|id| id == ceremony_id)
                })
                .map(|completed| completed.redirect.clone())
                .ok_or(DownstreamOauthError::InvalidOwnerAssertion);
        };
        let mut next = guard.clone();
        let approval_ceremony_ids = next.owner_ceremony_ids_for_consent(&ceremony.consent_id);
        next.completed_consents
            .retain(|_, completed| completed.expires_at > now);
        next.owner_authentication_ceremonies.remove(ceremony_id);
        if ceremony.expires_at <= now {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::OwnerChallengeExpired);
        }
        let Some(consent) = next.pending_consents.get(&ceremony.consent_id).cloned() else {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::InvalidOwnerAssertion);
        };
        if consent.expires_at <= now {
            let expired = expire_consent(&mut next, &ceremony.consent_id, &consent);
            self.commit_state(&mut guard, next)?;
            return Err(expired);
        }
        let expected_issuer_hash = self.issuer_hash();
        let expected_consent_binding = self.approval_binding(&ceremony.consent_id, &consent)?;
        if ceremony.decision != APPROVE
            || !crate::auth::verify_auth_token(&expected_issuer_hash, &ceremony.issuer_hash)
            || !crate::auth::verify_auth_token(&expected_consent_binding, &ceremony.consent_binding)
        {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::InvalidOwnerAssertion);
        }
        let asserted_id = match passkey_auth::CredentialId::from_b64url(&response.id) {
            Ok(id) => id,
            Err(_) => {
                self.commit_state(&mut guard, next)?;
                return Err(DownstreamOauthError::InvalidOwnerAssertion);
            }
        };
        let asserted_id_string = asserted_id.to_b64url();
        if !ceremony
            .credential_ids
            .iter()
            .any(|id| id == &asserted_id_string)
        {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::InvalidOwnerAssertion);
        }
        let Some(stored) = next.owner_credentials.get(&asserted_id_string).cloned() else {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::OwnerCredentialNotFound);
        };
        let success = match self.owner_security.webauthn.finish_authentication(
            &ceremony.state,
            &response,
            &stored.passkey,
        ) {
            Ok(success) if success.user_verified => success,
            Ok(_) | Err(_) => {
                self.commit_state(&mut guard, next)?;
                return Err(DownstreamOauthError::InvalidOwnerAssertion);
            }
        };
        let Some(owner_credential) = next.owner_credentials.get_mut(&asserted_id_string) else {
            self.commit_state(&mut guard, next)?;
            return Err(DownstreamOauthError::OwnerCredentialNotFound);
        };
        owner_credential.passkey.counter = success.new_counter;
        owner_credential.passkey.backup_eligible = Some(success.backup_eligible);
        owner_credential.passkey.backup_state = Some(success.backup_state);
        owner_credential.last_used_at = Some(now);
        let redirect = issue_code_for_consent(
            &mut next,
            &ceremony.consent_id,
            consent,
            approval_ceremony_ids,
            now,
        );
        self.commit_state(&mut guard, next)?;
        Ok(redirect)
    }

    pub async fn deny_consent(
        &self,
        consent_id: &str,
        csrf_token: &str,
    ) -> Result<AuthorizationRedirect, DownstreamOauthError> {
        self.ensure_durable()?;
        let now = epoch_secs();
        let mut guard = self.state.lock().await;
        if let Some(completed) = guard
            .completed_consents
            .get(consent_id)
            .filter(|completed| completed.expires_at > now)
        {
            return Ok(completed.redirect.clone());
        }
        let consent = guard
            .pending_consents
            .get(consent_id)
            .cloned()
            .ok_or(DownstreamOauthError::InvalidAuthorizationRequest)?;
        if consent.expires_at <= now {
            let mut next = guard.clone();
            let expired = expire_consent(&mut next, consent_id, &consent);
            self.commit_state(&mut guard, next)?;
            return Err(expired);
        }
        if !crate::auth::verify_auth_token(csrf_token, &consent.csrf_token) {
            return Err(DownstreamOauthError::InvalidAuthorizationRequest);
        }
        let redirect = AuthorizationRedirect {
            location: redirect_with_params(
                &consent.redirect_uri,
                &[("error", "access_denied"), ("state", &consent.state)],
            ),
        };
        let mut next = guard.clone();
        let approval_ceremony_ids = next.owner_ceremony_ids_for_consent(consent_id);
        next.completed_consents
            .retain(|_, completed| completed.expires_at > now);
        next.complete_consent(
            consent_id,
            consent.client_id,
            &redirect,
            approval_ceremony_ids,
            now,
        );
        self.commit_state(&mut guard, next)?;
        Ok(redirect)
    }

    pub async fn list_owner_credentials(&self) -> Vec<OwnerCredentialSummary> {
        let mut credentials = self
            .state
            .lock()
            .await
            .owner_credentials
            .values()
            .map(OwnerCredentialSummary::from)
            .collect::<Vec<_>>();
        credentials.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then(left.credential_id.cmp(&right.credential_id))
        });
        credentials
    }

    pub async fn remove_owner_credential(
        &self,
        credential_id: &str,
        allow_empty: bool,
    ) -> Result<RemoveOwnerCredentialOutcome, DownstreamOauthError> {
        self.ensure_durable()?;
        let mut guard = self.state.lock().await;
        if !guard.owner_credentials.contains_key(credential_id) {
            return Ok(RemoveOwnerCredentialOutcome::NotFound);
        }
        if guard.owner_credentials.len() == 1 && !allow_empty {
            return Ok(RemoveOwnerCredentialOutcome::FinalCredentialConfirmationRequired);
        }
        let mut next = guard.clone();
        next.owner_credentials.remove(credential_id);
        next.owner_authentication_ceremonies
            .retain(|_, ceremony| !ceremony.credential_ids.iter().any(|id| id == credential_id));
        self.commit_state(&mut guard, next)?;
        Ok(RemoveOwnerCredentialOutcome::Removed)
    }

    pub async fn owner_enrolled(&self) -> bool {
        !self.state.lock().await.owner_credentials.is_empty()
    }
}

impl DownstreamOauthState {
    fn owner_ceremony_ids_for_consent(&self, consent_id: &str) -> Vec<String> {
        let mut ids = self
            .owner_authentication_ceremonies
            .values()
            .filter(|ceremony| ceremony.consent_id == consent_id)
            .map(|ceremony| ceremony.id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        ids
    }

    fn discard_consent(&mut self, consent_id: &str) {
        self.pending_consents.remove(consent_id);
        self.owner_authentication_ceremonies
            .retain(|_, pending| pending.consent_id != consent_id);
    }

    fn complete_consent(
        &mut self,
        consent_id: &str,
        client_id: String,
        redirect: &AuthorizationRedirect,
        approval_ceremony_ids: Vec<String>,
        now: u64,
    ) {
        self.discard_consent(consent_id);
        self.completed_consents.insert(
            consent_id.to_string(),
            CompletedConsent {
                client_id,
                redirect: redirect.clone(),
                expires_at: now + AUTH_CODE_LIFETIME_SECS,
                approval_ceremony_ids,
            },
        );
    }
}

fn expire_consent(
    next: &mut DownstreamOauthState,
    consent_id: &str,
    consent: &PendingConsent,
) -> DownstreamOauthError {
    next.discard_consent(consent_id);
    DownstreamOauthError::AuthorizationExpired(ValidatedAuthorizationCallback {
        redirect_uri: consent.redirect_uri.clone(),
        state: consent.state.clone(),
    })
}

/// Turn an approved consent into a single-use authorization code, record the
/// redirect for replay, and extend the client's registration.
fn issue_code_for_consent(
    next: &mut DownstreamOauthState,
    consent_id: &str,
    consent: PendingConsent,
    approval_ceremony_ids: Vec<String>,
    now: u64,
) -> AuthorizationRedirect {
    let code = opaque_value();
    next.pending_codes.insert(
        code.clone(),
        PendingAuthorizationCode {
            client_id: consent.client_id.clone(),
            redirect_uri: consent.redirect_uri.clone(),
            code_challenge: consent.code_challenge,
            scopes: consent.scopes,
            resource: consent.resource,
            expires_at: now + AUTH_CODE_LIFETIME_SECS,
        },
    );
    if let Some(client) = next.clients.get_mut(&consent.client_id) {
        client.last_used_at = Some(now);
        client.expires_at = now + REGISTRATION_LIFETIME_SECS;
    }
    let redirect = AuthorizationRedirect {
        location: redirect_with_params(
            &consent.redirect_uri,
            &[("code", &code), ("state", &consent.state)],
        ),
    };
    next.complete_consent(
        consent_id,
        consent.client_id,
        &redirect,
        approval_ceremony_ids,
        now,
    );
    redirect
}
