//! Перезагрузка ККТ по команде `RestartKKT`: общий график ожидания связи и тексты ошибок.
//!
//! График взят из официального драйвера производителя Штрих-М (репозиторий
//! `github.com/shtrih-m/javapos_shtrih`, `SMFiscalPrinterImpl.rebootAndWait()`): после
//! команды перезагрузки — пауза 10 с, затем попытки подключения каждые 5 с. Общее ожидание
//! ограничено 60 с и тайм-аутом команды.

use crate::OpenKkmError;
use std::time::Duration;
use tokio::time::Instant;

/// Порядок действий при ручной перезагрузке ККТ (для текстов ошибок).
pub const MANUAL_REBOOT_STEPS: &str = "Порядок действий: 1) убедитесь, что на ККТ нет открытого \
     чека и она ничего не печатает; 2) выключите ККТ кнопкой питания; 3) подождите 10 секунд и \
     включите её; 4) дождитесь готовности ККТ (около 30 секунд); 5) проверьте кабель USB/COM или \
     сеть; 6) выполните команду GetDataKKT — ККТ должна ответить. Смена при перезагрузке не \
     закрывается";

/// График ожидания ККТ после команды перезагрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebootSchedule {
    /// Пауза перед первой попыткой связи.
    pub initial_wait: Duration,
    /// Пауза между попытками.
    pub interval: Duration,
    /// Наибольшее число попыток связи.
    pub attempts: u32,
    /// Наибольшее общее время ожидания (дополнительно ограничено тайм-аутом команды).
    pub max_total: Duration,
}

impl RebootSchedule {
    /// 10 с, затем попытки каждые 5 с (10 попыток в цикле и последняя — как в
    /// `rebootAndWait()` производителя), не дольше 60 с.
    pub const VENDOR: Self = Self {
        initial_wait: Duration::from_secs(10),
        interval: Duration::from_secs(5),
        attempts: 11,
        max_total: Duration::from_secs(60),
    };
}

impl Default for RebootSchedule {
    fn default() -> Self {
        Self::VENDOR
    }
}

/// Ожидание ККТ после перезагрузки: каждый вызов [`Self::next_attempt`] выдерживает паузу
/// по графику и сообщает, можно ли сделать ещё одну попытку связи.
pub struct RebootWaiter {
    schedule: RebootSchedule,
    start: Instant,
    deadline: Instant,
    made: u32,
}

impl RebootWaiter {
    /// Ожидание с общим сроком `min(schedule.max_total, budget)` от текущего момента.
    pub fn new(schedule: RebootSchedule, budget: Duration) -> Self {
        let start = Instant::now();
        let total = schedule.max_total.min(budget);
        Self {
            schedule,
            start,
            deadline: start.checked_add(total).unwrap_or(start),
            made: 0,
        }
    }

    /// Пауза перед очередной попыткой. `false` — попытки исчерпаны или срок истёк.
    /// Первая попытка (после начальной паузы, но не позже срока) выполняется всегда.
    pub async fn next_attempt(&mut self) -> bool {
        if self.made == 0 {
            let first = self
                .start
                .checked_add(self.schedule.initial_wait)
                .unwrap_or(self.deadline)
                .min(self.deadline);
            tokio::time::sleep_until(first).await;
            self.made = 1;
            return true;
        }
        let now = Instant::now();
        if self.made >= self.schedule.attempts || now >= self.deadline {
            return false;
        }
        let next = now
            .checked_add(self.schedule.interval)
            .unwrap_or(self.deadline)
            .min(self.deadline);
        tokio::time::sleep_until(next).await;
        self.made += 1;
        true
    }

    /// Время с начала ожидания.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

/// ККТ отправлена на перезагрузку, но не ответила в срок.
pub fn not_back_error(device: &str, waited: Duration) -> OpenKkmError {
    OpenKkmError::DeviceInactive(format!(
        "{device}: команда перезагрузки отправлена, но ККТ не ответила за {} с — возможно, \
         перезагрузка ещё идёт. Не повторяйте RestartKKT сразу: подождите 1–2 минуты и выполните \
         GetDataKKT. Если ККТ не отвечает — {MANUAL_REBOOT_STEPS}",
        waited.as_secs()
    ))
}

/// Текст успешного ответа на `RestartKKT`.
pub fn back_message(device: &str, waited: Duration) -> String {
    format!(
        "{device}: ККТ перезагружена и снова на связи (через {} с). Смена при перезагрузке не \
         закрывается",
        waited.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_schedule_fits_into_sixty_seconds() {
        let s = RebootSchedule::VENDOR;
        let worst = s.initial_wait + s.interval * (s.attempts - 1);
        assert_eq!(worst, Duration::from_secs(60));
        assert_eq!(s.max_total, Duration::from_secs(60));
    }

    #[tokio::test]
    async fn waiter_is_bounded_by_budget() {
        let s = RebootSchedule {
            initial_wait: Duration::from_millis(5),
            interval: Duration::from_millis(5),
            attempts: 1000,
            max_total: Duration::from_secs(60),
        };
        let mut w = RebootWaiter::new(s, Duration::from_millis(30));
        let mut n = 0;
        while w.next_attempt().await {
            n += 1;
            assert!(n < 100, "срок не ограничил попытки");
        }
        assert!(n >= 1);
        assert!(w.elapsed() >= Duration::from_millis(30));
    }

    #[tokio::test]
    async fn waiter_makes_at_most_scheduled_attempts() {
        let s = RebootSchedule {
            initial_wait: Duration::ZERO,
            interval: Duration::ZERO,
            attempts: 3,
            max_total: Duration::from_secs(60),
        };
        let mut w = RebootWaiter::new(s, Duration::from_secs(60));
        let mut n = 0;
        while w.next_attempt().await {
            n += 1;
        }
        assert_eq!(n, 3);
    }

    #[test]
    fn not_back_error_contains_algorithm() {
        let e = not_back_error("Штрих-М", Duration::from_secs(60)).to_string();
        assert!(e.contains("60 с"), "{e}");
        assert!(e.contains("кнопкой питания"), "{e}");
        assert!(e.contains("GetDataKKT"), "{e}");
    }
}
