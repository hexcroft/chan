//! Child-process plumbing shared by the integration suites that run real
//! `chan` servers: a transcript of a child's output and the server handle
//! that kills and reaps the child.

use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Drains a child's stdout+stderr in background threads into one transcript,
/// so the pipe buffers never fill (which would wedge the child) and a test
/// can scan the whole output after the fact.
#[derive(Clone)]
pub(crate) struct Transcript {
    lines: Arc<Mutex<Vec<String>>>,
    /// The drain threads, joined once the child has exited so a read after
    /// the exit sees every line the child wrote.
    readers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

/// How long the drain threads may take to reach EOF after the child has
/// exited. The child's pipes close with it, so they finish at once unless a
/// process it started still holds a pipe, which fails the test rather than
/// letting it read a partial transcript.
const READERS_AFTER_EXIT: Duration = Duration::from_secs(10);

impl Transcript {
    pub(crate) fn capture(child: &mut Child) -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(drain(out, lines.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(drain(err, lines.clone()));
        }
        Self {
            lines,
            readers: Arc::new(Mutex::new(readers)),
        }
    }

    /// Join the drain threads. Call only once the child has exited: until
    /// then its pipes stay open and the readers never finish.
    pub(crate) async fn join_readers(&self) {
        let deadline = Instant::now() + READERS_AFTER_EXIT;
        while !self
            .readers
            .lock()
            .unwrap()
            .iter()
            .all(std::thread::JoinHandle::is_finished)
        {
            assert!(
                Instant::now() < deadline,
                "the child exited but its output pipes stayed open for {READERS_AFTER_EXIT:?}: \
                 a process it started still holds them"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for reader in self.readers.lock().unwrap().drain(..) {
            reader.join().expect("a transcript reader panicked");
        }
    }

    pub(crate) fn find(&self, needle: &str) -> Option<String> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .find(|line| line.contains(needle))
            .cloned()
    }

    pub(crate) fn dump(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

fn drain<R: std::io::Read + Send + 'static>(
    reader: R,
    lines: Arc<Mutex<Vec<String>>>,
) -> std::thread::JoinHandle<()> {
    use std::io::BufRead;
    std::thread::spawn(move || {
        let buf = std::io::BufReader::new(reader);
        for line in buf.lines().map_while(Result::ok) {
            lines.lock().unwrap().push(line);
        }
    })
}

/// A spawned server process plus its captured output. Dropping it always
/// kills and reaps the child, so a panicking test never strands a server.
pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) out: Transcript,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
