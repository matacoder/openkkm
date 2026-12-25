use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio_serial::{DataBits, FlowControl, Parity, SerialPortBuilderExt, SerialStream, StopBits};

#[cfg(windows)]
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

type PortRegistry = HashMap<String, Weak<AsyncMutex<()>>>;

fn port_mutex(port_name: &str, create: bool) -> Option<Arc<AsyncMutex<()>>> {
    static REGISTRY: OnceLock<StdMutex<PortRegistry>> = OnceLock::new();
    let key = canonical_port_name(port_name);
    let mut registry = REGISTRY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.retain(|_, entry| entry.strong_count() > 0);
    registry.get(&key).and_then(Weak::upgrade).or_else(|| {
        create.then(|| {
            let mutex = Arc::new(AsyncMutex::new(()));
            registry.insert(key, Arc::downgrade(&mutex));
            mutex
        })
    })
}

fn get_port_mutex(port_name: &str) -> Arc<AsyncMutex<()>> {
    port_mutex(port_name, true).unwrap_or_default()
}

pub fn is_port_held_by_self(port_name: &str) -> bool {
    port_mutex(port_name, false).is_some_and(|mtx| mtx.try_lock().is_err())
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
        format!(
            "serial://{}@{}",
            self.normalized_port_name(),
            self.baud_rate
        )
    }

    fn is_connected(&self) -> bool {
        self._port_guard.is_some()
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
            .map_err(|e| OpenKkmError::Internal(format!("Сбой задачи открытия COM-порта: {e}")))?;

            match open_res {
                Ok(sp) => {
                    self.port = Arc::new(StdMutex::new(Some(sp)));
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
        let port = std::mem::take(&mut self.port);
        if let Some(guard) = self._port_guard.take() {
            // До завершения последнего ввода-вывода порт остаётся занят.
            let _ = tokio::task::spawn_blocking(move || {
                let handle = port.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(handle);
                drop(guard);
            })
            .await;
        }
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
                let mut guard = port_arc.lock().map_err(|_| {
                    OpenKkmError::Internal("Повреждена блокировка COM-порта".to_string())
                })?;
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
                Err(OpenKkmError::Internal(format!(
                    "Сбой задачи записи в COM-порт: {e}"
                )))
            }
            Err(_) => {
                self.disconnect().await;
                Err(OpenKkmError::Timeout {
                    timeout_ms: timeout.as_millis() as u64,
                    context: format!("Запись в {ep}"),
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
            let mut guard = port_arc.lock().map_err(|_| {
                OpenKkmError::Internal("Повреждена блокировка COM-порта".to_string())
            })?;
            let sp = guard.as_mut().ok_or_else(|| OpenKkmError::Transport {
                endpoint: ep_c.clone(),
                message: "COM-порт не открыт".to_string(),
            })?;

            loop {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: format!("Чтение из COM-порта {ep_c}"),
                    });
                }
                let slice_to = (deadline - now)
                    .min(Duration::from_millis(50))
                    .max(Duration::from_millis(5));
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
        .map_err(|e| OpenKkmError::Internal(format!("Сбой задачи чтения COM-порта: {e}")))?;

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
        format!(
            "serial://{}@{}",
            self.normalized_port_name(),
            self.baud_rate
        )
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

        let stream = builder
            .open_native_async()
            .map_err(|e| OpenKkmError::Transport {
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
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| OpenKkmError::Transport {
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
                    context: format!("Запись в {endpoint}"),
                })
            }
        }
    }

    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let endpoint = self.endpoint();
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| OpenKkmError::Transport {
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
                context: format!("Чтение из COM-порта {endpoint}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn disconnect_waits_for_last_io_and_releases_port() {
        let mut transport =
            SerialTransport::new("COM_TEST_BUSY".into(), 9600, Duration::from_secs(1));
        transport._port_guard = try_acquire_port_guard(&transport.port_name);
        let port = Arc::clone(&transport.port);
        let (ready, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || {
            let _locked = port.lock().unwrap_or_else(|e| e.into_inner());
            let _ = ready.send(());
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        assert!(started.await.is_ok());
        let name = transport.port_name.clone();
        {
            let close = transport.disconnect();
            tokio::pin!(close);
            assert!(tokio::time::timeout(Duration::from_millis(30), &mut close)
                .await
                .is_err());
            assert!(is_port_held_by_self(&name));
            assert!(release.send(()).is_ok());
            close.await;
        }
        assert!(!transport.is_connected());
        assert!(!is_port_held_by_self(&name));
        assert!(worker.await.is_ok());
    }

    #[test]
    fn registry_does_not_keep_dead_ports() {
        let name = "COM_TEST_WEAK";
        assert!(!is_port_held_by_self(name));
        let guard = try_acquire_port_guard(name);
        assert!(guard.is_some());
        assert!(is_port_held_by_self(name));
        assert!(try_acquire_port_guard(name).is_none());
        drop(guard);
        assert!(port_mutex(name, false).is_none());
        assert!(!is_port_held_by_self(name));
    }
}
