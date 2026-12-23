//! OAuth authentication commands for upstream MCP servers.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dialoguer::console::style;
use rmcp::transport::auth::{CredentialStore, StoredCredentials};

use plug_core::config;
use plug_core::ipc::{IpcResponse, OperatorRequest};
use plug_core::oauth;

use crate::OutputFormat;
use crate::ipc_client::{IpcClientError, unexpected};
use crate::ui;

#[derive(clap::Subcommand)]
pub(crate) enum AuthCommands {
    /// Authenticate with an OAuth-protected upstream server
    Login {
        /// Server name from config
        #[arg(long)]
        server: String,
        /// Print auth URL instead of opening browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Inject pre-obtained OAuth tokens for a server
    Inject {
        /// Server name
        #[arg(long)]
        server: String,
        /// Access token value
        #[arg(long)]
        access_token: String,
        /// Refresh token value (enables auto-renewal)
        #[arg(long)]
        refresh_token: Option<String>,
        /// Token lifetime in seconds
        #[arg(long)]
        expires_in: Option<u64>,
    },
    /// Store or remove the Slack Events signing secret in the OS Keychain
    SlackEvents {
        #[command(subcommand)]
        command: SlackEventCredentialCommands,
    },
    /// Show OAuth authentication status for all servers
    Status,
    /// Complete an OAuth flow non-interactively with a pre-obtained code
    Complete {
        /// Server name from config
        #[arg(long)]
        server: String,
        /// Authorization code from the OAuth callback
        #[arg(long)]
        code: String,
        /// CSRF state parameter from the OAuth callback
        #[arg(long)]
        state: String,
        /// Optional RFC 9207 issuer parameter from the OAuth callback
        #[arg(long)]
        issuer: Option<String>,
    },
    /// Clear stored OAuth credentials for a server
    Logout {
        /// Server name
        #[arg(long)]
        server: String,
    },
    /// List or revoke downstream OAuth client registrations
    Clients {
        #[command(subcommand)]
        command: DownstreamOauthClientCommands,
    },
    /// Enroll or administer downstream OAuth owner passkeys
    Owner {
        #[command(subcommand)]
        command: OwnerCommands,
    },
}

#[derive(clap::Subcommand)]
pub(crate) enum SlackEventCredentialCommands {
    /// Enter the source app signing secret interactively without echo
    Set {
        #[arg(long)]
        team_id: String,
        #[arg(long)]
        app_id: String,
    },
    /// Remove the stored signing secret; first disable events and restart through Plug.app
    Remove {
        #[arg(long)]
        team_id: String,
        #[arg(long)]
        app_id: String,
    },
}

#[derive(clap::Subcommand)]
pub(crate) enum DownstreamOauthClientCommands {
    /// List registered downstream OAuth clients without exposing credentials
    List,
    /// Revoke a client and every code or token issued to it
    Revoke {
        /// Registered client ID
        client_id: String,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::Subcommand)]
pub(crate) enum OwnerCommands {
    /// Enroll a new owner passkey
    Enroll {
        /// Print enrollment URL instead of opening browser
        #[arg(long)]
        no_browser: bool,
    },
    /// List enrolled owner passkeys
    List,
    /// Remove an enrolled owner passkey
    Remove {
        /// Owner credential ID
        credential_id: String,
        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,
    },
}

fn auth_recovery_hint(
    name: &str,
    authenticated: bool,
    health: Option<plug_core::types::ServerHealth>,
) -> String {
    use plug_core::types::ServerHealth;

    match (authenticated, health) {
        (false, Some(ServerHealth::AuthRequired)) | (false, None) => {
            format!("Run: plug auth login --server {name}")
        }
        (true, Some(ServerHealth::AuthRequired)) => format!(
            "Stored credentials are present, but re-auth is required — run: plug auth login --server {name}"
        ),
        (true, Some(ServerHealth::Failed)) => {
            "Credentials are present, but the server is failing for a non-auth reason — check `plug status` and `plug doctor`".to_string()
        }
        (true, Some(ServerHealth::Degraded)) => {
            "Credentials are present, but runtime health is degraded — compare `plug status` and `plug doctor`".to_string()
        }
        _ => String::new(),
    }
}

fn auth_status_source_text(live: bool) -> &'static str {
    if live {
        "Status reflects live daemon auth/runtime state."
    } else {
        "Daemon auth state unavailable; status reflects stored credentials and config only."
    }
}

fn auth_status_source(live: bool) -> &'static str {
    if live {
        crate::ipc_client::DaemonQueryAvailability::Available.status_source()
    } else {
        "stored_credentials_only"
    }
}

fn auth_status_json(servers: Vec<serde_json::Value>, live: bool) -> serde_json::Value {
    serde_json::json!({
        "runtime_available": live,
        "servers": servers,
        "status_source": auth_status_source(live),
    })
}

const DEFAULT_MANUAL_OAUTH_CALLBACK_PORT: u16 = 45_875;

fn default_dynamic_oauth_redirect_uri() -> String {
    format!("http://localhost:{DEFAULT_MANUAL_OAUTH_CALLBACK_PORT}/callback")
}

struct PersistedOauthClientState {
    reusable_registration: Option<plug_core::oauth::DynamicOauthClientRegistration>,
    has_persisted_credentials: bool,
}

fn persisted_oauth_client_state(
    server_config: &plug_core::config::ServerConfig,
    server_name: &str,
) -> PersistedOauthClientState {
    let persisted_store = oauth::get_or_create_store(server_name);
    let reusable_registration = if server_config.oauth_client_id.is_some() {
        None
    } else {
        persisted_store.dynamic_client_registration()
    };

    PersistedOauthClientState {
        reusable_registration,
        has_persisted_credentials: persisted_store.credential_snapshot().credentials.is_some(),
    }
}

fn loopback_callback_port(redirect_uri: &str) -> anyhow::Result<u16> {
    let port_str = redirect_uri
        .strip_prefix("http://localhost:")
        .or_else(|| redirect_uri.strip_prefix("http://127.0.0.1:"))
        .and_then(|suffix| suffix.strip_suffix("/callback"))
        .ok_or_else(|| {
            anyhow::anyhow!("expected loopback callback redirect URI ending in /callback")
        })?;

    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow::anyhow!("redirect URI does not contain a valid TCP port"))?;
    if port == 0 {
        anyhow::bail!("redirect URI uses port 0 and cannot be rebound for browser login");
    }

    Ok(port)
}

async fn bind_reusable_callback_listener(
    registration: &plug_core::oauth::DynamicOauthClientRegistration,
) -> anyhow::Result<tokio::net::TcpListener> {
    let port = loopback_callback_port(&registration.redirect_uri)?;
    tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind stored callback listener: {e}"))
}

