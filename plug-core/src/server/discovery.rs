//! rmcp discards the discovery error after successful legacy initialization.
//! Keep only its numeric code, never an upstream message or payload.
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, RequestId, ServerJsonRpcMessage};
use rmcp::service::RoleClient;
use rmcp::transport::Transport;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Default)]
pub(super) struct Discovery(Arc<OnceLock<Option<i32>>>);

impl Discovery {
    pub(super) fn observe<T: Transport<RoleClient>>(
        &self,
        inner: T,
    ) -> impl Transport<RoleClient, Error = T::Error> + use<T> {
        Observed {
            inner,
            pending: None,
            result: self.clone(),
            finished: false,
        }
    }

    pub(super) fn explanation(&self) -> Option<String> {
        Some(match self.0.get()? {
            None => "Discovery timed out".into(),
            Some(-32601) => "Server does not recognize discovery (-32601)".into(),
            Some(code) => format!("Server rejected discovery ({code})"),
        })
    }
}

struct Observed<T> {
    inner: T,
    pending: Option<RequestId>,
    result: Discovery,
    finished: bool,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for Observed<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if !self.finished
            && let ClientJsonRpcMessage::Request(request) = &item
        {
            match &request.request {
                ClientRequest::DiscoverRequest(_) => self.pending = Some(request.id.clone()),
                ClientRequest::InitializeRequest(_) => {
                    if self.pending.take().is_some() {
                        let _ = self.result.0.set(None);
                    }
                    self.finished = true;
                }
                _ => {}
            }
        }
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let message = self.inner.receive().await?;
        if let Some(id) = &self.pending {
            match &message {
                ServerJsonRpcMessage::Error(err) if err.id.as_ref() == Some(id) => {
                    let _ = self.result.0.set(Some(err.error.code.0));
                    self.pending = None;
                }
                ServerJsonRpcMessage::Response(reply) if &reply.id == id => {
                    self.pending = None;
                    self.finished = true;
                }
                _ => {}
            }
        }
        Some(message)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}
