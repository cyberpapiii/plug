//! What an upstream connection error says happened.
//!
//! rmcp hands Plug its transport errors typed but boxed. This is the one
//! place that opens them, so nothing else reads an error's words: a word such
//! as "404" may as well be in an address or in a tool's answer.

use std::error::Error;
use std::io;

use rmcp::service::{ClientInitializeError, ServiceError};
use rmcp::transport::streamable_http_client::StreamableHttpError;

use crate::transport::refusal_needs_sign_in;
use crate::transport::sse_client::LegacySseError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The server answered the request with this HTTP status.
    Refused {
        status: u16,
        /// The answer's `WWW-Authenticate` value.
        challenge: Option<String>,
    },
    /// The server does not know the session, so it did nothing with the
    /// request.
    SessionGone,
    /// No connection was made, so the request was never sent.
    NeverConnected,
    /// The connection was lost. The server may have the request.
    Broke,
}

impl Fault {
    /// `None` when `error` says none of these: a timeout, an answer that does
    /// not parse, an error the server's own code returned.
    pub(crate) fn of(error: &(dyn Error + 'static)) -> Option<Self> {
        if let Some(error) = error.downcast_ref::<ServiceError>() {
            return match error {
                ServiceError::TransportSend(error) => Self::of(&*error.error),
                ServiceError::TransportClosed => Some(Self::Broke),
                _ => None,
            };
        }
        if let Some(error) = error.downcast_ref::<ClientInitializeError>() {
            return match error {
                ClientInitializeError::TransportError { error, .. } => Self::of(&*error.error),
                _ => None,
            };
        }
        if let Some(error) = error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return Self::of_http(error);
        }
        if let Some(error) = error.downcast_ref::<LegacySseError>() {
            return match error {
                LegacySseError::UnexpectedStatus {
                    status,
                    challenge,
                    body,
                } => Some(Self::answered(status.as_u16(), challenge.as_deref(), body)),
                LegacySseError::Reqwest(error) => Self::of_request(error),
                _ => None,
            };
        }
        if let Some(error) = error.downcast_ref::<reqwest::Error>() {
            return Self::of_request(error);
        }
        Self::of_io(error.downcast_ref()?)
    }

    fn of_http(error: &StreamableHttpError<reqwest::Error>) -> Option<Self> {
        if let Some(status) = refused_with(error) {
            let text = match error {
                StreamableHttpError::UnexpectedServerResponse(text) => text,
                _ => "",
            };
            return Some(Self::answered(status, error.auth_challenge(), text));
        }
        match error {
            StreamableHttpError::SessionExpired => Some(Self::SessionGone),
            StreamableHttpError::Client(error) => Self::of_request(error),
            StreamableHttpError::Io(error) => Self::of_io(error),
            _ => None,
        }
    }

    /// Servers answer a session they do not know with 404, as the spec says,
    /// or with another refusal that says so.
    fn answered(status: u16, challenge: Option<&str>, body: &str) -> Self {
        let sign_in = matches!(status, 401 | 403);
        if status == 404 || !sign_in && body.to_lowercase().contains("session not found") {
            return Self::SessionGone;
        }
        Self::Refused {
            status,
            challenge: challenge.map(str::to_string),
        }
    }

    fn of_request(error: &reqwest::Error) -> Option<Self> {
        if let Some(status) = error.status() {
            return Some(Self::answered(status.as_u16(), None, ""));
        }
        if error.is_timeout() {
            return None;
        }
        if error.is_connect() {
            return Some(Self::NeverConnected);
        }
        if error.is_request() {
            return Some(Self::Broke);
        }
        // The connection may also break while the answer is read.
        anyhow::Chain::new(error).find_map(|cause| Self::of_io(cause.downcast_ref()?))
    }

    fn of_io(error: &io::Error) -> Option<Self> {
        match error.kind() {
            io::ErrorKind::ConnectionRefused => Some(Self::NeverConnected),
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => Some(Self::Broke),
            _ => None,
        }
    }

    pub(super) fn needs_sign_in(&self) -> bool {
        matches!(
            self,
            Self::Refused { status, challenge }
                if refusal_needs_sign_in(*status, challenge.as_deref())
        )
    }
}

/// The HTTP status an upstream refused a streamable-HTTP request with.
///
/// rmcp types a 401 or 403 that carries `WWW-Authenticate`, a 429 and a 5xx.
/// Any other refusal is `UnexpectedServerResponse("HTTP {status}: {body}")`
/// (its reqwest client's `post_message`), where the status exists only as text.
pub(super) fn refused_with(error: &StreamableHttpError<reqwest::Error>) -> Option<u16> {
    match error {
        StreamableHttpError::AuthRequired(_) => Some(401),
        StreamableHttpError::InsufficientScope(_) => Some(403),
        StreamableHttpError::HttpStatus(error) => Some(error.status),
        StreamableHttpError::UnexpectedServerResponse(message) => {
            message.strip_prefix("HTTP ")?.get(..3)?.parse().ok()
        }
        _ => None,
    }
}
