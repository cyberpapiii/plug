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
