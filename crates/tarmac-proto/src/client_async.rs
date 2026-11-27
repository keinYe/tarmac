//! Asynchronous client over tokio's `AsyncRead` / `AsyncWrite`, with the semantics of v3's
//! `client.ts`: at most [`MAX_IN_FLIGHT`] requests on the wire, sent in order; at most
//! [`MAX_QUEUED`] waiting and [`MAX_BUFFERED_BYTES`] of encoded frames accepted; a request that
//! times out before it is sent is dropped alone, one that times out on the wire closes the
//! connection, because the daemon may still be executing it.
//!
//! The I/O runs in a [`Driver`] the caller spawns on its own runtime; the runtime needs the time
//! driver for request timeouts.

use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout, timeout_at};

use crate::client::ClientError;
use crate::frame::{FrameDecoder, RequestFrame, ResultFrame, ServerFrame, encode_frame};
use crate::message::{Request, ServerEvent};

pub const MAX_IN_FLIGHT: usize = 8;
pub const MAX_QUEUED: usize = 1024;
pub const MAX_BUFFERED_BYTES: usize = 16 * 1024 * 1024;

const READ_CHUNK: usize = 64 * 1024;

type Reply = oneshot::Sender<Result<Value, ClientError>>;

struct Task {
    id: String,
    line: Vec<u8>,
    bytes: usize,
    reply: Reply,
}

struct InFlight {
    bytes: usize,
    reply: Reply,
}

#[derive(Default)]
struct State {
    closed: bool,
    queue: VecDeque<Task>,
    pending: HashMap<String, InFlight>,
    buffered: usize,
}

struct Shared {
    state: Mutex<State>,
    next_id: AtomicU64,
    wake_writer: Notify,
    closed: watch::Sender<bool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Closes the client and fails every accepted request with `error`.
    fn fail_all(&self, error: &ClientError) {
        let (pending, queue) = {
            let mut state = self.lock();
            state.closed = true;
            state.buffered = 0;
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.queue),
            )
        };
        for (_, request) in pending {
            let _ = request.reply.send(Err(error.clone()));
        }
        for task in queue {
            let _ = task.reply.send(Err(error.clone()));
        }
        self.closed.send_replace(true);
        self.wake_writer.notify_one();
    }

    fn finish(&self, result: ResultFrame) {
        let Some(request) = ({
            let mut state = self.lock();
            let request = state.pending.remove(&result.id);
            if let Some(request) = &request {
                state.buffered -= request.bytes;
            }
            request
        }) else {
            return;
        };
        let _ = request.reply.send(ClientError::from_result(
            result.ok,
            result.value,
            result.error,
        ));
        self.wake_writer.notify_one();
    }

    fn expire(
        &self,
        id: &str,
        reply: &mut oneshot::Receiver<Result<Value, ClientError>>,
    ) -> Result<Value, ClientError> {
        let mut state = self.lock();
        if state.pending.contains_key(id) {
            drop(state);
            self.fail_all(&ClientError::Timeout);
            return Err(ClientError::Timeout);
        }
        if let Some(index) = state.queue.iter().position(|task| task.id == id) {
            if let Some(task) = state.queue.remove(index) {
                state.buffered -= task.bytes;
            }
            return Err(ClientError::TimeoutBeforeSend);
        }
        drop(state);
        // Answered just as the timer fired.
        reply.try_recv().unwrap_or(Err(ClientError::Disconnected))
    }
}

/// A handle to the connection; cheap to clone.
#[derive(Clone)]
pub struct AsyncClient {
    shared: Arc<Shared>,
}

/// Reads and writes the connection until it ends; spawn [`Driver::run`].
pub struct Driver<R, W> {
    shared: Arc<Shared>,
    reader: R,
    writer: W,
    events: mpsc::UnboundedSender<ServerEvent>,
}

