use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio_serial::{DataBits, FlowControl, Parity, SerialPortBuilderExt, SerialStream, StopBits};

const OPEN_RETRY_DELAYS_MS: &[u64] = &[80, 200, 400];

/// Normalize a serial port name into a canonical key (e.g. `"\\.\com6"` -> `"COM6"` on Windows).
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

/// Asynchronous byte-stream serial transport.
///
/// - On **Windows**, uses native synchronous `serialport::SerialPort` inside `spawn_blocking`
///   with a single `CreateFileW` call (avoiding `mio-serial`'s double open/close + `FILE_FLAG_OVERLAPPED`
///   + delayed IOCP `NamedPipe` close bugs that trigger spurious `ERROR_ACCESS_DENIED` on PAX USB-CDC).
/// - On **Unix (Linux/macOS)**, uses `tokio_serial::SerialStream`.
pub struct SerialTransport {
    port_name: String,
    baud_rate: u32,
    #[cfg(not(windows))]
    default_timeout: Duration,
    #[cfg(windows)]
    port: Arc<StdMutex<Option<Box<dyn serialport::SerialPort>>>>,
    #[cfg(not(windows))]
    stream: Option<SerialStream>,
    _port_guard: Option<OwnedMutexGuard<()>>,
}

impl SerialTransport {
    pub fn new(port_name: String, baud_rate: u32, default_timeout: Duration) -> Self {
        #[cfg(windows)]
        let _ = default_timeout;
        Self {
            port_name,
            baud_rate,
            #[cfg(not(windows))]
            default_timeout,
            #[cfg(windows)]
            port: Arc::new(StdMutex::new(None)),
            #[cfg(not(windows))]
            stream: None,
            _port_guard: None,
        }
    }

    fn normalized_port_name(&self) -> String {
        canonical_port_name(&self.port_name)
    }
}

#[cfg(windows)]
#[async_trait]
impl ByteTransport for SerialTransport {
    fn endpoint(&self) -> String {
        format!("serial://{}@{}", self.normalized_port_name(), self.baud_rate)
    }

    fn is_connected(&self) -> bool {
        self.port
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    async fn connect(&mut self) -> Result<()> {
        self.disconnect().await;
        let path = self.normalized_port_name();
        let baud = self.baud_rate;
        let ep = self.endpoint();

        // Exclusive in-process ownership prevents actors, discovery and diagnostics from racing each other.
        let mtx = get_port_mutex(&path);
        let guard = tokio::time::timeout(Duration::from_secs(3), mtx.lock_owned())
            .await
            .map_err(|_| OpenKkmError::Transport {
                endpoint: ep.clone(),
                message: format!(
                    "COM-порт {path} временно занят другой внутренней операцией OpenKKM"
                ),
            })?;

        let mut last_err = None;
        for attempt in 0..=OPEN_RETRY_DELAYS_MS.len() {
            let p_clone = path.clone();
            let open_res = tokio::task::spawn_blocking(move || {
                let mut sp = serialport::new(&p_clone, baud)
                    .data_bits(serialport::DataBits::Eight)
                    .parity(serialport::Parity::None)
                    .stop_bits(serialport::StopBits::One)
                    .flow_control(serialport::FlowControl::None)
                    .timeout(Duration::from_millis(50))
                    .open()?;
                let _ = sp.write_data_terminal_ready(true);
                let _ = sp.clear(serialport::ClearBuffer::Input);
                Ok::<Box<dyn serialport::SerialPort>, serialport::Error>(sp)
            })
            .await
            .map_err(|e| OpenKkmError::Internal(format!("Serial open join error: {e}")))?;

            match open_res {
                Ok(sp) => {
                    if let Ok(mut slot) = self.port.lock() {
                        *slot = Some(sp);
                    }
                    self._port_guard = Some(guard);
                    tracing::info!(endpoint = %ep, attempt, "Serial port opened (native Win32)");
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
            endpoint: ep,
            message: format!(
                "Не удалось открыть COM-порт {path}: {}",
                last_err.unwrap_or_else(|| "неизвестная ошибка".to_string())
            ),
        })
    }

    async fn disconnect(&mut self) {
        let taken = self.port.lock().ok().and_then(|mut g| g.take());
        if let Some(sp) = taken {
            // Synchronous Win32 CloseHandle inside spawn_blocking — handle is guaranteed closed on return!
            let _ = tokio::task::spawn_blocking(move || drop(sp)).await;
            tracing::debug!(endpoint = %self.endpoint(), "Serial port closed (native Win32)");
        }
        self._port_guard.take();
    }

    async fn purge_rx(&mut self) {
        let port_arc = Arc::clone(&self.port);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = port_arc.lock() {
                if let Some(sp) = guard.as_mut() {
                    let _ = sp.clear(serialport::ClearBuffer::Input);
                }
            }
        })
        .await;
    }

