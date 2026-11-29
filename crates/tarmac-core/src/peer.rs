//! Connected client state and bounded async write queue (`peer.ts` in v3).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tarmac_proto::{FRAME_BYTES, ServerFrame, encode_frame};
use tarmac_sys::transport::LocalStream;
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::sync::Notify;

use crate::log::DaemonLog;

#[derive(Debug, Default)]
struct WriterState {
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    closed: bool,
}

#[derive(Debug)]
pub struct PeerHandle {
    pub id: u64,
    authenticated: AtomicBool,
    desktop: AtomicBool,
    app_id: StdMutex<Option<String>>,
    writer: StdMutex<WriterState>,
    wake_writer: Notify,
    log: Arc<DaemonLog>,
}

impl PeerHandle {
    pub fn new(id: u64, authenticated: bool, log: Arc<DaemonLog>) -> Arc<Self> {
        Arc::new(Self {
            id,
            authenticated: AtomicBool::new(authenticated),
            desktop: AtomicBool::new(false),
            app_id: StdMutex::new(None),
            writer: StdMutex::new(WriterState::default()),
            wake_writer: Notify::new(),
            log,
        })
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Acquire)
    }

    pub fn set_authenticated(&self, value: bool) {
        self.authenticated.store(value, Ordering::Release);
    }

    pub fn is_desktop(&self) -> bool {
        self.desktop.load(Ordering::Acquire)
    }

    pub fn set_desktop(&self, value: bool) {
        self.desktop.store(value, Ordering::Release);
    }

    pub fn app_id(&self) -> Option<String> {
        self.app_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_app_id(&self, app_id: Option<String>) {
        *self.app_id.lock().unwrap_or_else(|e| e.into_inner()) = app_id;
    }

    pub fn is_closed(&self) -> bool {
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub fn close(&self) {
        {
            let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return;
            }
            state.closed = true;
            state.queue.clear();
            state.bytes = 0;
        }
        self.wake_writer.notify_one();
    }

    /// Enqueues `frame` for writing. Closes the peer and logs the reason if encoding fails or the
    /// unsent backlog would exceed [`FRAME_BYTES`] (8 MiB).
    pub fn send(&self, frame: &ServerFrame) {
        let is_result = matches!(frame, ServerFrame::Result(_));
        if !self.is_authenticated() && !is_result {
            return;
        }
        let kind = match frame {
            ServerFrame::Result(_) => "result",
            ServerFrame::Event(event) => match event {
                tarmac_proto::ServerEvent::Snapshot { .. } => "snapshot",
                tarmac_proto::ServerEvent::Output { .. } => "output",
                tarmac_proto::ServerEvent::Resize { .. } => "resize",
                tarmac_proto::ServerEvent::Info { .. } => "info",
                tarmac_proto::ServerEvent::Resync { .. } => "resync",
                tarmac_proto::ServerEvent::FsChanged { .. } => "fs-changed",
                tarmac_proto::ServerEvent::FsSearchHits { .. } => "fs-search-hits",
                tarmac_proto::ServerEvent::FsSearchDone { .. } => "fs-search-done",
            },
        };
        let target = match frame {
            ServerFrame::Event(
                tarmac_proto::ServerEvent::Snapshot { session_id, .. }
                | tarmac_proto::ServerEvent::Output { session_id, .. }
                | tarmac_proto::ServerEvent::Resize { session_id, .. }
                | tarmac_proto::ServerEvent::Resync { session_id, .. },
            ) => format!(" session {session_id}"),
            _ => String::new(),
        };
        let line = match encode_frame(frame) {
            Ok(line) => line,
            Err(error) => {
                self.log.write(&format!(
                    "closed connection: cannot send {kind}{target}: {error}"
                ));
                self.close();
                return;
            }
        };
        let mut close_msg: Option<String> = None;
        {
            let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return;
            }
            if state.bytes + line.len() > FRAME_BYTES {
                close_msg = Some(format!(
                    "closed connection: {} bytes not read by the client, sending {kind}{target}",
                    state.bytes
                ));
                state.closed = true;
                state.queue.clear();
                state.bytes = 0;
            } else {
                state.bytes += line.len();
                state.queue.push_back(line);
            }
        }
        if let Some(msg) = close_msg {
            self.log.write(&msg);
        }
        self.wake_writer.notify_one();
    }

    pub async fn run_writer(self: Arc<Self>, mut writer: WriteHalf<LocalStream>) {
        loop {
            let batch: Vec<Vec<u8>> = {
                let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
                if state.queue.is_empty() {
                    if state.closed {
                        break;
                    }
                    Vec::new()
                } else {
                    state.queue.drain(..).collect()
                }
            };
            if batch.is_empty() {
                self.wake_writer.notified().await;
                continue;
            }
            let mut written_bytes = 0usize;
            for line in &batch {
                if let Err(error) = writer.write_all(line).await {
                    self.log
                        .write(&format!("closed connection: write failed: {error}"));
                    self.close();
                    let _ = writer.shutdown().await;
                    return;
                }
                written_bytes += line.len();
            }
            if let Err(error) = writer.flush().await {
                self.log
                    .write(&format!("closed connection: flush failed: {error}"));
                self.close();
                let _ = writer.shutdown().await;
                return;
            }
            let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            state.bytes = state.bytes.saturating_sub(written_bytes);
            if state.closed && state.queue.is_empty() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    }
}
