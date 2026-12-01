use super::*;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// Bumped whenever this client sends a message. Endpoint readers drop back to
/// the short poll interval when it changes, so the server's reply to a
/// keystroke after an idle stretch is not picked up late.
static CLIENT_SEND_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(in crate::client) fn note_client_send() {
    CLIENT_SEND_EPOCH.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn start_endpoint_transport(
    stream: LocalStream,
    lifetime: impl Send + 'static,
    event_tx: &tokio::sync::mpsc::Sender<ClientLoopEvent>,
    endpoint_id: endpoint::ClientEndpointId,
    generation: u64,
    max_frame_size: usize,
    surface_decoder: Option<protocol::surface_reuse::Decoder>,
) -> Result<endpoint::NativeEndpointTransport, ClientError> {
    let reader = stream.try_clone().map_err(ClientError::ConnectionFailed)?;
    let transport = endpoint::NativeEndpointTransport::with_lifetime(stream, lifetime)
        .map_err(ClientError::ConnectionFailed)?;
    let stopped = transport.stop_handle();
    let event_tx = event_tx.clone();
    std::thread::Builder::new()
        .name("endpoint-reader".into())
        .spawn(move || {
            server_reader_thread(
                reader,
                event_tx,
                &stopped,
                max_frame_size,
                endpoint_id,
                generation,
                surface_decoder,
            );
        })
        .map_err(ClientError::ConnectionFailed)?;
    Ok(transport)
}

/// Reads complete frames while retaining partial-read progress across nonblocking polls.
pub(super) fn server_reader_thread(
    mut stream: LocalStream,
    event_tx: tokio::sync::mpsc::Sender<ClientLoopEvent>,
    should_quit: &Arc<AtomicBool>,
    max_frame_size: usize,
    endpoint_id: endpoint::ClientEndpointId,
    generation: u64,
    mut surface_decoder: Option<protocol::surface_reuse::Decoder>,
) {
    if stream.set_nonblocking(true).is_err() {
        let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected {
            endpoint_id,
            generation,
        });
        return;
    }

    let mut stream = EndpointReader {
        stream: &mut stream,
        stopped: should_quit,
        deadline: None,
        final_peek_used: false,
    };
    loop {
        if should_quit.load(Ordering::Acquire) {
            break;
        }

        let message = protocol::read_message(&mut stream, max_frame_size).and_then(|message| {
            match &mut surface_decoder {
                Some(decoder) => decoder.decode(message).map_err(|error| {
                    protocol::FramingError::Io(io::Error::new(io::ErrorKind::InvalidData, error))
                }),
                None => Ok(message),
            }
        });
        match message {
            Ok(msg) => {
                if event_tx
                    .blocking_send(ClientLoopEvent::ServerMessage {
                        endpoint_id: endpoint_id.clone(),
                        generation,
                        message: Box::new(msg),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(protocol::FramingError::UnexpectedEof) => {
                let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected {
                    endpoint_id: endpoint_id.clone(),
                    generation,
                });
                break;
            }
            Err(protocol::FramingError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) => {
                warn!(err = %err, "server read error");
                let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected {
                    endpoint_id: endpoint_id.clone(),
                    generation,
                });
                break;
            }
        }
    }
}

/// Base poll interval for `PollBackoff` on platforms that poll client streams.
const CLIENT_STREAM_POLL_BASE: Duration = Duration::from_millis(2);
/// Longest idle poll for a client stream: its first frame after an idle
/// stretch (for example the echo of a keystroke) waits at most this long.
const CLIENT_STREAM_POLL_MAX: Duration = Duration::from_millis(4);

pub(super) struct EndpointReader<'a> {
    pub(super) stream: &'a mut LocalStream,
    pub(super) stopped: &'a AtomicBool,
    pub(super) deadline: Option<Instant>,
    /// Set once a read has used the single peek allowed past `deadline`. One
    /// reader serves one handshake frame, so the allowance covers the frame as
    /// a whole rather than each fragment of it.
    pub(super) final_peek_used: bool,
}

impl io::Read for EndpointReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Each read starts at the short poll interval (data just arrived or a
        // frame is in progress) and backs off only while the stream stays idle.
        let backoff =
            crate::platform::PollBackoff::with_max(CLIENT_STREAM_POLL_BASE, CLIENT_STREAM_POLL_MAX);
        let mut send_epoch = CLIENT_SEND_EPOCH.load(Ordering::Relaxed);
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(0);
            }
            // Peek before checking the deadline, so data that arrived during
            // the last sleep is read even when that sleep ended at the deadline.
            let remaining = self
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                if self.final_peek_used {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "handshake response timed out",
                    ));
                }
                self.final_peek_used = true;
            }
            match crate::ipc::poll_local_stream_read_count(self.stream, buffer)? {
                crate::ipc::LocalStreamReadCount::Data(count) => return Ok(count),
                crate::ipc::LocalStreamReadCount::Closed => return Ok(0),
                crate::ipc::LocalStreamReadCount::Pending => {
                    if remaining.is_some_and(|remaining| remaining.is_zero()) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "handshake response timed out",
                        ));
                    }
                    let remaining = remaining.unwrap_or(Duration::from_millis(100));
                    let current_epoch = CLIENT_SEND_EPOCH.load(Ordering::Relaxed);
                    if current_epoch != send_epoch {
                        send_epoch = current_epoch;
                        backoff.reset();
                    }
                    crate::platform::wait_client_stream_readable(self.stream, remaining, &backoff)?;
                }
            }
        }
    }
}

pub(in crate::client) fn write_to_local_server(
    stream: &mut LocalStream,
    msg: &ClientMessage,
) -> io::Result<()> {
    note_client_send();
    protocol::write_message(stream, msg).map_err(|error| io::Error::other(error.to_string()))
}

