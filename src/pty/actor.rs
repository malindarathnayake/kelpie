use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// Per-pane cap on automated input (API sends and supervisor submits) accepted
/// but not yet written to the PTY. Each request reserves its whole size before
/// it is queued (`reserve_api_input`), so a child that stops reading stdin makes
/// automated senders fail cleanly instead of growing server memory.
/// The cap applies only to automated writes: interactive input from attached
/// clients is not charged against it, since a person cannot type 16 MiB.
const MAX_PENDING_INPUT_BYTES: usize = 16 * 1024 * 1024;
/// Error text for a full automated-input budget.
const PANE_INPUT_FULL: &str = "pane input queue is full";
/// Terminal responses (DA/DSR replies) are generated from PTY output and have
/// their own budget, so user input never crowds out a reply. Past this cap the
/// child has stopped reading its input, so further replies are dropped and
/// logged once per stall.
const MAX_PENDING_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Budget charged per queued terminal response on top of its bytes: the queue
/// entry, its `Bytes` handle and its reservation. Without it a flood of tiny
/// replies (`ESC[5n` answered by `ESC[0n`) would queue millions of entries
/// whose memory far exceeds their few payload bytes [CWE-770].
const RESPONSE_ENTRY_OVERHEAD: usize = 128;

/// A shared byte budget. Each `ByteReservation` returns its bytes on drop:
/// after the write completes, or when the queued write is discarded (queue
/// cleared, channel closed, actor gone), so no path leaves a residual charge.
struct ByteBudget {
    used: AtomicUsize,
    cap: usize,
    /// Set after a rejection is logged; cleared by the next admission.
    rejection_logged: AtomicBool,
}

impl ByteBudget {
    fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            cap,
            rejection_logged: AtomicBool::new(false),
        })
    }

    /// Reserves `len` bytes if they fit under the cap, all or nothing. A
    /// request larger than the cap never fits, even into an empty budget.
    fn try_reserve(self: &Arc<Self>, len: usize) -> Option<ByteReservation> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(len).filter(|total| *total <= self.cap)
            })
            .ok()?;
        self.rejection_logged.store(false, Ordering::Release);
        Some(ByteReservation {
            budget: Arc::clone(self),
            len,
        })
    }

    /// Reserves one terminal response: its bytes plus `RESPONSE_ENTRY_OVERHEAD`.
    fn try_reserve_response(self: &Arc<Self>, len: usize) -> Option<ByteReservation> {
        self.try_reserve(len.saturating_add(RESPONSE_ENTRY_OVERHEAD))
    }

    /// True for the first rejection since the last admission (log once).
    fn first_rejection(&self) -> bool {
        !self.rejection_logged.swap(true, Ordering::AcqRel)
    }

    #[cfg(test)]
    fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

struct ByteReservation {
    budget: Arc<ByteBudget>,
    len: usize,
}

impl ByteReservation {
    /// Moves the first `len` bytes of this reservation into a new one, so a
    /// part can be released at its own write boundary.
    fn split_off(&mut self, len: usize) -> ByteReservation {
        let len = len.min(self.len);
        self.len -= len;
        ByteReservation {
            budget: Arc::clone(&self.budget),
            len,
        }
    }
}

#[cfg(unix)]
type DataCommand = unix::PtyIoDataCommand;
#[cfg(windows)]
type DataCommand = windows::PtyIoDataCommand;

/// Admission for one automated request (API send or supervisor submit): its
/// bytes against the pane's input budget and one slot in the actor's bounded
/// command channel. Taken before any side effect of the request, so queueing
/// it afterwards cannot fail for capacity. Dropping it releases both; queueing
/// spends the slot and hands the bytes to the write, which releases them once
/// written or discarded.
pub(crate) struct InputReservation {
    bytes: Option<ByteReservation>,
    slot: Option<tokio::sync::mpsc::OwnedPermit<DataCommand>>,
}

impl std::fmt::Debug for InputReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputReservation")
            .field("bytes", &self.bytes)
            .field("slot", &self.slot.is_some())
            .finish()
    }
}

impl InputReservation {
    /// Admission for interactive input: no bytes, no held slot.
    fn none() -> Self {
        Self {
            bytes: None,
            slot: None,
        }
    }

    /// A reservation that holds nothing (test channels without a budget).
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self::none()
    }

    /// Keeps the bytes but gives the channel slot back, for a request that
    /// is parked for a while before it is queued.
    #[cfg(debug_assertions)]
    pub(crate) fn release_slot(mut self) -> Self {
        self.slot = None;
        self
    }
}

/// Queues `command` through the held slot, or tries the channel when no slot
/// is held (interactive input, or a parked request that gave its slot back).
// The error hands the command back, as `try_send` does, so callers can return
// the caller's bytes.
#[allow(clippy::result_large_err)]
fn send_data(
    data_tx: &tokio::sync::mpsc::Sender<DataCommand>,
    slot: Option<tokio::sync::mpsc::OwnedPermit<DataCommand>>,
    command: DataCommand,
) -> Result<(), tokio::sync::mpsc::error::TrySendError<DataCommand>> {
    match slot {
        Some(slot) => {
            slot.send(command);
            Ok(())
        }
        None => data_tx.try_send(command),
    }
}

/// Reserves the whole of an automated request up front: its bytes and a
/// command-channel slot. Fails with `InvalidInput` when the request alone
/// exceeds the cap, with `WouldBlock` ("pane input queue is full") when the
/// bytes or a slot are not available now, and with `BrokenPipe` when the
/// actor is gone.
fn reserve_api_input(
    budget: &Arc<ByteBudget>,
    data_tx: &tokio::sync::mpsc::Sender<DataCommand>,
    len: usize,
) -> std::io::Result<InputReservation> {
    let bytes = reserve_api_bytes(budget, len)?;
    let slot = data_tx
        .clone()
        .try_reserve_owned()
        .map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                std::io::Error::new(std::io::ErrorKind::WouldBlock, PANE_INPUT_FULL)
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed")
            }
        })?;
    Ok(InputReservation {
        bytes,
        slot: Some(slot),
    })
}

fn reserve_api_bytes(
    budget: &Arc<ByteBudget>,
    len: usize,
) -> std::io::Result<Option<ByteReservation>> {
    if len == 0 {
        return Ok(None);
    }
    if len > budget.cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "pane input request of {len} bytes exceeds the {} MiB pane input limit",
                budget.cap / (1024 * 1024)
            ),
        ));
    }
    budget
        .try_reserve(len)
        .map(Some)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::WouldBlock, PANE_INPUT_FULL))
}

impl Drop for ByteReservation {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.len, Ordering::AcqRel);
    }
}

impl std::fmt::Debug for ByteReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteReservation")
            .field("len", &self.len)
            .finish()
    }
}

/// Reservations compare by size so queued writes stay comparable in tests.
impl PartialEq for ByteReservation {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
    }
}