/// Restart the server so the running daemon uses its new credentials. False
/// when no daemon is running.
async fn refresh_live_daemon_server(server_name: &str) -> anyhow::Result<bool> {
    let request = plug_core::ipc::OperatorRequest::RestartServer {
        server_id: server_name.to_string(),
    };

    match crate::ipc_client::operator(request).await {
        Ok(IpcResponse::Ok) => Ok(true),
        Ok(other) => Err(unexpected(other)),
        Err(IpcClientError::NotRunning) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn cmd_auth(
    config_path: Option<&PathBuf>,
    command: AuthCommands,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    match command {
        AuthCommands::Login { server, no_browser } => {
            cmd_auth_login(config_path, &server, no_browser).await
        }
        AuthCommands::Complete {
            server,
            code,
            state,
            issuer,
        } => cmd_auth_complete(config_path, &server, &code, &state, issuer.as_deref()).await,
        AuthCommands::Inject {
            server,
            access_token,
            refresh_token,
            expires_in,
        } => {
            cmd_auth_inject(
                config_path,
                &server,
                &access_token,
                refresh_token.as_deref(),
                expires_in,
            )
            .await
        }
        AuthCommands::SlackEvents { command } => cmd_slack_event_credential(command),
        AuthCommands::Status => cmd_auth_status(config_path, output).await,
        AuthCommands::Logout { server } => cmd_auth_logout(&server).await,
        AuthCommands::Clients { command } => {
            cmd_downstream_oauth_clients(config_path, command, output).await
        }
        AuthCommands::Owner { command } => {
            cmd_downstream_oauth_owner(config_path, command, output).await
        }
    }
}

fn require_interactive_signing_secret_entry(
    input_terminal: bool,
    output_terminal: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        input_terminal && output_terminal,
        "signing secret entry requires an interactive terminal; secret flags, pipes, and environment input are not supported"
    );
    Ok(())
}

fn cmd_slack_event_credential(command: SlackEventCredentialCommands) -> anyhow::Result<()> {
    use plug_core::slack_events::credentials::{KeychainSigningSecrets, SigningCredential};
    use std::io::IsTerminal;
    match command {
        SlackEventCredentialCommands::Set { team_id, app_id } => {
            let credential = SigningCredential::new(&team_id, &app_id)?;
            require_interactive_signing_secret_entry(
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
            )?;
            let secret = dialoguer::Password::new()
                .with_prompt("Slack MCP signing secret (input hidden)")
                .with_confirmation("Confirm signing secret", "Inputs do not match")
                .interact()?;
            credential.save(&KeychainSigningSecrets, &secret.into())?;
            ui::print_success_line(
                "Stored Slack Events signing secret in the OS Keychain. Enable configuration and restart only through Plug.app when ready.",
            );
        }
        SlackEventCredentialCommands::Remove { team_id, app_id } => {
            SigningCredential::new(&team_id, &app_id)?.remove(&KeychainSigningSecrets)?;
            ui::print_success_line(
                "Removed stored Slack Events signing secret. A running receiver keeps its loaded secret until the managed restart.",
            );
        }
    }
    Ok(())
}

/// Make sure the daemon can answer. It is reached over its socket whichever
/// file it was started with; only a plain command may start one.
async fn ensure_daemon(config_path: Option<&PathBuf>) -> anyhow::Result<()> {
    if config_path.is_none() {
        crate::runtime::ensure_daemon_with_feedback(None, false).await?;
    }
    Ok(())
}

async fn daemon_snapshot() -> anyhow::Result<plug_core::ipc::OperatorSnapshot> {
    match crate::ipc_client::operator(OperatorRequest::Snapshot).await? {
        IpcResponse::OperatorSnapshot { snapshot } => Ok(*snapshot),
        other => Err(unexpected(other)),
    }
}

async fn cmd_downstream_oauth_clients(
    config_path: Option<&PathBuf>,
    command: DownstreamOauthClientCommands,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    ensure_daemon(config_path).await?;
    match command {
        DownstreamOauthClientCommands::List => {
            let clients = daemon_snapshot().await?.downstream_clients;
            match output {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&clients)?),
                OutputFormat::Text => print_registered_clients(&clients),
            }
        }
        DownstreamOauthClientCommands::Revoke { client_id, yes } => {
            if !yes
                && !dialoguer::Confirm::new()
                    .with_prompt(format!("Revoke {client_id} and all of its Plug tokens?"))
                    .default(false)
                    .interact()?
            {
                ui::print_info_line("Revocation cancelled");
                return Ok(());
            }
            revoke_registered_client(&client_id).await?;
            ui::print_success_line(format!(
                "Revoked {client_id} and all of its downstream OAuth grants"
            ));
        }
    }
    Ok(())
}

async fn revoke_registered_client(client_id: &str) -> anyhow::Result<()> {
    let request = OperatorRequest::RevokeDownstreamClient {
        client_id: client_id.to_string(),
    };
    match crate::ipc_client::operator(request).await? {
        IpcResponse::DownstreamClientRevoked { .. } => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn print_registered_clients(clients: &[plug_core::downstream_oauth::RegisteredClientSummary]) {
    if clients.is_empty() {
        ui::print_info_line("No downstream OAuth clients are registered");
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    println!("{}", style("Registered downstream OAuth clients").bold());
    for registered in clients {
        println!(
            "  {} ({})",
            style(&registered.client_name).bold(),
            registered.client_id
        );
        println!("    Redirects: {}", registered.redirect_uris.join(", "));
        println!("    {}", registered_client_timeline(registered, now));
    }
}

/// When a registration was made and last used, and when it lapses, so the
/// stale one among several of the same name is the obvious one to revoke.
fn registered_client_timeline(
    registered: &plug_core::downstream_oauth::RegisteredClientSummary,
    now: u64,
) -> String {
    let ago = |at: u64| format!("{} ago", ui::format_duration(now.saturating_sub(at)));
    let last_used = registered
        .last_used_at
        .map_or_else(|| "never".to_string(), ago);
    let expiry = if registered.expires_at > now {
        format!(
            "expires in {}",
            ui::format_duration(registered.expires_at - now)
        )
    } else {
        "expired".to_string()
    };
    // The registration outlives the sign-in made under it.
    let sign_in = if registered.signed_in || registered.expires_at <= now {
        ""
    } else {
        ", needs sign-in"
    };
    format!(
        "Registered {}, last used {last_used}, {expiry}{sign_in}",
        ago(registered.created_at)
    )
}

fn owner_enrollment_manual_url(
    enrollment_url: &str,
    no_browser: bool,
    browser_opened: bool,
) -> Option<&str> {
    (no_browser || !browser_opened).then_some(enrollment_url)
}

fn validate_owner_enrollment_url<'a>(
    public_base_url: &str,
    enrollment_url: &'a str,
) -> anyhow::Result<&'a str> {
    let expected = reqwest::Url::parse(public_base_url)?;
    let candidate = reqwest::Url::parse(enrollment_url).map_err(|_| {
        anyhow::anyhow!("the local Plug service returned an invalid enrollment URL")
    })?;
    let fragment = candidate.fragment().unwrap_or_default();
    let bootstrap = fragment.strip_prefix("bootstrap=").unwrap_or_default();
    let valid_bootstrap = bootstrap.len() == 43
        && bootstrap
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if candidate.scheme() != "https"
        || candidate.origin() != expected.origin()
        || !candidate.username().is_empty()
        || candidate.password().is_some()
        || candidate.path() != plug_core::downstream_oauth::paths::OWNER_ENROLL
        || candidate.query().is_some()
        || !valid_bootstrap
    {
        anyhow::bail!("the local Plug service returned an invalid enrollment URL");
    }
    Ok(enrollment_url)
}

fn owner_removal_prompt(label: &str, removing_final: bool) -> String {
    if removing_final {
        format!(
            "Remove final owner passkey {label}? New downstream OAuth grants will fail until another passkey is enrolled."
        )
    } else {
        format!("Remove owner passkey {label}?")
    }
}

/// Where owners sign in, from the config file; fails unless it turns
/// downstream OAuth on.
fn owner_sign_in_base_url(config_path: Option<&PathBuf>) -> anyhow::Result<String> {
    let http = config::load_config(config_path)?.http;
    if http.auth_mode != config::DownstreamAuthMode::Oauth {
        anyhow::bail!("downstream OAuth is not enabled");
    }
    http.public_base_url
        .ok_or_else(|| anyhow::anyhow!("downstream OAuth public base URL is missing"))
}

async fn owner_enrollment_url(public_base_url: &str) -> anyhow::Result<String> {
    let url = match crate::ipc_client::operator(OperatorRequest::EnrollOwnerPasskey).await {
        Ok(IpcResponse::OwnerEnrollment { url }) => url,
        Ok(other) => return Err(unexpected(other)),
        Err(IpcClientError::Refused { message, .. }) => {
            anyhow::bail!("the running Plug service rejected owner enrollment ({message})")
        }
        Err(error) => return Err(error.into()),
    };
    validate_owner_enrollment_url(public_base_url, &url)?;
    Ok(url)
}

/// Remove one owner passkey, asking through `confirm` unless `yes`. Removing
/// the last one takes a warning of its own, also when it only became the last
/// one while the first question was open. False when the answer was no.
async fn remove_owner_passkey(
    credential_id: &str,
    yes: bool,
    mut confirm: impl FnMut(String) -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    let passkeys = daemon_snapshot().await?.owner_passkeys;
    let Some(passkey) = passkeys
        .iter()
        .find(|passkey| passkey.credential_id == credential_id)
    else {
        anyhow::bail!("owner credential not found");
    };
    let mut last = passkeys.len() == 1;
    loop {
        if !yes && !confirm(owner_removal_prompt(&passkey.label, last))? {
            return Ok(false);
        }
        let request = OperatorRequest::RemoveOwnerPasskey {
            credential_id: credential_id.to_string(),
            allow_last: yes || last,
        };
        let (code, message) = match crate::ipc_client::operator(request).await {
            Ok(IpcResponse::Ok) => return Ok(true),
            Ok(other) => return Err(unexpected(other)),
            Err(IpcClientError::Refused { code, message }) => (code, message),
            Err(error) => return Err(error.into()),
        };
        match code.as_str() {
            "LAST_OWNER_PASSKEY" if !last => last = true,
            "UNKNOWN_OWNER_PASSKEY" => anyhow::bail!("owner credential not found"),
            _ => anyhow::bail!(
                "the running Plug service rejected owner credential removal ({message})"
            ),
        }
    }
}

async fn cmd_downstream_oauth_owner(
    config_path: Option<&PathBuf>,
    command: OwnerCommands,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let public_base_url = owner_sign_in_base_url(config_path)?;
    ensure_daemon(config_path).await?;
    match command {
        OwnerCommands::Enroll { no_browser } => {
            let enrollment_url = owner_enrollment_url(&public_base_url).await?;
            let browser_opened = !no_browser
                && open::that(&enrollment_url)
                    .inspect_err(|_| {
                        eprintln!("Could not open browser. Open enrollment URL manually.");
                    })
                    .is_ok();
            let manual_url =
                owner_enrollment_manual_url(&enrollment_url, no_browser, browser_opened);
            match output {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "browser_opened": browser_opened,
                        "enrollment_url": manual_url,
                    }))?
                ),
                OutputFormat::Text => {
                    if let Some(url) = manual_url {
                        println!("Open this URL in your browser to enroll an owner passkey:\n");
                        println!("  {url}");
                    } else {
                        ui::print_success_line("Opened owner passkey enrollment in your browser");
                    }
                }
            }
        }
        OwnerCommands::List => {
            let credentials = daemon_snapshot().await?.owner_passkeys;
            match output {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&credentials)?),
                OutputFormat::Text => {
                    if credentials.is_empty() {
                        ui::print_info_line("No owner passkeys are enrolled");
                    } else {
                        println!("{}", style("Enrolled owner passkeys").bold());
                        for credential in credentials {
                            println!("  {}", style(&credential.label).bold());
                            println!("    ID: {}", credential.credential_id);
                            println!("    Created: {}", credential.created_at);
                            if let Some(last_used_at) = credential.last_used_at {
                                println!("    Last used: {last_used_at}");
                            }
                        }
                    }
                }
            }
        }
        OwnerCommands::Remove { credential_id, yes } => {
            let removed = remove_owner_passkey(&credential_id, yes, |prompt| {
                Ok(dialoguer::Confirm::new()
                    .with_prompt(prompt)
                    .default(false)
                    .interact()?)
            })
            .await?;
            match output {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({"credential_id": credential_id, "removed": removed})
                ),
                OutputFormat::Text if removed => {
                    ui::print_success_line(format!("Removed owner passkey {credential_id}"))
                }
                OutputFormat::Text => ui::print_info_line("Owner passkey removal cancelled"),
            }
        }
    }
    Ok(())
}

