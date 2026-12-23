//! Reads frames from an IPC connection, also while notifications go out on it.

use plug_core::ipc;

/// Reads frames straight off the socket at first, and through a task once the
/// connection races reads against notifications in a `select!`.
///
/// `ipc::read_frame` keeps a partial frame inside its own future, so dropping
/// it mid-frame loses those bytes and desyncs the protocol. Receiving from the
/// task's channel is cancellation-safe.
pub(super) struct FrameReader {
    reader: Option<tokio::net::unix::OwnedReadHalf>,
    frame_rx: Option<tokio::sync::mpsc::Receiver<anyhow::Result<Option<Vec<u8>>>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl FrameReader {
    pub(super) fn new(reader: tokio::net::unix::OwnedReadHalf) -> Self {
        Self {
            reader: Some(reader),
            frame_rx: None,
            task: None,
        }
    }

    /// Move the read half onto a task. Required before `next` goes in a
    /// `select!`.
    pub(super) fn ensure_multiplexed(&mut self) {
        if self.frame_rx.is_some() {
            return;
        }
        let Some(mut reader) = self.reader.take() else {
            return;
        };
        // One frame at most, so a stalled request handler still stops the peer
        // from filling memory.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let handle = tokio::spawn(async move {
            loop {
                let frame = ipc::read_frame(&mut reader).await;
                let is_end = matches!(frame, Ok(None) | Err(_));
                if tx.send(frame).await.is_err() || is_end {
                    break;
                }
            }
        });
        self.frame_rx = Some(rx);
        self.task = Some(handle);
    }

    /// The next frame. Cancellation-safe only after `ensure_multiplexed`.
    pub(super) async fn next(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        if let Some(rx) = self.frame_rx.as_mut() {
            return match rx.recv().await {
                Some(result) => result,
                // The task already reported why it ended.
                None => Ok(None),
            };
        }
        let reader = self
            .reader
            .as_mut()
            .expect("FrameReader read half missing without a reader task");
        ipc::read_frame(reader).await
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{IpcRequest, IpcResponse};
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn length_prefixed_frame_round_trip() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (_r1, mut w1) = client.into_split();
        let (mut r2, _w2) = server.into_split();

        let payload = b"hello world";

        let write_task = tokio::spawn(async move {
            ipc::write_frame(&mut w1, payload).await.unwrap();
        });

        let read_task = tokio::spawn(async move {
            let data = ipc::read_frame(&mut r2).await.unwrap().unwrap();
            assert_eq!(data, payload);
        });

        write_task.await.unwrap();
        read_task.await.unwrap();
    }

    #[tokio::test]
    async fn frame_too_large_rejected() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (_r1, mut w1) = client.into_split();
        let (mut r2, _w2) = server.into_split();

        use plug_core::ipc::MAX_FRAME_SIZE;
        w1.write_u32(MAX_FRAME_SIZE + 1).await.unwrap();

        let result = ipc::read_frame(&mut r2).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("frame too large"));
    }

    #[tokio::test]
    async fn ipc_request_response_over_socket() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (mut r_client, mut w_client) = client.into_split();
        let (mut r_server, mut w_server) = server.into_split();

        let request = IpcRequest::Status;
        let payload = serde_json::to_vec(&request).unwrap();

        let client_task = tokio::spawn(async move {
            ipc::write_frame(&mut w_client, &payload).await.unwrap();

            let frame = ipc::read_frame(&mut r_client).await.unwrap().unwrap();
            let resp: IpcResponse = serde_json::from_slice(&frame).unwrap();
            resp
        });

        let server_task = tokio::spawn(async move {
            let frame = ipc::read_frame(&mut r_server).await.unwrap().unwrap();
            let req: IpcRequest = serde_json::from_slice(&frame).unwrap();
            assert!(matches!(req, IpcRequest::Status));

            let response = IpcResponse::Status {
                servers: vec![],
                clients: 2,
                uptime_secs: 100,
                runtime_version: "test-version".to_string(),
                resource_subscriptions: 0,
            };
            ipc::send_response(&mut w_server, &response).await.unwrap();
        });

        server_task.await.unwrap();
        let resp = client_task.await.unwrap();

        match resp {
            IpcResponse::Status {
                servers,
                clients,
                uptime_secs,
                ..
            } => {
                assert!(servers.is_empty());
                assert_eq!(clients, 2);
                assert_eq!(uptime_secs, 100);
            }
            _ => panic!("expected Status response"),
        }
    }
}
