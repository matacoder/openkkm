use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::{DataBits, FlowControl, Parity, SerialPortBuilderExt, SerialStream, StopBits};

pub struct SerialTransport {
    port_name: String,
    baud_rate: u32,
    default_timeout: Duration,
    stream: Option<SerialStream>,
}

impl SerialTransport {
    pub fn new(port_name: String, baud_rate: u32, default_timeout: Duration) -> Self {
        Self {
            port_name,
            baud_rate,
            default_timeout,
            stream: None,
        }
    }

    fn normalized_port_name(&self) -> String {
        #[cfg(windows)]
        {
            // On Windows, COM10+ requires the `\\.\COMxx` prefix.
            let upper = self.port_name.to_ascii_uppercase();
            if upper.starts_with("COM") && !self.port_name.starts_with(r"\\.\") {
                return format!(r"\\.\{}", self.port_name);
            }
        }
        self.port_name.clone()
    }
}

#[async_trait]
impl ByteTransport for SerialTransport {
    fn endpoint(&self) -> String {
        format!("serial://{}@{}", self.port_name, self.baud_rate)
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    async fn connect(&mut self) -> Result<()> {
        self.disconnect().await;
        let path = self.normalized_port_name();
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
        self.stream = Some(stream);
        tracing::info!(endpoint = %self.endpoint(), "Serial port opened");
        Ok(())
    }

    async fn disconnect(&mut self) {
        if let Some(_stream) = self.stream.take() {
            // Drop immediately releases the OS serial handle.
            tracing::debug!(endpoint = %self.endpoint(), "Serial port closed");
        }
    }

    async fn purge_rx(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let mut drain = [0u8; 256];
        loop {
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
