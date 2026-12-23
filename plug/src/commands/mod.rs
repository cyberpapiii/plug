pub(crate) mod auth;
pub(crate) mod clients;
pub(crate) mod config;
pub(crate) mod doctor;
pub(crate) mod events;
pub(crate) mod import;
pub(crate) mod links;
pub(crate) mod overview;
pub(crate) mod reload;
pub(crate) mod repair;
pub(crate) mod secrets;
pub(crate) mod servers;
pub(crate) mod setup;
pub(crate) mod tools;
pub(crate) mod uninstall;

use crate::ipc_client::{IpcClientError, unexpected};

/// Apply one validated operator mutation: directly to disk when `--config`
/// points at an offline file, or through the running daemon over IPC.
pub(crate) async fn apply_operator_mutation(
    config_path: Option<&std::path::PathBuf>,
    mutation: plug_core::operator::OperatorMutation,
) -> anyhow::Result<plug_core::operator::OperatorMutationResult> {
    if let Some(path) = config_path {
        return Ok(plug_core::operator::apply_operator_mutation(path, mutation)?.1);
    }

    crate::runtime::ensure_daemon_with_feedback(None, false).await?;
    let request = plug_core::ipc::OperatorRequest::Mutate {
        mutation: Box::new(mutation),
        secret_store: None,
    };
    match crate::ipc_client::operator(request)
        .await
        .map_err(IpcClientError::without_code)?
    {
        plug_core::ipc::IpcResponse::OperatorMutation { result, .. } => Ok(result),
        other => Err(unexpected(other)),
    }
}
