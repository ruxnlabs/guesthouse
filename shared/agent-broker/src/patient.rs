//! Reads and writes that nobody has to wait for longer than they want to.

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Between two looks at whether the read is still wanted.
const LOOK: Duration = Duration::from_millis(100);

/// Reads from a socket for as long as `goes_on` says so, and leaves it as one whose reads wait for ever.
pub(crate) struct Patient<'a, F: Fn() -> bool> {
    socket: &'a UnixStream,
    goes_on: F,
}

impl<'a, F: Fn() -> bool> Patient<'a, F> {
    pub(crate) fn new(socket: &'a UnixStream, goes_on: F) -> io::Result<Self> {
        socket.set_read_timeout(Some(LOOK))?;
        Ok(Self { socket, goes_on })
    }
}

impl<F: Fn() -> bool> Read for Patient<'_, F> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        // Also before a read that may find something: whoever sends a byte now and then isn't waited for either.
        while (self.goes_on)() {
            match self.socket.read(into) {
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                read => return read,
            }
        }
        Err(ErrorKind::TimedOut.into())
    }
}

impl<F: Fn() -> bool> Drop for Patient<'_, F> {
    fn drop(&mut self) {
        let _ = self.socket.set_read_timeout(None);
    }
}

/// Writes all of it to a socket for as long as `goes_on` says so. The socket's writes wait no longer than for a
/// look after this.
pub(crate) fn write_all(
    mut socket: &UnixStream,
    mut bytes: &[u8],
    goes_on: impl Fn() -> bool,
) -> io::Result<()> {
    socket.set_write_timeout(Some(LOOK))?;
    while !bytes.is_empty() {
        // Also before a write that may get rid of something: whoever takes a byte now and then isn't waited for.
        if !goes_on() {
            return Err(ErrorKind::TimedOut.into());
        }
        match socket.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