/// The OAuth server `server_name` names, and its URL.
fn oauth_server<'a>(
    cfg: &'a config::Config,
    server_name: &str,
) -> anyhow::Result<(&'a plug_core::config::ServerConfig, &'a str)> {
    let server_config = cfg
        .servers
        .get(server_name)
        .ok_or_else(|| anyhow::anyhow!("server '{server_name}' not found in config"))?;
    if !server_config.is_oauth() {
        anyhow::bail!(
            "server '{server_name}' is not configured for OAuth (set auth = \"oauth\" in config)"
        );
    }
    let url = server_config
        .url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("server '{server_name}' has no URL configured"))?;
    Ok((server_config, url))
}

/// A sign-in to one server, bound to the authority its metadata names.
struct SignIn {
    manager: rmcp::transport::auth::AuthorizationManager,
    credentials: oauth::CompositeCredentialStore,
    authority: oauth::VerifiedOAuthAuthority,
}

impl SignIn {
    /// Discover the server's authorization metadata, verify its authority
    /// and bind the server's stored credentials to it.
    async fn start(server_name: &str, url: &str) -> anyhow::Result<Self> {
        let mut manager = plug_core::upstream_http::authorization_manager(url)
            .await
            .map_err(|e| anyhow::anyhow!("failed to initialize OAuth for '{server_name}': {e}"))?;

        // `set_credential_store` takes ownership, so these are fresh instances
        // over the same file and Keychain entries the daemon's stores read.
        let credentials = oauth::CompositeCredentialStore::new(server_name.to_string());
        manager.set_credential_store(credentials.clone());
        manager.set_state_store(oauth::CompositeStateStore::new(server_name.to_string()));

        ui::print_info_line("Discovering authorization server metadata...");
        let metadata = manager
            .resolve_metadata()
            .await
            .map_err(|e| anyhow::anyhow!("metadata discovery failed: {e}"))?;
        let authority = oauth::VerifiedOAuthAuthority::verify(url, &metadata.metadata)
            .map_err(|e| anyhow::anyhow!("OAuth authority verification failed: {e}"))?;
        credentials
            .bind_verified_authority(&authority)
            .map_err(|e| anyhow::anyhow!("stored credential binding conflict: {e}"))?;
        manager.set_metadata(metadata.metadata);
        Ok(Self {
            manager,
            credentials,
            authority,
        })
    }

    /// Use the configured OAuth client, or the registration kept from an
    /// earlier sign-in. False when there is neither.
    fn configure_known_client(
        &mut self,
        server_config: &plug_core::config::ServerConfig,
        reusable_registration: Option<&plug_core::oauth::DynamicOauthClientRegistration>,
        redirect_uri: &str,
        scopes: &[String],
    ) -> anyhow::Result<bool> {
        let oauth_config = if let Some(client_id) = &server_config.oauth_client_id {
            ui::print_info_line("Using configured OAuth client...");
            rmcp::transport::auth::OAuthClientConfig::new(
                client_id.clone(),
                redirect_uri.to_string(),
            )
            .with_scopes(scopes.to_vec())
        } else if let Some(registration) = reusable_registration {
            ui::print_info_line("Reusing existing OAuth client registration...");
            registration.to_oauth_client_config(scopes.to_vec())
        } else {
            return Ok(false);
        };
        self.manager
            .configure_client(oauth_config)
            .map_err(|e| anyhow::anyhow!("failed to configure OAuth client: {e}"))?;
        Ok(true)
    }

    /// Check the callback came from the verified authority, trade the code
    /// for a token, and tell the running daemon.
    async fn exchange_callback(
        self,
        code: &str,
        csrf_state: &str,
        callback_issuer: Option<&str>,
    ) -> anyhow::Result<()> {
        self.authority
            .validate_callback_issuer(callback_issuer)
            .map_err(|e| anyhow::anyhow!("OAuth callback issuer validation failed: {e}"))?;
        ui::print_info_line("Exchanging authorization code for token...");
        self.manager
            .exchange_code_for_token_with_issuer(code, csrf_state, callback_issuer)
            .await
            .map_err(|e| anyhow::anyhow!("token exchange failed: {e}"))?;
        Ok(())
    }

    async fn finish(
        self,
        server_name: &str,
        code: &str,
        csrf_state: &str,
        callback_issuer: Option<&str>,
    ) -> anyhow::Result<()> {
        self.exchange_callback(code, csrf_state, callback_issuer)
            .await?;
        ui::print_success_line(format!("Successfully authenticated server '{server_name}'"));
        report_live_refresh(server_name, "Credentials were saved").await;
        Ok(())
    }
}

/// Ask the running daemon to pick up `server_name`'s new credentials and say
/// how that went; `done` says what already happened to them.
async fn report_live_refresh(server_name: &str, done: &str) {
    match refresh_live_daemon_server(server_name).await {
        Ok(true) => ui::print_info_line(format!(
            "Refreshed live daemon state for server '{server_name}'"
        )),
        Ok(false) => {}
        Err(err) => ui::print_warning_line(format!(
            "{done}, but the running service did not reload them automatically: {err}. Next: {}.",
            crate::runtime::restart_advice()
        )),
    }
}