impl Eq for ByteReservation {}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn a_response_is_charged_its_entry_overhead() {
        let budget = ByteBudget::new(4 + RESPONSE_ENTRY_OVERHEAD);
        let reply = budget.try_reserve_response(4).expect("one reply fits");
        assert_eq!(budget.used(), 4 + RESPONSE_ENTRY_OVERHEAD);
        assert!(
            budget.try_reserve_response(1).is_none(),
            "a second tiny reply is charged its entry, not one byte"
        );
        drop(reply);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn reservations_release_on_drop() {
        let budget = ByteBudget::new(10);
        let first = budget.try_reserve(6).expect("fits");
        assert!(budget.try_reserve(5).is_none(), "over the cap");
        let second = budget.try_reserve(4).expect("fits exactly");
        assert_eq!(budget.used(), 10);
        drop(first);
        assert_eq!(budget.used(), 4);
        drop(second);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn oversized_request_is_refused_even_when_empty() {
        let budget = ByteBudget::new(10);
        let (data_tx, _data_rx) = tokio::sync::mpsc::channel::<DataCommand>(4);
        assert!(budget.try_reserve(11).is_none());
        let err = reserve_api_input(&budget, &data_tx, 11).expect_err("oversize refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(budget.used(), 0);
        let held = reserve_api_input(&budget, &data_tx, 10).expect("fits exactly");
        let err = reserve_api_input(&budget, &data_tx, 1).expect_err("full");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(held);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn automated_request_also_holds_a_channel_slot() {
        let budget = ByteBudget::new(100);
        let (data_tx, data_rx) = tokio::sync::mpsc::channel::<DataCommand>(1);
        let held = reserve_api_input(&budget, &data_tx, 5).expect("slot and bytes");
        let err = reserve_api_input(&budget, &data_tx, 5).expect_err("no slot left");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(budget.used(), 5, "a refused request leaves no byte charge");
        drop(held);
        assert!(reserve_api_input(&budget, &data_tx, 5).is_ok());
        drop(data_rx);
        let err = reserve_api_input(&budget, &data_tx, 5).expect_err("closed");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn split_reservation_releases_each_part_separately() {
        let budget = ByteBudget::new(10);
        let mut enter = budget.try_reserve(7).unwrap();
        let text = enter.split_off(5);
        assert_eq!(budget.used(), 7);
        drop(text);
        assert_eq!(budget.used(), 2);
        drop(enter);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn rejection_is_logged_once_until_the_next_admission() {
        let budget = ByteBudget::new(1);
        let held = budget.try_reserve(1).unwrap();
        assert!(budget.try_reserve(1).is_none());
        assert!(budget.first_rejection());
        assert!(!budget.first_rejection());
        drop(held);
        let _again = budget.try_reserve(1).unwrap();
        assert!(budget.first_rejection());
    }
}

#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows {
    use std::io::{Read, Write};
    use std::sync::{mpsc as std_mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use portable_pty::{MasterPty, PtySize};
    use tokio::sync::{mpsc, oneshot};
    use tracing::{debug, warn};

    use super::{
        reserve_api_input, send_data, ByteBudget, ByteReservation, InputReservation,
        MAX_PENDING_INPUT_BYTES, MAX_PENDING_RESPONSE_BYTES,
    };

    /// Queues a terminal response for the writer. Returns false if the writer
    /// is gone. A response over the response budget is dropped and logged once.
    fn send_terminal_response(
        pane_id: u32,
        write_tx: &std_mpsc::Sender<PtyIoWriteCommand>,
        budget: &Arc<ByteBudget>,
        bytes: Bytes,
    ) -> bool {
        let Some(reservation) = budget.try_reserve_response(bytes.len()) else {
            if budget.first_rejection() {
                warn!(pane_id, "PTY input stalled; dropping terminal responses");
            }
            return true;
        };
        write_tx
            .send(PtyIoWriteCommand::Write(bytes, Some(reservation)))
            .is_ok()
    }

    pub(crate) struct PtyReadResult {
        pub terminal_responses: Vec<Bytes>,
    }

    type ReadCallback = Box<dyn FnMut(&[u8]) -> PtyReadResult + Send + 'static>;
    type ReaderExitCallback = Box<dyn FnOnce() + Send + 'static>;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct PtyResize {
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    }

    struct PtyResizeRequest {
        resize: PtyResize,
        terminal_responses: Vec<Bytes>,
    }

    pub(crate) struct PtyIoActorConfig {
        pub pane_id: u32,
        pub master: Box<dyn MasterPty + Send>,
        pub initially_quiesced: bool,
        pub on_read: ReadCallback,
        pub on_reader_exit: Option<ReaderExitCallback>,
    }

    pub(super) enum PtyIoDataCommand {
        /// User input with its admission reservation (`None` only in tests).
        WriteUserInput(Bytes, Option<ByteReservation>),
        SubmitUserInput {
            text: Bytes,
            enter: Bytes,
            delay: Duration,
            deadline: Option<Instant>,
            reply: std_mpsc::Sender<std::io::Result<()>>,
            /// Admission reservation for text and Enter, held until the reply.
            reservation: Option<ByteReservation>,
            /// Fork: write-boundary fence checked before the first text byte.
            fence: Option<crate::supervisor::fence::SubmitFence>,
        },
    }

    enum PtyIoWriteCommand {
        /// Bytes plus the reservation released once the write finishes or the
        /// command is dropped unwritten.
        Write(Bytes, Option<ByteReservation>),
        SubmissionPart {
            bytes: Bytes,
            deadline: Option<Instant>,
            reply: oneshot::Sender<std::io::Result<()>>,
            enter_completion: Option<std_mpsc::Sender<()>>,
            /// Fork: set only on the text part of a fenced submission.
            fence: Option<crate::supervisor::fence::SubmitFence>,
            /// The part's share of the submission's input reservation, released
            /// by the writer as soon as the part is written (or refused).
            reservation: Option<ByteReservation>,
        },
    }

    struct InputAcceptance {
        accepting: bool,
        enter_completion: Option<std_mpsc::Receiver<()>>,
    }

    enum PtyIoControlCommand {
        Resize(PtyResizeRequest),
        Shutdown,
    }

    #[derive(Clone)]
    pub(crate) struct PtyIoActorHandle {
        pane_id: u32,
        data_tx: mpsc::Sender<PtyIoDataCommand>,
        control_tx: std_mpsc::Sender<PtyIoControlCommand>,
        write_tx: std_mpsc::Sender<PtyIoWriteCommand>,
        input_budget: Arc<ByteBudget>,
        response_budget: Arc<ByteBudget>,
        response_order: Arc<Mutex<()>>,
        accepting: Arc<Mutex<InputAcceptance>>,
    }

    impl PtyIoActorHandle {
        /// Interactive input: never refused for capacity (see
        /// `MAX_PENDING_INPUT_BYTES`).
        pub(crate) fn try_write_user_input(
            &self,
            bytes: Bytes,
        ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
            self.try_write_reserved_input(bytes, InputReservation::none())
        }

        /// Reserves an automated request's whole size and a command slot,
        /// before any side effect of sending it.
        pub(crate) fn reserve_api_input(&self, len: usize) -> std::io::Result<InputReservation> {
            reserve_api_input(&self.input_budget, &self.data_tx, len)
        }

        /// Queues input that holds `reservation` until it is written.
        pub(crate) fn try_write_reserved_input(
            &self,
            bytes: Bytes,
            reservation: InputReservation,
        ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
            if !self
                .accepting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .accepting
            {
                return Err(mpsc::error::TrySendError::Closed(bytes));
            }
            if bytes.is_empty() {
                // Nothing to write; never let an empty payload take a queue slot.
                return Ok(());
            }
            let InputReservation {
                bytes: byte_reservation,
                slot,
            } = reservation;
            send_data(
                &self.data_tx,
                slot,
                PtyIoDataCommand::WriteUserInput(bytes, byte_reservation),
            )
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(command) => {
                    let PtyIoDataCommand::WriteUserInput(bytes, _) = command else {
                        unreachable!("queued write returned another command")
                    };
                    mpsc::error::TrySendError::Full(bytes)
                }
                mpsc::error::TrySendError::Closed(command) => {
                    let PtyIoDataCommand::WriteUserInput(bytes, _) = command else {
                        unreachable!("queued write returned another command")
                    };
                    mpsc::error::TrySendError::Closed(bytes)
                }
            })
        }

        pub(crate) fn queue_user_input_submission(
            &self,
            text: Bytes,
            enter: Bytes,
            delay: Duration,
            deadline: Option<Instant>,
        ) -> std::io::Result<std_mpsc::Receiver<std::io::Result<()>>> {
            self.queue_fenced_user_input_submission(text, enter, delay, deadline, None)
        }

        /// Fork: as `queue_user_input_submission`, with an optional write-boundary fence.
        pub(crate) fn queue_fenced_user_input_submission(
            &self,
            text: Bytes,
            enter: Bytes,
            delay: Duration,
            deadline: Option<Instant>,
            fence: Option<crate::supervisor::fence::SubmitFence>,
        ) -> std::io::Result<std_mpsc::Receiver<std::io::Result<()>>> {
            let reservation = self.reserve_api_input(text.len() + enter.len())?;
            self.queue_reserved_submission(text, enter, delay, deadline, fence, reservation)
        }

        /// As `queue_fenced_user_input_submission`, with text and Enter already
        /// reserved by the caller (`reserve_api_input`).
        pub(crate) fn queue_reserved_submission(
            &self,
            text: Bytes,
            enter: Bytes,
            delay: Duration,
            deadline: Option<Instant>,
            fence: Option<crate::supervisor::fence::SubmitFence>,
            reservation: InputReservation,
        ) -> std::io::Result<std_mpsc::Receiver<std::io::Result<()>>> {
            let accepting = self
                .accepting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !accepting.accepting {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pty actor closed",
                ));
            }
            let InputReservation {
                bytes: reservation,
                slot,
            } = reservation;
            let (reply_tx, reply_rx) = std_mpsc::channel();
            send_data(
                &self.data_tx,
                slot,
                PtyIoDataCommand::SubmitUserInput {
                    text,
                    enter,
                    delay,
                    deadline,
                    reply: reply_tx,
                    reservation,
                    fence,
                },
            )
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    std::io::Error::new(std::io::ErrorKind::WouldBlock, "pty input queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed")
                }
            })?;
            Ok(reply_rx)
        }

        pub(crate) fn write_terminal_response(&self, response: impl FnOnce() -> Option<Bytes>) {
            let _order = self
                .response_order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(bytes) = response().filter(|bytes| !bytes.is_empty()) {
                send_terminal_response(self.pane_id, &self.write_tx, &self.response_budget, bytes);
            }
        }

        pub(crate) fn resize(
            &self,
            rows: u16,
            cols: u16,
            cell_width_px: u32,
            cell_height_px: u32,
            terminal_responses: Vec<Bytes>,
        ) {
            let _ = self
                .control_tx
                .send(PtyIoControlCommand::Resize(PtyResizeRequest {
                    resize: PtyResize {
                        rows,
                        cols,
                        cell_width_px,
                        cell_height_px,
                    },
                    terminal_responses,
                }));
        }

        pub(crate) fn shutdown(&self) {
            let mut accepting = self
                .accepting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Give a queued Enter the same grace as process termination. A blocked
            // pipe writer must not prevent teardown from terminating the child.
            if let Some(completion) = accepting.enter_completion.take() {
                let _ = completion.recv_timeout(Duration::from_millis(250));
            }
            accepting.accepting = false;
            drop(accepting);
            let _ = self.control_tx.send(PtyIoControlCommand::Shutdown);
        }
    }

    pub(crate) struct PtyIoActor;

    impl PtyIoActor {
        pub(crate) fn spawn(config: PtyIoActorConfig) -> std::io::Result<PtyIoActorHandle> {
            let PtyIoActorConfig {
                pane_id,
                master,
                initially_quiesced,
                mut on_read,
                on_reader_exit,
            } = config;

            let mut reader = master
                .try_clone_reader()
                .map_err(|err| std::io::Error::other(err.to_string()))?;
            let mut writer = master
                .take_writer()
                .map_err(|err| std::io::Error::other(err.to_string()))?;
            let (data_tx, mut data_rx) = mpsc::channel::<PtyIoDataCommand>(1024);
            let (control_tx, control_rx) = std_mpsc::channel::<PtyIoControlCommand>();
            let (write_tx, write_rx) = std_mpsc::channel::<PtyIoWriteCommand>();
            let response_order = Arc::new(Mutex::new(()));
            let input_budget = ByteBudget::new(MAX_PENDING_INPUT_BYTES);
            let response_budget = ByteBudget::new(MAX_PENDING_RESPONSE_BYTES);
            let accepting = Arc::new(Mutex::new(InputAcceptance {
                accepting: !initially_quiesced,
                enter_completion: None,
            }));

            {
                let accepting = Arc::clone(&accepting);
                crate::thread_spawn::spawn_named("kelpie-pty-writer", move || {
                    run_writer_until_exit(&mut writer, write_rx, &accepting);
                    debug!(pane_id, "windows pty writer thread exiting");
                })?;
            }

            {
                let write_tx = write_tx.clone();
                let accepting = Arc::clone(&accepting);
                tokio::spawn(async move {
                    run_input_forwarder(&mut data_rx, write_tx, accepting).await;
                    debug!(pane_id, "windows pty input task exiting");
                });
            }

            {
                let write_tx = write_tx.clone();
                let response_order = Arc::clone(&response_order);
                let response_budget = Arc::clone(&response_budget);
                crate::thread_spawn::spawn_named("kelpie-pty-reader", move || {
                    let mut buf = [0u8; 8192];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                let _order = response_order
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                let result = on_read(&buf[..n]);
                                if result.terminal_responses.into_iter().any(|response| {
                                    !send_terminal_response(
                                        pane_id,
                                        &write_tx,
                                        &response_budget,
                                        response,
                                    )
                                }) {
                                    break;
                                }
                            }
                            Err(err) => {
                                debug!(pane_id, err = %err, "windows pty reader failed");
                                break;
                            }
                        }
                    }
                    if let Some(on_reader_exit) = on_reader_exit {
                        on_reader_exit();
                    }
                    debug!(pane_id, "windows pty reader thread exiting");
                })?;
            }

            {
                let write_tx = write_tx.clone();
                let response_budget = Arc::clone(&response_budget);
                crate::thread_spawn::spawn_named("kelpie-pty-control", move || {
                    for command in control_rx {
                        match command {
                            PtyIoControlCommand::Resize(request) => {
                                let size = request.resize;
                                if let Err(err) = master.resize(PtySize {
                                    rows: size.rows,
                                    cols: size.cols,
                                    pixel_width: size.cell_width_px.min(u16::MAX as u32) as u16,
                                    pixel_height: size.cell_height_px.min(u16::MAX as u32) as u16,
                                }) {
                                    warn!(pane_id, err = %err, "windows pty resize failed");
                                }
                                if request.terminal_responses.into_iter().any(|response| {
                                    !send_terminal_response(
                                        pane_id,
                                        &write_tx,
                                        &response_budget,
                                        response,
                                    )
                                }) {
                                    break;
                                }
                            }
                            PtyIoControlCommand::Shutdown => break,
                        }
                    }
                    debug!(pane_id, "windows pty control thread exiting");
                })?;
            }

            Ok(PtyIoActorHandle {
                pane_id,
                data_tx,
                control_tx,
                write_tx,
                input_budget,
                response_budget,
                response_order,
                accepting,
            })
        }
    }

    /// Runs the writer, then closes input admission: once the writer is gone,
    /// new input must fail as closed instead of being acknowledged and then
    /// discarded. Dropping `write_rx` drops every queued write and with it
    /// each reservation, so no charge outlives the writer.
    fn run_writer_until_exit(
        writer: &mut impl Write,
        write_rx: std_mpsc::Receiver<PtyIoWriteCommand>,
        accepting: &Mutex<InputAcceptance>,
    ) {
        run_writer(writer, write_rx);
        accepting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accepting = false;
    }

    fn run_writer(writer: &mut impl Write, write_rx: std_mpsc::Receiver<PtyIoWriteCommand>) {
        for command in write_rx {
            let result = match command {
                // The reservation drops (releases) at the end of this arm.
                PtyIoWriteCommand::Write(bytes, _reservation) => write_and_flush(writer, &bytes),
                PtyIoWriteCommand::SubmissionPart {
                    bytes,
                    deadline,
                    reply,
                    enter_completion,
                    fence,
                    reservation,
                } => {
                    let result = if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        Err(input_submission_timed_out())
                    } else if !crate::supervisor::fence::admit(fence.as_ref()) {
                        // Fork write boundary: last check before the first text byte.
                        Err(crate::supervisor::fence::fenced_error())
                    } else {
                        write_and_flush(writer, &bytes)
                    };
                    let failed = result.as_ref().is_err_and(|err| {
                        err.kind() != std::io::ErrorKind::TimedOut
                            && !crate::supervisor::fence::is_fenced_error(err)
                    });
                    // Release the part's bytes before anyone can observe the reply.
                    drop(reservation);
                    // Wake synchronous shutdown directly; it may be blocking the executor
                    // worker that would otherwise receive the async acknowledgement.
                    drop(enter_completion);
                    let _ = reply.send(result);
                    if failed {
                        break;
                    }
                    continue;
                }
            };
            if result.is_err() {
                break;
            }
        }
    }

    async fn run_input_forwarder(
        data_rx: &mut mpsc::Receiver<PtyIoDataCommand>,
        write_tx: std_mpsc::Sender<PtyIoWriteCommand>,
        accepting: Arc<Mutex<InputAcceptance>>,
    ) {
        // Input that arrives while a submission is in flight waits here, in
        // order, so the bounded command channel keeps draining and typing is
        // not refused behind a submission stalled on a child that is not
        // reading. Interactive input is unbounded by design.
        let mut deferred = std::collections::VecDeque::new();
        loop {
            let command = match deferred.pop_front() {
                Some(command) => command,
                None => match data_rx.recv().await {
                    Some(command) => command,
                    None => break,
                },
            };
            match command {
                PtyIoDataCommand::WriteUserInput(bytes, reservation) => {
                    // The reservation travels with the bytes to the writer.
                    if write_tx
                        .send(PtyIoWriteCommand::Write(bytes, reservation))
                        .is_err()
                    {
                        break;
                    }
                }
                PtyIoDataCommand::SubmitUserInput {
                    text,
                    enter,
                    delay,
                    deadline,
                    reply,
                    reservation,
                    fence,
                } => {
                    // The text part is released once the text is written; the
                    // Enter part is held until the submission finishes.
                    let mut enter_reservation = reservation;
                    let text_reservation = enter_reservation
                        .as_mut()
                        .map(|reservation| reservation.split_off(text.len()));
                    let result = if deadline.is_some_and(|deadline| {
                        deadline.saturating_duration_since(Instant::now()) <= delay
                    }) {
                        // Nothing is written; free the text share before the
                        // reply, like the Enter share below.
                        drop(text_reservation);
                        Err(input_submission_timed_out())
                    } else {
                        let text_deadline =
                            deadline.and_then(|deadline| deadline.checked_sub(delay));
                        let submission = async {
                            write_fenced_submission_part(
                                &write_tx,
                                text,
                                text_deadline,
                                None,
                                fence,
                                text_reservation,
                            )
                            .await?;
                            if enter.is_empty() {
                                // Fork: key-only fenced write (`agent.interrupt`): the key
                                // bytes are the fenced part; no delay and no Enter follow.
                                return Ok(());
                            }
                            // A started text write is committed. Finish Enter even if the caller
                            // stops waiting so a timeout cannot leave a partial prompt.
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            write_submission_part(&write_tx, enter, None, Some(&accepting)).await
                        };
                        tokio::pin!(submission);
                        loop {
                            tokio::select! {
                                biased;
                                result = &mut submission => break result,
                                Some(command) = data_rx.recv() => deferred.push_back(command),
                            }
                        }
                    };
                    let failed = result.as_ref().is_err_and(|err| {
                        err.kind() != std::io::ErrorKind::TimedOut
                            && !crate::supervisor::fence::is_fenced_error(err)
                    });
                    // Free the capacity before replying, so a caller that sends
                    // again right after completion sees the whole budget.
                    drop(enter_reservation);
                    let _ = reply.send(result);
                    if failed {
                        break;
                    }
                }
            }
        }
    }

    async fn write_submission_part(
        write_tx: &std_mpsc::Sender<PtyIoWriteCommand>,
        bytes: Bytes,
        deadline: Option<Instant>,
        accepting: Option<&Arc<Mutex<InputAcceptance>>>,
    ) -> std::io::Result<()> {
        write_fenced_submission_part(write_tx, bytes, deadline, accepting, None, None).await
    }

    async fn write_fenced_submission_part(
        write_tx: &std_mpsc::Sender<PtyIoWriteCommand>,
        bytes: Bytes,
        deadline: Option<Instant>,
        accepting: Option<&Arc<Mutex<InputAcceptance>>>,
        fence: Option<crate::supervisor::fence::SubmitFence>,
        reservation: Option<ByteReservation>,
    ) -> std::io::Result<()> {
        let completion = {
            let (reply, completion) = oneshot::channel();
            let mut accepting = accepting.map(|accepting| {
                accepting
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            });
            let enter_completion = if let Some(accepting) = accepting.as_mut() {
                if !accepting.accepting {
                    return Err(pty_actor_closed());
                }
                let (done, completion) = std_mpsc::channel();
                accepting.enter_completion = Some(completion);
                Some(done)
            } else {
                None
            };
            write_tx
                .send(PtyIoWriteCommand::SubmissionPart {
                    bytes,
                    deadline,
                    reply,
                    enter_completion,
                    fence,
                    reservation,
                })
                .map_err(|_| pty_actor_closed())?;
            completion
        };
        completion.await.unwrap_or_else(|_| Err(pty_actor_closed()))
    }

    fn pty_actor_closed() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed")
    }

    fn input_submission_timed_out() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "input submission timed out before the write started",
        )
    }

    fn write_and_flush(writer: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
        writer.write_all(bytes)?;
        writer.flush()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn user_input(bytes: Bytes) -> PtyIoDataCommand {
            PtyIoDataCommand::WriteUserInput(bytes, None)
        }

        fn input_acceptance(accepting: bool) -> Arc<Mutex<InputAcceptance>> {
            Arc::new(Mutex::new(InputAcceptance {
                accepting,
                enter_completion: None,
            }))
        }

        fn test_runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap()
        }

        async fn next_write_command(
            receiver: &std_mpsc::Receiver<PtyIoWriteCommand>,
        ) -> PtyIoWriteCommand {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match receiver.try_recv() {
                        Ok(command) => return command,
                        Err(std_mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                        Err(err) => panic!("writer disconnected: {err}"),
                    }
                }
            })
            .await
            .expect("async forwarder queues writer command")
        }

        struct RecordingWriter {
            writes: Vec<(Vec<u8>, Instant)>,
            flushes: Vec<Instant>,
            fail_after: Option<usize>,
            flushed: std_mpsc::Sender<()>,
        }

        impl Write for RecordingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_after == Some(self.writes.len()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "writer closed",
                    ));
                }
                self.writes.push((bytes.to_vec(), Instant::now()));
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes.push(Instant::now());
                let _ = self.flushed.send(());
                Ok(())
            }
        }

        fn run_recorded_submission(
            fail_after: Option<usize>,
            delay: Duration,
            deadline: Option<Instant>,
            during_delay: impl FnOnce(
                &std_mpsc::Sender<PtyIoWriteCommand>,
                &Arc<Mutex<InputAcceptance>>,
            ),
        ) -> (RecordingWriter, std::io::Result<()>) {
            let (flushed_tx, flushed_rx) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after,
                flushed: flushed_tx,
            };
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply_tx, reply_rx) = std_mpsc::channel();
            let accepting = input_acceptance(true);
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"prompt"),
                    enter: Bytes::from_static(b"\r"),
                    delay,
                    deadline,
                    reply: reply_tx,
                    fence: None,
                })
                .unwrap();
            data_tx
                .try_send(user_input(Bytes::from_static(b"user")))
                .unwrap();
            let writer_thread = std::thread::spawn(move || {
                run_writer(&mut writer, write_rx);
                writer
            });
            let input_write_tx = write_tx.clone();
            let input_accepting = Arc::clone(&accepting);
            let runtime = test_runtime();
            let input_task = runtime.spawn(async move {
                run_input_forwarder(&mut data_rx, input_write_tx, input_accepting).await
            });
            flushed_rx.recv().expect("prompt was flushed");
            during_delay(&write_tx, &accepting);
            let result = reply_rx.recv().expect("writer reports submission");
            drop(data_tx);
            runtime.block_on(input_task).expect("input task joins");
            drop(write_tx);
            (writer_thread.join().expect("writer thread joins"), result)
        }

        #[test]
        fn submission_sequences_user_input_but_allows_terminal_responses() {
            let delay = Duration::from_millis(30);
            let (writer, result) = run_recorded_submission(None, delay, None, |write_tx, _| {
                write_tx
                    .send(PtyIoWriteCommand::Write(
                        Bytes::from_static(b"response"),
                        None,
                    ))
                    .unwrap();
            });
            result.expect("submission succeeds");

            assert_eq!(writer.writes[0].0, b"prompt");
            assert_eq!(writer.writes[1].0, b"response");
            assert_eq!(writer.writes[2].0, b"\r");
            assert_eq!(writer.writes[3].0, b"user");
            assert!(writer.writes[2].1.duration_since(writer.flushes[0]) >= delay);
        }

        #[test]
        fn submission_returns_enter_write_failure() {
            let (_writer, result) =
                run_recorded_submission(Some(1), Duration::ZERO, None, |_, _| {});
            let err = result.expect_err("enter failure reaches caller");

            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        }

        #[test]
        fn shutdown_during_submission_delay_cancels_enter() {
            let (writer, result) =
                run_recorded_submission(None, Duration::from_millis(30), None, |_, accepting| {
                    accepting.lock().unwrap().accepting = false;
                });
            let err = result.expect_err("shutdown cancels enter");
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(
                writer
                    .writes
                    .iter()
                    .map(|write| write.0.as_slice())
                    .collect::<Vec<_>>(),
                vec![b"prompt"]
            );
        }

        #[test]
        fn expired_queued_submission_is_not_written() {
            let (flushed_tx, _flushed_rx) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: None,
                flushed: flushed_tx,
            };
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (first_reply_tx, first_reply_rx) = std_mpsc::channel();
            let (expired_reply_tx, expired_reply_rx) = std_mpsc::channel();
            let accepting = input_acceptance(true);
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"first"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::from_millis(30),
                    deadline: None,
                    reply: first_reply_tx,
                    fence: None,
                })
                .unwrap();
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"expired"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::ZERO,
                    deadline: Some(Instant::now() + Duration::from_millis(10)),
                    reply: expired_reply_tx,
                    fence: None,
                })
                .unwrap();

            let writer_thread = std::thread::spawn(move || {
                run_writer(&mut writer, write_rx);
                writer
            });
            let input_write_tx = write_tx.clone();
            let runtime = test_runtime();
            let input_task = runtime.spawn(async move {
                run_input_forwarder(&mut data_rx, input_write_tx, accepting).await
            });
            first_reply_rx.recv().unwrap().unwrap();
            let err = expired_reply_rx.recv().unwrap().unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

            drop(data_tx);
            runtime.block_on(input_task).unwrap();
            drop(write_tx);
            let writer = writer_thread.join().unwrap();
            assert_eq!(
                writer
                    .writes
                    .iter()
                    .map(|write| write.0.as_slice())
                    .collect::<Vec<_>>(),
                vec![b"first".as_slice(), b"\r".as_slice()]
            );
        }

        #[test]
        fn tripped_fence_drops_submission_before_first_byte() {
            let (flushed_tx, _flushed_rx) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: None,
                flushed: flushed_tx,
            };
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply_tx, reply_rx) = std_mpsc::channel();
            let fence = crate::supervisor::fence::SubmitFence::new();
            fence.trip(crate::supervisor::fence::FenceReason::OwnerInput);
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"fenced"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::ZERO,
                    deadline: None,
                    reply: reply_tx,
                    fence: Some(fence.clone()),
                })
                .unwrap();
            data_tx
                .try_send(user_input(Bytes::from_static(b"after")))
                .unwrap();
            let writer_thread = std::thread::spawn(move || {
                run_writer(&mut writer, write_rx);
                writer
            });
            let input_write_tx = write_tx.clone();
            let runtime = test_runtime();
            let input_task = runtime.spawn(async move {
                run_input_forwarder(&mut data_rx, input_write_tx, input_acceptance(true)).await
            });
            let err = reply_rx.recv().unwrap().unwrap_err();
            assert!(crate::supervisor::fence::is_fenced_error(&err));

            drop(data_tx);
            runtime.block_on(input_task).unwrap();
            drop(write_tx);
            let writer = writer_thread.join().unwrap();
            assert_eq!(
                writer
                    .writes
                    .iter()
                    .map(|write| write.0.as_slice())
                    .collect::<Vec<_>>(),
                vec![b"after".as_slice()],
                "a fenced submission writes zero bytes and keeps the pane writable"
            );
            assert!(!fence.close().committed);
        }

        /// Writer boundary: the fence trips after the forwarder handed the text part to the
        /// writer queue and before the parked writer checks it; the writer still drops it.
        #[test]
        fn fence_tripped_after_handoff_to_parked_writer_drops_submission() {
            let (flushed_tx, _flushed_rx) = std_mpsc::channel();
            let writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: None,
                flushed: flushed_tx,
            };
            let (data_tx, mut data_rx) = mpsc::channel(2);
            // Forwarder -> test (interposed queue), test -> writer.
            let (forwarder_tx, forwarder_rx) = std_mpsc::channel();
            let (writer_tx, writer_rx) = std_mpsc::channel();
            let (gate_tx, gate_rx) = std_mpsc::channel::<()>();
            let writer_thread = std::thread::spawn(move || {
                let mut writer = writer;
                // Parked: consumes nothing until the test opens the gate.
                gate_rx.recv().expect("gate opened");
                run_writer(&mut writer, writer_rx);
                writer
            });
            let (reply_tx, reply_rx) = std_mpsc::channel();
            let fence = crate::supervisor::fence::SubmitFence::new();
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"fenced"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::from_millis(30),
                    deadline: None,
                    reply: reply_tx,
                    fence: Some(fence.clone()),
                })
                .unwrap();
            let runtime = test_runtime();
            let input_task = runtime.spawn(async move {
                run_input_forwarder(&mut data_rx, forwarder_tx, input_acceptance(true)).await
            });

            let handed = runtime.block_on(next_write_command(&forwarder_rx));
            assert!(
                matches!(
                    &handed,
                    PtyIoWriteCommand::SubmissionPart { fence: Some(_), .. }
                ),
                "the fenced text part reached the writer queue"
            );
            assert!(fence.trip(crate::supervisor::fence::FenceReason::OwnerInput));
            writer_tx.send(handed).unwrap();
            gate_tx.send(()).unwrap();

            let err = reply_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("submission reply")
                .unwrap_err();
            assert!(crate::supervisor::fence::is_fenced_error(&err));

            data_tx
                .try_send(user_input(Bytes::from_static(b"after")))
                .unwrap();
            let later = runtime.block_on(next_write_command(&forwarder_rx));
            writer_tx.send(later).unwrap();
            drop(data_tx);
            runtime.block_on(input_task).unwrap();
            while let Ok(command) = forwarder_rx.try_recv() {
                writer_tx.send(command).unwrap();
            }
            drop(writer_tx);
            let writer = writer_thread.join().unwrap();
            assert_eq!(
                writer
                    .writes
                    .iter()
                    .map(|write| write.0.as_slice())
                    .collect::<Vec<_>>(),
                vec![b"after".as_slice()],
                "no text and no Enter from the fenced submission; later input still written"
            );
            assert!(!fence.close().committed, "the fence was never committed");
        }

        /// Runs one fenced key-only submission (empty Enter, as `agent.interrupt` queues)
        /// followed by ordinary input; returns the recorded writes and the reply.
        fn run_key_only_submission(
            fence: crate::supervisor::fence::SubmitFence,
        ) -> (Vec<Vec<u8>>, std::io::Result<()>) {
            let (flushed_tx, _flushed_rx) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: None,
                flushed: flushed_tx,
            };
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply_tx, reply_rx) = std_mpsc::channel();
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"\x1b"),
                    enter: Bytes::new(),
                    delay: Duration::ZERO,
                    deadline: Some(Instant::now() + Duration::from_secs(5)),
                    reply: reply_tx,
                    fence: Some(fence),
                })
                .unwrap();
            data_tx
                .try_send(user_input(Bytes::from_static(b"after")))
                .unwrap();
            let writer_thread = std::thread::spawn(move || {
                run_writer(&mut writer, write_rx);
                writer
            });
            let input_write_tx = write_tx.clone();
            let runtime = test_runtime();
            let input_task = runtime.spawn(async move {
                run_input_forwarder(&mut data_rx, input_write_tx, input_acceptance(true)).await
            });
            let result = reply_rx.recv().expect("submission reply");
            drop(data_tx);
            runtime.block_on(input_task).unwrap();
            drop(write_tx);
            let writer = writer_thread.join().unwrap();
            (
                writer.writes.into_iter().map(|write| write.0).collect(),
                result,
            )
        }

        #[test]
        fn key_only_fenced_submission_writes_the_key_once_without_enter() {
            let fence = crate::supervisor::fence::SubmitFence::new();
            let (writes, result) = run_key_only_submission(fence.clone());
            result.expect("key-only submission succeeds");
            assert_eq!(
                writes,
                vec![b"\x1b".to_vec(), b"after".to_vec()],
                "exactly the key bytes, no Enter, then later input"
            );
            assert!(fence.close().committed);
        }

        #[test]
        fn tripped_key_only_submission_writes_zero_bytes() {
            let fence = crate::supervisor::fence::SubmitFence::new();
            fence.trip(crate::supervisor::fence::FenceReason::OwnerInput);
            let (writes, result) = run_key_only_submission(fence.clone());
            let err = result.unwrap_err();
            assert!(crate::supervisor::fence::is_fenced_error(&err));
            assert_eq!(writes, vec![b"after".to_vec()]);
            assert!(!fence.close().committed);
        }

        #[tokio::test]
        async fn abandoned_committed_submission_finishes_without_blocking_executor() {
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply_tx, reply_rx) = std_mpsc::channel();
            let deadline = Instant::now() + Duration::from_millis(50);
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    reservation: None,
                    text: Bytes::from_static(b"committed"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::from_millis(20),
                    deadline: Some(deadline),
                    reply: reply_tx,
                    fence: None,
                })
                .unwrap();
            data_tx
                .try_send(user_input(Bytes::from_static(b"after")))
                .unwrap();
            drop(data_tx);
            let forwarder = tokio::spawn(async move {
                run_input_forwarder(&mut data_rx, write_tx, input_acceptance(true)).await
            });

            let PtyIoWriteCommand::SubmissionPart { bytes, reply, .. } =
                next_write_command(&write_rx).await
            else {
                panic!("text must be first");
            };
            assert_eq!(bytes, b"committed".as_slice());
            assert!(reply_rx.try_recv().is_err(), "completion waits for flush");
            // A text write can finish after the caller's deadline. Its acknowledgement
            // must still be consumed, and Enter must follow even after the caller leaves.
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            drop(reply_rx);
            reply.send(Ok(())).unwrap();
            let PtyIoWriteCommand::SubmissionPart {
                bytes,
                deadline,
                reply,
                enter_completion,
                ..
            } = next_write_command(&write_rx).await
            else {
                panic!("queued user input cannot overtake Enter");
            };
            assert_eq!(bytes, b"\r".as_slice());
            assert!(deadline.is_none(), "committed Enter cannot expire");
            assert!(
                write_rx.try_recv().is_err(),
                "user input waits for Enter flush"
            );
            drop(enter_completion);
            reply.send(Ok(())).unwrap();
            forwarder.await.unwrap();
            let PtyIoWriteCommand::Write(bytes, _) = write_rx.try_recv().unwrap() else {
                panic!("ordinary user input follows Enter");
            };
            assert_eq!(bytes, b"after".as_slice());
        }

        #[test]
        fn shutdown_gives_queued_enter_a_bounded_grace() {
            for outcome in ["flushed", "failed", "disconnected", "stalled"] {
                let runtime = test_runtime();
                let accepting = input_acceptance(true);
                let (data_tx, _data_rx) = mpsc::channel(1);
                let (control_tx, control_rx) = std_mpsc::channel();
                let (write_tx, write_rx) = std_mpsc::channel();
                let handle = PtyIoActorHandle {
                    pane_id: 1,
                    data_tx,
                    control_tx,
                    write_tx: write_tx.clone(),
                    input_budget: ByteBudget::new(MAX_PENDING_INPUT_BYTES),
                    response_budget: ByteBudget::new(MAX_PENDING_RESPONSE_BYTES),
                    response_order: Arc::new(Mutex::new(())),
                    accepting: Arc::clone(&accepting),
                };
                let input_accepting = Arc::clone(&accepting);
                let input_task = runtime.spawn(async move {
                    write_submission_part(
                        &write_tx,
                        Bytes::from_static(b"\r"),
                        None,
                        Some(&input_accepting),
                    )
                    .await
                });
                let command = write_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let (shutdown_done_tx, shutdown_done_rx) = std_mpsc::channel();
                let shutdown = std::thread::spawn(move || {
                    handle.shutdown();
                    shutdown_done_tx.send(()).unwrap();
                });
                if outcome == "stalled" {
                    // Keep the queued Enter and its completion sender alive until
                    // shutdown returns, as a blocked pipe writer would do.
                    let result = shutdown_done_rx.recv_timeout(Duration::from_secs(2));
                    drop(command);
                    shutdown.join().unwrap();
                    assert!(result.is_ok(), "stalled Enter cannot prevent teardown");
                    assert!(matches!(
                        control_rx.try_recv(),
                        Ok(PtyIoControlCommand::Shutdown)
                    ));
                    assert!(!accepting.lock().unwrap().accepting);
                    assert!(runtime.block_on(input_task).unwrap().is_err());
                    continue;
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while accepting.try_lock().is_ok() {
                    assert!(Instant::now() < deadline, "shutdown takes acceptance lock");
                    std::thread::yield_now();
                }
                assert!(
                    shutdown_done_rx.try_recv().is_err(),
                    "shutdown waits for Enter"
                );
                assert!(
                    control_rx.try_recv().is_err(),
                    "master stays open until Enter finishes"
                );

                let (flushed_tx, _flushed_rx) = std_mpsc::channel();
                let mut writer = RecordingWriter {
                    writes: vec![],
                    flushes: vec![],
                    fail_after: (outcome == "failed").then_some(0),
                    flushed: flushed_tx,
                };
                // Shutdown cannot rely on the async receiver running. Writer completion,
                // write failure, and discarded queued commands must all release it.
                if outcome == "disconnected" {
                    drop(command);
                } else {
                    let (writer_tx, writer_rx) = std_mpsc::channel();
                    writer_tx.send(command).unwrap();
                    drop(writer_tx);
                    run_writer(&mut writer, writer_rx);
                }
                shutdown_done_rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
                shutdown.join().unwrap();
                let result = runtime.block_on(input_task).unwrap();
                assert_eq!(result.is_err(), outcome != "flushed");
                assert_eq!(writer.flushes.len(), usize::from(outcome == "flushed"));
                assert!(!accepting.lock().unwrap().accepting);
            }
        }

        #[tokio::test]
        async fn enter_rejects_quiesced_actor_and_failed_enqueue_releases_shutdown_wait() {
            let (write_tx, write_rx) = std_mpsc::channel();
            let accepting = input_acceptance(false);
            let error =
                write_submission_part(&write_tx, Bytes::from_static(b"\r"), None, Some(&accepting))
                    .await
                    .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert!(write_rx.try_recv().is_err());
            accepting.lock().unwrap().accepting = true;
            drop(write_rx);
            let error =
                write_submission_part(&write_tx, Bytes::from_static(b"\r"), None, Some(&accepting))
                    .await
                    .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            let completion = accepting.lock().unwrap().enter_completion.take().unwrap();
            assert!(matches!(
                completion.try_recv(),
                Err(std_mpsc::TryRecvError::Disconnected)
            ));
        }

        fn test_handle(
            data_capacity: usize,
        ) -> (PtyIoActorHandle, mpsc::Receiver<PtyIoDataCommand>) {
            let (data_tx, data_rx) = mpsc::channel(data_capacity);
            let (control_tx, _control_rx) = std_mpsc::channel();
            let (write_tx, _write_rx) = std_mpsc::channel();
            (
                PtyIoActorHandle {
                    pane_id: 1,
                    data_tx,
                    control_tx,
                    write_tx,
                    input_budget: ByteBudget::new(MAX_PENDING_INPUT_BYTES),
                    response_budget: ByteBudget::new(MAX_PENDING_RESPONSE_BYTES),
                    response_order: Arc::new(Mutex::new(())),
                    accepting: input_acceptance(true),
                },
                data_rx,
            )
        }

        #[test]
        fn interactive_input_is_never_refused_for_capacity() {
            let (handle, mut data_rx) = test_handle(1024);
            let _full = handle
                .input_budget
                .try_reserve(MAX_PENDING_INPUT_BYTES)
                .unwrap();
            handle
                .try_write_user_input(Bytes::from_static(b"typed"))
                .expect("typing passes a full API budget");
            assert!(data_rx.try_recv().is_ok());
        }

        #[test]
        fn api_input_is_refused_at_admission_once_the_byte_cap_is_reserved() {
            let (handle, mut data_rx) = test_handle(1024);
            let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
            let api_write = |bytes: Bytes| {
                let reservation = handle.reserve_api_input(bytes.len())?;
                handle
                    .try_write_reserved_input(bytes, reservation)
                    .map_err(std::io::Error::other)
            };
            for _ in 0..MAX_PENDING_INPUT_BYTES / chunk.len() {
                api_write(chunk.clone()).expect("input under the cap is admitted");
            }
            assert_eq!(handle.input_budget.used(), MAX_PENDING_INPUT_BYTES);
            assert_eq!(
                api_write(chunk.clone()).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(
                handle
                    .queue_user_input_submission(
                        Bytes::from_static(b"prompt"),
                        Bytes::from_static(b"\r"),
                        Duration::ZERO,
                        None,
                    )
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock),
                "submissions share the input budget"
            );

            // Dropping a queued command (completed or discarded) releases it.
            drop(data_rx.try_recv().expect("queued input"));
            api_write(chunk.clone()).expect("released bytes admit new input");
            drop(data_rx);
            assert_eq!(
                handle.input_budget.used(),
                0,
                "a closed channel releases every queued reservation"
            );
            assert!(
                matches!(
                    handle.try_write_user_input(chunk.clone()),
                    Err(mpsc::error::TrySendError::Closed(_))
                ),
                "a closed actor is reported as closed, not full"
            );
            assert_eq!(
                handle.input_budget.used(),
                0,
                "a closed channel releases every queued reservation"
            );
        }

        #[test]
        fn writer_exit_closes_admission_for_surviving_handles() {
            let (handle, _data_rx) = test_handle(4);
            let (flushed, _flushes) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: Some(0),
                flushed,
            };
            let (write_tx, write_rx) = std_mpsc::channel();
            write_tx
                .send(PtyIoWriteCommand::Write(Bytes::from_static(b"x"), None))
                .unwrap();
            run_writer_until_exit(&mut writer, write_rx, &handle.accepting);
            assert!(matches!(
                handle.try_write_user_input(Bytes::from_static(b"after")),
                Err(mpsc::error::TrySendError::Closed(_))
            ));
        }

        #[test]
        fn writer_releases_a_submission_parts_bytes_before_replying() {
            let (flushed, _flushes) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: None,
                flushed,
            };
            let budget = ByteBudget::new(MAX_PENDING_INPUT_BYTES);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply, mut completion) = oneshot::channel();
            write_tx
                .send(PtyIoWriteCommand::SubmissionPart {
                    bytes: Bytes::from_static(b"prompt"),
                    deadline: None,
                    reply,
                    enter_completion: None,
                    fence: None,
                    reservation: budget.try_reserve(6),
                })
                .unwrap();
            drop(write_tx);
            run_writer(&mut writer, write_rx);
            assert!(completion.try_recv().unwrap().is_ok());
            assert_eq!(budget.used(), 0);
        }

        #[tokio::test]
        async fn input_behind_a_stalled_submission_keeps_draining_in_order() {
            let (data_tx, mut data_rx) = mpsc::channel(2);
            let (write_tx, write_rx) = std_mpsc::channel();
            let (reply_tx, reply_rx) = std_mpsc::channel();
            data_tx
                .try_send(PtyIoDataCommand::SubmitUserInput {
                    text: Bytes::from_static(b"prompt"),
                    enter: Bytes::from_static(b"\r"),
                    delay: Duration::ZERO,
                    deadline: None,
                    reply: reply_tx,
                    reservation: None,
                    fence: None,
                })
                .unwrap();
            let forwarder = tokio::spawn(async move {
                run_input_forwarder(&mut data_rx, write_tx, input_acceptance(true)).await
            });
            let PtyIoWriteCommand::SubmissionPart { bytes, reply, .. } =
                next_write_command(&write_rx).await
            else {
                panic!("the submission text comes first");
            };
            assert_eq!(bytes, b"prompt".as_slice());

            // The text write is stalled. Far more input than the channel holds
            // still gets in.
            for index in 0..10u8 {
                let give_up = Instant::now() + Duration::from_secs(2);
                loop {
                    match data_tx.try_send(user_input(Bytes::from(vec![b'a' + index]))) {
                        Ok(()) => break,
                        Err(mpsc::error::TrySendError::Full(_)) if Instant::now() < give_up => {
                            tokio::task::yield_now().await;
                        }
                        Err(err) => panic!("typed input refused behind a submission: {err}"),
                    }
                }
            }
            assert!(
                write_rx.try_recv().is_err(),
                "input waits behind the submission"
            );

            reply.send(Ok(())).unwrap();
            let PtyIoWriteCommand::SubmissionPart { bytes, reply, .. } =
                next_write_command(&write_rx).await
            else {
                panic!("Enter follows the text");
            };
            assert_eq!(bytes, b"\r".as_slice());
            reply.send(Ok(())).unwrap();
            for index in 0..10u8 {
                let PtyIoWriteCommand::Write(bytes, _) = next_write_command(&write_rx).await else {
                    panic!("typed input follows the submission");
                };
                assert_eq!(bytes, Bytes::from(vec![b'a' + index]), "order is kept");
            }
            assert!(reply_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .is_ok());
            drop(data_tx);
            forwarder.await.unwrap();
        }

        #[test]
        fn empty_input_takes_no_queue_slot_even_at_the_cap() {
            let (handle, mut data_rx) = test_handle(1);
            let held = handle
                .input_budget
                .try_reserve(MAX_PENDING_INPUT_BYTES)
                .unwrap();
            for _ in 0..4 {
                handle
                    .try_write_user_input(Bytes::new())
                    .expect("empty is a no-op");
            }
            assert!(data_rx.try_recv().is_err(), "nothing was queued");
            drop(held);
        }

        #[test]
        fn writer_releases_reservations_after_writes_and_on_exit() {
            let (flushed, _flushes) = std_mpsc::channel();
            let mut writer = RecordingWriter {
                writes: Vec::new(),
                flushes: Vec::new(),
                fail_after: Some(1),
                flushed,
            };
            let budget = ByteBudget::new(MAX_PENDING_INPUT_BYTES);
            let (write_tx, write_rx) = std_mpsc::channel();
            for bytes in [&b"one"[..], b"two", b"three"] {
                write_tx
                    .send(PtyIoWriteCommand::Write(
                        Bytes::copy_from_slice(bytes),
                        budget.try_reserve(bytes.len()),
                    ))
                    .unwrap();
            }
            // The second write fails and the writer exits with "three" queued.
            run_writer(&mut writer, write_rx);
            assert_eq!(budget.used(), 0, "no residual charge after a writer error");
            assert!(
                !send_terminal_response(1, &write_tx, &budget, Bytes::from_static(b"x")),
                "a gone writer is reported, not mistaken for a full budget"
            );
            assert_eq!(budget.used(), 0);
        }

        #[test]
        fn terminal_responses_have_their_own_budget_and_drop_at_its_cap() {
            let (handle, _data_rx) = test_handle(4);
            let (write_tx, write_rx) = std_mpsc::channel();
            let _input = handle
                .input_budget
                .try_reserve(MAX_PENDING_INPUT_BYTES)
                .unwrap();
            assert!(send_terminal_response(
                1,
                &write_tx,
                &handle.response_budget,
                Bytes::from_static(b"\x1b[1;1R")
            ));
            assert!(
                write_rx.try_recv().is_ok(),
                "a reply passes a full input budget"
            );

            let _replies = handle
                .response_budget
                .try_reserve(MAX_PENDING_RESPONSE_BYTES)
                .unwrap();
            assert!(send_terminal_response(
                1,
                &write_tx,
                &handle.response_budget,
                Bytes::from_static(b"\x1b[1;1R")
            ));
            assert!(
                write_rx.try_recv().is_err(),
                "a reply over its cap is dropped"
            );
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::*;
