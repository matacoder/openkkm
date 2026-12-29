use crate::ByteTransport;
use async_trait::async_trait;
use openkkm_core::{OpenKkmError, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Programmable fault-injecting mock transport for deterministic unit and chaos testing.
#[derive(Debug, Clone)]
pub enum MockAction {
    /// Deliver bytes (optionally split into small chunks to simulate fragmented serial/TCP reads).
    Bytes(Vec<u8>),
    /// Simulate read timeout.
    Timeout,
    /// Simulate sudden USB/TCP disconnect mid-exchange.
    Disconnect,
}

pub type MockResponder = Box<dyn Fn(&[u8]) -> Vec<MockAction> + Send + Sync>;

#[derive(Default)]
pub struct MockState {
    pub connected: bool,
    /// Имитация EOF, обнаруженного во время `purge_rx` (удалённая сторона закрыла соединение).
    pub disconnect_on_purge: bool,
    pub connect_failures_remaining: usize,
    pub max_read_chunk: usize,
    pub sent_frames: Vec<Vec<u8>>,
    pub rx_queue: VecDeque<MockAction>,
    pub rx_buffer: VecDeque<u8>,
    pub on_write: Option<MockResponder>,
    /// Запись ровно этих байтов завершается ошибкой транспорта (байты не доходят до
    /// «устройства», обработчик `on_write` не вызывается).
    pub fail_write_of: Option<Vec<u8>>,
}

pub struct MockTransport {
    name: String,
    pub state: Arc<Mutex<MockState>>,
}

impl MockTransport {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            state: Arc::new(Mutex::new(MockState::default())),
        }
    }

    pub fn with_responder<F>(name: impl Into<String>, responder: F) -> Self
    where
        F: Fn(&[u8]) -> Vec<MockAction> + Send + Sync + 'static,
    {
        let t = Self::new(name);
        if let Ok(mut st) = t.state.lock() {
            st.on_write = Some(Box::new(responder));
        }
        t
    }

    pub fn push_rx(&self, action: MockAction) {
        if let Ok(mut st) = self.state.lock() {
            st.rx_queue.push_back(action);
        }
    }

    pub fn set_max_read_chunk(&self, size: usize) {
        if let Ok(mut st) = self.state.lock() {
            st.max_read_chunk = size;
        }
    }

    pub fn set_connect_failures(&self, count: usize) {
        if let Ok(mut st) = self.state.lock() {
            st.connect_failures_remaining = count;
        }
    }

    /// Следующий `purge_rx` обнаружит закрытие соединения удалённой стороной (EOF).
    pub fn set_disconnect_on_purge(&self, value: bool) {
        if let Ok(mut st) = self.state.lock() {
            st.disconnect_on_purge = value;
        }
    }

    /// Запись ровно этих байтов будет завершаться ошибкой транспорта.
    pub fn fail_write_of(&self, data: Vec<u8>) {
        if let Ok(mut st) = self.state.lock() {
            st.fail_write_of = Some(data);
        }
    }

    pub fn sent_frames(&self) -> Vec<Vec<u8>> {
        self.state
            .lock()
            .map(|st| st.sent_frames.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ByteTransport for MockTransport {
    fn endpoint(&self) -> String {
        format!("mock://{}", self.name)
    }

    fn is_connected(&self) -> bool {
        self.state.lock().map(|s| s.connected).unwrap_or(false)
    }

    async fn connect(&mut self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| OpenKkmError::Internal("Mock mutex poisoned".into()))?;
        if st.connect_failures_remaining > 0 {
            st.connect_failures_remaining -= 1;
            return Err(OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: "Simulated connect failure".to_string(),
            });
        }
        st.connected = true;
        Ok(())
    }

    async fn disconnect(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.connected = false;
            st.rx_buffer.clear();
        }
    }

    async fn purge_rx(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.rx_buffer.clear();
            if st.disconnect_on_purge {
                st.disconnect_on_purge = false;
                st.connected = false;
            }
        }
    }

    async fn write_all(&mut self, data: &[u8], _timeout: Duration) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| OpenKkmError::Internal("Mock mutex poisoned".into()))?;
        if !st.connected {
            return Err(OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: "Mock transport not connected".to_string(),
            });
        }
        if st.fail_write_of.as_deref() == Some(data) {
            return Err(OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: "Simulated write failure".to_string(),
            });
        }
        st.sent_frames.push(data.to_vec());
        if let Some(ref responder) = st.on_write {
            let actions = responder(data);
            for a in actions {
                st.rx_queue.push_back(a);
            }
        }
        Ok(())
    }

    async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| OpenKkmError::Internal("Mock mutex poisoned".into()))?;
        if !st.connected {
            return Err(OpenKkmError::Transport {
                endpoint: self.endpoint(),
                message: "Mock transport not connected".to_string(),
            });
        }

        if st.rx_buffer.is_empty() {
            match st.rx_queue.pop_front() {
                Some(MockAction::Bytes(bytes)) => {
                    st.rx_buffer.extend(bytes);
                }
                Some(MockAction::Timeout) => {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: format!("Mock timeout on {}", self.endpoint()),
                    });
                }
                Some(MockAction::Disconnect) => {
                    st.connected = false;
                    return Ok(0); // EOF
                }
                None => {
                    return Err(OpenKkmError::Timeout {
                        timeout_ms: timeout.as_millis() as u64,
                        context: format!("Mock RX queue empty on {}", self.endpoint()),
                    });
                }
            }
        }

        let limit = if st.max_read_chunk > 0 {
            buf.len().min(st.max_read_chunk)
        } else {
            buf.len()
        };
        let mut n = 0;
        while n < limit {
            let Some(b) = st.rx_buffer.pop_front() else {
                break;
            };
            buf[n] = b;
            n += 1;
        }
        Ok(n)
    }
}