async fn cmd_auth_login(
    config_path: Option<&PathBuf>,
    server_name: &str,
    no_browser: bool,
) -> anyhow::Result<()> {
    let cfg = config::load_config(config_path)?;
    let (server_config, url) = oauth_server(&cfg, server_name)?;

    ui::print_info_line(format!(
        "Starting OAuth login for server '{server_name}'..."
    ));
    let mut sign_in = SignIn::start(server_name, url).await?;
    let scopes: Vec<String> = server_config.oauth_scopes.clone().unwrap_or_default();

    let PersistedOauthClientState {
        reusable_registration,
        has_persisted_credentials,
    } = persisted_oauth_client_state(server_config, server_name);

    // Bind the callback listener early so we know the port for the redirect URI.
    // For reusable registrations, bind the previously registered loopback port when possible.
    // If that redirect cannot be rebound, fall back to manual code entry so we can still
    // preserve registration compatibility without minting a new provider-side integration.
    let callback_listener = if no_browser {
        None
    } else if let Some(registration) = reusable_registration.as_ref() {
        match bind_reusable_callback_listener(registration).await {
            Ok(listener) => Some(listener),
            Err(error) => {
                ui::print_warning_line(format!(
                    "Stored OAuth registration for '{server_name}' uses redirect URI {} which cannot be rebound locally ({error}). Falling back to manual code entry to preserve the existing registration.",
                    registration.redirect_uri
                ));
                None
            }
        }
    } else {
        Some(
            tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| anyhow::anyhow!("failed to bind localhost callback listener: {e}"))?,
        )
    };

    let redirect_uri = reusable_registration
        .as_ref()
        .map(|registration| registration.redirect_uri.clone())
        .unwrap_or_else(|| match &callback_listener {
            Some(listener) => {
                let port = listener
                    .local_addr()
                    .expect("callback listener local addr")
                    .port();
                format!("http://localhost:{port}/callback")
            }
            None => default_dynamic_oauth_redirect_uri(),
        });

    if !sign_in.configure_known_client(
        server_config,
        reusable_registration.as_ref(),
        &redirect_uri,
        &scopes,
    )? {
        if has_persisted_credentials {
            ui::print_warning_line(format!(
                "Stored credentials for '{server_name}' do not include reusable dynamic registration metadata. Plug will register one new OAuth client so future reauth can reuse it safely."
            ));
        }
        ui::print_info_line("Registering client with authorization server...");
        let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let reg_config = sign_in
            .manager
            .register_client("plug", &redirect_uri, &scope_refs)
            .await
            .map_err(|e| anyhow::anyhow!("client registration failed: {e}"))?;
        sign_in
            .credentials
            .remember_dynamic_client_registration(&reg_config)
            .map_err(|e| anyhow::anyhow!("failed to persist OAuth client registration: {e}"))?;
    }

    let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let auth_url = sign_in
        .manager
        .get_authorization_url(&scope_refs)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get authorization URL: {e}"))?;

    if no_browser {
        println!();
        println!("Open this URL in your browser to authorize:");
        println!();
        println!("  {auth_url}");
        println!();
    } else {
        ui::print_info_line("Opening browser for authorization...");
        if let Err(e) = open::that(&auth_url) {
            eprintln!("Could not open browser: {e}");
            println!();
            println!("Open this URL manually:");
            println!();
            println!("  {auth_url}");
            println!();
        }
    }

    let (code, csrf_state, callback_issuer) = if let Some(listener) = callback_listener {
        ui::print_info_line("Waiting for OAuth callback on localhost...");
        await_oauth_callback(listener, Duration::from_secs(120)).await?
    } else {
        // Manual entry fallback for --no-browser / headless environments.
        use std::io::Write;
        println!("After authorizing, paste the authorization code from the callback URL:");
        print!("> ");
        std::io::stdout().flush()?;

        let mut code_line = String::new();
        std::io::stdin().read_line(&mut code_line)?;
        let code = code_line.trim().to_string();
        if code.is_empty() {
            anyhow::bail!("no authorization code provided");
        }

        println!("Paste the state parameter from the callback URL:");
        print!("> ");
        std::io::stdout().flush()?;

        let mut state_line = String::new();
        std::io::stdin().read_line(&mut state_line)?;
        let state = state_line.trim().to_string();
        if state.is_empty() {
            anyhow::bail!("no state parameter provided");
        }

        (code, state, None)
    };

    sign_in
        .finish(server_name, &code, &csrf_state, callback_issuer.as_deref())
        .await
}

/// Non-interactive OAuth code exchange for agents that obtained an authorization
/// code through an external mechanism (e.g. a separate browser step orchestrated
/// by an agent). Completes the token exchange without any browser or stdin
/// interaction.
async fn cmd_auth_complete(
    config_path: Option<&PathBuf>,
    server_name: &str,
    code: &str,
    csrf_state: &str,
    callback_issuer: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = config::load_config(config_path)?;
    let (server_config, url) = oauth_server(&cfg, server_name)?;
    let mut sign_in = SignIn::start(server_name, url).await?;
    let scopes: Vec<String> = server_config.oauth_scopes.clone().unwrap_or_default();

    let PersistedOauthClientState {
        reusable_registration,
        has_persisted_credentials,
    } = persisted_oauth_client_state(server_config, server_name);
    let redirect_uri = reusable_registration
        .as_ref()
        .map(|registration| registration.redirect_uri.clone())
        .unwrap_or_else(default_dynamic_oauth_redirect_uri);

    if !sign_in.configure_known_client(
        server_config,
        reusable_registration.as_ref(),
        &redirect_uri,
        &scopes,
    )? {
        anyhow::bail!(
            "server '{server_name}' has no reusable OAuth client registration for non-interactive completion. {} Start the login flow first with `plug auth login --server {server_name} --no-browser` or configure `oauth_client_id`.",
            if has_persisted_credentials {
                "Stored credentials exist, but they were created before plug persisted reusable registration metadata."
            } else {
                "No prior reusable registration is available."
            }
        );
    }

    sign_in
        .finish(server_name, code, csrf_state, callback_issuer)
        .await
}

/// Persist an externally obtained token for `server_name`.
///
/// For an OAuth server the store is bound to the server's discovered
/// authority first, exactly as `plug auth login` does, because the runtime
/// only accepts an issuer/resource-bound pair: an unbound save on a fresh
/// store is never used and leaves the server AuthRequired. Returns whether a
/// stored refresh token can actually be used for background refresh.
async fn inject_credentials(
    server_name: &str,
    server_config: &plug_core::config::ServerConfig,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_in: Option<u64>,
) -> anyhow::Result<bool> {
    use oauth2::{AccessToken, RefreshToken, basic::BasicTokenType};
    use rmcp::transport::auth::VendorExtraTokenFields;

    let is_oauth = server_config.is_oauth();
    let store = oauth::get_or_create_store(server_name);
    if is_oauth {
        let url = server_config
            .url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("server '{server_name}' has no URL configured"))?;
        oauth::bind_discovered_authority(
            &store,
            url,
            std::time::Duration::from_secs(server_config.timeout_secs),
        )
        .await
        .map_err(|e| anyhow::anyhow!("OAuth authority verification failed: {e}"))?;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut token = oauth2::StandardTokenResponse::<VendorExtraTokenFields, BasicTokenType>::new(
        AccessToken::new(access_token.to_string()),
        BasicTokenType::Bearer,
        VendorExtraTokenFields::default(),
    );

    if let Some(rt) = refresh_token {
        token.set_refresh_token(Some(RefreshToken::new(rt.to_string())));
    }
    if let Some(secs) = expires_in {
        token.set_expires_in(Some(&std::time::Duration::from_secs(secs)));
    }

    let snapshot = store.credential_snapshot();
    let existing_client_id = snapshot
        .credentials
        .as_ref()
        .map(|creds| creds.client_id.as_str());
    let (client_id, refreshable) = oauth::injected_client_identity(
        is_oauth,
        server_config.oauth_client_id.as_deref(),
        existing_client_id,
        refresh_token.is_some(),
    );

    let stored = StoredCredentials::new(client_id, Some(token), vec![], Some(now));

    store
        .save(stored)
        .await
        .map_err(|e| anyhow::anyhow!("failed to save injected credentials: {e}"))?;
    Ok(refreshable)
}

async fn cmd_auth_inject(
    config_path: Option<&PathBuf>,
    server_name: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_in: Option<u64>,
) -> anyhow::Result<()> {
    let cfg = config::load_config(config_path)?;
    let server_config = cfg
        .servers
        .get(server_name)
        .ok_or_else(|| anyhow::anyhow!("server '{server_name}' not found in config"))?;
    let refreshable = inject_credentials(
        server_name,
        server_config,
        access_token,
        refresh_token,
        expires_in,
    )
    .await?;

    report_live_refresh(server_name, "Credentials were stored").await;

    ui::print_success_line(format!("Injected credentials for server '{server_name}'"));

    if refresh_token.is_some() {
        if refreshable {
            ui::print_info_line("Refresh token stored -- background refresh is enabled");
        } else {
            ui::print_warning_line(
                "Refresh token stored, but automatic refresh is unavailable without a configured OAuth client ID.",
            );
        }
    } else {
        ui::print_info_line("No refresh token -- token will not auto-renew");
    }

    if let Some(secs) = expires_in {
        ui::print_info_line(format!("Token expires in {}", ui::format_duration(secs)));
    }

    Ok(())
}

struct AuthServerRow {
    url: Option<String>,
    authenticated: bool,
    health: Option<plug_core::types::ServerHealth>,
    scopes: Option<Vec<String>>,
    token_expires_in_secs: Option<u64>,
    warnings: Vec<String>,
    recovery_hint: String,
    from_live_daemon: bool,
}

fn resolve_auth_server_row(
    name: &str,
    sc: &plug_core::config::ServerConfig,
    live: Option<&plug_core::ipc::IpcAuthServerInfo>,
) -> AuthServerRow {
    let snapshot = if live.is_none() {
        Some(oauth::get_or_create_store(name).fallback_auth_snapshot())
    } else {
        None
    };
    let authenticated = live.map(|live| live.authenticated).unwrap_or_else(|| {
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.credentials.as_ref())
            .is_some()
    });
    let health = live.map(|s| s.health);
    let url = live.and_then(|s| s.url.clone()).or_else(|| sc.url.clone());
    let scopes = live
        .and_then(|s| s.scopes.clone())
        .or_else(|| sc.oauth_scopes.clone());
    let token_expires_in_secs = live
        .and_then(|s| s.token_expires_in_secs)
        .or_else(|| snapshot.as_ref().and_then(|s| s.token_expires_in_secs));
    let warnings = live.map(|s| s.warnings.clone()).unwrap_or_else(|| {
        snapshot
            .as_ref()
            .map(|s| s.warnings.clone())
            .unwrap_or_default()
    });
    let recovery_hint = auth_recovery_hint(name, authenticated, health);
    AuthServerRow {
        url,
        authenticated,
        health,
        scopes,
        token_expires_in_secs,
        warnings,
        recovery_hint,
        from_live_daemon: live.is_some(),
    }
}

