//! Supervise a long-running HTTP sidecar (llama-server): lazy start, health check,
//! restart on crash, stop after an idle timeout to free memory.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::Mutex;

pub type ArgsFn = Arc<dyn Fn(u16) -> Vec<OsString> + Send + Sync>;

#[derive(Clone)]
pub struct SupervisorConfig {
    pub name: String,
    pub program: PathBuf,
    /// Command-line arguments for a given port. The server must listen on 127.0.0.1:port.
    pub args: ArgsFn,
    pub envs: Vec<(OsString, OsString)>,
    /// Path that returns 200 once the server is ready (llama-server: `/health`).
    pub health_path: String,
    pub startup_timeout: Duration,
    /// Stop the server after this long without [`Supervisor::ensure_running`] calls.
    pub idle_timeout: Option<Duration>,
    /// How often the monitor checks for crashes and idleness.
    pub monitor_interval: Duration,
    /// Append the server's stderr here (stdout is discarded).
    pub log_file: Option<PathBuf>,
}

impl SupervisorConfig {
    /// llama-server with a model, on 127.0.0.1 only, all layers on the GPU.
    pub fn llama_server(program: PathBuf, model: PathBuf, extra: Vec<OsString>) -> Self {
        let args: ArgsFn = Arc::new(move |port| {
            let mut a: Vec<OsString> = vec![
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string().into(),
                "-m".into(),
                model.clone().into(),
                "-ngl".into(),
                "999".into(),
            ];
            a.extend(extra.iter().cloned());
            a
        });
        Self {
            name: "llama-server".into(),
            program,
            args,
            envs: Vec::new(),
            health_path: "/health".into(),
            startup_timeout: Duration::from_secs(300),
            idle_timeout: Some(Duration::from_secs(600)),
            monitor_interval: Duration::from_secs(1),
            log_file: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("{name}: failed to start {program}: {source}")]
    Spawn {
        name: String,
        program: PathBuf,
        source: std::io::Error,
    },
    #[error("{name}: not healthy after {secs} s")]
    StartupTimeout { name: String, secs: u64 },
    #[error("{name}: exited during startup ({status})")]
    ExitedDuringStartup { name: String, status: String },
}

struct State {
    child: Option<Child>,
    port: u16,
    last_used: Instant,
    /// Set by ensure_running, cleared by stop/idle; a crash while wanted triggers a restart.
    wanted: bool,
    starts: u64,
    restarts: u64,
}

pub struct Supervisor {
    cfg: SupervisorConfig,
    state: Mutex<State>,
    http: reqwest::Client,
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

impl Supervisor {
    /// Create the supervisor and its monitor task (needs a tokio runtime). Nothing starts
    /// until the first [`ensure_running`](Self::ensure_running).
    pub fn new(cfg: SupervisorConfig) -> Arc<Self> {
        let sup = Arc::new(Self {
            cfg,
            state: Mutex::new(State {
                child: None,
                port: 0,
                last_used: Instant::now(),
                wanted: false,
                starts: 0,
                restarts: 0,
            }),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .expect("http client"),
        });
        tokio::spawn(monitor(Arc::downgrade(&sup)));
        sup
    }

    pub fn name(&self) -> &str {
        &self.cfg.name
    }

    /// Start the server if needed (or restart it if it died), wait until healthy, and
    /// return its base URL. Counts as use for the idle timer.
    pub async fn ensure_running(&self) -> Result<String, SupervisorError> {
        let mut st = self.state.lock().await;
        st.last_used = Instant::now();
        st.wanted = true;
        let alive = match st.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        };
        if alive && self.healthy(st.port).await {
            return Ok(self.base_url(st.port));
        }
        if !alive {
            if st.child.take().is_some() {
                st.restarts += 1;
                tracing::warn!(name = %self.cfg.name, "sidecar died; restarting");
            }
            self.spawn(&mut st)?;
        }
        self.wait_healthy(&mut st).await?;
        st.last_used = Instant::now();
        Ok(self.base_url(st.port))
    }

    /// Mark use without checking health (e.g. during a long request).
    pub async fn touch(&self) {
        self.state.lock().await.last_used = Instant::now();
    }

