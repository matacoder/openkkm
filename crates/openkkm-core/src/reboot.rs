//! Перезагрузка ККТ по команде `RestartKKT`: общий график ожидания связи и тексты ошибок.
//!
//! График взят из официального драйвера производителя Штрих-М (репозиторий
//! `github.com/shtrih-m/javapos_shtrih`, `SMFiscalPrinterImpl.rebootAndWait()`): после
//! команды перезагрузки — пауза 10 с, затем попытки подключения каждые 5 с. Общее ожидание
//! ограничено 60 с и тайм-аутом команды: перед каждой проверкой срок проверяется заново, а
//! сама проверка ограничена оставшимся временем ([`RebootWaiter::probe_limit`]).
//!
//! Подтверждение перезагрузки. «ККТ перезагружена» отвечается, только если после команды
//! был замечен перерыв связи, а затем ККТ снова ответила нормальным состоянием. Без перерыва
//! ответ рабочей ККТ не отличить от случая, когда команда до ККТ не дошла. Чтобы короткая
//! перезагрузка (быстрее 10 с) тоже оставила след, до первой попытки по графику
//! производителя делается ранняя проверка ([`RebootSchedule::early_probe`], 3 с).
//!
//! Исход каждой проверки — [`Probe`]:
//! - [`Probe::NoLink`] — сбой связи (порт не открылся или пропал, тайм-аут, нет ответа на
//!   рукопожатие, `NAK`, «нет связи» библиотеки производителя). Только это — перерыв связи.
//! - [`Probe::AnsweredWithError`] — ККТ ответила кодом ошибки. ККТ включена и отвечает,
//!   поэтому это не перерыв связи; но и не подтверждение возврата: нормального состояния
//!   ещё нет (после перерыва — возможно, ККТ ещё загружается), ожидание продолжается.
//! - [`Probe::Ready`] — ККТ ответила нормальным состоянием.
//! - [`Probe::Unknown`] — прочие ошибки (например, сессия драйвера занята): проверка ничего
//!   не показала и в учёт не идёт.
//!
//! Если ККТ ответила (нормально или кодом ошибки) и на раннюю проверку, и на первую попытку
//! по графику, перерыва связи не было — ответ [`OpenKkmError::NotConfirmed`] («перезагрузку
//! подтвердить не удалось, ККТ на связи»), а не успех и не «ККТ не отвечает».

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

/// Исход одной проверки связи после команды перезагрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// ККТ ответила нормальным состоянием.
    Ready,
    /// ККТ ответила кодом ошибки: она включена и на связи, но нормального состояния нет.
    AnsweredWithError,
    /// Сбой связи: достоверного ответа ККТ нет. Только такой исход — перерыв связи.
    NoLink,
    /// Ни ответа ККТ, ни подтверждённого сбоя связи (например, сессия драйвера занята
    /// незавершённым вызовом): проверка ничего не показала и в учёт не идёт.
    Unknown,
}

impl Probe {
    /// Исход проверки по её результату; `is_link_failure` отличает сбой связи от ответа ККТ
    /// с кодом ошибки (например, [`OpenKkmError::is_link_failure`] и коды «нет связи»
    /// библиотеки производителя).
    pub fn classify<T>(
        result: &crate::Result<T>,
        is_link_failure: impl Fn(&OpenKkmError) -> bool,
    ) -> Self {
        match result {
            Ok(_) => Self::Ready,
            Err(e) if is_link_failure(e) => Self::NoLink,
            Err(OpenKkmError::FiscalDevice { .. }) => Self::AnsweredWithError,
            Err(_) => Self::Unknown,
        }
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
/// сообщает, можно ли сделать ещё одну проверку связи (не дольше [`Self::probe_limit`]);
/// её исход передаётся в [`Self::observe`] или [`Self::record`].
pub struct RebootWaiter {
    schedule: RebootSchedule,
    start: Instant,
    deadline: Instant,
    early_done: bool,
    last_was_early: bool,
    made: u32,
    gap: bool,
    last: Option<Probe>,
    last_error: Option<String>,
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
            last: None,
            last_error: None,
        }
    }

