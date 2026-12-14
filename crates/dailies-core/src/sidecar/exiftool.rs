//! One long-lived `exiftool -stay_open True -@ -` process. ExifTool's start-up cost on
//! Windows (Perl unpack) is paid once, not per clip. If the process dies it is respawned
//! and the command retried once.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum ExifToolError {
    #[error("exiftool I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("exiftool argument contains a newline")]
    BadArg,
    #[error("exiftool exited")]
    Exited,
    #[error("exiftool timed out")]
    Timeout,
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct ExifTool {
    program: PathBuf,
    proc: Mutex<Option<Proc>>,
    seq: std::sync::atomic::AtomicU64,
    timeout: Duration,
    spawns: std::sync::atomic::AtomicU64,
}

impl ExifTool {
    /// Nothing starts until the first [`execute`](Self::execute).
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            proc: Mutex::new(None),
            seq: Default::default(),
            timeout: Duration::from_secs(120),
            spawns: Default::default(),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// How many exiftool processes have been started (1 in steady state).
    pub fn spawn_count(&self) -> u64 {
        self.spawns.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn spawn(&self) -> Result<Proc, ExifToolError> {
        let mut cmd = Command::new(&self.program);
        cmd.args(["-stay_open", "True", "-@", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::no_console_window(&mut cmd);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or(ExifToolError::Exited)?;
        let stdout = BufReader::new(child.stdout.take().ok_or(ExifToolError::Exited)?);
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    tracing::debug!(target: "dailies::exiftool", "{l}");
                }
            });
        }
        self.spawns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Proc {
            child,
            stdin,
            stdout,
        })
    }

    async fn run_once(&self, p: &mut Proc, args: &[&str]) -> Result<String, ExifToolError> {
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let mut req = String::from("-charset\nfilename=utf8\n");
        for a in args {
            req.push_str(a);
            req.push('\n');
        }
        req.push_str(&format!("-execute{n}\n"));
        p.stdin.write_all(req.as_bytes()).await?;
        p.stdin.flush().await?;
        let marker = format!("{{ready{n}}}");
        let mut out = String::new();
        let read = async {
            let mut line = String::new();
            loop {
                line.clear();
                if p.stdout.read_line(&mut line).await? == 0 {
                    return Err(ExifToolError::Exited);
                }
                if line.trim_end() == marker {
                    return Ok(());
                }
                out.push_str(&line);
            }
        };
        tokio::time::timeout(self.timeout, read)
            .await
            .map_err(|_| ExifToolError::Timeout)??;
        Ok(out)
    }

    /// Run one exiftool command (e.g. `["-j", "-G1", path]`) and return its stdout.
    pub async fn execute(&self, args: &[&str]) -> Result<String, ExifToolError> {
        if args.iter().any(|a| a.contains('\n') || a.contains('\r')) {
            return Err(ExifToolError::BadArg);
        }
        let mut guard = self.proc.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.spawn()?);
            }
            let p = guard.as_mut().expect("spawned");
            match self.run_once(p, args).await {
                Ok(out) => return Ok(out),
                Err(
                    e @ (ExifToolError::Exited | ExifToolError::Io(_) | ExifToolError::Timeout),
                ) if attempt == 0 => {
                    tracing::warn!(error = %e, "exiftool died; respawning");
                    if let Some(mut old) = guard.take() {
                        let _ = old.child.kill().await;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(ExifToolError::Exited)
    }

    /// The process id, if running (tests).
    pub async fn pid(&self) -> Option<u32> {
        self.proc.lock().await.as_ref().and_then(|p| p.child.id())
    }

    /// Ask exiftool to exit cleanly.
    pub async fn close(&self) {
        if let Some(mut p) = self.proc.lock().await.take() {
            let _ = p.stdin.write_all(b"-stay_open\nFalse\n").await;
            let _ = p.stdin.flush().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), p.child.wait()).await;
            let _ = p.child.kill().await;
        }
    }
}
