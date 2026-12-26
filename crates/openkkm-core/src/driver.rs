use crate::api::{CommandRequest, CommandResponse, UnitListItem};
use crate::config::DeviceConfig;
use crate::error::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceHealth {
    Online,
    Degraded,
    Offline,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStatusSnapshot {
    pub num_device: u32,
    pub id_device: String,
    pub name: String,
    pub health: DeviceHealth,
    pub last_error: Option<String>,
    pub last_ok_at: Option<DateTime<Utc>>,
    pub total_commands: u64,
    pub failed_commands: u64,
    pub unit_info: UnitListItem,
}

/// Unified asynchronous device driver trait.
/// Each driver instance is owned exclusively by a single Tokio actor task —
/// eliminating shared lock contention, race conditions, and interleaved serial frames.
#[async_trait]
pub trait DeviceDriver: Send + Sync {
    fn config(&self) -> &DeviceConfig;

    /// Initialize or probe hardware connectivity. Must be safe to call repeatedly on reconnect.
    async fn init(&mut self) -> Result<()>;

    /// Execute a JSON API command on this device.
    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse>;

    /// Предварительная проверка фискального документа без обращения к устройству.
    ///
    /// Вызывается менеджером ДО эквайринга: если чек заведомо не будет принят ККТ
    /// (например, некорректный признак агента), оплата по карте не должна проводиться.
    /// Реализация по умолчанию ничего не проверяет.
    fn validate_check(&self, _request: &CommandRequest) -> Result<()> {
        Ok(())
    }

    /// Проверка готовности к фискальному документу перед оплатой по карте.
    ///
    /// Вызывается менеджером ДО эквайринга. В отличие от [`Self::validate_check`] может
    /// обращаться к устройству: драйвер выполняет те же проверки, что и перед отправкой
    /// документа (например, определяет ККТ и проверяет, что предыдущая операция сверена),
    /// чтобы отказ ККТ не обнаружился после списания денег. По умолчанию —
    /// [`Self::validate_check`].
    async fn prepare_check(&mut self, request: &CommandRequest) -> Result<()> {
        self.validate_check(request)
    }

    /// Build a `List` entry snapshot for this device.
    fn list_item(&self, active: bool) -> UnitListItem;

    /// Close/reset underlying port handles cleanly (e.g., on fatal transport error or shutdown).
    async fn reset_connection(&mut self);

    /// Забирает результат операции, которая завершилась на устройстве уже после того, как
    /// кассе был возвращён «исход неизвестен» (тайм-аут ответа). `IdCommand` в ответе —
    /// идентификатор, с которым операция была передана драйверу. Повторный вызов возвращает
    /// следующий результат или `None`. По умолчанию драйвер поздних результатов не хранит.
    fn take_late_result(&mut self) -> Option<CommandResponse> {
        None
    }

    /// Идёт ли на устройстве операция, которую сервер уже не ждёт (например, оплата на PIN-pad
    /// продолжается в фоне после тайм-аута ответа кассе). Пока `true`, устройство нельзя
    /// считать свободным: остановка сервера и новые операции эквайринга должны отклоняться.
    /// По умолчанию фоновых операций нет.
    fn operation_in_flight(&self) -> bool {
        false
    }

    /// Есть ли у драйвера несобранные поздние результаты ([`Self::take_late_result`]).
    /// Сервер забирает их после каждой команды и на такте слежения независимо от
    /// [`Self::operation_in_flight`]: результат операции, завершившейся раньше проверки
    /// признака или пока выполнялась следующая команда, не остаётся в очереди драйвера.
    /// По умолчанию поздних результатов нет.
    fn has_pending_late_results(&self) -> bool {
        false
    }

    /// Фактический тайм-аут, который драйвер применит к команде `req` (с учётом минимумов
    /// драйвера и настроек транспорта): столько стоит ждать ответа драйвера, прежде чем
    /// отвечать клиенту. `None` — драйвер собственного тайм-аута не задаёт.
    fn effective_command_timeout(&self, _req: &CommandRequest) -> Option<std::time::Duration> {
        None
    }
}