    fn at(&self, offset: Duration) -> Instant {
        self.start
            .checked_add(offset)
            .unwrap_or(self.deadline)
            .min(self.deadline)
    }

    /// Пауза перед очередной проверкой. `false` — попытки исчерпаны или срок истёк (в том
    /// числе во время предыдущей, долгой проверки): тогда проверка не делается.
    pub async fn next_attempt(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            return false;
        }
        let mut target = None;
        if !self.early_done {
            self.early_done = true;
            if let Some(early) = self
                .schedule
                .early_probe
                .filter(|e| *e < self.schedule.initial_wait)
            {
                self.last_was_early = true;
                target = Some(self.at(early));
            }
        }
        let target = match target {
            Some(t) => t,
            None => {
                self.last_was_early = false;
                if self.made >= self.schedule.attempts {
                    return false;
                }
                let t = if self.made == 0 {
                    self.at(self.schedule.initial_wait)
                } else {
                    Instant::now()
                        .checked_add(self.schedule.interval)
                        .unwrap_or(self.deadline)
                        .min(self.deadline)
                };
                self.made += 1;
                t
            }
        };
        tokio::time::sleep_until(target).await;
        Instant::now() < self.deadline
    }

    /// Время до конца ожидания.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Предел времени одной проверки: `per_probe`, но не больше оставшегося срока.
    pub fn probe_limit(&self, per_probe: Duration) -> Duration {
        per_probe.min(self.remaining())
    }

    /// Проверка `probe` с пределом [`Self::probe_limit`]: не уложилась — сбой связи
    /// ([`OpenKkmError::Timeout`]).
    pub async fn bounded<T>(
        &self,
        per_probe: Duration,
        probe: impl std::future::Future<Output = crate::Result<T>>,
    ) -> crate::Result<T> {
        let limit = self.probe_limit(per_probe);
        tokio::time::timeout(limit, probe)
            .await
            .unwrap_or_else(|_| {
                Err(OpenKkmError::Timeout {
                    timeout_ms: limit.as_millis() as u64,
                    context: "проверка связи с ККТ после перезагрузки".into(),
                })
            })
    }

    /// Исход проверки по её результату (см. [`Probe::classify`]); текст ошибки ответа ККТ
    /// запоминается для итоговой ошибки [`Self::expired_error`].
    pub fn observe<T>(
        &mut self,
        result: &crate::Result<T>,
        is_link_failure: impl Fn(&OpenKkmError) -> bool,
    ) -> Option<RebootVerdict> {
        let probe = Probe::classify(result, is_link_failure);
        if let (Probe::AnsweredWithError, Err(e)) = (probe, result) {
            self.last_error = Some(e.to_string());
        }
        self.record(probe)
    }

    /// Исход проверки связи. `Some` — ожидание закончено: [`RebootVerdict::Back`], если
    /// перерыв связи уже был и ККТ ответила нормальным состоянием; [`RebootVerdict::NoGap`],
    /// если ККТ ответила (нормально или кодом ошибки) и на раннюю проверку, и на попытку по
    /// графику. `None` — ждать дальше: сбой связи (перерыв), ответ только на раннюю проверку
    /// (перезагрузка могла ещё не начаться) или ответ с кодом ошибки после перерыва (ККТ
    /// загружается).
    pub fn record(&mut self, probe: Probe) -> Option<RebootVerdict> {
        if probe == Probe::Unknown {
            return None;
        }
        self.last = Some(probe);
        match probe {
            Probe::NoLink => {
                self.gap = true;
                None
            }
            Probe::Ready if self.gap => Some(RebootVerdict::Back),
            Probe::AnsweredWithError if self.gap => None,
            _ if self.last_was_early => None,
            _ => Some(RebootVerdict::NoGap),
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

    /// Ошибка, когда срок или попытки кончились без итога. По последней проверке: сбоя
    /// связи или проверок не было — «не ответила»; ККТ ответила кодом ошибки после перерыва —
    /// «отвечает с ошибкой»; ККТ отвечала без перерыва — «перезагрузка не подтверждена»
    /// (`no_gap_note` — уточнение драйвера).
    pub fn expired_error(&self, device: &str, no_gap_note: &str) -> OpenKkmError {
        let waited = self.elapsed();
        match self.last {
            None | Some(Probe::NoLink | Probe::Unknown) => not_back_error(device, waited),
            Some(Probe::AnsweredWithError) if self.gap => answers_with_error(
                device,
                waited,
                self.last_error
                    .as_deref()
                    .unwrap_or("код ошибки не получен"),
            ),
            Some(_) => no_gap_error(device, waited, no_gap_note),
        }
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

/// После перерыва связи ККТ снова отвечает, но кодом ошибки, а не нормальным состоянием.
pub fn answers_with_error(device: &str, waited: Duration, error: &str) -> OpenKkmError {
    OpenKkmError::DeviceInactive(format!(
        "{device}: после команды перезагрузки был перерыв связи, ККТ снова отвечает, но с \
         ошибкой ({error}) — нормального состояния за {} с не получено, возможно, ККТ ещё \
         загружается. Не повторяйте RestartKKT сразу: подождите 1–2 минуты и выполните \
         GetDataKKT. Если ошибка сохраняется — {MANUAL_REBOOT_STEPS}",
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

    fn fiscal() -> crate::Result<()> {
        Err(OpenKkmError::FiscalDevice {
            code: 0x50,
            message: "Идёт печать".into(),
        })
    }

    fn timeout() -> crate::Result<()> {
        Err(OpenKkmError::Timeout {
            timeout_ms: 3000,
            context: "нет ответа".into(),
        })
    }

    #[test]
    fn vendor_schedule_fits_into_sixty_seconds() {
        let s = RebootSchedule::VENDOR;
        let worst = s.initial_wait + s.interval * (s.attempts - 1);
        assert_eq!(worst, Duration::from_secs(60));
        assert_eq!(s.max_total, Duration::from_secs(60));
        assert!(s.early_probe.is_some_and(|e| e < s.initial_wait));
    }

    #[test]
    fn probe_classification_separates_link_failure_from_device_error() {
        let link = OpenKkmError::is_link_failure;
        assert_eq!(Probe::classify(&Ok(()), link), Probe::Ready);
        assert_eq!(Probe::classify(&timeout(), link), Probe::NoLink);
        assert_eq!(
            Probe::classify(&fiscal(), link),
            Probe::AnsweredWithError,
            "ККТ ответила кодом ошибки — она на связи"
        );
        let transport: crate::Result<()> = Err(OpenKkmError::Transport {
            endpoint: "COM3".into(),
            message: "порт не найден".into(),
        });
        assert_eq!(Probe::classify(&transport, link), Probe::NoLink);
        let busy: crate::Result<()> = Err(OpenKkmError::InvalidRequest("занято".into()));
        assert_eq!(Probe::classify(&busy, link), Probe::Unknown);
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
            assert_eq!(w.record(Probe::NoLink), None);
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
        assert_eq!(
            w.record(Probe::Ready),
            None,
            "ответ на раннюю проверку — ждать дальше"
        );
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::Ready), Some(RebootVerdict::NoGap));

        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::NoLink), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::Ready), Some(RebootVerdict::Back));

        // Ранняя проверка прошла, затем перерыв и ответ — тоже подтверждение.
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::Ready), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::NoLink), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::Ready), Some(RebootVerdict::Back));
    }

    /// Ревью: ответ ККТ с кодом ошибки — не перерыв связи. Ошибка, затем нормальный ответ —
    /// «не подтверждена», а не «перезагружена». Сбой связи, затем нормальный ответ —
    /// «перезагружена».
    #[tokio::test(start_paused = true)]
    async fn device_error_answer_is_not_a_gap() {
        let link = OpenKkmError::is_link_failure;
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&fiscal(), link), None);
        assert!(!w.gap_seen());
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&Ok(()), link), Some(RebootVerdict::NoGap));

        // Ошибка и на раннюю проверку, и на попытку по графику — ККТ на связи.
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&fiscal(), link), None);
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&fiscal(), link), Some(RebootVerdict::NoGap));

        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(60));
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&timeout(), link), None);
        assert!(w.gap_seen());
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&Ok(()), link), Some(RebootVerdict::Back));
    }

    /// После перерыва ККТ отвечает только кодом ошибки: возврат не подтверждён, ожидание
    /// идёт до срока, итог — «отвечает с ошибкой» с текстом ошибки ККТ.
    #[tokio::test(start_paused = true)]
    async fn error_answers_after_gap_wait_until_deadline() {
        let link = OpenKkmError::is_link_failure;
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(30));
        assert!(w.next_attempt().await);
        assert_eq!(w.observe(&timeout(), link), None);
        while w.next_attempt().await {
            assert_eq!(w.observe(&fiscal(), link), None);
        }
        let e = w.expired_error("Штрих-М", "");
        assert!(
            matches!(&e, OpenKkmError::DeviceInactive(m)
                if m.contains("снова отвечает, но с ошибкой") && m.contains("Идёт печать")
                    && m.contains("30 с") && m.contains("кнопкой питания")),
            "{e:?}"
        );
    }

    /// Ревью: долгая ранняя проверка исчерпала срок — попытка по графику не делается,
    /// итог — «не ответила за N с».
    #[tokio::test(start_paused = true)]
    async fn slow_early_probe_exhausting_budget_stops_attempts() {
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(8));
        assert!(w.next_attempt().await);
        assert_eq!(w.elapsed(), Duration::from_secs(3));
        // Проверка висит дольше оставшегося срока и обрывается по нему.
        let res: crate::Result<()> = w
            .bounded(Duration::from_secs(30), std::future::pending())
            .await;
        assert!(matches!(res, Err(OpenKkmError::Timeout { .. })), "{res:?}");
        assert_eq!(
            w.elapsed(),
            Duration::from_secs(8),
            "проверка ограничена сроком"
        );
        assert_eq!(w.observe(&res, OpenKkmError::is_link_failure), None);
        assert!(!w.next_attempt().await, "срок истёк — попыток больше нет");
        assert_eq!(w.elapsed(), Duration::from_secs(8));
        let e = w.expired_error("АТОЛ", "").to_string();
        assert!(e.contains("не ответила за 8 с"), "{e}");
    }

    /// Предел проверки — меньшее из её тайм-аута и оставшегося срока.
    #[tokio::test(start_paused = true)]
    async fn probe_limit_is_bounded_by_remaining_budget() {
        let w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(12));
        assert_eq!(
            w.probe_limit(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(
            w.probe_limit(Duration::from_secs(5)),
            Duration::from_secs(2)
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(w.probe_limit(Duration::from_secs(5)), Duration::ZERO);
    }

    /// Ранняя проверка прошла, а срок кончился до попытки по графику: ККТ на связи —
    /// «не подтверждена», а не «не ответила».
    #[tokio::test(start_paused = true)]
    async fn answered_early_then_expired_is_not_confirmed() {
        let mut w = RebootWaiter::new(RebootSchedule::VENDOR, Duration::from_secs(5));
        assert!(w.next_attempt().await);
        assert_eq!(w.record(Probe::Ready), None);
        assert!(!w.next_attempt().await);
        let e = w.expired_error("АТОЛ", "");
        assert!(matches!(e, OpenKkmError::NotConfirmed(_)), "{e:?}");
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
