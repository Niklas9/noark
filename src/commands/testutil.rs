use std::path::Path;
use std::sync::OnceLock;

use crate::config::Config;

/// One post-quantum key pair per test process, so fixtures stay short.
pub fn identity() -> &'static age::pq::Identity {
    static IDENTITY: OnceLock<age::pq::Identity> = OnceLock::new();
    IDENTITY.get_or_init(age::pq::Identity::generate)
}

/// The public `age1pq1…` recipient of [`identity`].
pub fn recipient() -> String {
    identity().to_public().to_string()
}

/// A required `[encryption]` section for [`identity`].
pub fn encryption_toml() -> String {
    format!("[encryption]\nrecipients = [\"{}\"]\n", recipient())
}

/// A small post-quantum age file (to [`identity`]) for tests that queue a
/// backup payload by hand. Fixed per process, so tests can compare bytes.
pub fn age_payload() -> &'static [u8] {
    static PAYLOAD: OnceLock<Vec<u8>> = OnceLock::new();
    PAYLOAD.get_or_init(|| {
        use std::io::Write;
        let mut output = crate::encryption::PayloadWriter::new(Vec::new(), &encryption()).unwrap();
        output.write_all(b"zstd-bytes").unwrap();
        output.finish().unwrap().0
    })
}

/// Validated encryption to [`identity`].
pub fn encryption() -> crate::encryption::Encryption {
    crate::encryption::Encryption::parse(&[recipient()]).unwrap()
}

/// A config with one `files` source over `dir/data`, state and temp dirs
/// under `dir`, and the given extra TOML appended.
pub fn config_in(dir: &Path, extra: &str) -> Config {
    // Route logs into the test harness's capture buffer so failures show them.
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter(tracing_subscriber::EnvFilter::new("debug"))
        .try_init();
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), b"hello").unwrap();
    let text = format!(
        r#"
[noark]
host = "app1"
schedule = "15 3 * * *"
state_dir = "{state}"
temp_dir = "{temp}"
[storage]
endpoint = "http://127.0.0.1:1"
region = "r"
bucket = "b"
path_style = true
{encryption}
[tiers]
daily = true
weekly = "sun"
monthly = 1
[[source]]
name = "uploads"
type = "files"
paths = ["{data}"]
{extra}
"#,
        state = dir.join("state").display(),
        temp = dir.join("temp").display(),
        data = data.display(),
        encryption = encryption_toml(),
    );
    Config::from_toml(&text).unwrap()
}

/// A writer that fails on the `n`-th write, to exercise every `?` on output.
pub struct FailAfter {
    remaining: usize,
}

impl FailAfter {
    pub fn new(successful_writes: usize) -> Self {
        FailAfter { remaining: successful_writes }
    }
}

impl std::io::Write for FailAfter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::other("output closed"));
        }
        self.remaining -= 1;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
