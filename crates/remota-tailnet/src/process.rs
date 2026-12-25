//! Runs a helper program and collects what it prints.

use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code, or the signal number when the program was killed.
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub timeout: Option<Duration>,
    /// Most bytes accepted on each of stdout and stderr.
    pub max_output: u64,
}

impl Limits {
    pub const NONE: Self = Self {
        timeout: None,
        max_output: u64::MAX,
    };
}

/// Runs to completion without input, draining both pipes at once so neither can fill up and stall
/// the program. The program is killed when it exceeds a limit.
pub(crate) fn run(command: &mut Command, limits: Limits) -> io::Result<CommandOutput> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = collect(&mut child, limits);
    if output.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

/// Finishes when the program has exited and everything it wrote is read. The end of its output is no
/// sign of that: macOS cannot create a pipe that is close-on-exec from the start, so a program that
/// another thread starts at the same moment may inherit our pipes and hold them open for hours.
fn collect(child: &mut Child, limits: Limits) -> io::Result<CommandOutput> {
    let deadline = limits.timeout.map(|timeout| Instant::now() + timeout);
    let mut stdout = Output::new(child.stdout.take())?;
    let mut stderr = Output::new(child.stderr.take())?;
    loop {
        // Asked before reading, so what an exited program wrote is already in the pipes.
        let exited = child.try_wait()?;
        let progress =
            stdout.read_some(limits.max_output)? | stderr.read_some(limits.max_output)?;
        if let Some(status) = exited
            && !progress
        {
            return Ok(CommandOutput {
                status: status.code().or_else(|| status.signal()).unwrap_or(-1),
                stdout: stdout.data,
                stderr: stderr.data,
            });
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(ErrorKind::TimedOut.into());
        }
        if !progress {
            wait_for_activity([stdout.poll(), stderr.poll()], deadline);
        }
    }
}

/// Waits until a pipe is ready, and at most as long as an exit may go unnoticed.
fn wait_for_activity(pipes: [Option<libc::pollfd>; 2], deadline: Option<Instant>) {
    let mut pipes: Vec<_> = pipes.into_iter().flatten().collect();
    // A program that closed its pipes is about to exit.
    let longest = Duration::from_millis(if pipes.is_empty() { 1 } else { 20 });
    let left = deadline.map_or(longest, |at| at.saturating_duration_since(Instant::now()));
    let millis = left.min(longest).as_millis().max(1) as libc::c_int;
    // SAFETY: the pointer and the length describe a live vector. Failing only means not waiting.
    unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, millis) };
}

fn set_nonblocking(pipe: RawFd) -> io::Result<()> {
    // SAFETY: only reads and changes the flags of a descriptor that the caller owns.
    let done = unsafe {
        let flags = libc::fcntl(pipe, libc::F_GETFL);
        flags >= 0 && libc::fcntl(pipe, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    done.then_some(()).ok_or_else(io::Error::last_os_error)
}

struct Output<R> {
    /// `None` once it ended.
    pipe: Option<R>,
    data: Vec<u8>,
}

impl<R: Read + AsRawFd> Output<R> {
    fn new(pipe: Option<R>) -> io::Result<Self> {
        if let Some(pipe) = &pipe {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        Ok(Self { pipe, data: vec![] })
    }

    fn poll(&self) -> Option<libc::pollfd> {
        self.pipe.as_ref().map(|pipe| libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
    }

    /// Returns whether anything changed.
    fn read_some(&mut self, max: u64) -> io::Result<bool> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(false);
        };
        let mut chunk = [0u8; 16 * 1024];
        match pipe.read(&mut chunk) {
            Ok(0) => self.pipe = None,
            Ok(count) => self.data.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if self.data.len() as u64 > max {
            return Err(io::Error::new(ErrorKind::FileTooLarge, "too much output"));
        }
        Ok(true)
    }
}

/// `strerror` text without the "(os error N)" Rust appends.
pub(crate) fn error_text(error: &io::Error) -> String {
    let text = error.to_string();
    text.split(" (os error")
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout_ms: u64, max_output: u64) -> io::Result<CommandOutput> {
        let limits = Limits {
            timeout: Some(Duration::from_millis(timeout_ms)),
            max_output,
        };
        run(Command::new("/bin/sh").args(["-c", script]), limits)
    }

    #[test]
    fn collects_output_and_status() {
        let output = sh("cat; printf hello; echo err >&2; exit 3", 5000, 100).unwrap();
        assert_eq!(
            (output.status, output.stdout.as_slice()),
            (3, b"hello".as_slice())
        );
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(sh("kill -9 $$", 5000, 100).unwrap().status, 9);
    }

    #[test]
    fn drains_more_than_a_pipe_holds_on_both_streams() {
        let script = "head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero";
        let output = sh(script, 10_000, u64::MAX).unwrap();
        assert_eq!(
            (output.stdout.len(), output.stderr.len()),
            (300_000, 300_000)
        );
    }

    #[test]
    fn kills_what_runs_too_long_or_prints_too_much() {
        let started = Instant::now();
        assert_eq!(
            sh("exec sleep 20", 100, 100).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            sh("exec yes", 10_000, 1000).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    /// macOS cannot create a pipe that is close-on-exec from the start, so a program that another
    /// thread starts at the wrong moment, such as a browser, inherits our end and keeps it open.
    #[test]
    fn a_pipe_that_someone_else_holds_open_does_not_delay_the_result() {
        let started = Instant::now();
        let script = "sleep 20 & echo $!";
        let output = run(Command::new("/bin/sh").args(["-c", script]), Limits::NONE).unwrap();
        let elapsed = started.elapsed();
        let holder = String::from_utf8(output.stdout).unwrap();
        // SAFETY: only signals the `sleep` this test started.
        let killed = unsafe { libc::kill(holder.trim().parse().unwrap(), libc::SIGKILL) };
        assert_eq!((output.status, killed), (0, 0));
        assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    }

    #[test]
    fn a_program_that_closes_its_output_does_not_escape_the_timeout() {
        let started = Instant::now();
        let error = sh("exec >&- 2>&-; exec sleep 20", 100, 100).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn error_text_is_plain() {
        assert_eq!(
            error_text(&io::Error::from_raw_os_error(libc::EACCES)),
            "Permission denied"
        );
    }
}
