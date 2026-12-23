use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_serial::{DataBits, FlowControl, Parity, SerialPortBuilderExt, SerialStream, StopBits};

/// Windows `mio` `NamedPipe` cancels its pending overlapped IOCP read on drop,
/// and the kernel handle only finishes closing after IOCP processes the cancellation (~50–150ms).
#[cfg(windows)]
const CLOSE_SETTLE: Duration = Duration::from_millis(150);
#[cfg(not(windows))]
const CLOSE_SETTLE: Duration = Duration::from_millis(10);

const OPEN_RETRY_DELAYS_MS: &[u64] = &[60, 150, 300];

/// Normalize a serial port name into a canonical key (e.g. `"\\.\com6"` -> `"COM6"` on Windows).
///
/// NOTE: Both `serialport 4.x` and `mio-serial 5.x` automatically prepend `\\.\` on Windows!
/// Prepending `\\.\` ourselves causes `mio-serial` to double-prefix (`\\.\​\\.\COM6`) on Windows.
pub fn canonical_port_name(port_name: &str) -> String {
    #[cfg(windows)]
    {
        let trimmed = port_name.trim();
        let stripped = trimmed
            .strip_prefix(r"\\.\")
            .or_else(|| trimmed.strip_prefix(r"//./"))
            .unwrap_or(trimmed);
        stripped.to_ascii_uppercase()
    }
    #[cfg(not(windows))]
    {
        port_name.trim().to_string()
    }
}

fn port_lock_registry() -> &'static StdMutex<HashMap<String, Arc<AsyncMutex<()>>>> {
    static REGISTRY: OnceLock<StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn get_port_mutex(port_name: &str) -> Arc<AsyncMutex<()>> {
    let key = canonical_port_name(port_name);
    let mut guard = port_lock_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// Returns `true` if another OpenKKM actor/probe inside THIS process currently owns `port_name`.
pub fn is_port_held_by_self(port_name: &str) -> bool {
    let mtx = get_port_mutex(port_name);
    let held = mtx.try_lock().is_err();
    held
}

/// Try to acquire an exclusive in-process guard for `port_name` without blocking.
/// Used by diagnostics/discovery so they never race against an active OpenKKM device actor.
pub fn try_acquire_port_guard(port_name: &str) -> Option<OwnedMutexGuard<()>> {
    let mtx = get_port_mutex(port_name);
    mtx.try_lock_owned().ok()
}

pub struct SerialTransport {
    port_name: String,
    baud_rate: u32,
    default_timeout: Duration,
    stream: Option<SerialStream>,
    _port_guard: Option<OwnedMutexGuard<()>>,
}

impl SerialTransport {
    pub fn new(port_name: String, baud_rate: u32, default_timeout: Duration) -> Self {
        Self {
            port_name,
            baud_rate,
            default_timeout,
            stream: None,
            _port_guard: None,
        }
    }

    fn normalized_port_name(&self) -> String {
        canonical_port_name(&self.port_name)
    }
}

#[async_trait]
impl ByteTransport for SerialTransport {
    fn endpoint(&self) -> String {
        format!("serial://{}@{}", self.normalized_port_name(), self.baud_rate)
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    async fn connect(&mut self) -> Result<()> {
        self.disconnect().await;
        let path = self.normalized_port_name();

        // Acquire exclusive in-process ownership of this COM port before opening the OS handle,
        // preventing OpenKKM actors, discovery probes and diagnostics from racing each other.
        let mtx = get_port_mutex(&path);
        let guard = tokio::time::timeout(Duration::from_secs(3), mtx.lock_owned())
            .await
            .map_err(|_| OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: format!(
                    "COM-порт {path} временно занят другой внутренней операцией OpenKKM"
                ),
            })?;

        let builder = tokio_serial::new(&path, self.baud_rate)
            .data_bits(DataBits::Eight)
            .parity(Parity::None)
            .stop_bits(StopBits::One)
            .flow_control(FlowControl::None)
            .timeout(self.default_timeout);

        let mut last_err = None;
        for attempt in 0..=OPEN_RETRY_DELAYS_MS.len() {
            match builder.clone().open_native_async() {
                Ok(stream) => {
                    self._port_guard = Some(guard);
                    self.stream = Some(stream);
                    tracing::info!(endpoint = %self.endpoint(), attempt, "Serial port opened");
                    return Ok(());
                }
                Err(e) => {
                    let msg = e.to_string();
                    let lower = msg.to_lowercase();
                    let maybe_settling = lower.contains("отказано в доступе")
                        || lower.contains("access is denied")
                        || lower.contains("permission denied")
                        || lower.contains("sharing violation")
                        || lower.contains("используется другим процессом");
                    last_err = Some(msg);
                    if maybe_settling {
                        if let Some(&delay_ms) = OPEN_RETRY_DELAYS_MS.get(attempt) {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            continue;
                        }
                    }
                    break;
                }
            }
        }
        Err(OpenKkmError::Transport {
            endpoint: self.endpoint(),
            message: format!(
                "Не удалось открыть COM-порт {path}: {}",
                last_err.unwrap_or_else(|| "неизвестная ошибка".to_string())
            ),
        })
    }

    async fn disconnect(&mut self) {
        if let Some(stream) = self.stream.take() {
            drop(stream);
            // Wait for Windows IOCP / mio NamedPipe handle cancellation to finish
            // BEFORE releasing `_port_guard`, so the next opener never hits ERROR_ACCESS_DENIED.
            tokio::time::sleep(CLOSE_SETTLE).await;
            tracing::debug!(endpoint = %self.endpoint(), "Serial port closed");
        }
        self._port_guard.take();
    }

    async fn purge_rx(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let mut drain = [0u8; 256];
        // Bounded to 32 chunks / ~500ms so continuous serial noise can never loop forever.
        for _ in 0..32 {
            match tokio::time::timeout(Duration::from_millis(15), stream.read(&mut drain)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(_)) => continue,
                Ok(Err(_)) => {
                    self.disconnect().await;
                    break;
                }
                Err(_) => break,
            }
        }
    }

    async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        let endpoint = self.endpoint();
        let stream = self.stream.as_mut().ok_or_else(|| OpenKkmError::Transport {
            endpoint: endpoint.clone(),
            message: "COM-порт не открыт".to_string(),
        })?;
        let res = tokio::time::timeout(timeout, async {
            stream.write_all(data).await?;
            stream.flush().await
        })
        .await;
        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.disconnect().await;
                Err(OpenKkmError::Transport {
                    endpoint,
                    message: format!("Ошибка записи в COM-порт: {e}"),
                })
            }
            Err(_) => {
                self.disconnect().await;
                Err(OpenKkmError::Timeout {
                    timeout_ms: timeout.as_millis() as u64,
                    context: format!("Serial write to {endpoint}"),
                })
            }
        }
    }

    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let endpoint = self.endpoint();
        let stream = self.stream.as_mut().ok_or_else(|| OpenKkmError::Transport {
            endpoint: endpoint.clone(),
            message: "COM-порт не открыт".to_string(),
        })?;
        match tokio::time::timeout(timeout, stream.read(buf)).await {
            Ok(Ok(n)) => Ok(n),
            Ok(Err(e)) => {
                self.disconnect().await;
                Err(OpenKkmError::Transport {
                    endpoint,
                    message: format!("Ошибка чтения из COM-порта: {e}"),
                })
            }
            Err(_) => Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: format!("Serial read from {endpoint}"),
            }),
        }
    }
}