pub(super) trait ClientMessageSink {
    fn send_client_message(&mut self, message: &ClientMessage) -> io::Result<()>;
}

impl ClientMessageSink for LocalStream {
    fn send_client_message(&mut self, message: &ClientMessage) -> io::Result<()> {
        write_to_local_server(self, message)
    }
}

impl ClientMessageSink for endpoint::EndpointRegistry {
    fn send_client_message(&mut self, message: &ClientMessage) -> io::Result<()> {
        // The lifecycle loop consumes failures for every endpoint, including Local. A send
        // failure must not bypass that transition or tear down unrelated connections.
        self.send(message);
        Ok(())
    }
}

pub(super) fn write_to_server(
    stream: &mut impl ClientMessageSink,
    msg: &ClientMessage,
) -> io::Result<()> {
    stream.send_client_message(msg)
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    #[cfg(unix)]
    use interprocess::local_socket::traits::Listener as _;
    use std::io::{Read as _, Write as _};

    #[test]
    fn data_already_waiting_is_read_even_at_the_deadline() {
        let path = std::env::temp_dir().join(format!(
            "kelpie-deadline-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = crate::ipc::bind_private_local_listener(&path).unwrap();
        let mut client = crate::ipc::connect_local_stream(&path).unwrap();
        let mut server = listener.accept().unwrap();
        let _ = std::fs::remove_file(&path);
        server.write_all(b"hello").unwrap();
        server.flush().unwrap();
        crate::ipc::set_local_stream_polling(&mut client, true).unwrap();
        let stopped = AtomicBool::new(false);
        let mut buffer = [0u8; 16];
        // Give the bytes time to arrive, then read with a deadline already past.
        std::thread::sleep(Duration::from_millis(50));
        let count = EndpointReader {
            stream: &mut client,
            stopped: &stopped,
            deadline: Some(Instant::now()),
            final_peek_used: false,
        }
        .read(&mut buffer)
        .expect("data waiting at the deadline is still read");
        assert_eq!(&buffer[..count], b"hello");

        // One reader serves one frame: after its final peek past the deadline,
        // later fragments are refused even if they have arrived.
        server.write_all(b"late").unwrap();
        server.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let mut frame_reader = EndpointReader {
            stream: &mut client,
            stopped: &stopped,
            deadline: Some(Instant::now()),
            final_peek_used: true,
        };
        assert_eq!(
            frame_reader.read(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        let count = EndpointReader {
            stream: &mut client,
            stopped: &stopped,
            deadline: Some(Instant::now()),
            final_peek_used: false,
        }
        .read(&mut buffer)
        .expect("a fresh frame gets its own final peek");
        assert_eq!(&buffer[..count], b"late");

        let err = EndpointReader {
            stream: &mut client,
            stopped: &stopped,
            deadline: Some(Instant::now()),
            final_peek_used: false,
        }
        .read(&mut buffer)
        .expect_err("an empty stream past its deadline times out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::client::endpoint::EndpointTransport as _;
    use interprocess::local_socket::traits::Listener as _;
    use std::io::{Read as _, Write as _};
    use std::time::Instant;

    #[test]
    fn upload_cancellation_preserves_pending_endpoint_download() {
        let path = std::env::temp_dir().join(format!(
            "kelpie-cancel-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = crate::ipc::bind_private_local_listener(&path).unwrap();
        let client = crate::ipc::connect_local_stream(&path).unwrap();
        let mut bridge = listener.accept().unwrap();
        std::fs::remove_file(path).unwrap();
        drop(listener);
        let mut reader_stream = client.try_clone().unwrap();
        let mut writer = endpoint::NativeEndpointTransport::with_lifetime(client, ()).unwrap();
        let stopped = writer.stop_handle();
        struct ForwardedInput(std::sync::mpsc::Sender<Vec<u8>>);
        impl io::Write for ForwardedInput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (forwarded_tx, forwarded_rx) = std::sync::mpsc::channel();
        let cancel = crate::remote::bridge_upload_cancellation_for_test(
            bridge.try_clone().unwrap(),
            ForwardedInput(forwarded_tx),
        );
        let message = ClientMessage::ClientShellFocus { focused: false };
        let mut expected = Vec::new();
        protocol::write_message(&mut expected, &message).unwrap();
        writer.send(&message).unwrap();
        let mut forwarded = Vec::new();
        while forwarded.len() < expected.len() {
            forwarded.extend(forwarded_rx.recv_timeout(Duration::from_secs(3)).unwrap());
        }
        assert_eq!(forwarded, expected);
        cancel();

        // A client write after upload cancellation must not stop the download reader.
        writer
            .send(&ClientMessage::ClientShellFocus { focused: true })
            .unwrap();
        let flushed = writer.flush(Instant::now() + Duration::from_secs(3));
        if flushed.is_ok() {
            let received: ClientMessage =
                protocol::read_message(&mut bridge, protocol::MAX_FRAME_SIZE).unwrap();
            assert_eq!(received, ClientMessage::ClientShellFocus { focused: true });
        }
        const FINAL: &[u8] = b"pending-download: FINAL OUTPUT\n";
        bridge.write_all(FINAL).unwrap();
        drop(bridge);
        let mut output = Vec::new();
        EndpointReader {
            stream: &mut reader_stream,
            stopped: &stopped,
            deadline: None,
            final_peek_used: false,
        }
        .read_to_end(&mut output)
        .unwrap();
        assert_eq!(output, FINAL);
        assert!(flushed.is_ok(), "client write failed: {flushed:?}");
        assert!(!stopped.load(Ordering::Acquire));
        assert!(writer.take_error().is_none());
    }
}
