//! Перезагрузка ККТ по команде `RestartKKT`: общий график ожидания связи и тексты ошибок.
//!
//! График взят из официального драйвера производителя Штрих-М (репозиторий
//! `github.com/shtrih-m/javapos_shtrih`, `SMFiscalPrinterImpl.rebootAndWait()`): после
//! команды перезагрузки — пауза 10 с, затем попытки подключения каждые 5 с. Общее ожидание
//! ограничено 60 с и тайм-аутом команды.
//!
//! Подтверждение перезагрузки. «ККТ перезагружена» отвечается, только если после команды
//! был замечен перерыв связи (хотя бы одна проверка связи не прошла), а затем ККТ снова
//! ответила. Без перерыва ответ рабочей ККТ не отличить от случая, когда команда до ККТ не
//! дошла. Чтобы короткая перезагрузка (быстрее 10 с) тоже оставила след, до первой попытки
//! по графику производителя делается ранняя проверка ([`RebootSchedule::early_probe`], 3 с).
//! Во время перезагрузки она не проходит, и это ожидаемо: подключение по-прежнему
//! восстанавливается по графику производителя. Если ККТ ответила и на раннюю проверку, и на
//! первую попытку по графику, перерыва связи не было — ответ [`OpenKkmError::NotConfirmed`]
//! («перезагрузку подтвердить не удалось, ККТ на связи»), а не успех и не «ККТ не отвечает».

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
    /// Ранняя проверка связи до первой попытки по графику: замечает перерыв связи у ККТ,
    /// которая перезагружается быстрее `initial_wait`. Не входит в `attempts`. `None` или
    /// значение не меньше `initial_wait` — без ранней проверки.
    pub early_probe: Option<Duration>,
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
    /// Ранняя проверка через 3 с, затем график производителя: 10 с, далее попытки каждые 5 с
    /// (10 попыток в цикле и последняя — как в `rebootAndWait()`), не дольше 60 с.
    pub const VENDOR: Self = Self {
        early_probe: Some(Duration::from_secs(3)),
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

/// Итог ожидания, когда ККТ ответила.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootVerdict {
    /// После команды был перерыв связи, затем ККТ ответила — перезагрузка подтверждена.
    Back,
    /// ККТ отвечала на каждую проверку без перерыва — перезагрузка не подтверждена.
    NoGap,
}

/// Ожидание ККТ после перезагрузки: [`Self::next_attempt`] выдерживает паузу по графику и
/// сообщает, можно ли сделать ещё одну проверку связи; её исход передаётся в [`Self::record`].
pub struct RebootWaiter {
    schedule: RebootSchedule,
    start: Instant,
    deadline: Instant,
    early_done: bool,
    last_was_early: bool,
    made: u32,
    gap: bool,
}

impl RebootWaiter {
    /// Ожидание с общим сроком `min(schedule.max_total, budget)` от текущего момента
    /// (момента отправки команды перезагрузки).
    pub fn new(schedule: RebootSchedule, budget: Duration) -> Self {
        let start = Instant::now();
        let total = schedule.max_total.min(budget);
        Self {
            schedule,
            start,
            deadline: start.checked_add(total).unwrap_or(start),
            early_done: false,
            last_was_early: false,
            made: 0,
            gap: false,
        }
    }

    fn at(&self, offset: Duration) -> Instant {
        self.start
            .checked_add(offset)
            .unwrap_or(self.deadline)
            .min(self.deadline)
    }