async fn cmd_auth_status(
    config_path: Option<&PathBuf>,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let cfg = config::load_config(config_path)?;

    let mut oauth_servers: Vec<_> = cfg.servers.iter().filter(|(_, sc)| sc.is_oauth()).collect();
    oauth_servers.sort_by_key(|(name, _)| (*name).clone());

    if oauth_servers.is_empty() {
        match output {
            OutputFormat::Text => {
                ui::print_info_line("No OAuth-configured servers found");
            }
            OutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&auth_status_json(Vec::new(), false))?
                );
            }
        }
        return Ok(());
    }

    let (live_auth_status, live_unavailable_reason) =
        match crate::ipc_client::request(plug_core::ipc::IpcRequest::AuthStatus).await {
            Ok(plug_core::ipc::IpcResponse::AuthStatus { servers }) => (
                Some(
                    servers
                        .into_iter()
                        .map(|s| (s.name.clone(), s))
                        .collect::<std::collections::HashMap<_, _>>(),
                ),
                None,
            ),
            Ok(_) => (None, Some("unexpected reply".to_string())),
            Err(IpcClientError::NotRunning) => (None, None),
            Err(error) => (None, Some(error.without_code().to_string())),
        };

    match output {
        OutputFormat::Text => {
            println!();
            println!("{}", style("OAuth Server Status").bold());
            println!("{}", style("─".repeat(50)).dim());
            println!(
                "{}",
                style(auth_status_source_text(live_auth_status.is_some())).dim()
            );
            if live_auth_status.is_none() {
                ui::print_warning_line(match &live_unavailable_reason {
                    Some(reason) => format!("Live daemon auth state is unavailable: {reason}"),
                    None => "Live daemon auth state is unavailable. Start the shared service with `plug start` for authoritative runtime auth status.".to_string(),
                });
            }
            println!();

            for (name, sc) in &oauth_servers {
                // A disabled server never runs, so its stored credentials
                // age out and the store's warnings are noise, not a fault.
                if !sc.enabled {
                    println!(
                        "  {} {} ({})",
                        style("○").dim(),
                        style(name).bold(),
                        style("disabled").dim()
                    );
                    println!();
                    continue;
                }
                let row = resolve_auth_server_row(
                    name,
                    sc,
                    live_auth_status.as_ref().and_then(|m| m.get(*name)),
                );

                let status = match (row.authenticated, row.health) {
                    (false, _) => style("not authenticated").red(),
                    (true, Some(plug_core::types::ServerHealth::AuthRequired)) => {
                        style("credentials present, re-auth required").yellow()
                    }
                    (true, Some(plug_core::types::ServerHealth::Failed)) => {
                        style("credentials present, server failed").red()
                    }
                    (true, Some(plug_core::types::ServerHealth::Degraded)) => {
                        style("authenticated, degraded").yellow()
                    }
                    (true, Some(plug_core::types::ServerHealth::Healthy)) => {
                        style("authenticated").green()
                    }
                    (true, None) => style("credentials present, runtime unavailable").yellow(),
                };

                println!(
                    "  {} {} ({})",
                    ui::status_marker(
                        &row.health
                            .unwrap_or(plug_core::types::ServerHealth::Degraded)
                    ),
                    style(name).bold(),
                    status,
                );

                if let Some(ref url) = row.url {
                    println!("    URL: {url}");
                }
                if let Some(ref scopes) = row.scopes
                    && !scopes.is_empty()
                {
                    println!("    Scopes: {}", scopes.join(", "));
                }

                if let Some(remaining) = row.token_expires_in_secs {
                    println!("    Token expires in: {}", ui::format_duration(remaining));
                } else if row.authenticated {
                    println!("    Token: expired (refresh pending)");
                }

                for warning in row.warnings {
                    ui::print_warning_line(format!("{name}: {warning}"));
                }

                if !row.recovery_hint.is_empty() {
                    println!("    {}", row.recovery_hint);
                }
                println!();
            }
        }
        OutputFormat::Json => {
            let mut servers = Vec::new();
            for (name, sc) in &oauth_servers {
                if !sc.enabled {
                    servers.push(serde_json::json!({
                        "name": name,
                        "url": sc.url.clone(),
                        "enabled": false,
                        "warnings": [],
                    }));
                    continue;
                }
                let row = resolve_auth_server_row(
                    name,
                    sc,
                    live_auth_status.as_ref().and_then(|m| m.get(*name)),
                );
                servers.push(serde_json::json!({
                    "name": name,
                    "url": row.url,
                    "authenticated": row.authenticated,
                    "health": row.health.map(|value| format!("{value:?}")),
                    "scopes": row.scopes,
                    "token_expires_in_secs": row.token_expires_in_secs,
                    "warnings": row.warnings,
                    "recovery_hint": row.recovery_hint,
                    "status_source": auth_status_source(row.from_live_daemon),
                }));
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&auth_status_json(
                    servers,
                    live_auth_status.is_some(),
                ))?
            );
        }
    }

    Ok(())
}

/// Accepts a single GET request to `/callback`, extracts `code` and `state`
/// query parameters, returns a success page to the browser, and shuts down.
///
/// Returns `(code, state, issuer)` or an error if the timeout expires or parameters
/// are missing.
async fn await_oauth_callback(
    listener: tokio::net::TcpListener,
    timeout: Duration,
) -> anyhow::Result<(String, String, Option<String>)> {
    // Wrap the entire accept + read + respond cycle in the timeout so a
    // slow or malicious connection cannot hang the CLI indefinitely.
    tokio::time::timeout(timeout, await_oauth_callback_inner(listener))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "timed out waiting for OAuth callback ({}s)",
                timeout.as_secs()
            )
        })?
}

async fn await_oauth_callback_inner(
    listener: tokio::net::TcpListener,
) -> anyhow::Result<(String, String, Option<String>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut stream, _addr) = listener
        .accept()
        .await
        .map_err(|e| anyhow::anyhow!("failed to accept callback connection: {e}"))?;

    // Read the HTTP request in a loop until we see the end-of-headers
    // marker (\r\n\r\n). A single read() is not guaranteed to return the
    // full request on a TCP stream.
    let mut buf = vec![0u8; 4096];
    let mut total = 0;
    loop {
        let n = stream
            .read(&mut buf[total..])
            .await
            .map_err(|e| anyhow::anyhow!("failed to read callback request: {e}"))?;
        if n == 0 {
            break;
        }
        total += n;
        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if total >= buf.len() {
            break;
        }
    }
    let request = String::from_utf8_lossy(&buf[..total]);

    let request_line = request.lines().next().unwrap_or("");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();

    // Extract query parameters using standard URL decoding. OAuth callback
    // values are opaque and must be forwarded exactly as decoded from the URL.
    let request_url = format!("http://localhost{path}");
    let params = reqwest::Url::parse(&request_url)
        .map_err(|e| anyhow::anyhow!("invalid callback URL: {e}"))?;
    let params: std::collections::HashMap<String, String> = params
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();

    if let Some(err) = params.get("error") {
        let desc = params
            .get("error_description")
            .map(|d| format!(": {d}"))
            .unwrap_or_default();
        let escaped_err = html_escape(err);
        let escaped_desc = html_escape(&desc);
        let error_html = callback_page(
            "Authentication failed",
            &format!("<p>{escaped_err}{escaped_desc}</p><p>You can close this tab.</p>"),
        );
        let _ = stream.write_all(error_html.as_bytes()).await;
        let _ = stream.shutdown().await;
        anyhow::bail!("authorization server returned error: {err}{desc}");
    }

    let code = params
        .get("code")
        .ok_or_else(|| anyhow::anyhow!("callback URL missing 'code' parameter"))?
        .to_string();
    let state = params
        .get("state")
        .ok_or_else(|| anyhow::anyhow!("callback URL missing 'state' parameter"))?
        .to_string();
    let issuer = params.get("iss").cloned();

    let received_html = callback_page(
        "Response received",
        "<p>Return to Plug to see whether sign-in completes. You can close this tab.</p>",
    );
    let _ = stream.write_all(received_html.as_bytes()).await;
    let _ = stream.shutdown().await;

    Ok((code, state, issuer))
}