    async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        let ep = self.endpoint();
        if !self.is_connected() {
            return Err(OpenKkmError::Transport {
                endpoint: ep,
                message: "COM-порт не открыт".to_string(),
            });
        }
        let payload = data.to_vec();
        let port_arc = Arc::clone(&self.port);
        let effective_to = timeout.max(Duration::from_millis(200));
        let ep_c = ep.clone();

        let task_res = tokio::time::timeout(
            effective_to + Duration::from_millis(250),
            tokio::task::spawn_blocking(move || {
                let mut guard = port_arc.lock().map_err(|_| OpenKkmError::Internal(
                    "Poisoned serial port lock".to_string(),
                ))?;
                let sp = guard.as_mut().ok_or_else(|| OpenKkmError::Transport {
                    endpoint: ep_c.clone(),
                    message: "COM-порт не открыт".to_string(),
                })?;
                let _ = sp.set_timeout(effective_to);
                std::io::Write::write_all(sp, &payload).map_err(|e| OpenKkmError::Transport {
                    endpoint: ep_c.clone(),
                    message: format!("Ошибка записи в COM-порт: {e}"),
                })?;
                std::io::Write::flush(sp).map_err(|e| OpenKkmError::Transport {
                    endpoint: ep_c,
                    message: format!("Ошибка flush COM-порта: {e}"),
                })?;
                Ok::<(), OpenKkmError>(())
            }),
        )
        .await;

        match task_res {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => {
                self.disconnect().await;
                Err(e)
            }
            Ok(Err(e)) => {
                self.disconnect().await;
                Err(OpenKkmError::Internal(format!("Serial write join error: {e}")))
            }
            Err(_) => {
                self.disconnect().await;
                Err(OpenKkmError::Timeout {
                    timeout_ms: timeout.as_millis() as u64,
                    context: format!("Serial write to {ep}"),
                })
            }
        }
    }

    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let ep = self.endpoint();
        if !self.is_connected() {
            return Err(OpenKkmError::Transport {
                endpoint: ep,
                message: "COM-порт не открыт".to_string(),
            });
        }
        let req_len = buf.len().max(1);
        let port_arc = Arc::clone(&self.port);
        let ep_c = ep.clone();

        let read_res = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + timeout;
            let mut tmp = vec![0u8; req_len];
            let mut guard = port_arc.lock().map_err(|_| OpenKkmError::Internal(
                "Poisoned serial port lock".to_string(),
            ))?;
            let sp = guard.as_mut().ok_or_else(|| OpenKkmError::Transport {
                endpoint: ep_c.clone(),
                message: "COM-порт не открыт".to_string(),
            })?;

            loop {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: format!("Serial read from {ep_c}"),
                    });
                }
                let slice_to = (deadline - now).min(Duration::from_millis(50)).max(Duration::from_millis(5));
                let _ = sp.set_timeout(slice_to);

                match std::io::Read::read(sp, &mut tmp) {
                    Ok(n) if n > 0 => {
                        tmp.truncate(n);
                        return Ok(tmp);
                    }
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(e) => {
                        return Err(OpenKkmError::Transport {
                            endpoint: ep_c,
                            message: format!("Ошибка чтения из COM-порта: {e}"),
                        });
                    }
                }
            }
        })
        .await
        .map_err(|e| OpenKkmError::Internal(format!("Serial read join error: {e}")))?;

        match read_res {
            Ok(data) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
            Err(e @ OpenKkmError::Timeout { .. }) => Err(e),
            Err(e) => {
                self.disconnect().await;
                Err(e)
            }
        }
    }
}

#[cfg(not(windows))]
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

        let stream = builder.open_native_async().map_err(|e| OpenKkmError::Transport {
            endpoint: self.endpoint(),
            message: format!("Не удалось открыть COM-порт {path}: {e}"),
        })?;
        self._port_guard = Some(guard);
        self.stream = Some(stream);
        tracing::info!(endpoint = %self.endpoint(), "Serial port opened");
        Ok(())
    }

    async fn disconnect(&mut self) {
        if let Some(_stream) = self.stream.take() {
            tracing::debug!(endpoint = %self.endpoint(), "Serial port closed");
        }
        self._port_guard.take();
    }

    async fn purge_rx(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let mut drain = [0u8; 256];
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