    /// Пауза перед очередной проверкой. `false` — попытки исчерпаны или срок истёк.
    /// Ранняя проверка и первая попытка по графику (не позже срока) выполняются всегда.
    pub async fn next_attempt(&mut self) -> bool {
        if !self.early_done {
            self.early_done = true;
            if let Some(early) = self
                .schedule
                .early_probe
                .filter(|e| *e < self.schedule.initial_wait)
            {
                tokio::time::sleep_until(self.at(early)).await;
                self.last_was_early = true;
                return true;
            }
        }
        self.last_was_early = false;
        if self.made == 0 {
            tokio::time::sleep_until(self.at(self.schedule.initial_wait)).await;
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

    /// Исход проверки связи. `Some` — ожидание закончено: [`RebootVerdict::Back`], если
    /// перерыв связи уже был, [`RebootVerdict::NoGap`], если ККТ ответила и на раннюю
    /// проверку, и на попытку по графику. `None` — ждать дальше: ККТ не ответила (перерыв
    /// связи) или ответила только на раннюю проверку (перезагрузка могла ещё не начаться).
    pub fn record(&mut self, answered: bool) -> Option<RebootVerdict> {
        if !answered {
            self.gap = true;
            return None;
        }
        if self.gap {
            Some(RebootVerdict::Back)
        } else if self.last_was_early {
            None
        } else {
            Some(RebootVerdict::NoGap)
        }
    }

    /// Был ли замечен перерыв связи.
    pub fn gap_seen(&self) -> bool {
        self.gap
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

/// Команда перезагрузки отправлена, но ККТ отвечала без перерыва связи: перезагрузка не
/// подтверждена. `note` — уточнение драйвера, дописывается после основного текста.
pub fn no_gap_error(device: &str, waited: Duration, note: &str) -> OpenKkmError {
    OpenKkmError::NotConfirmed(format!(
        "{device}: команда перезагрузки отправлена, но перерыва связи не было — перезагрузку \
         подтвердить не удалось; ККТ на связи (отвечала на все проверки за {} с){note}. Смена и \
         документы не затронуты. Если ККТ работает нормально, перезагрузка не нужна. Если \
         неисправность сохраняется, не повторяйте RestartKKT подряд, а перезагрузите ККТ \
         вручную. {MANUAL_REBOOT_STEPS}",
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
        assert!(s.early_probe.is_some_and(|e| e < s.initial_wait));
    }

    #[tokio::test]
    async fn waiter_is_bounded_by_budget() {
        let s = RebootSchedule {
            early_probe: None,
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
            early_probe: None,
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

    /// Моменты проверок по графику производителя: ранняя через 3 с, затем 10, 15, 20 с.
    #[tokio::test(start_paused = true)]
    async fn waiter_early_probe_then_vendor_schedule() {
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        let mut at = Vec::new();
        while at.len() < 4 && w.next_attempt().await {
            at.push(w.elapsed().as_secs());
            assert_eq!(w.record(false), None);
        }
        assert_eq!(at, vec![3, 10, 15, 20]);
        assert!(w.gap_seen());
    }

    /// Ответ без перерыва: ранняя проверка прошла — ждать попытки по графику; прошла и она —
    /// «не подтверждена». Перерыв, затем ответ — «перезагружена».
    #[tokio::test(start_paused = true)]
    async fn waiter_requires_gap_for_confirmation() {
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(true), None, "ответ на раннюю проверку — ждать дальше");
        assert!(w.next_attempt().await);
        assert_eq!(w.record(true), Some(RebootVerdict::NoGap));

        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(false), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(true), Some(RebootVerdict::Back));

        // Ранняя проверка прошла, затем перерыв и ответ — тоже подтверждение.
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(true), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(false), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(true), Some(RebootVerdict::Back));
    }

    #[test]
    fn not_back_error_contains_algorithm() {
        let e = not_back_error("Штрих-М", Duration::from_secs(60)).to_string();
        assert!(e.contains("60 с"), "{e}");
        assert!(e.contains("кнопкой питания"), "{e}");
        assert!(e.contains("GetDataKKT"), "{e}");
    }

    #[test]
    fn no_gap_error_is_honest_and_not_fiscal() {
        let e = no_gap_error("АТОЛ", Duration::from_secs(10), "");
        assert!(matches!(e, OpenKkmError::NotConfirmed(_)), "{e:?}");
        let text = e.to_string();
        assert!(text.contains("перерыва связи не было"), "{text}");
        assert!(text.contains("подтвердить не удалось"), "{text}");
        assert!(text.contains("ККТ на связи"), "{text}");
        assert!(text.contains("кнопкой питания"), "{text}");
        assert_eq!(e.to_execute_status(), crate::api::ExecuteStatus::Error);
    }
}
