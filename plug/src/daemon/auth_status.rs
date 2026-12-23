//! Auth-status IPC surface — per-server OAuth state for CLI/agent inspection.

use plug_core::ipc::IpcResponse;

use super::Daemon;

pub(super) async fn dispatch_auth_status(daemon: &Daemon) -> IpcResponse {
    IpcResponse::AuthStatus {
        servers: auth_status_from_statuses(
            daemon,
            &daemon.engine.server_manager().server_statuses(),
        )
        .await,
    }
}

/// The body of `AuthStatus`, against server statuses the caller already has,
/// since building them clones every configured server.
///
/// It reads the config the daemon is running, not config.toml, which may be
/// half saved: the app polls this every few seconds.
pub(super) async fn auth_status_from_statuses(
    daemon: &Daemon,
    statuses: &[plug_core::types::ServerStatus],
) -> Vec<plug_core::ipc::IpcAuthServerInfo> {
    use plug_core::oauth;

    let config = std::sync::Arc::clone(&daemon.engine.config());

    let status_map: std::collections::HashMap<&str, &plug_core::types::ServerStatus> =
        statuses.iter().map(|s| (s.server_id.as_str(), s)).collect();

    // A disabled server has no runtime status, so the health fallback below
    // would call it degraded forever. `doctor` and the engine skip them too.
    let mut oauth_servers: Vec<_> = config
        .servers
        .iter()
        .filter(|(_, sc)| sc.is_oauth() && sc.enabled)
        .collect();
    oauth_servers.sort_by_key(|(name, _)| (*name).clone());

    let mut servers = Vec::new();
    for (name, sc) in &oauth_servers {
        let store = oauth::get_or_create_store(name);
        let snapshot = store.snapshot(oauth::KeychainRead::Never);
        let has_creds = snapshot.credentials.is_some();

        let health = status_map
            .get(name.as_str())
            .map(|s| s.health)
            .unwrap_or_else(|| {
                if has_creds {
                    plug_core::types::ServerHealth::Degraded
                } else {
                    plug_core::types::ServerHealth::AuthRequired
                }
            });

        servers.push(plug_core::ipc::IpcAuthServerInfo {
            name: (*name).clone(),
            url: sc.url.clone(),
            authenticated: has_creds,
            health,
            scopes: sc.oauth_scopes.clone(),
            token_expires_in_secs: snapshot.token_expires_in_secs,
            warnings: snapshot.warnings,
        });
    }

    servers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::test_support::{
        auth_status_test_daemon, clear_store, temp_config_path, write_oauth_config_with_enabled,
    };
    use oauth2::{AccessToken, RefreshToken, basic::BasicTokenType};
    use rmcp::transport::auth::CredentialStore;
    use rmcp::transport::auth::{StoredCredentials, VendorExtraTokenFields};
    use std::time::Duration;

    fn seeded_credentials() -> StoredCredentials {
        let mut token =
            oauth2::StandardTokenResponse::<VendorExtraTokenFields, BasicTokenType>::new(
                AccessToken::new("access-token".to_string()),
                BasicTokenType::Bearer,
                VendorExtraTokenFields::default(),
            );
        token.set_refresh_token(Some(RefreshToken::new("refresh-token".to_string())));
        token.set_expires_in(Some(&Duration::from_secs(3600)));

        StoredCredentials::new(
            "test-client".to_string(),
            Some(token),
            vec!["read".to_string()],
            Some(0),
        )
    }

    /// A daemon with one OAuth server, named after `label`, and whatever
    /// credentials it has stored.
    async fn daemon_with_oauth_server(
        label: &str,
        enabled: bool,
        credentials: Option<StoredCredentials>,
    ) -> (String, Daemon) {
        let config_path = temp_config_path(label);
        let server_name = format!("{label}-{}", std::process::id());
        write_oauth_config_with_enabled(&config_path, &[server_name.as_str()], enabled);
        clear_store(&server_name).await;
        if let Some(credentials) = credentials {
            plug_core::oauth::get_or_create_store(&server_name)
                .save(credentials)
                .await
                .unwrap();
        }
        (server_name, auth_status_test_daemon(config_path))
    }

    async fn reported(daemon: &Daemon) -> Vec<plug_core::ipc::IpcAuthServerInfo> {
        match dispatch_auth_status(daemon).await {
            IpcResponse::AuthStatus { servers } => servers,
            other => panic!("expected auth status response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn auth_status_without_credentials_reports_auth_required() {
        let (server_name, daemon) = daemon_with_oauth_server("oauth-missing", true, None).await;
        let servers = reported(&daemon).await;

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, server_name);
        assert!(!servers[0].authenticated);
        assert_eq!(
            servers[0].health,
            plug_core::types::ServerHealth::AuthRequired
        );
        assert!(servers[0].token_expires_in_secs.is_none());
        assert!(servers[0].warnings.is_empty());

        clear_store(&server_name).await;
    }

    #[tokio::test]
    async fn auth_status_with_credentials_and_no_runtime_reports_degraded() {
        let (server_name, daemon) =
            daemon_with_oauth_server("oauth-degraded", true, Some(seeded_credentials())).await;
        let servers = reported(&daemon).await;

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, server_name);
        assert!(servers[0].authenticated);
        assert_eq!(servers[0].health, plug_core::types::ServerHealth::Degraded);
        assert!(servers[0].token_expires_in_secs.is_some());
        assert!(servers[0].warnings.is_empty());

        clear_store(&server_name).await;
    }

    #[tokio::test]
    async fn auth_status_does_not_probe_keyring_only_credentials() {
        let (server_name, daemon) =
            daemon_with_oauth_server("oauth-keyring-only", true, None).await;
        plug_core::oauth::seed_test_keyring_credentials(&server_name, &seeded_credentials());
        let servers = reported(&daemon).await;

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, server_name);
        assert!(!servers[0].authenticated);
        assert_eq!(
            servers[0].health,
            plug_core::types::ServerHealth::AuthRequired
        );
        assert!(servers[0].token_expires_in_secs.is_none());
        assert!(servers[0].warnings.is_empty());

        let recovery = plug_core::oauth::get_or_create_store(&server_name)
            .snapshot(plug_core::oauth::KeychainRead::IfNeeded);
        assert_eq!(recovery.source, Some("keyring"));

        clear_store(&server_name).await;
    }

    /// A disabled OAuth server has no runtime status, and must not be reported
    /// as `Degraded` for that.
    #[tokio::test]
    async fn auth_status_omits_disabled_servers_with_stored_credentials() {
        let (server_name, daemon) =
            daemon_with_oauth_server("oauth-disabled", false, Some(seeded_credentials())).await;
        let servers = reported(&daemon).await;

        assert!(
            servers.is_empty(),
            "disabled server leaked into auth status: {servers:?}"
        );

        clear_store(&server_name).await;
    }

    #[tokio::test]
    async fn auth_status_prefers_runtime_auth_required_over_cached_credentials() {
        let (server_name, daemon) =
            daemon_with_oauth_server("oauth-runtime", true, Some(seeded_credentials())).await;
        daemon
            .engine
            .server_manager()
            .mark_auth_required(&server_name);

        let servers = reported(&daemon).await;

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, server_name);
        assert!(servers[0].authenticated);
        assert_eq!(
            servers[0].health,
            plug_core::types::ServerHealth::AuthRequired
        );
        assert!(servers[0].warnings.is_empty());

        clear_store(&server_name).await;
    }
}
