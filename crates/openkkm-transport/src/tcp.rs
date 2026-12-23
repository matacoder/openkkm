use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub struct TcpTransport {
    host: String,
    port: u16,
    connect_timeout: Duration,
    stream: Option<TcpStream>,
}

impl TcpTransport {
    pub fn new(host: String, port: u16, connect_timeout: Duration) -> Self {
        Self {
            host,
            port,
            connect_timeout,
            stream: None,
        }
    }
}

#[async_trait]
impl ByteTransport for TcpTransport {
    fn endpoint(&self) -> String {
        format!("tcp://{}:{}", self.host, self.port)
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    async fn connect(&mut self) -> Result<()> {
        self.disconnect().await;
        let addr = format!("{}:{}", self.host, self.port);
        let stream = tokio::time::timeout(self.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| OpenKkmError::Timeout {
                timeout_ms: self.connect_timeout.as_millis() as u64,
                context: format!("TCP connect to {addr}"),
            })?
            .map_err(|e| OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: format!("Ошибка TCP подключения: {e}"),
            })?;
        let _ = stream.set_nodelay(true);
        self.stream = Some(stream);
        tracing::info!(endpoint = %self.endpoint(), "TCP transport connected");
        Ok(())
    }

    async fn disconnect(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let _ = s.shutdown().await;
            tracing::debug!(endpoint = %self.endpoint(), "TCP transport closed");
        }
    }

    async fn purge_rx(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let mut drain = [0u8; 256];
        loop {
            match tokio::time::timeout(Duration::from_millis(10), stream.read(&mut drain)).await {
                Ok(Ok(0)) => {
                    self.disconnect().await;
                    break;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) => {
                    self.disconnect().await;
                    break;
                }
                Err(_) => break, // No more stale data
            }
        }
    }

    async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        let endpoint = self.endpoint();
        let stream = self.stream.as_mut().ok_or_else(|| OpenKkmError::Transport {
            endpoint: endpoint.clone(),
            message: "TCP порт не открыт".to_string(),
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
                    message: format!("Ошибка TCP записи: {e}"),
                })
            }
            Err(_) => {
                self.disconnect().await;
                Err(OpenKkmError::Timeout {
                    timeout_ms: timeout.as_millis() as u64,
                    context: format!("TCP write to {endpoint}"),
                })
            }
        }
    }

    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let endpoint = self.endpoint();
        let stream = self.stream.as_mut().ok_or_else(|| OpenKkmError::Transport {
            endpoint: endpoint.clone(),
            message: "TCP порт не открыт".to_string(),
        })?;
        match tokio::time::timeout(timeout, stream.read(buf)).await {
            Ok(Ok(n)) => Ok(n),
            Ok(Err(e)) => {
                self.disconnect().await;
                Err(OpenKkmError::Transport {
                    endpoint,
                    message: format!("Ошибка TCP чтения: {e}"),
                })
            }
            Err(_) => Err(OpenKkmError::Timeout {
                timeout_ms: timeout.as_millis() as u64,
                context: format!("TCP read from {endpoint}"),
            }),
        }
    }
}
