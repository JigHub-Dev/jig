//! A raw protocol client: one request per connection, with a caller-chosen request id.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

/// How long a response may take before the call fails.
const READ_LIMIT: Duration = Duration::from_secs(300);

/// Talks to `jigd` over its Unix socket.
#[derive(Debug, Clone)]
pub struct Rpc {
    socket: PathBuf,
}

impl Rpc {
    /// A client for the socket inside the jig home `home`.
    pub fn new(home: &Path) -> Rpc {
        Rpc {
            socket: jig_fs::socket_path(home),
        }
    }

    /// Sends one request; an `Err` means no complete response arrived (the server may have acted).
    pub fn call(&self, id: &str, op: &str, args: Value) -> std::io::Result<Value> {
        let mut stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(READ_LIMIT))?;
        let line = format!("{}\n", json!({"id": id, "op": op, "args": args}));
        stream.write_all(line.as_bytes())?;
        let mut reply = String::new();
        let n = BufReader::new(stream).read_line(&mut reply)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the server closed the connection without answering",
            ));
        }
        serde_json::from_str(&reply)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// The `result` of a request that must succeed; panics with the response otherwise.
    pub fn ok(&self, op: &str, args: Value) -> Value {
        let id = format!("rpc-{op}-{}", unique());
        let r = self
            .call(&id, op, args)
            .unwrap_or_else(|e| panic!("{op}: no response: {e}"));
        assert_eq!(r["ok"], true, "{op} failed: {r}");
        r["result"].clone()
    }
}

/// A process-unique number for request ids.
pub fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
}