    pub async fn stop(&self) {
        let mut st = self.state.lock().await;
        st.wanted = false;
        if let Some(mut c) = st.child.take() {
            let _ = c.kill().await;
            tracing::info!(name = %self.cfg.name, "sidecar stopped");
        }
    }

    pub async fn pid(&self) -> Option<u32> {
        self.state.lock().await.child.as_ref().and_then(|c| c.id())
    }
    pub async fn is_running(&self) -> bool {
        let mut st = self.state.lock().await;
        st.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }
    /// The base URL if the server is up right now, without starting it or waiting: `None`
    /// while it is stopped, dead, or being started by someone else (the state lock is
    /// held for the whole start). For callers that must never pay for a cold start (the
    /// search query rewrite, P7-T1).
    pub fn running_url(&self) -> Option<String> {
        let mut st = self.state.try_lock().ok()?;
        let alive = st
            .child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        alive.then(|| self.base_url(st.port))
    }
    /// Restarts after a crash (not counting the first start).
    pub async fn restarts(&self) -> u64 {
        self.state.lock().await.restarts
    }
    pub async fn starts(&self) -> u64 {
        self.state.lock().await.starts
    }

    fn base_url(&self, port: u16) -> String {
        format!("http://127.0.0.1:{port}")
    }

    async fn healthy(&self, port: u16) -> bool {
        let url = format!("{}{}", self.base_url(port), self.cfg.health_path);
        matches!(self.http.get(url).send().await, Ok(r) if r.status().is_success())
    }

    fn spawn(&self, st: &mut State) -> Result<(), SupervisorError> {
        let err = |source| SupervisorError::Spawn {
            name: self.cfg.name.clone(),
            program: self.cfg.program.clone(),
            source,
        };
        let port = free_port().map_err(err)?;
        let mut cmd = Command::new(&self.cfg.program);
        cmd.args((self.cfg.args)(port))
            .envs(self.cfg.envs.iter().cloned())
            .env("DAILIES_SIDECAR_PORT", port.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true);
        match &self.cfg.log_file {
            Some(p) => {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .map_err(err)?;
                cmd.stderr(f);
            }
            None => {
                cmd.stderr(std::process::Stdio::null());
            }
        }
        super::no_console_window(&mut cmd);
        let child = cmd.spawn().map_err(err)?;
        tracing::info!(name = %self.cfg.name, port, pid = child.id(), "sidecar started");
        st.child = Some(child);
        st.port = port;
        st.starts += 1;
        Ok(())
    }

    async fn wait_healthy(&self, st: &mut State) -> Result<(), SupervisorError> {
        let deadline = Instant::now() + self.cfg.startup_timeout;
        loop {
            if let Some(c) = st.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                st.child = None;
                return Err(SupervisorError::ExitedDuringStartup {
                    name: self.cfg.name.clone(),
                    status: status.to_string(),
                });
            }
            if self.healthy(st.port).await {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(SupervisorError::StartupTimeout {
                    name: self.cfg.name.clone(),
                    secs: self.cfg.startup_timeout.as_secs(),
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Restart crashed servers that are still wanted; stop idle ones.
async fn monitor(sup: Weak<Supervisor>) {
    loop {
        let interval = match sup.upgrade() {
            Some(s) => s.cfg.monitor_interval,
            None => return,
        };
        tokio::time::sleep(interval).await;
        let Some(s) = sup.upgrade() else { return };
        let mut st = s.state.lock().await;
        let exited = match st.child.as_mut() {
            Some(c) => c.try_wait().ok().flatten(),
            None => None,
        };
        if let Some(status) = exited {
            st.child = None;
            if st.wanted {
                st.restarts += 1;
                tracing::warn!(name = %s.cfg.name, %status, "sidecar crashed; restarting");
                if let Err(e) = s.spawn(&mut st) {
                    tracing::error!(name = %s.cfg.name, error = %e, "sidecar restart failed");
                }
            }
            continue;
        }
        if let Some(idle) = s.cfg.idle_timeout
            && st.child.is_some()
            && st.last_used.elapsed() >= idle
        {
            st.wanted = false;
            if let Some(mut c) = st.child.take() {
                let _ = c.kill().await;
            }
            tracing::info!(name = %s.cfg.name, idle_secs = idle.as_secs(), "sidecar idle; stopped to free memory");
        }
    }
}
