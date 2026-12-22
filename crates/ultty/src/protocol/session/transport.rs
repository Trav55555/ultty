//! Native protocol session socket I/O and framing.

use std::io::{self, Read, Write};

use bytes::Buf;
use tracing::{debug, warn};
use ultty_protocol::{AppMessage, Decode, Encode, TerminalMessage, FRAME_MAGIC};

use super::errors::NativeProtocolError;
use super::{Link, NativeSession, MAX_READ_BUF};

const MAX_WRITE_BUF: usize = 16 * 1024 * 1024;
const MAX_READ_PER_POLL: usize = 4 * 1024 * 1024;

impl NativeSession {
    /// Read data from socket into the session read buffer.
    pub(super) fn read_from_socket(&mut self) -> io::Result<usize> {
        let Link::Socket(stream) = &mut self.link else {
            // In-band input is pushed by the server, never read here.
            return Err(io::ErrorKind::WouldBlock.into());
        };
        let mut temp = [0u8; 65536];
        let mut total = 0usize;
        while total < MAX_READ_PER_POLL {
            match stream.read(&mut temp) {
                Ok(0) => break,
                Ok(n) => {
                    self.read_buf.extend_from_slice(&temp[..n]);
                    total += n;
                    if self.read_buf.len() > MAX_READ_BUF {
                        warn!(
                            "Session {} read buffer exceeded {} bytes, disconnecting",
                            self.session_id, MAX_READ_BUF
                        );
                        return Err(io::Error::new(
                            io::ErrorKind::OutOfMemory,
                            "read buffer exceeded maximum size",
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if total == 0 {
                        return Err(e);
                    }
                    break;
                }
                Err(e) => {
                    if total == 0 {
                        return Err(e);
                    }
                    break;
                }
            }
        }
        if total > 0 {
            self.last_activity = std::time::Instant::now();
        }
        Ok(total)
    }

    /// Decode the next complete message in the session read buffer.
    ///
    /// Returns the message together with the number of wire bytes it
    /// occupied, or `None` when the buffer holds no complete message. Bytes
    /// that are no message (a bad header, a payload that does not decode)
    /// are skipped, so valid messages behind them are not held back until
    /// more bytes arrive. Every skip shortens the buffer, which ends the loop.
    pub(super) fn try_decode_message(&mut self) -> io::Result<Option<(AppMessage, usize)>> {
        while self.read_buf.len() >= 8 {
            let magic = u16::from_le_bytes([self.read_buf[0], self.read_buf[1]]);
            if magic != u16::from_le_bytes(FRAME_MAGIC) {
                self.resync_read_buffer(magic);
                continue;
            }

            let payload_len = u32::from_le_bytes([
                self.read_buf[4],
                self.read_buf[5],
                self.read_buf[6],
                self.read_buf[7],
            ]) as usize;

            let total_len = 8 + payload_len;
            if self.read_buf.len() < total_len {
                return Ok(None);
            }

            let mut cursor = &self.read_buf[..total_len];
            match AppMessage::decode(&mut cursor) {
                Ok(msg) => {
                    self.read_buf.advance(total_len);
                    return Ok(Some((msg, total_len)));
                }
                Err(e) => {
                    warn!(
                        "Session {} decode error (skipping {} byte message): {}",
                        self.session_id, total_len, e
                    );
                    self.queue_protocol_error(NativeProtocolError::decode_failure(total_len, e));
                    self.read_buf.advance(total_len);
                }
            }
        }
        Ok(None)
    }

    fn resync_read_buffer(&mut self, magic: u16) {
        warn!(
            "Session {} invalid magic 0x{:04x}, attempting resync",
            self.session_id, magic
        );

        let magic_bytes = FRAME_MAGIC;
        let scan_limit = self.read_buf.len().saturating_sub(1).min(65536);

        for i in 1..scan_limit {
            if self.read_buf[i] == magic_bytes[0]
                && i + 1 < self.read_buf.len()
                && self.read_buf[i + 1] == magic_bytes[1]
            {
                warn!(
                    "Session {} resync: skipped {} bytes to next magic",
                    self.session_id, i
                );
                self.read_buf.advance(i);
                return;
            }
        }

        let discard_end = scan_limit.min(self.read_buf.len());
        let keep =
            if discard_end < self.read_buf.len() || self.read_buf.last() == Some(&magic_bytes[0]) {
                1
            } else {
                0
            };
        let discard = discard_end - keep;
        self.read_buf.advance(discard);
    }

    /// Queue a terminal message for the client.
    pub(super) fn send_message(&mut self, msg: &TerminalMessage) -> io::Result<()> {
        let outgoing = match &self.link {
            Link::InBand { outgoing, .. } => outgoing.len(),
            Link::Socket(_) => 0,
        };
        let prev_len = self.write_buf.len();
        msg.encode(&mut self.write_buf);
        if outgoing.saturating_add(self.write_buf.len()) > MAX_WRITE_BUF {
            self.write_buf.truncate(prev_len);
            self.output_overflow = true;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "native output queue is full",
            ));
        }
        debug!("Session {} queued message: {:?}", self.session_id, msg);
        Ok(())
    }

    /// Flush pending writes to the session socket, or for an in-band
    /// session, move them to its outgoing queue.
    pub(super) fn flush_writes(&mut self) -> io::Result<()> {
        let stream = match &mut self.link {
            Link::Socket(stream) => stream,
            Link::InBand {
                phase: super::InBandPhase::Unconfirmed(_),
                ..
            } => return Ok(()),
            Link::InBand { outgoing, .. } => {
                outgoing.extend_from_slice(&self.write_buf);
                self.write_buf.clear();
                return Ok(());
            }
        };
        while !self.write_buf.is_empty() {
            match stream.write(&self.write_buf) {
                Ok(0) => {
                    self.write_buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write to socket",
                    ));
                }
                Ok(n) => {
                    self.write_buf.advance(n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.write_buf.clear();
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_manager::TabId;

    #[test]
    fn stalled_socket_eventually_refuses_output_and_closes() {
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut session = NativeSession::new(stream, 1, TabId::new(0)).unwrap();
        let message = TerminalMessage::ClipboardContent {
            text: Some("x".repeat(64 * 1024)),
        };
        let mut refused = false;
        for _ in 0..1024 {
            match session.send_message(&message) {
                Ok(()) => session.flush_writes().unwrap(),
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                    refused = true;
                    break;
                }
            }
        }
        assert!(refused, "a non-reading socket must reach the queue limit");
        assert!(!session.check_keepalive().unwrap());
    }

    #[test]
    fn output_to_a_closed_peer_is_dropped_so_nothing_waits_to_be_written() {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut session = NativeSession::new(stream, 1, TabId::new(0)).unwrap();
        drop(peer);
        session.send_message(&TerminalMessage::Ping).unwrap();
        assert!(session.flush_writes().is_err());
        assert!(!session.has_pending_writes());
    }

    #[test]
    fn full_native_output_queue_rejects_without_partial_frame() {
        let mut session = NativeSession::new_in_band(1, TabId::new(0), None, Vec::new());
        let Link::InBand { outgoing, .. } = &mut session.link else {
            unreachable!()
        };
        outgoing.resize(MAX_WRITE_BUF - 1, 0);
        let error = session.send_message(&TerminalMessage::Ping).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(session.write_buf.is_empty());
        let Link::InBand { outgoing, .. } = &session.link else {
            unreachable!()
        };
        assert_eq!(outgoing.len(), MAX_WRITE_BUF - 1);
        assert!(!session.check_keepalive().unwrap());
    }
}
