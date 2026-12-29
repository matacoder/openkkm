use thiserror::Error;

pub type Result<T> = std::result::Result<T, OpenKkmError>;

#[derive(Debug, Error)]
pub enum OpenKkmError {
    #[error("Устройство не найдено: {0}")]
    DeviceNotFound(String),

    #[error("Устройство отключено или неактивно: {0}")]
    DeviceInactive(String),

    #[error("Команда не поддерживается устройством: {0}")]
    UnsupportedCommand(String),

    #[error("Некорректные параметры команды: {0}")]
    InvalidRequest(String),

    #[error("Тайм-аут операции ({timeout_ms} мс): {context}")]
    Timeout { timeout_ms: u64, context: String },

    #[error("Ошибка транспорта ({endpoint}): {message}")]
    Transport { endpoint: String, message: String },

    #[error("Ошибка протокола ({protocol}): {message}")]
    Protocol { protocol: String, message: String },

    #[error("Ошибка ККТ (код {code}): {message}")]
    FiscalDevice { code: i32, message: String },

    #[error("Ошибка эквайрингового терминала (код {code}): {message}")]
    AcquiringDevice { code: String, message: String },

    #[error("Ошибка маркировки: {0}")]
    Marking(String),

    #[error("Конфликт IdCommand: {0}")]
    Conflict(String),

    #[error("Исход операции неизвестен, проверьте состояние устройства: {0}")]
    Indeterminate(String),

    /// Команда отправлена устройству, но её действие подтвердить не удалось, хотя устройство
    /// на связи (например, `RestartKKT` без перерыва связи). Не ошибка ККТ и не неизвестный
    /// исход фискальной операции.
    #[error("Результат команды не подтверждён: {0}")]
    NotConfirmed(String),

    #[error("Ошибка хранения данных: {0}")]
    Storage(String),

    #[error("Внутренняя ошибка: {0}")]
    Internal(String),
}

impl OpenKkmError {
    pub fn is_retryable_transport(&self) -> bool {
        matches!(
            self,
            OpenKkmError::Timeout { .. } | OpenKkmError::Transport { .. }
        )
    }

    /// Код статуса `/Execute`. Неизвестный исход — `Run` (1), а не `Error` (2):
    /// статус 2 клиенты трактуют как «не выполнено» и повторяют с новым IdCommand,
    /// что даёт двойной чек/списание. Подробности — `CommandResponse::mark_indeterminate`.
    pub fn to_execute_status(&self) -> crate::api::ExecuteStatus {
        match self {
            OpenKkmError::DeviceNotFound(_) => crate::api::ExecuteStatus::NotFound,
            OpenKkmError::Indeterminate(_) => crate::api::ExecuteStatus::Run,
            _ => crate::api::ExecuteStatus::Error,
        }
    }
}