impl AsyncClient {
    /// A client over `reader` and `writer`, its driver, and the server events in arrival order.
    pub fn new<R, W>(
        reader: R,
        writer: W,
    ) -> (
        AsyncClient,
        Driver<R, W>,
        mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(0),
            wake_writer: Notify::new(),
            closed: watch::Sender::new(false),
        });
        let (events, received) = mpsc::unbounded_channel();
        let driver = Driver {
            shared: shared.clone(),
            reader,
            writer,
            events,
        };
        (AsyncClient { shared }, driver, received)
    }

    /// Queues `request` at once and resolves with its result. The timeout counts from this call.
    pub fn request(
        &self,
        request: Request,
        wait: Duration,
    ) -> impl Future<Output = Result<Value, ClientError>> + Send + 'static + use<> {
        let now = Instant::now();
        let deadline = now
            .checked_add(wait)
            .unwrap_or(now + Duration::from_secs(365 * 24 * 3600));
        let shared = self.shared.clone();
        let queued = self.enqueue(request);
        async move {
            let (id, mut reply) = queued?;
            match timeout_at(deadline, &mut reply).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(ClientError::Disconnected),
                Err(_) => shared.expire(&id, &mut reply),
            }
        }
    }

    fn enqueue(
        &self,
        request: Request,
    ) -> Result<(String, oneshot::Receiver<Result<Value, ClientError>>), ClientError> {
        if self.is_closed() {
            return Err(ClientError::Disconnected);
        }
        let id = (self.shared.next_id.fetch_add(1, Ordering::Relaxed) + 1).to_string();
        let line = encode_frame(&RequestFrame {
            id: id.clone(),
            request,
        })?;
        let bytes = line.len();
        let (reply, received) = oneshot::channel();
        {
            let mut state = self.shared.lock();
            if state.closed {
                return Err(ClientError::Disconnected);
            }
            // Queued requests the writer will put on the wire as soon as it runs do not wait.
            let free_slots = MAX_IN_FLIGHT.saturating_sub(state.pending.len());
            if state.queue.len().saturating_sub(free_slots) >= MAX_QUEUED {
                return Err(ClientError::QueueFull);
            }
            if state.buffered + bytes > MAX_BUFFERED_BYTES {
                return Err(ClientError::BufferFull);
            }
            state.buffered += bytes;
            state.queue.push_back(Task {
                id: id.clone(),
                line,
                bytes,
                reply,
            });
        }
        self.shared.wake_writer.notify_one();
        Ok((id, received))
    }

    /// Fails every accepted request with [`ClientError::Disconnected`] and ends the driver.
    pub fn close(&self) {
        self.shared.fail_all(&ClientError::Disconnected);
    }

    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    /// Resolves once the connection has ended (at once if it already has), or fails with
    /// [`ClientError::ShutdownTimeout`] after `wait`; the connection stays usable then.
    pub async fn wait_for_disconnect(&self, wait: Duration) -> Result<(), ClientError> {
        let mut closed = self.shared.closed.subscribe();
        match timeout(wait, closed.wait_for(|closed| *closed)).await {
            Ok(_) => Ok(()),
            Err(_) => Err(ClientError::ShutdownTimeout),
        }
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Driver<R, W> {
    /// Runs until the stream ends, fails, sends a bad frame (for example from a v3 daemon) or the
    /// client closes; then fails the remaining requests with that reason.
    pub async fn run(self) -> Result<(), ClientError> {
        let Driver {
            shared,
            mut reader,
            mut writer,
            events,
        } = self;
        let mut closed = shared.closed.subscribe();
        let outcome = first(
            read_loop(&shared, &mut reader, &events),
            write_loop(&shared, &mut writer),
            async {
                let _ = closed.wait_for(|closed| *closed).await;
                Ok(())
            },
        )
        .await;
        shared.fail_all(outcome.as_ref().err().unwrap_or(&ClientError::Disconnected));
        let _ = writer.shutdown().await;
        outcome
    }
}

async fn read_loop<R: AsyncRead + Unpin>(
    shared: &Shared,
    reader: &mut R,
    events: &mpsc::UnboundedSender<ServerEvent>,
) -> Result<(), ClientError> {
    let mut decoder = FrameDecoder::<ServerFrame>::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        while let Some(frame) = decoder.next_frame() {
            match frame? {
                ServerFrame::Result(result) => shared.finish(result),
                ServerFrame::Event(event) => {
                    let _ = events.send(event);
                }
            }
        }
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| ClientError::io(&error))?;
        if read == 0 {
            return Ok(());
        }
        decoder.feed(&chunk[..read]);
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    shared: &Shared,
    writer: &mut W,
) -> Result<(), ClientError> {
    loop {
        let line = {
            let mut state = shared.lock();
            if state.closed {
                return Ok(());
            }
            let task = if state.pending.len() < MAX_IN_FLIGHT {
                state.queue.pop_front()
            } else {
                None
            };
            task.map(
                |Task {
                     id,
                     line,
                     bytes,
                     reply,
                 }| {
                    state.pending.insert(id, InFlight { bytes, reply });
                    line
                },
            )
        };
        match line {
            Some(line) => {
                writer
                    .write_all(&line)
                    .await
                    .map_err(|error| ClientError::io(&error))?;
                writer
                    .flush()
                    .await
                    .map_err(|error| ClientError::io(&error))?;
            }
            None => shared.wake_writer.notified().await,
        }
    }
}

/// The output of whichever future completes first.
async fn first<T>(
    a: impl Future<Output = T>,
    b: impl Future<Output = T>,
    c: impl Future<Output = T>,
) -> T {
    let (mut a, mut b, mut c) = (pin!(a), pin!(b), pin!(c));
    poll_fn(|cx| {
        if let Poll::Ready(value) = a.as_mut().poll(cx) {
            return Poll::Ready(value);
        }
        if let Poll::Ready(value) = b.as_mut().poll(cx) {
            return Poll::Ready(value);
        }
        c.as_mut().poll(cx)
    })
    .await
}