/// The page the browser shows when sign-in comes back to Plug: Plug's icon,
/// a heading, and what to do next, as a whole HTTP response.
fn callback_page(title: &str, message_html: &str) -> String {
    const ICON: &str = include_str!("../../../docs/assets/plug-icon.svg");
    format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Connection: close\r\n\r\n\
         <!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title}</title><style>\
         :root{{color-scheme:light dark}}\
         body{{margin:0;min-height:100vh;display:flex;flex-direction:column;align-items:center;\
         justify-content:center;padding:16px;text-align:center;background:#f4f7fb;color:#0f1b2d;\
         font:16px/1.5 -apple-system,BlinkMacSystemFont,\"Segoe UI\",Helvetica,Arial,sans-serif}}\
         svg{{width:72px;height:72px;margin-bottom:16px}}h1{{margin:0 0 8px;font-size:1.5rem}}\
         p{{margin:0 0 6px;color:#4a5a70}}\
         @media (prefers-color-scheme:dark){{body{{background:#0d131c;color:#edf2f8}}p{{color:#9aa8bb}}}}\
         </style></head><body>{ICON}<h1>{title}</h1>{message_html}</body></html>"
    )
}

/// Minimal HTML escaping for values interpolated into HTML responses.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

async fn cmd_auth_logout(server_name: &str) -> anyhow::Result<()> {
    let store = oauth::get_or_create_store(server_name);
    store
        .clear_credentials_preserve_registration()
        .await
        .map_err(|e| anyhow::anyhow!("failed to clear credentials: {e}"))?;

    ui::print_success_line(format!("Logged out from server '{server_name}'"));
    report_live_refresh(server_name, "Stored credentials were cleared").await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use plug_core::downstream_oauth::DownstreamOauthManager;
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn issuer_required_callback_reaches_token_endpoint_only_for_correct_issuer() {
        use axum::{Json, Router, routing::post};
        use rmcp::transport::auth::{AuthorizationMetadata, OAuthClientConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let hits = count.clone();
        let app = Router::new().route(
            "/token",
            post(move || {
                hits.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(serde_json::json!({"access_token":"test-only","token_type":"Bearer"}))
                }
            }),
        );
        let serving = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let issuer = format!("{origin}/issuer");
        let resource = format!("{origin}/mcp");
        for (received, expected_success) in [
            (Some(issuer.as_str()), true),
            (None, false),
            (Some("https://different.example"), false),
        ] {
            let mut manager = plug_core::upstream_http::authorization_manager(&resource)
                .await
                .unwrap();
            let metadata: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
                "issuer":issuer,"authorization_endpoint":format!("{origin}/authorize"),
                "token_endpoint":format!("{origin}/token"),
                "authorization_response_iss_parameter_supported":true
            }))
            .unwrap();
            let authority = oauth::VerifiedOAuthAuthority::verify(&resource, &metadata).unwrap();
            manager.set_metadata(metadata);
            manager
                .configure_client(OAuthClientConfig::new(
                    "fixture",
                    format!("{origin}/callback"),
                ))
                .unwrap();
            let url =
                reqwest::Url::parse(&manager.get_authorization_url(&["search"]).await.unwrap())
                    .unwrap();
            let state = url
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned();
            let session = SignIn {
                manager,
                authority,
                credentials: oauth::CompositeCredentialStore::new("in-memory-issuer-test".into()),
            };
            let result = session
                .exchange_callback("fixture-code", &state, received)
                .await;
            assert_eq!(result.is_ok(), expected_success, "{result:?}");
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        serving.abort();
    }

    #[test]
    fn slack_events_secret_entry_requires_terminal_without_accessing_credentials() {
        for (input, output) in [(false, false), (false, true), (true, false)] {
            assert!(require_interactive_signing_secret_entry(input, output).is_err());
        }
        assert!(require_interactive_signing_secret_entry(true, true).is_ok());
    }

    #[test]
    fn registered_client_timeline_shows_age_use_and_expiry() {
        let day = 86_400;
        let mut registered = plug_core::downstream_oauth::RegisteredClientSummary {
            client_id: "client".to_string(),
            client_name: "Cursor".to_string(),
            redirect_uris: Vec::new(),
            source: plug_core::downstream_oauth::ClientSource::DynamicRegistration,
            created_at: 100 * day - 19 * day,
            last_used_at: Some(100 * day - 19 * day),
            expires_at: 100 * day + 71 * day,
            signed_in: true,
            client_key: "oauth:client".to_string(),
            target: Some("cursor".to_string()),
        };
        assert_eq!(
            registered_client_timeline(&registered, 100 * day),
            "Registered 19d ago, last used 19d ago, expires in 71d"
        );
        registered.signed_in = false;
        assert_eq!(
            registered_client_timeline(&registered, 100 * day),
            "Registered 19d ago, last used 19d ago, expires in 71d, needs sign-in"
        );
        registered.last_used_at = None;
        registered.expires_at = 99 * day;
        assert_eq!(
            registered_client_timeline(&registered, 100 * day),
            "Registered 19d ago, last used never, expired"
        );
    }

    #[test]
    fn default_dynamic_oauth_redirect_uri_uses_real_loopback_port() {
        assert_eq!(
            default_dynamic_oauth_redirect_uri(),
            format!("http://localhost:{DEFAULT_MANUAL_OAUTH_CALLBACK_PORT}/callback")
        );
    }

    #[test]
    fn loopback_callback_port_accepts_supported_loopback_redirects() {
        assert_eq!(
            loopback_callback_port("http://localhost:43189/callback").unwrap(),
            43189
        );
        assert_eq!(
            loopback_callback_port("http://127.0.0.1:43189/callback").unwrap(),
            43189
        );
    }

    #[test]
    fn loopback_callback_port_rejects_port_zero_and_non_loopback_redirects() {
        assert!(loopback_callback_port("http://localhost:0/callback").is_err());
        assert!(loopback_callback_port("https://example.com/callback").is_err());
    }

    #[test]
    fn reusable_dynamic_registration_skips_configured_clients() {
        let server = plug_core::config::ServerConfig {
            transport: plug_core::config::TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            auth: Some("oauth".to_string()),
            oauth_client_id: Some("configured-client".to_string()),
            ..Default::default()
        };

        assert!(
            persisted_oauth_client_state(&server, "configured")
                .reusable_registration
                .is_none()
        );
    }

    #[tokio::test]
    async fn reusable_dynamic_registration_loads_persisted_registration() {
        let server_name = format!("auth-registration-{}", std::process::id());
        let server = plug_core::config::ServerConfig {
            transport: plug_core::config::TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            auth: Some("oauth".to_string()),
            ..Default::default()
        };

        let store = oauth::get_or_create_store(&server_name);
        store.clear().await.unwrap();
        store
            .remember_dynamic_client_registration(
                &rmcp::transport::auth::OAuthClientConfig::new(
                    "dynamic-client-123",
                    "http://localhost:43189/callback",
                )
                .with_client_secret("secret-xyz")
                .with_scopes(vec!["read".to_string()]),
            )
            .expect("persist registration");

        let registration =
            persisted_oauth_client_state(&server, &server_name).reusable_registration;
        let registration = registration.expect("expected reusable registration");
        assert_eq!(
            registration,
            oauth::DynamicOauthClientRegistration {
                client_id: "dynamic-client-123".to_string(),
                client_secret: Some("secret-xyz".to_string()),
                redirect_uri: "http://localhost:43189/callback".to_string(),
            }
        );

        store.clear().await.unwrap();
    }

    #[test]
    fn injected_client_identity_requires_configured_oauth_client_for_refresh() {
        let server = plug_core::config::ServerConfig {
            transport: plug_core::config::TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            auth: Some("oauth".to_string()),
            oauth_client_id: Some("client-123".to_string()),
            ..Default::default()
        };

        let (client_id, refreshable) = oauth::injected_client_identity(
            server.is_oauth(),
            server.oauth_client_id.as_deref(),
            None,
            true,
        );
        assert_eq!(client_id, "client-123");
        assert!(refreshable);

        let (fallback_client_id, fallback_refreshable) = oauth::injected_client_identity(
            server.is_oauth(),
            server.oauth_client_id.as_deref(),
            None,
            false,
        );
        assert_eq!(fallback_client_id, "injected");
        assert!(!fallback_refreshable);
    }

    #[test]
    fn injected_client_identity_reuses_existing_oauth_client_for_refresh() {
        let server = plug_core::config::ServerConfig {
            transport: plug_core::config::TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            auth: Some("oauth".to_string()),
            ..Default::default()
        };

        let (client_id, refreshable) = oauth::injected_client_identity(
            server.is_oauth(),
            server.oauth_client_id.as_deref(),
            Some("dynamic-client-123"),
            true,
        );
        assert_eq!(client_id, "dynamic-client-123");
        assert!(refreshable);
    }

    #[test]
    fn auth_status_source_text_distinguishes_live_from_fallback() {
        assert!(auth_status_source_text(true).contains("live daemon"));
        assert!(auth_status_source_text(false).contains("stored credentials"));
    }

    #[test]
    fn auth_status_json_exposes_source_and_compat_scope() {
        let servers = vec![serde_json::json!({
            "name": "notion",
            "status_source": "live_daemon",
            "warnings": ["token file mirror exists but keyring entry is missing"],
        })];
        let json = auth_status_json(servers, true);
        assert_eq!(json["runtime_available"], true);
        assert_eq!(json["status_source"], "live_daemon");
        assert_eq!(json["servers"][0]["name"], "notion");
        assert_eq!(
            json["servers"][0]["warnings"][0],
            "token file mirror exists but keyring entry is missing"
        );
    }

    #[test]
    fn auth_status_json_empty_case_keeps_stable_envelope() {
        let json = auth_status_json(Vec::new(), false);
        assert_eq!(json["runtime_available"], false);
        assert_eq!(json["status_source"], "stored_credentials_only");
        assert!(json["servers"].as_array().is_some());
        assert_eq!(json["servers"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn auth_owner_json_contains_summaries_only() {
        let credentials = vec![plug_core::downstream_oauth::OwnerCredentialSummary {
            credential_id: "credential-1".to_string(),
            label: "Plug owner passkey".to_string(),
            created_at: 1,
            last_used_at: None,
        }];

        let json = serde_json::to_value(&credentials).unwrap();
        let item = &json.as_array().expect("array")[0];
        assert_eq!(item["credential_id"], "credential-1");
        assert!(item.get("passkey").is_none());
        assert!(item.get("public_key").is_none());
        assert!(item.get("ceremony").is_none());
    }

    #[test]
    fn auth_owner_browser_failure_returns_manual_fragment_url() {
        let url = "https://plug.example.com/oauth/owner/enroll#bootstrap=secret";
        assert_eq!(owner_enrollment_manual_url(url, false, false), Some(url));
        assert_eq!(owner_enrollment_manual_url(url, true, false), Some(url));
        assert_eq!(owner_enrollment_manual_url(url, false, true), None);
    }

    #[test]
    fn auth_owner_remove_warns_when_removing_final_credential() {
        let final_prompt = owner_removal_prompt("MacBook passkey", true);
        assert!(final_prompt.contains("final owner passkey"));
        assert!(final_prompt.contains("New downstream OAuth grants will fail"));

        let ordinary_prompt = owner_removal_prompt("iPhone passkey", false);
        assert_eq!(ordinary_prompt, "Remove owner passkey iPhone passkey?");
    }

    #[test]
    fn auth_owner_enrollment_url_requires_exact_public_fragment_contract() {
        let valid = "https://plug.example.com/oauth/owner/enroll#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(
            validate_owner_enrollment_url("https://plug.example.com", valid).unwrap(),
            valid
        );
        for invalid in [
            "http://plug.example.com/oauth/owner/enroll#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "https://evil.example/oauth/owner/enroll#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "https://plug.example.com/oauth/owner/enroll?bootstrap=x#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "https://plug.example.com/other#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "https://plug.example.com/oauth/owner/enroll#bootstrap=short",
            "https://user@plug.example.com/oauth/owner/enroll#bootstrap=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ] {
            assert!(
                validate_owner_enrollment_url("https://plug.example.com", invalid).is_err(),
                "accepted {invalid}"
            );
        }
    }

    /// A daemon on this test's socket that signs remote clients in, and its
    /// issuer.
    async fn start_oauth_daemon(
        config: plug_core::config::Config,
        manager: DownstreamOauthManager,
    ) -> Arc<plug_core::engine::Engine> {
        let engine = plug_core::engine::Engine::new(config);
        engine.start().await;
        let http = plug_core::http::server::HttpState::new(
            Arc::clone(engine.tool_router()),
            Arc::new(plug_core::session::SessionStore::new(1800, 100)),
            engine.cancel_token().clone(),
        )
        .with_auth(plug_core::http::server::HttpAuth::Oauth(manager));
        let lock = crate::daemon::RuntimeLock::acquire().expect("runtime lock");
        let endpoint = crate::daemon::Endpoint::bind(&lock)
            .await
            .expect("daemon socket");
        let serving = crate::daemon::serve(
            endpoint,
            Arc::clone(&engine),
            plug_core::paths::default_config_path(),
            Arc::new(http),
            plug_core::ipc::DaemonOwnershipMode::Unknown,
            tokio_util::sync::CancellationToken::new(),
        );
        let mut daemon = tokio::spawn(async move {
            let _lock = lock;
            serving.await;
            anyhow::Ok(())
        });
        crate::ipc_client::wait_for_daemon(&mut daemon).await;
        engine
    }

    fn oauth_manager(state_path: std::path::PathBuf) -> DownstreamOauthManager {
        DownstreamOauthManager::new_with_state_path(
            plug_core::downstream_oauth::DownstreamOauthConfig {
                public_base_url: "https://plug.example.com".to_string(),
                oauth_scopes: vec!["tools:read".to_string(), "tasks:use".to_string()],
            },
            state_path,
        )
        .expect("OAuth manager")
    }

    /// Enroll a passkey through the URL `plug auth owner enroll` prints.
    async fn enroll_passkey(manager: &DownstreamOauthManager) -> String {
        let url = owner_enrollment_url("https://plug.example.com")
            .await
            .expect("enrollment URL");
        let (_, bootstrap) = url.split_once("#bootstrap=").expect("bootstrap");
        let challenge = manager
            .start_owner_registration(bootstrap)
            .await
            .expect("start enrollment");
        let mut authenticator =
            plug_core::downstream_oauth::test_owner::BrowserAuthenticator::new();
        authenticator.credential_id = uuid::Uuid::new_v4().into_bytes().to_vec();
        let response = authenticator.registration_response(
            &challenge.public_key.challenge,
            "plug.example.com",
            "https://plug.example.com",
            true,
        );
        manager
            .finish_owner_registration(&challenge.ceremony_id, response)
            .await
            .expect("finish enrollment")
            .credential_id
    }

    #[tokio::test]
    async fn owner_passkeys_are_enrolled_listed_and_removed_over_the_socket() {
        let manager = oauth_manager(plug_core::paths::test::scratch("owner").join("oauth.json"));
        let engine = start_oauth_daemon(Default::default(), manager.clone()).await;
        let first = enroll_passkey(&manager).await;
        let second = enroll_passkey(&manager).await;
        let listed = daemon_snapshot().await.unwrap().owner_passkeys;
        assert_eq!(listed.len(), 2);

        let mut asked = Vec::new();
        let removed = remove_owner_passkey(&first, false, |prompt| {
            asked.push(prompt);
            Ok(false)
        })
        .await
        .unwrap();
        assert!(!removed);
        assert_eq!(asked.len(), 1);
        assert!(!asked[0].contains("final"), "{asked:?}");
        assert_eq!(manager.list_owner_credentials().await.len(), 2);

        assert!(
            remove_owner_passkey(&first, false, |_| Ok(true))
                .await
                .unwrap()
        );
        let error = remove_owner_passkey(&first, true, |_| unreachable!())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "owner credential not found");

        // The last one is asked about as the last one, once.
        asked = Vec::new();
        assert!(
            remove_owner_passkey(&second, false, |prompt| {
                asked.push(prompt);
                Ok(true)
            })
            .await
            .unwrap()
        );
        assert_eq!(asked.len(), 1);
        assert!(asked[0].contains("final"), "{asked:?}");
        assert!(manager.list_owner_credentials().await.is_empty());
        engine.shutdown().await;
    }

    /// The other passkey goes while the question is open, so the answer was
    /// not about the last one: ask again before removing it.
    #[tokio::test]
    async fn a_passkey_that_became_the_last_one_is_asked_about_again() {
        let manager = oauth_manager(plug_core::paths::test::scratch("owner").join("oauth.json"));
        let engine = start_oauth_daemon(Default::default(), manager.clone()).await;
        let first = enroll_passkey(&manager).await;
        let second = enroll_passkey(&manager).await;

        let mut asked = Vec::new();
        let removed = remove_owner_passkey(&second, false, |prompt| {
            asked.push(prompt);
            if asked.len() == 1 {
                // The question blocks this thread, so the other removal
                // happens on one of its own.
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            tokio::runtime::Runtime::new()
                                .unwrap()
                                .block_on(manager.remove_owner_credential(&first, false))
                        })
                        .join()
                        .unwrap()
                })?;
                return Ok(true);
            }
            Ok(false)
        })
        .await
        .unwrap();

        assert!(!removed);
        assert_eq!(asked.len(), 2);
        assert!(!asked[0].contains("final"), "{asked:?}");
        assert!(asked[1].contains("final"), "{asked:?}");
        assert_eq!(manager.list_owner_credentials().await.len(), 1);
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn revoking_over_the_socket_ends_a_url_valued_metadata_client_and_its_token() {
        plug_core::tls::ensure_rustls_provider_installed();
        let state_path = plug_core::paths::test::scratch("operator-cimd-revoke").join("oauth.json");
        let initial = oauth_manager(state_path.clone());
        let registered = initial
            .register_client(
                plug_core::downstream_oauth::ClientRegistrationRequest {
                    redirect_uris: vec!["https://client.example/callback".to_string()],
                    client_name: Some("metadata client".to_string()),
                    token_endpoint_auth_method: Some("none".to_string()),
                    grant_types: Some(vec!["authorization_code".to_string()]),
                    response_types: Some(vec!["code".to_string()]),
                    scope: None,
                },
                "operator-cimd-revoke",
            )
            .await
            .expect("register fixture client");
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let consent = initial
            .begin_authorization(plug_core::downstream_oauth::AuthorizationRequest {
                response_type: "code",
                client_id: &registered.client_id,
                redirect_uri: &registered.redirect_uris[0],
                state: "operator-cimd-revoke-state",
                code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                code_challenge_method: "S256",
                scope: Some("tools:read"),
                resource: "https://plug.example.com/mcp",
            })
            .await
            .expect("begin authorization");
        let redirect =
            plug_core::downstream_oauth::test_owner::approve_consent(&initial, &consent.consent_id)
                .await
                .expect("approve fixture consent");
        let code = reqwest::Url::parse(&redirect.location)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .unwrap();
        let tokens = initial
            .exchange_authorization_code(
                &registered.client_id,
                &code,
                &registered.redirect_uris[0],
                verifier,
                "https://plug.example.com/mcp",
            )
            .await
            .expect("issue fixture token");
        drop(initial);

        let cimd_client_id = "https://client.example/oauth/metadata.json";
        let persisted = std::fs::read_to_string(&state_path)
            .expect("read persisted OAuth fixture")
            .replace(&registered.client_id, cimd_client_id)
            .replace("dynamic_registration", "metadata_document");
        std::fs::write(&state_path, persisted).expect("write CIMD fixture");
        let manager = oauth_manager(state_path);
        let engine = start_oauth_daemon(Default::default(), manager.clone()).await;

        revoke_registered_client(cimd_client_id)
            .await
            .expect("revoke over the socket");
        assert!(
            manager
                .validate_access_token_for(&tokens.access_token, &manager.resource(),)
                .await
                .is_none()
        );

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_revoke_blocks_a_request_validated_before_revocation_from_creating_task() {
        let mut config = plug_core::config::Config::default();
        config.servers.insert(
            "mock".to_string(),
            plug_core::test_helpers::mock_server("echo"),
        );
        let manager = oauth_manager(plug_core::paths::test::scratch("revoke").join("oauth.json"));
        let engine = start_oauth_daemon(config, manager.clone()).await;
        let tool_router = engine.tool_router().clone();

        let client = manager
            .register_client(
                plug_core::downstream_oauth::ClientRegistrationRequest {
                    redirect_uris: vec!["https://client.example/callback".to_string()],
                    client_name: Some("race client".to_string()),
                    token_endpoint_auth_method: Some("none".to_string()),
                    grant_types: Some(vec!["authorization_code".to_string()]),
                    response_types: Some(vec!["code".to_string()]),
                    scope: None,
                },
                "runtime-revoke-test",
            )
            .await
            .expect("register client");
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let consent = manager
            .begin_authorization(plug_core::downstream_oauth::AuthorizationRequest {
                response_type: "code",
                client_id: &client.client_id,
                redirect_uri: &client.redirect_uris[0],
                state: "runtime-revoke-state",
                code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                code_challenge_method: "S256",
                scope: Some("tools:read tasks:use"),
                resource: "https://plug.example.com/mcp",
            })
            .await
            .expect("begin authorization");
        let redirect =
            plug_core::downstream_oauth::test_owner::approve_consent(&manager, &consent.consent_id)
                .await
                .expect("approve consent");
        let code = reqwest::Url::parse(&redirect.location)
            .expect("redirect URL")
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .expect("authorization code");
        let tokens = manager
            .exchange_authorization_code(
                &client.client_id,
                &code,
                &client.redirect_uris[0],
                verifier,
                "https://plug.example.com/mcp",
            )
            .await
            .expect("exchange code");

        // Barrier: middleware validation has completed and captured the old
        // client generation, but task dispatch has not begun.
        let claims = manager
            .validate_access_token_for(&tokens.access_token, &manager.resource())
            .await
            .expect("token must validate before revocation");
        let principal = plug_core::types::PrincipalId::downstream_oauth(
            manager.base_url(),
            claims.client_id.clone(),
            claims.resource.clone(),
        );
        let owner = plug_core::tasks::TaskOwner::new(principal.owner_key());
        let context = plug_core::proxy::DownstreamCallContext::http(
            "validated-before-revoke",
            rmcp::model::RequestId::from(rmcp::model::NumberOrString::Number(1)),
            plug_core::types::ClientType::Unknown,
        )
        .with_trace_id(Arc::<str>::from("00000000000000000000000000000001"))
        .with_authorization(principal, claims.scopes)
        .with_principal_lifecycle(claims.principal_lifecycle);

        revoke_registered_client(&client.client_id)
            .await
            .expect("revoke over the socket");

        let error = tool_router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, Some(context))
            .await
            .expect_err("a pre-revocation validation cannot create after the revocation");
        assert_eq!(error.code, rmcp::model::ErrorCode(-32001));
        assert_eq!(tool_router.task_count_for_owner(&owner).await, 0);

        engine.shutdown().await;
    }

    /// listener. Proves the happy path extracts both parameters correctly.
    #[tokio::test]
    async fn callback_extracts_code_and_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle =
            tokio::spawn(
                async move { await_oauth_callback(listener, Duration::from_secs(5)).await },
            );

        let mut client = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        client
            .write_all(
                b"GET /callback?code=abc123&state=xyz789&iss=https%3A%2F%2Fauth.example HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();

        let (code, state, issuer) = handle.await.unwrap().unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz789");
        assert_eq!(issuer.as_deref(), Some("https://auth.example"));
        let mut response = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut client, &mut response)
            .await
            .unwrap();
        assert!(response.contains("Response received"));
        assert!(!response.contains("Authentication successful"));
    }

    /// token exchange.
    #[tokio::test]
    async fn callback_decodes_percent_encoded_code_and_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle =
            tokio::spawn(
                async move { await_oauth_callback(listener, Duration::from_secs(5)).await },
            );

        let mut client = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        client
            .write_all(
                b"GET /callback?code=abc%2F123%2Bxyz%3D&state=hello%20world HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();

        let (code, state, issuer) = handle.await.unwrap().unwrap();
        assert_eq!(code, "abc/123+xyz=");
        assert_eq!(state, "hello world");
        assert_eq!(issuer, None);
    }

    /// redirects with an error parameter instead of a code.
    #[tokio::test]
    async fn callback_returns_error_on_oauth_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle =
            tokio::spawn(
                async move { await_oauth_callback(listener, Duration::from_secs(5)).await },
            );

        let mut client = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        client
            .write_all(
                b"GET /callback?error=access_denied&error_description=user+refused HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();

        let err = handle.await.unwrap().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("access_denied"), "got: {msg}");
    }

    #[tokio::test]
    async fn callback_rejects_missing_code() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle =
            tokio::spawn(
                async move { await_oauth_callback(listener, Duration::from_secs(5)).await },
            );

        let mut client = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        client
            .write_all(b"GET /callback?state=xyz789 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        let err = handle.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("missing 'code'"), "got: {}", err);
    }

    #[tokio::test]
    async fn callback_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let err = await_oauth_callback(listener, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "got: {}", err);
    }

    /// `plug auth inject` on a store with no prior login used to save an
    /// unbound legacy record. The runtime only admits issuer/resource-bound
    /// pairs, so the injected token was never used and the server stayed
    /// AuthRequired.
    #[tokio::test]
    async fn inject_on_an_empty_store_is_usable_by_the_runtime() {
        plug_core::tls::ensure_rustls_provider_installed();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let authority = tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::NOT_FOUND });
            axum::serve(listener, app).await.unwrap();
        });
        let resource_url = format!("http://{address}/mcp");
        let server_name = format!("auth-inject-{}", uuid::Uuid::new_v4());
        let server = plug_core::config::ServerConfig {
            transport: plug_core::config::TransportType::Http,
            url: Some(resource_url.clone()),
            auth: Some("oauth".to_string()),
            ..Default::default()
        };
        let store = oauth::get_or_create_store(&server_name);
        store.clear().await.unwrap();

        inject_credentials(&server_name, &server, "injected-access", None, Some(3600))
            .await
            .expect("inject succeeds");

        let token = oauth::verified_access_token_for_resource(
            &server_name,
            &resource_url,
            Duration::from_secs(30),
        )
        .await
        .expect("runtime lookup succeeds");
        assert_eq!(token.as_deref(), Some("injected-access"));

        authority.abort();
        store.clear().await.unwrap();
    }
}
