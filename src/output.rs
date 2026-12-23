//! Standard output that tolerates a reader closing the pipe early.

use std::io::{self, ErrorKind, Write};

/// Discards output once the reader has gone away, as with `... | head`.
///
/// The command still runs to completion, so its exit code keeps its meaning:
/// closing the pipe can never hide a failed `--min-score` gate. Every other
/// write error, such as a full disk, is returned unchanged.
pub(crate) struct PipeTolerant<W> {
    inner: W,
    closed: bool,
}

/// Standard output for reports and other command results.
pub(crate) fn stdout() -> PipeTolerant<io::Stdout> {
    PipeTolerant::new(io::stdout())
}

impl<W: Write> PipeTolerant<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            closed: false,
        }
    }

    /// Runs `operation`, or returns `discarded` when the pipe is closed.
    fn attempt<T>(
        &mut self,
        discarded: T,
        operation: impl FnOnce(&mut W) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.closed {
            return Ok(discarded);
        }
        match operation(&mut self.inner) {
            Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(discarded)
            }
            result => result,
        }
    }
}

impl<W: Write> Write for PipeTolerant<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.attempt(buffer.len(), |inner| inner.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.attempt((), |inner| inner.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing {
        kind: ErrorKind,
        calls: usize,
    }

    impl Write for Failing {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            Err(self.kind.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(self.kind.into())
        }
    }

    fn failing(kind: ErrorKind) -> PipeTolerant<Failing> {
        PipeTolerant::new(Failing { kind, calls: 0 })
    }

    #[test]
    fn a_closed_pipe_discards_all_later_output() {
        let mut output = failing(ErrorKind::BrokenPipe);
        writeln!(output, "first").unwrap();
        writeln!(output, "second").unwrap();
        output.flush().unwrap();
        assert_eq!(output.inner.calls, 1);
    }

    #[test]
    fn other_write_failures_are_reported() {
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other] {
            let mut output = failing(kind);
            assert_eq!(output.write_all(b"x").unwrap_err().kind(), kind);
            assert_eq!(output.flush().unwrap_err().kind(), kind);
        }
    }
}
