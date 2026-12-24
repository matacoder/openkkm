pub mod mock;
pub mod serial;
pub mod tcp;

use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result, TransportConfig};
use std::time::Duration;

/// Low-level asynchronous byte-stream transport for fiscal and acquiring hardware.
/// Every method enforces strict timeouts so no hardware glitch can hang an actor.
#[async_trait]
pub trait ByteTransport: Send + Sync {
    fn endpoint(&self) -> String;
    fn is_connected(&self) -> bool;

    async fn connect(&mut self) -> Result<()>;
    async fn disconnect(&mut self);

    /// Drain any stale unread bytes from the OS/driver receive buffer before sending a new frame.
    async fn purge_rx(&mut self);

    async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()>;
    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize>;

    /// Read exact number of bytes within the total `timeout` deadline.
    async fn read_exact(&mut self, buf: &mut [u8], timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut offset = 0usize;
        while offset < buf.len() {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(OpenKkmError::Timeout {
                    timeout_ms: timeout.as_millis() as u64,
                    context: format!(
                        "read_exact({}) got {offset}/{} bytes",
                        self.endpoint(),
                        buf.len()
                    ),
                });
            }
            let remaining = deadline - now;
            let n = self.read_some(&mut buf[offset..], remaining).await?;
            if n == 0 {
                self.disconnect().await;
                return Err(OpenKkmError::Transport {
                    endpoint: self.endpoint(),
                    message: format!(
                        "Соединение разорвано удаленной стороной (EOF после {offset}/{} байт)",
                        buf.len()
                    ),
                });
            }
            offset += n;
        }
        Ok(())
    }

    async fn read_byte(&mut self, timeout: Duration) -> Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b, timeout).await?;
        Ok(b[0])
    }

    /// Ensure connected with exponential backoff retry.
    async fn ensure_connected(&mut self, max_attempts: usize) -> Result<()> {
        if self.is_connected() {
            return Ok(());
        }
        let mut backoff = Duration::from_millis(100);
        let attempts = max_attempts.max(1);
        let mut last_err = None;
        for attempt in 1..=attempts {
            match self.connect().await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::warn!(
                        endpoint = %self.endpoint(),
                        attempt,
                        max_attempts = attempts,
                        error = %e,
                        "Transport connect failed"
                    );
                    self.disconnect().await;
                    last_err = Some(e);
                    if attempt < attempts {
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(2));
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| OpenKkmError::Transport {
            endpoint: self.endpoint(),
            message: "Не удалось установить соединение".to_string(),
        }))
    }
}

/// Construct a concrete transport from `TransportConfig`.
pub fn build_transport(cfg: &TransportConfig) -> Result<Box<dyn ByteTransport>> {
    match cfg {
        TransportConfig::Serial {
            port,
            baud_rate,
            timeout_ms,
        } => Ok(Box::new(serial::SerialTransport::new(
            port.clone(),
            *baud_rate,
            Duration::from_millis(*timeout_ms),
        ))),
        TransportConfig::Tcp {
            host,
            port,
            timeout_ms,
        } => Ok(Box::new(tcp::TcpTransport::new(
            host.clone(),
            *port,
            Duration::from_millis(*timeout_ms),
        ))),
        TransportConfig::UsbAuto => Err(OpenKkmError::InvalidRequest(
            "UsbAuto transport requires ATOL DTO10 (fptr10.dll / libfptr10.so) installed on host"
                .to_string(),
        )),
        TransportConfig::Http { url, .. } => Err(OpenKkmError::InvalidRequest(format!(
            "HTTP transport ({url}) is handled directly by HTTP-capable drivers (e.g. INPAS DualConnector 2.0)"
        ))),
        TransportConfig::DualConnectorDll { .. } => Err(OpenKkmError::InvalidRequest(
            "DualConnectorDll transport is handled directly by the INPAS DualConnector driver"
                .to_string(),
        )),
        TransportConfig::Virtual => Err(OpenKkmError::InvalidRequest(
            "Virtual transport is only valid for emulator devices".to_string(),
        )),
    }
}

/// Enumerate available serial ports on Windows and Linux.
pub fn list_serial_ports() -> Vec<String> {
    serialport::available_ports()
        .map(|ports| ports.into_iter().map(|p| p.port_name).collect())
        .unwrap_or_default()
}
