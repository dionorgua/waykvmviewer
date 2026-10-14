//! Byte I/O used by the CH9329 implementation and its scripted test doubles.
//! Application input handling uses the report transport, not this interface.

use std::io;
use std::time::Instant;

/// One owned, already-open byte stream. Implementations perform no protocol
/// encoding, parsing, synchronization, or command retries.
///
/// Each read/write uses the supplied absolute deadline, including readiness waits
/// and interrupted system calls. An expired deadline returns ErrorKind::TimedOut.
/// The transaction owner computes the deadline from its configured timeout and
/// reuses it across all partial transfers; progress must not restart the timeout.
///
/// Other failures retain their io::Error diagnostics. EOF or disconnection must
/// be handled as a failed session by the transaction owner. Implementations also
/// release owned device resources automatically when dropped.
pub trait Ch9329Io {
    /// Writes some bytes and returns the count accepted, at most bytes.len().
    /// Short writes are valid; the caller continues with the unsent suffix.
    /// For nonempty input, Ok(0) means no progress and must fail the transaction.
    /// A successful write does not establish device acceptance or TARGET delivery.
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize>;

    /// Reads some bytes into the supplied buffer and returns the count filled,
    /// at most bytes.len(). A read may contain a fragment or multiple frames.
    /// For a nonempty buffer, Ok(0) means EOF, not a timeout or an idle stream.
    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize>;
}
