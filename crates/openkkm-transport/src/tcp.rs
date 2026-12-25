use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Максимальный объём «старых» данных, вычитываемых `purge_rx` за один вызов.
pub const PURGE_MAX_BYTES: usize = 64 * 1024;
/// Максимальная длительность одного вызова `purge_rx`.
pub const PURGE_MAX_DURATION: Duration = Duration::from_millis(300);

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
        let endpoint = self.endpoint();
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        // Ограничиваем очистку и по объёму, и по времени: устройство, непрерывно шлющее данные,
        // не должно навсегда блокировать отправку команды.
        let mut drain = [0u8; 256];
        let mut drained = 0usize;
        let deadline = tokio::time::Instant::now() + PURGE_MAX_DURATION;
        loop {
            if drained >= PURGE_MAX_BYTES || tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    endpoint = %endpoint,
                    drained,
                    "TCP purge_rx остановлен по лимиту: устройство продолжает передавать данные"
                );
                break;
            }
            match tokio::time::timeout(Duration::from_millis(10), stream.read(&mut drain)).await {
                Ok(Ok(0)) => {
                    // Удалённая сторона закрыла соединение: вызывающий код обязан
                    // переподключиться (`ensure_connected`) перед отправкой.
                    self.disconnect().await;
                    break;
                }
                Ok(Ok(n)) => {
                    drained += n;
                    continue;
                }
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
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| OpenKkmError::Transport {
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
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| OpenKkmError::Transport {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn purge_detects_remote_close_and_ensure_connected_reconnects() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?
            .port();
        tokio::spawn(async move {
            // Первое соединение сразу закрывается, второе держим открытым.
            if let Ok((s, _)) = listener.accept().await {
                drop(s);
            }
            if let Ok((s, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(2)).await;
                drop(s);
            }
        });
        let mut t = TcpTransport::new("127.0.0.1".into(), port, Duration::from_secs(2));
        t.ensure_connected(1).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        t.purge_rx().await;
        assert!(
            !t.is_connected(),
            "EOF при очистке должен закрыть соединение"
        );
        t.ensure_connected(1).await?;
        t.write_all(&[0x05], Duration::from_secs(1)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn purge_is_bounded_when_device_streams_without_pause() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|e| OpenKkmError::Internal(e.to_string()))?
            .port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let chunk = [0x55u8; 1024];
                while s.write_all(&chunk).await.is_ok() {}
            }
        });
        let mut t = TcpTransport::new("127.0.0.1".into(), port, Duration::from_secs(2));
        t.ensure_connected(1).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let res = tokio::time::timeout(Duration::from_secs(3), t.purge_rx()).await;
        assert!(
            res.is_ok(),
            "purge_rx не должен зацикливаться на непрерывном потоке"
        );
        Ok(())
    }
}
