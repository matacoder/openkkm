//! Pure-Rust fiscal driver for Shtrih-M / Retail-01F / Elves-MF / Yarus (FFD 1.2).
//!
//! Works over Serial (USB-COM / RS-232) and TCP/IP without any external proprietary DLLs.

pub mod protocol;

use async_trait::async_trait;
use chrono::{NaiveDate, NaiveDateTime, Utc};
use openkkm_core::api::{CommandRequest, CommandResponse, KktInfo, RegisterItem, UnitListItem};
use openkkm_core::config::{DeviceConfig, ShtrihDeviceSettings};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::marking::extract_unified_marking_code;
use openkkm_core::marking_check::{self, CheckOutcome};
use openkkm_core::reboot::{
    self, RebootSchedule, RebootVerdict, RebootWaiter, MANUAL_REBOOT_STEPS,
};
use openkkm_core::tlv::{encode_tlv_list, tags, TlvField};
use openkkm_core::{OpenKkmError, Result};
use openkkm_transport::ByteTransport;
use protocol::{decode_cp1251, describe_shtrih_error, encode_cp1251_fixed, exchange_command};
use std::time::Duration;

/// Maximum Shtrih-M frame payload (`LEN` is one byte).
const MAX_FRAME_PAYLOAD: usize = 255;
/// Maximum value of a 5-byte little-endian money field (kopecks).
const U40_MAX: u64 = 0xFF_FFFF_FFFF;
/// Maximum value of a 6-byte little-endian quantity field (millionths).
const U48_MAX: u64 = 0xFFFF_FFFF_FFFF;

/// `0x10` Короткий запрос состояния ККТ.
const CMD_SHORT_STATUS: u8 = protocol::CMD_SHORT_STATUS;
/// `0xFE 0xF3` Сервисная команда «перезагрузка» (`ServiceCommand.CODE_REBOOT` официального
/// драйвера производителя): код функции `F3` и 4 байта параметра, равные 0. ККТ не отвечает.
/// Команда `0xFE 0xED` (перезагрузка в режим загрузчика DFU) не используется.
const CMD_REBOOT: [u8; 6] = [0xFE, 0xF3, 0x00, 0x00, 0x00, 0x00];
/// Тайм-аут обмена при отправке команды перезагрузки.
const REBOOT_IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Тайм-аут запроса состояния при ожидании связи после перезагрузки.
const REBOOT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Почему ККТ нельзя перезагружать в режиме `mode` / подрежиме `submode` (ответ `0x10`).
///
/// Протокол ККТ Штрих-М, режимы ККТ (младший полубайт): 1 — выдача данных; 8 — открытый
/// документ; 10 — тестовый прогон; 11 — печать полного фискального отчёта; 12 — печать
/// отчёта ЭКЛЗ/ФН; 13–15 — работа с фискальным подкладным документом. Подрежимы: 3 — ожидание
/// команды продолжения печати; 4, 5 — фаза печати. В этих состояниях перезагрузка прервала бы
/// документ или печать.
fn reboot_blocker(mode: u8, submode: u8) -> Option<&'static str> {
    match (mode & 0x0F, submode) {
        (8, _) => Some("открыт документ (чек)"),
        (13..=15, _) => Some("идёт работа с подкладным документом"),
        (10..=12, _) => Some("идёт печать отчёта"),
        (1, _) => Some("идёт выдача данных"),
        (_, 3) => Some("ККТ ожидает продолжения печати"),
        (_, 4 | 5) => Some("идёт печать"),
        _ => None,
    }
}

/// `0x8D` Открыть чек.
const CMD_OPEN_RECEIPT: u8 = 0x8D;
/// `0x88` Аннулирование чека.
const CMD_CANCEL_RECEIPT: u8 = 0x88;
/// `0xFF 0x0C` Передать произвольную TLV-структуру (реквизит чека).
const CMD_SEND_TLV: [u8; 2] = [0xFF, 0x0C];
/// `0xFF 0x4D` Передать TLV-структуру, привязанную к последней операции (реквизит позиции).
const CMD_SEND_TLV_OPERATION: [u8; 2] = [0xFF, 0x4D];
/// `0xFF 0x46` Операция V2 (ФФД 1.2).
const CMD_OPERATION_V2: [u8; 2] = [0xFF, 0x46];
/// `0xFF 0x45` Закрытие чека расширенное V2.
const CMD_CLOSE_RECEIPT: [u8; 2] = [0xFF, 0x45];
/// `0xFF 0x61` Проверка маркированного товара (передача КМ в ФН для проверки).
const CMD_CHECK_MARKING: [u8; 2] = [0xFF, 0x61];
/// `0xFF 0x69` Принять или отвергнуть КМ.
const CMD_ACCEPT_MARKING: [u8; 2] = [0xFF, 0x69];
/// `0xFF 0x67` Привязка маркированного товара к позиции.
const CMD_BIND_MARKING: [u8; 2] = [0xFF, 0x67];
/// Manufacturer timeout for marking commands `0xFF 0x61` / `0xFF 0x67`.
const MARKING_TIMEOUT: Duration = Duration::from_secs(40);

/// Marking code commands of one position (FFD 1.2, FN-M).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MarkingPlan {
    /// `0xFF 0x61` — проверка КМ (планируемый статус 2003, режим обработки 2102).
    check: Vec<u8>,
    /// `0xFF 0x69` — принять КМ.
    accept: Vec<u8>,
    /// `0xFF 0x67` — привязка КМ к позиции (после `0xFF 0x46`).
    bind: Vec<u8>,
    accept_on_bad: bool,
}

/// One fiscal position prepared (and validated) before the receipt is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PositionPlan {
    marking: Option<MarkingPlan>,
    /// `0xFF 0x46` operation command.
    operation: Vec<u8>,
    /// Position-bound TLV commands (`0xFF 0x4D`) sent right after the operation.
    after: Vec<Vec<u8>>,
}

/// Whole receipt prepared before any command reaches the KKT.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceiptPlan {
    is_correction: bool,
    open: Vec<u8>,
    receipt_tlv: Vec<Vec<u8>>,
    positions: Vec<PositionPlan>,
    close: Vec<u8>,
}

/// Map OpenKKM `TypeCheck` to (`0x8D` document type, `0xFF 0x46` operation type).
///
/// `0x8D`: 0 — продажа (приход), 1 — покупка (расход), 2 — возврат продажи, 3 — возврат покупки.
/// `0xFF 0x46`: 1 — приход, 2 — возврат прихода, 3 — расход, 4 — возврат расхода.
fn operation_types(type_check: i32) -> Result<(u8, u8)> {
    match type_check {
        0 | 2 => Ok((0, 1)),   // приход / коррекция прихода
        1 | 3 => Ok((2, 2)),   // возврат прихода / коррекция возврата прихода
        10 | 12 => Ok((1, 3)), // расход / коррекция расхода
        11 | 13 => Ok((3, 4)), // возврат расхода / коррекция возврата расхода
        other => Err(OpenKkmError::InvalidRequest(format!(
            "Неизвестный тип чека TypeCheck={other}"
        ))),
    }
}

fn is_correction_type(type_check: i32) -> bool {
    matches!(type_check, 2 | 3 | 12 | 13)
}

/// Convert rubles to kopecks without binary floating point drift.
///
/// The value is first rounded to millionths of a ruble, so products like `0.3 * 0.95`
/// (`0.284999…` in `f64`) become exactly `0.285` and then round half-up to 29 kopecks.
fn kopecks(value: f64, what: &str) -> Result<u64> {
    if !value.is_finite() {
        return Err(OpenKkmError::InvalidRequest(format!(
            "{what}: некорректное числовое значение"
        )));
    }
    if value < 0.0 {
        return Err(OpenKkmError::InvalidRequest(format!(
            "{what}: отрицательная сумма {value} недопустима"
        )));
    }
    let micro = (value * 1_000_000.0).round();
    if micro >= 1e20 {
        return Err(OpenKkmError::InvalidRequest(format!(
            "{what}: сумма {value} слишком велика"
        )));
    }
    let kop = (micro as u128 + 5_000) / 10_000;
    u64::try_from(kop)
        .ok()
        .filter(|&k| k <= U40_MAX)
        .ok_or_else(|| {
            OpenKkmError::InvalidRequest(format!("{what}: сумма {value} слишком велика"))
        })
}

fn opt_kopecks(value: Option<f64>, what: &str) -> Result<u64> {
    value.map_or(Ok(0), |v| kopecks(v, what))
}

fn push_le_u40(buf: &mut Vec<u8>, val: u64) {
    let bytes = val.to_le_bytes();
    buf.extend_from_slice(&bytes[..5]);
}

fn push_le_u48(buf: &mut Vec<u8>, val: u64) {
    let bytes = val.to_le_bytes();
    buf.extend_from_slice(&bytes[..6]);
}

/// Map OpenKKM VAT rate code to the Shtrih-M tax number of `0xFF 0x46`.
///
/// Numbering of the manufacturer driver (`Tax1`): 1 — 20%, 2 — 10%, 3 — 0%, 4 — без НДС,
/// 5 — 20/120, 6 — 10/110; 7..12 — ставки 2025–2026. It differs from the tag 1199 values.
fn map_tax_code(tax: Option<i32>) -> Result<u8> {
    match tax.unwrap_or(-1) {
        18 | 20 => Ok(1),   // НДС 20%
        10 => Ok(2),        // НДС 10%
        0 => Ok(3),         // НДС 0%
        -1 => Ok(4),        // Без НДС
        118 | 120 => Ok(5), // НДС 20/120
        110 => Ok(6),       // НДС 10/110
        5 => Ok(7),         // НДС 5%
        7 => Ok(8),         // НДС 7%
        105 => Ok(9),       // НДС 5/105
        107 => Ok(10),      // НДС 7/107
        22 => Ok(11),       // НДС 22%
        122 => Ok(12),      // НДС 22/122
        other => Err(OpenKkmError::InvalidRequest(format!(
            "Неизвестная ставка НДС {other}"
        ))),
    }
}

/// Encode a text requisite for the FN TLV structure (CP866, as required for FN TLV data).
fn text_tlv(tag: u16, text: &str) -> TlvField {
    TlvField::cp866(tag, text.trim())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// «Сведения обо всех оплатах по чеку безналичными» (тег 1234, приказ ФНС ЕД-7-20/236@,
/// таблицы 11.3 и 11.4): по одному тегу 1235 (1082, 1236, 1237, 1238) на каждую оплату.
/// Тег 1237 в составе 1235 обязателен, а 1234 — сведения обо **всех** оплатах, поэтому
/// контейнер формируется, только если у каждой записи есть идентификатор и сумма записей
/// равна тегу 1081 ([`openkkm_core::digital_ruble::device_details`]); иначе `None` — тег
/// 1234 необязателен и не передаётся, сумма остаётся в теге 1081 (см. `docs/STANDARDS.md`).
fn non_cash_payments_stlv(request: &CommandRequest) -> Result<Option<TlvField>> {
    let Some(list) = openkkm_core::digital_ruble::device_details(request) else {
        return Ok(None);
    };
    let mut records = Vec::new();
    for (i, p) in list.into_iter().enumerate() {
        let n = i + 1;
        let sum = kopecks(p.sum, &format!("NonCashPayments[{n}].Sum"))?;
        let Some(id) = non_empty(p.id.as_deref()) else {
            return Ok(None);
        };
        let mut children = vec![
            TlvField::vln(tags::NON_CASH_PAYMENT_SUM, sum),
            TlvField::u8(tags::NON_CASH_PAYMENT_METHOD, p.method),
            text_tlv(tags::NON_CASH_PAYMENT_ID, id),
        ];
        if let Some(info) = non_empty(p.additional_info.as_deref()) {
            children.push(text_tlv(tags::NON_CASH_PAYMENT_ADDITIONAL, info));
        }
        records.push(TlvField::stlv(tags::NON_CASH_PAYMENT_STLV, &children)?);
    }
    TlvField::stlv(tags::NON_CASH_PAYMENTS_STLV, &records).map(Some)
}

/// Build a TLV transfer command (`0xFF 0x0C` / `0xFF 0x4D`) and check the frame limit.
fn tlv_command(code: [u8; 2], password: [u8; 4], field: &TlvField) -> Result<Vec<u8>> {
    let encoded = encode_tlv_list(std::slice::from_ref(field))?;
    let header = code.len() + password.len();
    if header + encoded.len() > MAX_FRAME_PAYLOAD {
        return Err(OpenKkmError::InvalidRequest(format!(
            "Реквизит {}: длина значения {} байт превышает допустимые {} байт для одной команды Штрих-М",
            field.tag,
            field.value.len(),
            MAX_FRAME_PAYLOAD - header - 4
        )));
    }
    let mut cmd = Vec::with_capacity(header + encoded.len());
    cmd.extend_from_slice(&code);
    cmd.extend_from_slice(&password);
    cmd.extend_from_slice(&encoded);
    Ok(cmd)
}

/// Parse the correction base date (tag 1178) into unixtime (00:00 UTC of that date).
fn parse_correction_date(raw: &str) -> Result<u32> {
    let s = raw.trim();
    let date = ["%Y-%m-%d", "%d.%m.%Y"]
        .iter()
        .find_map(|f| NaiveDate::parse_from_str(s, f).ok())
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%d.%m.%Y %H:%M:%S"]
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
                .map(|dt| dt.date())
        })
        .or_else(|| chrono::DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.date_naive()))
        .ok_or_else(|| {
            OpenKkmError::InvalidRequest(format!(
                "CorrectionBaseDate: не удалось разобрать дату «{s}» (ожидается ГГГГ-ММ-ДД или ДД.ММ.ГГГГ)"
            ))
        })?;
    let ts = date
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or(-1);
    u32::try_from(ts).map_err(|_| {
        OpenKkmError::InvalidRequest(format!(
            "CorrectionBaseDate: дата «{s}» вне допустимого диапазона"
        ))
    })
}

pub struct ShtrihDriver {
    config: DeviceConfig,
    settings: ShtrihDeviceSettings,
    transport: Box<dyn ByteTransport>,
    cached_info: KktInfo,
    model_name: String,
    /// График ожидания связи после перезагрузки ККТ (`RestartKKT`).
    reboot_schedule: RebootSchedule,
}

/// Planned marked item status (tag 2003): 1/2 — штучный/мерный реализован, 3/4 — возвращён.
fn planned_marking_status(type_check: i32, measured: bool) -> u8 {
    let is_return = matches!(type_check, 1 | 3 | 11 | 13);
    match (is_return, measured) {
        (false, false) => 1,
        (false, true) => 2,
        (true, false) => 3,
        (true, true) => 4,
    }
}

/// Позиция без AcceptOnBad не регистрируется, если результат проверки КМ (тег 2106) по
/// таблице 111 приказа ФНС России № ЕД-7-20/662@ отрицателен («[М-]»). «[М]» (проверка
/// не выполнена или нет ответа ОИСМ) продажу не блокирует. Для значения вне таблицы
/// вывода о результате нет; оно блокирует продажу, только если по битам таблицы 110
/// проверка выполнена с отрицательным результатом (как до введения таблицы 111).
fn marking_result_is_bad(result_2106: u8) -> bool {
    match marking_check::check_outcome(result_2106) {
        CheckOutcome::Negative => true,
        CheckOutcome::Unknown => {
            let fn_checked = result_2106 & 0x01 != 0;
            let fn_ok = result_2106 & 0x02 != 0;
            let oism_checked = result_2106 & 0x04 != 0;
            let oism_ok = result_2106 & 0x08 != 0;
            (fn_checked && !fn_ok) || (oism_checked && !oism_ok)
        }
        CheckOutcome::Positive | CheckOutcome::NotChecked => false,
    }
}

impl ShtrihDriver {
    pub fn new(config: DeviceConfig, transport: Box<dyn ByteTransport>) -> Self {
        let settings = config.shtrih.clone().unwrap_or_default();
        Self {
            config,
            settings,
            transport,
            cached_info: KktInfo {
                ffd_version: "1.2".to_string(),
                ffd_version_fn: "1.2".to_string(),
                ffd_version_kkt: "1.2".to_string(),
                ..Default::default()
            },
            model_name: "Штрих-М / Ритейл-01Ф".to_string(),
            reboot_schedule: RebootSchedule::VENDOR,
        }
    }

    fn pwd_le(&self) -> [u8; 4] {
        self.settings.operator_password.to_le_bytes()
    }

    fn admin_pwd_le(&self) -> [u8; 4] {
        self.settings.admin_password.to_le_bytes()
    }

    /// Execute a single-byte or two-byte (`0xFF <subcmd>`) Shtrih-M command and verify status byte == 0.
    async fn run_cmd(&mut self, payload: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        self.transport.ensure_connected(3).await?;
        let resp = exchange_command(self.transport.as_mut(), payload, timeout).await?;
        // Неполный кадр (нет байта ошибки или успешный ответ короче минимального для команды):
        // исход команды неизвестен — она могла выполниться (например, чек закрыт).
        let incomplete = || {
            OpenKkmError::Indeterminate(format!(
                "ККТ Штрих-М: неполный ответ на команду {} ({} байт, ожидалось не меньше {}); \
                 команда могла быть выполнена. Не повторяйте операцию до проверки состояния ККТ",
                protocol::command_code(payload)
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<String>(),
                resp.len(),
                protocol::min_success_len(payload)
            ))
        };
        let Some(err_code) = protocol::response_error_code(payload, &resp) else {
            return Err(incomplete());
        };
        if err_code == 0 && resp.len() < protocol::min_success_len(payload) {
            return Err(incomplete());
        }
        if err_code != 0 {
            return Err(OpenKkmError::FiscalDevice {
                code: i32::from(err_code),
                message: format!(
                    "Штрих-М (0x{err_code:02X}): {}",
                    describe_shtrih_error(err_code)
                ),
            });
        }
        Ok(resp)
    }

    /// Короткий запрос состояния ККТ (`0x10`) и разбор режима и флагов.
    ///
    /// Протокол ККТ Штрих-М: ответ `10h` — 16 (или 17) байт: код команды, код ошибки, номер
    /// оператора (1), флаги ККТ (2, LE), режим ККТ (1), подрежим ККТ (1), …
    /// Режим ККТ — младший полубайт: 2 — смена открыта, 24 часа не кончились; 3 — смена
    /// открыта, 24 часа кончились; 4 — смена закрыта (Приложение 1).
    /// Если режим не получен или не определяет состояние смены, `session_state` = 0
    /// («неизвестно»): прежнее значение не сохраняется.
    async fn refresh_short_status(&mut self, timeout: Duration) -> Result<()> {
        self.read_short_status(timeout).await?;
        // Also query device type name (`0xFC`) best-effort
        if let Ok(dt) = self.run_cmd(&[0xFC], Duration::from_secs(2)).await {
            if dt.len() > 7 {
                let name = decode_cp1251(&dt[7..]);
                if !name.is_empty() {
                    self.model_name = name;
                }
            }
        }
        Ok(())
    }

    /// Только короткий запрос состояния (`0x10`), без дополнительных запросов: им
    /// проверяется связь после перезагрузки, где лишний запрос мог бы исказить итог.
    async fn read_short_status(&mut self, timeout: Duration) -> Result<()> {
        // Пока состояние не подтверждено ответом ККТ, оно неизвестно.
        self.cached_info.session_state = 0;
        let mut cmd = Vec::with_capacity(5);
        cmd.push(CMD_SHORT_STATUS);
        cmd.extend_from_slice(&self.pwd_le());
        // `run_cmd` отклоняет ответ короче `min_success_len` (16 байт для `0x10`).
        let resp = self.run_cmd(&cmd, timeout).await?;

        self.cached_info.session_state = match resp.get(5).map(|m| m & 0x0F) {
            Some(2) => 2,
            Some(3) => 3,
            Some(4) => 1,
            _ => 0,
        };
        // Флаги ККТ, бит 1 — рулон чековой ленты, бит 7 — оптический датчик чековой ленты
        // (0 — бумаги нет). Бумаги нет, когда оба признака сброшены.
        if let Some(&flags_lo) = resp.get(3) {
            self.cached_info.paper_over = (flags_lo & 0x02) == 0 && (flags_lo & 0x80) == 0;
        }
        self.cached_info.fn_is_fiscal = true;
        Ok(())
    }

    /// Перезагрузка ККТ (`RestartKKT`) сервисной командой `FE F3`.
    ///
    /// Перед командой читается состояние (`0x10`): открыт документ, идёт печать или состояние
    /// не прочитано — перезагрузка не выполняется. Закрытая смена не требуется: перезагрузка
    /// смену не закрывает. Кадр отправляется без ожидания ответа, порт закрывается. Сбой
    /// ENQ/NAK или записи кадра — ошибка без ожидания связи. После записанного кадра — ранняя
    /// проверка через 3 с и восстановление связи по графику производителя (10 с, далее каждые
    /// 5 с) в пределах тайм-аута команды; «перезагружена» — только если был перерыв связи
    /// (см. [`openkkm_core::reboot`]). Команда перезагрузки не повторяется.
    async fn restart_kkt(&mut self, timeout: Duration) -> Result<String> {
        let mut cmd = Vec::with_capacity(5);
        cmd.push(CMD_SHORT_STATUS);
        cmd.extend_from_slice(&self.pwd_le());
        let status = self
            .run_cmd(&cmd, REBOOT_PROBE_TIMEOUT)
            .await
            .map_err(|e| {
                OpenKkmError::DeviceInactive(format!(
                "Штрих-М: не удалось прочитать состояние ККТ ({e}) — перезагрузка не выполнялась. \
                 Проверьте связь с ККТ и повторите. Если ККТ не отвечает — {MANUAL_REBOOT_STEPS}"
            ))
            })?;
        let mode = status.get(5).copied().unwrap_or(0);
        let submode = status.get(6).copied().unwrap_or(0);
        if let Some(reason) = reboot_blocker(mode, submode) {
            return Err(OpenKkmError::InvalidRequest(format!(
                "Штрих-М: {reason} (режим {}, подрежим {submode}) — перезагрузка не выполнялась. \
                 Завершите или отмените документ, дождитесь окончания печати и повторите RestartKKT",
                mode & 0x0F
            )));
        }

        let sent =
            protocol::send_without_reply(self.transport.as_mut(), &CMD_REBOOT, REBOOT_IO_TIMEOUT)
                .await;
        // ККТ уходит в перезагрузку: соединение закрывается в любом случае.
        self.transport.disconnect().await;
        self.cached_info.session_state = 0;
        // Ожидание связи начинается только после полностью записанного кадра. Сбой ENQ/NAK до
        // кадра или сбой записи самого кадра — ошибка без ожидания: команда до ККТ, скорее
        // всего, не дошла, и рабочая ККТ ответила бы на опрос, дав ложное «перезагружена».
        if let Err(e) = sent {
            let what = if matches!(e, OpenKkmError::Indeterminate(_)) {
                "кадр команды перезагрузки не записан в порт полностью"
            } else {
                "ККТ не приняла команду перезагрузки"
            };
            return Err(OpenKkmError::DeviceInactive(format!(
                "Штрих-М: {what} ({e}) — команда перезагрузки не отправлена, ожидание связи не \
                 выполнялось. Проверьте кабель USB/COM или сеть и выполните GetDataKKT: если ККТ \
                 отвечает, повторите RestartKKT; если не отвечает — {MANUAL_REBOOT_STEPS}"
            )));
        }
        tracing::warn!("Штрих-М: ККТ отправлена на перезагрузку, ожидание связи");

        // Перерыв связи — только сбой связи: порт не открылся или пропал, тайм-аут, нет ответа
        // на ENQ, NAK, искажённый или неполный кадр. Ответ ККТ с кодом ошибки (байт ошибки в
        // ответе на `0x10`) — ККТ на связи, перерывом не считается. Каждая проверка, включая
        // открытие порта, ограничена оставшимся сроком.
        let mut waiter = RebootWaiter::new(self.reboot_schedule, timeout);
        while waiter.next_attempt().await {
            let limit = waiter.probe_limit(REBOOT_PROBE_TIMEOUT);
            let probe = waiter
                .bounded(limit, async {
                    self.transport.ensure_connected(1).await?;
                    self.read_short_status(limit).await
                })
                .await;
            if probe.is_err() {
                self.transport.disconnect().await;
            }
            match waiter.observe(&probe, OpenKkmError::is_link_failure) {
                Some(RebootVerdict::Back) => {
                    return Ok(reboot::back_message("Штрих-М", waiter.elapsed()));
                }
                Some(RebootVerdict::NoGap) => {
                    tracing::warn!("Штрих-М: после команды перезагрузки перерыва связи не было");
                    return Err(reboot::no_gap_error("Штрих-М", waiter.elapsed(), ""));
                }
                None => {}
            }
        }
        Err(waiter.expired_error("Штрих-М", ""))
    }

    async fn query_ofd_status(&mut self, timeout: Duration) -> Result<()> {
        let mut cmd = vec![0xFF, 0x39]; // FNGetOFDExchangeStatus
        cmd.extend_from_slice(&self.admin_pwd_le());
        let resp = self.run_cmd(&cmd, timeout).await?;
        // Bytes 5..7 = number of queued OFD messages (u16 LE)
        if resp.len() >= 7 {
            let pending = u16::from_le_bytes([resp[5], resp[6]]);
            self.cached_info.ofd_num_error_doc = u64::from(pending);
            self.cached_info.ofd_error = if pending > 0 {
                format!("Не отправлено документов в ОФД: {pending}")
            } else {
                String::new()
            };
        }
        Ok(())
    }

    /// Receipt-level FFD 1.2 requisites sent with `0xFF 0x0C` after the receipt is opened.
    fn build_receipt_tlv(
        &self,
        request: &CommandRequest,
        is_correction: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let pwd = self.admin_pwd_le();
        let mut fields = Vec::new();
        if let Some(addr) = non_empty(request.client_address.as_deref()) {
            fields.push(text_tlv(tags::CLIENT_ADDRESS, addr));
        }
        if let Some(info) = non_empty(request.client_info.as_deref()) {
            fields.push(text_tlv(tags::CLIENT_INFO, info));
        }
        if let Some(inn) = non_empty(request.client_inn.as_deref()) {
            fields.push(text_tlv(tags::CLIENT_INN, inn));
        }
        if let Some(place) = non_empty(request.place_market.as_deref()) {
            fields.push(text_tlv(tags::PLACE_SETTLE, place));
        }
        if request.internet_mode == Some(true) {
            fields.push(TlvField::u8(1125, 1));
        }
        if let Some(tz) = request.time_zone.or(self.settings.timezone_zone) {
            if !(1..=11).contains(&tz) {
                return Err(OpenKkmError::InvalidRequest(format!(
                    "TimeZone: часовая зона {tz} вне диапазона 1..11 (тег 1011)"
                )));
            }
            fields.push(TlvField::u8(1011, tz));
        }
        if let Some(fd_ref) = request.fiscal_doc_number_ref.filter(|&n| n > 0) {
            let fd = u32::try_from(fd_ref).map_err(|_| {
                OpenKkmError::InvalidRequest(format!(
                    "FiscalDocNumberRef: номер {fd_ref} вне допустимого диапазона (тег 2040)"
                ))
            })?;
            fields.push(TlvField::u32(2040, fd));
        }
        // PAY-02: сведения обо всех оплатах безналичными (тег 1234) передаются, когда среди
        // них есть оплата цифровыми рублями (или передача включена в настройках для всех
        // безналичных чеков) и состав полон; иначе — только тег 1081.
        if self.settings.send_non_cash_details
            || openkkm_core::digital_ruble::has_digital_ruble_detail(request)
        {
            if let Some(field) = non_cash_payments_stlv(request)? {
                fields.push(field);
            }
        }
        if is_correction {
            let corr_type = match request.correction_type.unwrap_or(0) {
                0 => 0u8,
                1 => 1u8,
                other => {
                    return Err(OpenKkmError::InvalidRequest(format!(
                        "CorrectionType: недопустимое значение {other} (0 — самостоятельно, 1 — по предписанию)"
                    )))
                }
            };
            fields.push(TlvField::u8(tags::CORRECTION_TYPE, corr_type));
            let date_raw = non_empty(request.correction_base_date.as_deref()).ok_or_else(|| {
                OpenKkmError::InvalidRequest(
                    "Для чека коррекции обязательна дата корректируемого расчёта CorrectionBaseDate (тег 1178)".into(),
                )
            })?;
            let mut base = vec![TlvField::u32(
                tags::CORRECTION_BASE_DATE,
                parse_correction_date(date_raw)?,
            )];
            match non_empty(request.correction_base_number.as_deref()) {
                Some(number) => base.push(text_tlv(tags::CORRECTION_BASE_NUMBER, number)),
                None if corr_type == 1 => {
                    return Err(OpenKkmError::InvalidRequest(
                        "Для чека коррекции по предписанию обязателен номер предписания CorrectionBaseNumber (тег 1179)".into(),
                    ))
                }
                None => {}
            }
            fields.push(TlvField::stlv(tags::CORRECTION_BASE_STLV, &base)?);
        }
        fields
            .iter()
            .map(|f| tlv_command(CMD_SEND_TLV, pwd, f))
            .collect()
    }

    /// Build `0xFF 0x46` (Операция V2).
    #[allow(clippy::too_many_arguments)]
    fn build_operation(
        &self,
        fn_op: u8,
        qty_millionths: u64,
        price: u64,
        amount: u64,
        tax: u8,
        department: u8,
        method: u8,
        object: u8,
        name: &str,
    ) -> Vec<u8> {
        let mut pos = Vec::with_capacity(160);
        pos.extend_from_slice(&CMD_OPERATION_V2);
        pos.extend_from_slice(&self.pwd_le());
        pos.push(fn_op);
        push_le_u48(&mut pos, qty_millionths);
        push_le_u40(&mut pos, price);
        push_le_u40(&mut pos, amount);
        push_le_u40(&mut pos, U40_MAX); // сумма налога рассчитывается ККТ
        pos.push(tax);
        pos.push(department);
        pos.push(method);
        pos.push(object);
        pos.extend_from_slice(&encode_cp1251_fixed(name, 64));
        pos
    }

    fn build_marking(&self, reg: &RegisterItem, type_check: i32) -> Result<Option<MarkingPlan>> {
        let Some(gc) = reg.good_code_data.as_ref() else {
            return Ok(None);
        };
        let Some(code) = extract_unified_marking_code(gc)? else {
            if non_empty(gc.cis.as_deref()).is_some() || non_empty(gc.gtin.as_deref()).is_some() {
                return Err(OpenKkmError::Marking(format!(
                    "Позиция «{}»: для ККТ Штрих-М нужен полный код маркировки (TryBarCode, BarCode или MarkingCodeBase64)",
                    reg.name
                )));
            }
            return Ok(None);
        };
        if reg.package_quantity.unwrap_or(0) > 0 {
            return Err(OpenKkmError::Marking(format!(
                "Позиция «{}»: частичное выбытие маркированного товара (PackageQuantity) драйвером Штрих-М не поддерживается",
                reg.name
            )));
        }
        let km = code.as_bytes();
        let measure = reg.measure_of_quantity.filter(|&m| m != 0);
        let tlv = match measure {
            Some(m) => encode_tlv_list(&[
                TlvField::u8(tags::MEASURE_OF_QUANTITY_2108, m),
                TlvField::fvln(tags::QUANTITY, reg.quantity, 6),
            ])?,
            None => Vec::new(),
        };
        let km_len = u8::try_from(km.len())
            .ok()
            .filter(|_| 2 + 4 + 4 + km.len() + tlv.len() <= MAX_FRAME_PAYLOAD);
        let (Some(km_len), Ok(tlv_len)) = (km_len, u8::try_from(tlv.len())) else {
            return Err(OpenKkmError::Marking(format!(
                "Позиция «{}»: код маркировки длиной {} байт не помещается в команду Штрих-М",
                reg.name,
                km.len()
            )));
        };

        let mut check = Vec::with_capacity(10 + km.len() + tlv.len());
        check.extend_from_slice(&CMD_CHECK_MARKING);
        check.extend_from_slice(&self.pwd_le());
        check.push(planned_marking_status(type_check, measure.is_some())); // тег 2003
        check.push(0); // тег 2102 — режим обработки КМ
        check.push(km_len);
        check.push(tlv_len);
        check.extend_from_slice(km);
        check.extend_from_slice(&tlv);

        let mut accept = Vec::with_capacity(7);
        accept.extend_from_slice(&CMD_ACCEPT_MARKING);
        accept.extend_from_slice(&self.pwd_le());
        accept.push(1); // принять КМ

        let mut bind = Vec::with_capacity(7 + km.len());
        bind.extend_from_slice(&CMD_BIND_MARKING);
        bind.extend_from_slice(&self.pwd_le());
        bind.push(km_len);
        bind.extend_from_slice(km);

        Ok(Some(MarkingPlan {
            check,
            accept,
            bind,
            accept_on_bad: gc.accept_on_bad.unwrap_or(false),
        }))
    }

    /// Position-level requisites sent with `0xFF 0x4D` after `0xFF 0x46`.
    fn build_position_tlv(&self, reg: &RegisterItem) -> Result<Vec<Vec<u8>>> {
        let mut fields = Vec::new();
        if let Some(m) = reg.measure_of_quantity {
            fields.push(TlvField::u8(tags::MEASURE_OF_QUANTITY_2108, m));
        }
        if let Some(sign) = reg.agent_sign {
            let bit = u32::try_from(sign)
                .ok()
                .filter(|&b| b <= 6)
                .ok_or_else(|| {
                    OpenKkmError::InvalidRequest(format!("Неизвестный тип агента: {sign}"))
                })?;
            fields.push(TlvField::u8(tags::AGENT_SIGN, 1u8 << bit));
        }
        if let Some(ad) = reg.agent_data.as_ref() {
            let mut children = Vec::new();
            for (tag, value) in [
                (
                    tags::PAYING_AGENT_OPERATION,
                    ad.paying_agent_operation.as_deref(),
                ),
                (tags::PAYING_AGENT_PHONE, ad.paying_agent_phone.as_deref()),
                (
                    tags::RECEIVE_PAYMENTS_OPERATOR_PHONE,
                    ad.receive_payments_operator_phone.as_deref(),
                ),
                (
                    tags::MONEY_TRANSFER_OPERATOR_PHONE,
                    ad.money_transfer_operator_phone.as_deref(),
                ),
                (
                    tags::MONEY_TRANSFER_OPERATOR_NAME,
                    ad.money_transfer_operator_name.as_deref(),
                ),
                (
                    tags::MONEY_TRANSFER_OPERATOR_ADDRESS,
                    ad.money_transfer_operator_address.as_deref(),
                ),
                (
                    tags::MONEY_TRANSFER_OPERATOR_VATIN,
                    ad.money_transfer_operator_vatin.as_deref(),
                ),
            ] {
                if let Some(v) = non_empty(value) {
                    children.push(text_tlv(tag, v));
                }
            }
            if !children.is_empty() {
                fields.push(TlvField::stlv(tags::AGENT_DATA_STLV, &children)?);
            }
        }
        if let Some(pd) = reg.purveyor_data.as_ref() {
            let mut children = Vec::new();
            if let Some(v) = non_empty(pd.purveyor_phone.as_deref()) {
                children.push(text_tlv(tags::PURVEYOR_PHONE, v));
            }
            if let Some(v) = non_empty(pd.purveyor_name.as_deref()) {
                children.push(text_tlv(tags::PURVEYOR_NAME, v));
            }
            if !children.is_empty() {
                fields.push(TlvField::stlv(tags::PURVEYOR_DATA_STLV, &children)?);
            }
            if let Some(v) = non_empty(pd.purveyor_vatin.as_deref()) {
                fields.push(text_tlv(tags::PURVEYOR_VATIN, v));
            }
        }
        if let Some(v) = non_empty(reg.country_of_origin.as_deref()) {
            fields.push(text_tlv(tags::COUNTRY_OF_ORIGIN, v));
        }
        if let Some(v) = non_empty(reg.customs_declaration.as_deref()) {
            fields.push(text_tlv(tags::CUSTOMS_DECLARATION, v));
        }
        if let Some(excise) = reg.excise_amount {
            fields.push(TlvField::vln(
                tags::EXCISE_AMOUNT,
                kopecks(excise, "Акциз (тег 1229)")?,
            ));
        }
        if let Some(v) = non_empty(reg.additional_attribute.as_deref()) {
            fields.push(text_tlv(tags::ITEM_ADDITIONAL_ATTRIBUTE, v));
        }
        // FFD 1.2 отраслевой реквизит предмета расчёта (1260: 1262/1263/1264/1265)
        if let Some(gc) = reg.good_code_data.as_ref() {
            if let Some(value) = non_empty(gc.industry_props.as_deref()) {
                let industry = TlvField::stlv(
                    tags::INDUSTRY_ITEM_STLV,
                    &[
                        text_tlv(
                            tags::INDUSTRY_FOIV_ID,
                            non_empty(gc.props1262.as_deref()).unwrap_or("030"),
                        ),
                        text_tlv(
                            tags::INDUSTRY_DOC_DATE,
                            non_empty(gc.props1263.as_deref()).unwrap_or("21.11.2023"),
                        ),
                        text_tlv(
                            tags::INDUSTRY_DOC_NUMBER,
                            non_empty(gc.props1264.as_deref()).unwrap_or("1944"),
                        ),
                        text_tlv(tags::INDUSTRY_VALUE, value),
                    ],
                )?;
                fields.push(industry);
            }
        }
        let pwd = self.admin_pwd_le();
        fields
            .iter()
            .map(|f| tlv_command(CMD_SEND_TLV_OPERATION, pwd, f))
            .collect()
    }

    fn build_position(
        &self,
        reg: &RegisterItem,
        type_check: i32,
        fn_op: u8,
    ) -> Result<PositionPlan> {
        let what = |field: &str| format!("Позиция «{}»: {field}", reg.name);
        if !reg.quantity.is_finite() || reg.quantity <= 0.0 {
            return Err(OpenKkmError::InvalidRequest(what(
                "количество должно быть положительным",
            )));
        }
        let qty = (reg.quantity * 1_000_000.0).round();
        if qty < 1.0 || qty > U48_MAX as f64 {
            return Err(OpenKkmError::InvalidRequest(what(
                "недопустимое количество",
            )));
        }
        let price = kopecks(reg.price, &what("цена"))?;
        // Сервер передаёт итоговую сумму позиции с учётом скидки: 0 при цене > 0 — скидка 100%.
        let amount = kopecks(reg.amount, &what("сумма"))?;
        let department = u8::try_from(reg.department.unwrap_or(1).clamp(1, 16)).unwrap_or(1);
        let operation = self.build_operation(
            fn_op,
            qty as u64,
            price,
            amount,
            map_tax_code(reg.tax)?,
            department,
            reg.sign_method_calculation.unwrap_or(4),
            reg.sign_calculation_object.unwrap_or(1),
            &reg.name,
        );
        let mut after = self.build_position_tlv(reg)?;
        let marking = self.build_marking(reg, type_check)?;
        if let Some(m) = marking.as_ref() {
            after.push(m.bind.clone());
        }
        Ok(PositionPlan {
            marking,
            operation,
            after,
        })
    }

    /// Correction receipt without items: one position per non-zero `SumTax*` bucket.
    fn build_correction_positions(
        &self,
        request: &CommandRequest,
        fn_op: u8,
    ) -> Result<Vec<PositionPlan>> {
        let buckets: [(Option<f64>, i32, &str); 14] = [
            (request.sum_tax22, 22, "Коррекция (НДС 22%)"),
            (request.sum_tax20, 20, "Коррекция (НДС 20%)"),
            (request.sum_tax18, 18, "Коррекция (НДС 18%)"),
            (request.sum_tax10, 10, "Коррекция (НДС 10%)"),
            (request.sum_tax7, 7, "Коррекция (НДС 7%)"),
            (request.sum_tax5, 5, "Коррекция (НДС 5%)"),
            (request.sum_tax0, 0, "Коррекция (НДС 0%)"),
            (request.sum_tax_none, -1, "Коррекция (без НДС)"),
            (request.sum_tax122, 122, "Коррекция (НДС 22/122)"),
            (request.sum_tax120, 120, "Коррекция (НДС 20/120)"),
            (request.sum_tax118, 118, "Коррекция (НДС 18/118)"),
            (request.sum_tax110, 110, "Коррекция (НДС 10/110)"),
            (request.sum_tax107, 107, "Коррекция (НДС 7/107)"),
            (request.sum_tax105, 105, "Коррекция (НДС 5/105)"),
        ];
        let mut out = Vec::new();
        for (maybe_sum, tax, label) in buckets {
            let sum = opt_kopecks(maybe_sum, label)?;
            if sum == 0 {
                continue;
            }
            let name = non_empty(request.correction_description.as_deref()).unwrap_or(label);
            out.push(PositionPlan {
                marking: None,
                operation: self.build_operation(
                    fn_op,
                    1_000_000,
                    sum,
                    sum,
                    map_tax_code(Some(tax))?,
                    1,
                    4,
                    1,
                    name,
                ),
                after: Vec::new(),
            });
        }
        if out.is_empty() {
            return Err(OpenKkmError::InvalidRequest(
                "Чек коррекции не содержит ни позиций, ни сумм SumTax*".into(),
            ));
        }
        Ok(out)
    }

    fn build_close(&self, request: &CommandRequest) -> Result<Vec<u8>> {
        let mut elec_total = 0u64;
        for (v, what) in [
            (request.electronic_payment, "ElectronicPayment"),
            (request.cash_less_type1, "CashLessType1"),
            (request.cash_less_type2, "CashLessType2"),
            (request.cash_less_type3, "CashLessType3"),
        ] {
            elec_total = elec_total
                .checked_add(opt_kopecks(v, what)?)
                .filter(|&s| s <= U40_MAX)
                .ok_or_else(|| {
                    OpenKkmError::InvalidRequest("Переполнение суммы безналичной оплаты".into())
                })?;
        }
        let mut close = Vec::with_capacity(182);
        close.extend_from_slice(&CMD_CLOSE_RECEIPT);
        close.extend_from_slice(&self.pwd_le());
        push_le_u40(&mut close, opt_kopecks(request.cash, "Cash")?);
        push_le_u40(&mut close, elec_total);
        for _ in 3..=13 {
            push_le_u40(&mut close, 0); // payment types 3..13
        }
        push_le_u40(
            &mut close,
            opt_kopecks(request.advance_payment, "AdvancePayment")?,
        );
        push_le_u40(&mut close, opt_kopecks(request.credit, "Credit")?);
        push_le_u40(
            &mut close,
            opt_kopecks(request.cash_provision, "CashProvision")?,
        );
        close.push(0); // rounding
        for _ in 0..6 {
            push_le_u40(&mut close, 0); // tax sums auto
        }
        let tax_sys: u8 = match non_empty(request.tax_variant.as_deref()) {
            None => 0,
            Some(s) => match s.parse::<u8>() {
                Ok(bit) if bit <= 5 => 1u8 << bit,
                _ => {
                    return Err(OpenKkmError::InvalidRequest(format!(
                        "TaxVariant: неизвестная система налогообложения «{s}» (ожидается 0..5)"
                    )))
                }
            },
        };
        close.push(tax_sys);
        close.extend_from_slice(&encode_cp1251_fixed("", 40));
        Ok(close)
    }

    /// Validate the request and build every command of the receipt before touching the KKT.
    fn build_receipt_plan(&self, request: &CommandRequest) -> Result<ReceiptPlan> {
        openkkm_core::requirements_2027::reject_unsupported(request, "Касса Штрих-М")?;
        let type_check = request.type_check.unwrap_or(0);
        let (doc_type, fn_op) = operation_types(type_check)?;
        let is_correction = is_correction_type(type_check);
        let mut open = vec![CMD_OPEN_RECEIPT];
        open.extend_from_slice(&self.pwd_le());
        // ФФД 1.2: чек коррекции открывается тем же 0x8D с типом 0x80 | базовый тип.
        open.push(if is_correction {
            0x80 | doc_type
        } else {
            doc_type
        });

        let receipt_tlv = self.build_receipt_tlv(request, is_correction)?;
        let mut positions = Vec::new();
        for reg in request
            .check_strings
            .iter()
            .flatten()
            .filter_map(|line| line.register.as_ref())
        {
            positions.push(self.build_position(reg, type_check, fn_op)?);
        }
        if positions.is_empty() {
            if !is_correction {
                return Err(OpenKkmError::InvalidRequest(
                    "Чек не содержит позиций".into(),
                ));
            }
            positions = self.build_correction_positions(request, fn_op)?;
        }
        Ok(ReceiptPlan {
            is_correction,
            open,
            receipt_tlv,
            positions,
            close: self.build_close(request)?,
        })
    }

    async fn open_receipt(&mut self, open_cmd: &[u8], timeout: Duration) -> Result<()> {
        match self.run_cmd(open_cmd, timeout).await {
            Ok(_) => Ok(()),
            Err(OpenKkmError::FiscalDevice { code, .. })
                if self.settings.auto_open_shift && (code == 0x73 || code == 0xC4) =>
            {
                let mut open_shift = vec![0xE0];
                open_shift.extend_from_slice(&self.pwd_le());
                self.run_cmd(&open_shift, timeout).await?;
                self.cached_info.session_state = 2;
                self.run_cmd(open_cmd, timeout).await.map(|_| ())
            }
            Err(e) => Err(e),
        }
    }

    async fn register_position(&mut self, pos: &PositionPlan, timeout: Duration) -> Result<()> {
        let marking_timeout = timeout.max(MARKING_TIMEOUT);
        if let Some(m) = pos.marking.as_ref() {
            self.run_cmd(&m.check, marking_timeout).await?;
            let accepted = self.run_cmd(&m.accept, timeout).await?;
            // Отсутствующий байт результата (тег 2106) нулём не подменяется: 0 означал бы
            // «проверка не проводилась» и позиция прошла бы без AcceptOnBad.
            let Some(result_2106) = accepted.get(3).copied() else {
                return Err(OpenKkmError::Marking(
                    "ККТ Штрих-М не вернула результат проверки КМ (тег 2106) — позиция не зарегистрирована".into(),
                ));
            };
            if marking_result_is_bad(result_2106) && !m.accept_on_bad {
                return Err(OpenKkmError::Marking(format!(
                    "{}; позиция не зарегистрирована. Для продажи с таким результатом проверки передайте AcceptOnBad",
                    marking_check::describe_2106(result_2106)
                )));
            }
        }
        self.run_cmd(&pos.operation, timeout).await?;
        for cmd in &pos.after {
            self.run_cmd(cmd, marking_timeout).await?;
        }
        Ok(())
    }

    async fn fill_receipt(&mut self, plan: &ReceiptPlan, timeout: Duration) -> Result<()> {
        for cmd in &plan.receipt_tlv {
            self.run_cmd(cmd, timeout).await?;
        }
        for pos in &plan.positions {
            self.register_position(pos, timeout).await?;
        }
        Ok(())
    }

    /// Cancel the opened receipt after a failure and return the error to report.
    async fn abort_receipt(&mut self, error: OpenKkmError) -> OpenKkmError {
        let mut cancel = vec![CMD_CANCEL_RECEIPT];
        cancel.extend_from_slice(&self.pwd_le());
        match self.run_cmd(&cancel, Duration::from_secs(5)).await {
            Ok(_) => match error {
                // The receipt is cancelled, so nothing was fiscalized: the outcome is known.
                OpenKkmError::Indeterminate(msg) => OpenKkmError::Protocol {
                    protocol: "ShtrihM".to_string(),
                    message: format!("{msg}. Чек аннулирован"),
                },
                other => other,
            },
            Err(cancel_err) => {
                tracing::warn!(error = %cancel_err, "Не удалось аннулировать чек Штрих-М после ошибки");
                error
            }
        }
    }

    async fn print_non_fiscal(
        &mut self,
        request: &CommandRequest,
        timeout: Duration,
    ) -> Result<()> {
        // Non-fiscal text lines (`0x17`) + cut (`0x25`)
        let copies = request.number_copies.unwrap_or(1).clamp(1, 5);
        let Some(lines) = request.check_strings.as_ref() else {
            return Ok(());
        };
        for _ in 0..copies {
            for line in lines {
                if let Some(ref pt) = line.print_text {
                    let mut cmd = vec![0x17]; // PrintString
                    cmd.extend_from_slice(&self.pwd_le());
                    cmd.push(0x02); // receipt tape flag
                    cmd.extend_from_slice(&encode_cp1251_fixed(&pt.text, 40));
                    self.run_cmd(&cmd, timeout).await?;
                }
                if line.end_page.unwrap_or(false) {
                    let mut cut = vec![0x25];
                    cut.extend_from_slice(&self.pwd_le());
                    cut.push(1); // partial cut
                    self.run_cmd(&cut, timeout).await?;
                }
            }
        }
        Ok(())
    }

    /// Фискальный ли это чек (`RegisterCheck` с `IsFiscalCheck` ≠ false).
    fn is_fiscal_request(request: &CommandRequest) -> bool {
        request.is_fiscal_check.unwrap_or(true) && request.command == "RegisterCheck"
    }

    async fn execute_register_check(
        &mut self,
        request: &CommandRequest,
        timeout: Duration,
    ) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        let is_fiscal = Self::is_fiscal_request(request);

        if !is_fiscal {
            self.print_non_fiscal(request, timeout).await?;
            return Ok(CommandResponse::ok(&request.command, id_cmd, num));
        }

        // Everything is validated before the first command reaches the KKT.
        let plan = self.build_receipt_plan(request)?;

        // Cancel stale opened receipt if configured
        if request
            .cancel_opened_check
            .unwrap_or(self.settings.auto_cancel_opened_check)
        {
            let mut cancel = vec![CMD_CANCEL_RECEIPT];
            cancel.extend_from_slice(&self.pwd_le());
            if let Err(e) = self.run_cmd(&cancel, Duration::from_secs(2)).await {
                tracing::debug!(error = %e, "Открытого чека Штрих-М нет или аннулирование не требуется");
            }
        }

        self.open_receipt(&plan.open, timeout).await?;
        if let Err(e) = self.fill_receipt(&plan, timeout).await {
            return Err(self.abort_receipt(e).await);
        }
        let close_resp = match self.run_cmd(&plan.close, timeout).await {
            Ok(r) => r,
            // The receipt may already be closed: never cancel blindly.
            Err(e @ OpenKkmError::Indeterminate(_)) => return Err(e),
            Err(e) => return Err(self.abort_receipt(e).await),
        };
        tracing::debug!(correction = plan.is_correction, "Чек Штрих-М закрыт");

        let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
        resp.cash = request.cash;
        resp.electronic_payment = request.electronic_payment;
        resp.advance_payment = request.advance_payment;
        resp.credit = request.credit;
        resp.cash_provision = request.cash_provision;
        // Bytes 8..12 = Fiscal document number (u32 LE) when present
        if close_resp.len() >= 12 {
            let fd =
                u32::from_le_bytes([close_resp[8], close_resp[9], close_resp[10], close_resp[11]]);
            resp.check_number = Some(u64::from(fd));
        }
        Ok(resp)
    }
}

#[async_trait]
impl DeviceDriver for ShtrihDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    /// Вся сборка чека (типы операций, ставки, TLV, маркировка, суммы, СНО) выполняется
    /// той же чистой функцией, что и при пробитии, но без обмена с ККТ — до эквайринга.
    fn validate_check(&self, request: &CommandRequest) -> Result<()> {
        if !Self::is_fiscal_request(request) {
            return Ok(());
        }
        self.build_receipt_plan(request).map(|_| ())
    }

    async fn init(&mut self) -> Result<()> {
        self.transport.ensure_connected(3).await?;
        let _ = self.refresh_short_status(Duration::from_secs(3)).await;
        let _ = self.query_ofd_status(Duration::from_secs(3)).await;
        Ok(())
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let timeout = Duration::from_secs(
            request
                .timeout
                .unwrap_or(30)
                .clamp(5, protocol::MAX_TIMEOUT_SECS),
        );
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;

        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                self.refresh_short_status(timeout).await?;
                let _ = self.query_ofd_status(Duration::from_secs(3)).await;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.info = Some(self.cached_info.clone());
                resp.message = format!("{} на связи", self.model_name);
                Ok(resp)
            }
            "GetLineLength" => {
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.line_length = Some(self.settings.line_length);
                Ok(resp)
            }
            "OpenShift" => {
                let mut cmd = vec![0xE0];
                cmd.extend_from_slice(&self.pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                self.cached_info.session_state = 2;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "CloseShift" => {
                let mut cmd = vec![0x41];
                cmd.extend_from_slice(&self.admin_pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                self.cached_info.session_state = 1;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "XReport" | "ReportX" => {
                let mut cmd = vec![0x40];
                cmd.extend_from_slice(&self.admin_pwd_le());
                self.run_cmd(&cmd, timeout).await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "OfdReport" => {
                self.query_ofd_status(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.info = Some(self.cached_info.clone());
                resp.message = if self.cached_info.ofd_num_error_doc > 0 {
                    format!(
                        "Не отправлено документов в ОФД: {}",
                        self.cached_info.ofd_num_error_doc
                    )
                } else {
                    "Все документы отправлены в ОФД".to_string()
                };
                Ok(resp)
            }
            "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                let mut cmd = vec![0x28];
                cmd.extend_from_slice(&self.pwd_le());
                cmd.push(0); // drawer #0
                self.run_cmd(&cmd, timeout).await?;
                Ok(CommandResponse::ok(&request.command, id_cmd, num))
            }
            "DepositingCash" => {
                let amount = request.amount.unwrap_or(0.0);
                let mut cmd = vec![0x50];
                cmd.extend_from_slice(&self.pwd_le());
                push_le_u40(&mut cmd, kopecks(amount, "Amount")?);
                self.run_cmd(&cmd, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(amount);
                Ok(resp)
            }
            "PaymentCash" => {
                let amount = request.amount.unwrap_or(0.0);
                let mut cmd = vec![0x51];
                cmd.extend_from_slice(&self.pwd_le());
                push_le_u40(&mut cmd, kopecks(amount, "Amount")?);
                self.run_cmd(&cmd, timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.cash = Some(amount);
                Ok(resp)
            }
            "RegisterCheck" | "PrintDocument" => {
                self.execute_register_check(request, timeout).await
            }
            "RestartKKT" => {
                let message = self.restart_kkt(timeout).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.message = message;
                resp.info = Some(self.cached_info.clone());
                Ok(resp)
            }
            other => Err(OpenKkmError::UnsupportedCommand(format!(
                "ККТ Штрих-М не поддерживает команду {other}"
            ))),
        }
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        let (ip, port) = match &self.config.transport {
            openkkm_core::TransportConfig::Tcp { host, port, .. } => {
                (host.clone(), port.to_string())
            }
            openkkm_core::TransportConfig::Serial {
                port, baud_rate, ..
            } => (String::new(), format!("{port}@{baud_rate}")),
            openkkm_core::TransportConfig::UsbAuto => (String::new(), "USB (auto)".to_string()),
            openkkm_core::TransportConfig::Http { url, .. } => (url.clone(), "HTTP".to_string()),
            openkkm_core::TransportConfig::Virtual
            | openkkm_core::TransportConfig::DualConnectorDll { .. } => {
                (String::new(), "virtual".to_string())
            }
        };
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: self.model_name.clone(),
            ip,
            port,
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            ofd_error: self.cached_info.ofd_error.clone(),
            ofd_num_error_doc: self.cached_info.ofd_num_error_doc,
            fn_is_fiscal: self.cached_info.fn_is_fiscal,
            paper_over: self.cached_info.paper_over,
            ffd_version: "1.2".to_string(),
            ffd_version_fn: "1.2".to_string(),
            ffd_version_kkt: "1.2".to_string(),
            is_register_check: true,
            ..Default::default()
        }
    }

    async fn reset_connection(&mut self) {
        self.transport.disconnect().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openkkm_core::api::{CheckString, ExecuteStatus, GoodCodeData, PrintString, RegisterItem};
    use openkkm_core::config::{DeviceKind, TransportConfig};
    use openkkm_core::tlv::decode_tlv_list;
    use openkkm_transport::mock::{MockAction, MockTransport};
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<Vec<u8>>>>;
    type Override = Box<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

    const MARKING_CODE: &str = "010463010678999621VI3)2oZSN_nXf\x1d91EE06\x1d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=";

    fn cfg() -> DeviceConfig {
        DeviceConfig {
            num_device: 1,
            id_device: "shtrih-1".to_string(),
            name: "Ритейл-01Ф".to_string(),
            kind: DeviceKind::ShtrihM,
            enabled: true,
            hardware_id: None,
            auto_managed: false,
            transport: TransportConfig::Virtual,
            atol: None,
            dreamkas: None,
            shtrih: Some(ShtrihDeviceSettings::default()),
            inpas: None,
            sberbank: None,
            scale: None,
            atol_online: None,
        }
    }

    fn default_response(payload: &[u8]) -> Vec<u8> {
        match payload {
            [0xFF, 0x45, ..] => {
                let mut p = vec![0xFF, 0x45, 0x00, 30, 0, 0, 0, 0];
                p.extend_from_slice(&77u32.to_le_bytes());
                p
            }
            [0xFF, 0x69, ..] => vec![0xFF, 0x69, 0x00, 0x0F],
            // Ошибка, 2004, причина, 2100, длина доп. данных, код ответа ФН, 2106.
            [0xFF, 0x61, ..] => vec![0xFF, 0x61, 0x00, 0x0F, 0, 0, 0, 0, 0x0F],
            [0xFF, sub, ..] => vec![0xFF, *sub, 0x00, 30, 0, 0, 0],
            [CMD_SHORT_STATUS, ..] => short_status(0x02, 0x82),
            [cmd, ..] => vec![*cmd, 0x00, 30],
            [] => vec![],
        }
    }

    /// Mock KKT: logs every command payload; `custom` may replace the response payload.
    fn driver_with(custom: Override) -> (ShtrihDriver, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let lc = Arc::clone(&log);
        let mock = MockTransport::with_responder("shtrih-mock", move |w| {
            if w == [protocol::ENQ] {
                return vec![MockAction::Bytes(vec![protocol::NAK])];
            }
            if w.first() == Some(&protocol::STX) && w.len() >= 4 {
                let payload = w[2..w.len() - 1].to_vec();
                if let Ok(mut g) = lc.lock() {
                    g.push(payload.clone());
                }
                let resp = custom(&payload).unwrap_or_else(|| default_response(&payload));
                if resp.is_empty() {
                    return vec![MockAction::Bytes(vec![protocol::NAK])];
                }
                let mut out = vec![protocol::ACK];
                out.extend_from_slice(&protocol::encode_frame(&resp).unwrap_or_default());
                return vec![MockAction::Bytes(out)];
            }
            vec![]
        });
        (ShtrihDriver::new(cfg(), Box::new(mock)), log)
    }

    fn driver() -> (ShtrihDriver, Log) {
        driver_with(Box::new(|_| None))
    }

    fn sent(log: &Log) -> Vec<Vec<u8>> {
        log.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn with_code<'a>(log: &'a [Vec<u8>], code: &'a [u8]) -> impl Iterator<Item = &'a Vec<u8>> + 'a {
        log.iter().filter(move |p| p.starts_with(code))
    }

    fn item(name: &str, qty: f64, price: f64, amount: f64, tax: i32) -> RegisterItem {
        RegisterItem {
            name: name.to_string(),
            quantity: qty,
            price,
            amount,
            tax: Some(tax),
            ..Default::default()
        }
    }

    fn receipt(type_check: i32, items: Vec<RegisterItem>) -> CommandRequest {
        CommandRequest {
            command: "RegisterCheck".to_string(),
            num_device: 1,
            is_fiscal_check: Some(true),
            type_check: Some(type_check),
            cancel_opened_check: Some(false),
            check_strings: Some(
                items
                    .into_iter()
                    .map(|r| CheckString {
                        register: Some(r),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// Fields of `0xFF 0x46`: (operation type, quantity, price, amount, tax byte).
    fn op_fields(p: &[u8]) -> (u8, u64, u64, u64, u8) {
        let le = |b: &[u8]| {
            b.iter()
                .rev()
                .fold(0u64, |acc, &x| (acc << 8) | u64::from(x))
        };
        (p[6], le(&p[7..13]), le(&p[13..18]), le(&p[18..23]), p[28])
    }

    /// Decoded TLV fields sent with `code` (`0xFF 0x0C` / `0xFF 0x4D`).
    fn tlvs(log: &[Vec<u8>], code: [u8; 2]) -> Vec<TlvField> {
        with_code(log, &code)
            .flat_map(|p| decode_tlv_list(&p[6..]).unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn shtrih_driver_executes_register_check_and_status() {
        let (mut drv, _) = driver();
        assert!(drv.init().await.is_ok());
        let mut req = receipt(0, vec![item("Яблоки 1 кг", 1.0, 250.0, 250.0, 22)]);
        req.electronic_payment = Some(250.0);
        let resp = drv
            .execute(&req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        assert_eq!(resp.check_number, Some(77));
    }

    // Находка 3: тип операции FF46 по типу чека.
    #[test]
    fn operation_type_mapping_matches_protocol() {
        for (tc, expected) in [
            (0, (0, 1)),
            (1, (2, 2)),
            (2, (0, 1)),
            (3, (2, 2)),
            (10, (1, 3)),
            (11, (3, 4)),
            (12, (1, 3)),
            (13, (3, 4)),
        ] {
            assert_eq!(operation_types(tc).ok(), Some(expected), "TypeCheck={tc}");
        }
        assert!(operation_types(5).is_err());
    }

    #[tokio::test]
    async fn sale_return_and_purchase_use_correct_operation_types() {
        for (tc, doc, op) in [(0, 0u8, 1u8), (1, 2, 2), (10, 1, 3), (11, 3, 4)] {
            let (mut drv, log) = driver();
            let res = drv
                .execute(&receipt(tc, vec![item("Товар", 1.0, 10.0, 10.0, 20)]))
                .await;
            assert!(res.is_ok(), "{res:?}");
            let log = sent(&log);
            let open = with_code(&log, &[0x8D]).next().cloned().unwrap_or_default();
            assert_eq!(open.get(5), Some(&doc), "0x8D для TypeCheck={tc}");
            let ops: Vec<_> = with_code(&log, &CMD_OPERATION_V2).collect();
            assert_eq!(ops.len(), 1);
            assert_eq!(op_fields(ops[0]).0, op, "FF46 для TypeCheck={tc}");
        }
    }

    // Находка 9: копейки без дрейфа f64.
    #[test]
    fn kopecks_are_rounded_without_float_drift() {
        assert_eq!(kopecks(0.3 * 0.95, "x").ok(), Some(29));
        assert_eq!(kopecks(0.5 * 0.57, "x").ok(), Some(29));
        assert_eq!(kopecks(1.005, "x").ok(), Some(101));
        assert_eq!(kopecks(0.0, "x").ok(), Some(0));
        assert!(kopecks(-0.01, "x").is_err());
        assert!(kopecks(f64::NAN, "x").is_err());
    }

    #[tokio::test]
    async fn position_sum_uses_stable_rounding() {
        let (mut drv, log) = driver();
        let res = drv
            .execute(&receipt(0, vec![item("Развес", 0.95, 0.3, 0.3 * 0.95, 20)]))
            .await;
        assert!(res.is_ok(), "{res:?}");
        let log = sent(&log);
        let op = with_code(&log, &CMD_OPERATION_V2)
            .next()
            .cloned()
            .unwrap_or_default();
        let (_, qty, price, amount, _) = op_fields(&op);
        assert_eq!((qty, price, amount), (950_000, 30, 29));
    }

    // Находка 8: amount == 0 при price > 0 — скидка 100%, отрицательная сумма — ошибка.
    #[tokio::test]
    async fn full_discount_keeps_zero_amount_and_negative_is_rejected() {
        let (mut drv, log) = driver();
        let res = drv
            .execute(&receipt(0, vec![item("Подарок", 2.0, 100.0, 0.0, 20)]))
            .await;
        assert!(res.is_ok(), "{res:?}");
        let log = sent(&log);
        let op = with_code(&log, &CMD_OPERATION_V2)
            .next()
            .cloned()
            .unwrap_or_default();
        assert_eq!(op_fields(&op).3, 0);

        let (mut drv, log) = driver();
        let res = drv
            .execute(&receipt(0, vec![item("Минус", 1.0, 100.0, -5.0, 20)]))
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::InvalidRequest(_))),
            "{res:?}"
        );
        assert!(
            sent(&log).iter().all(|p| p.first() != Some(&0x8D)),
            "чек не должен открываться"
        );
    }

    // Находка 4: ошибки открытия чека не проглатываются.
    #[tokio::test]
    async fn open_receipt_protocol_error_is_propagated() {
        let (mut drv, log) = driver_with(Box::new(|p| (p.first() == Some(&0x8D)).then(Vec::new)));
        let res = drv
            .execute(&receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]))
            .await;
        assert!(res.is_err(), "{res:?}");
        assert_eq!(with_code(&sent(&log), &CMD_OPERATION_V2).count(), 0);
    }

    // Находка 4: при ошибке позиции чек аннулируется, возвращается исходная ошибка.
    #[tokio::test]
    async fn failed_position_cancels_receipt_and_returns_original_error() {
        let (mut drv, log) = driver_with(Box::new(|p| {
            p.starts_with(&CMD_OPERATION_V2)
                .then(|| vec![0xFF, 0x46, 0x33])
        }));
        let res = drv
            .execute(&receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]))
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::FiscalDevice { code: 0x33, .. })),
            "{res:?}"
        );
        let log = sent(&log);
        let open_at = log
            .iter()
            .position(|p| p.first() == Some(&0x8D))
            .unwrap_or(usize::MAX);
        assert!(
            log.iter().skip(open_at).any(|p| p.first() == Some(&0x88)),
            "{log:?}"
        );
        assert_eq!(with_code(&log, &CMD_CLOSE_RECEIPT).count(), 0);
    }

    /// Ответ на закрытие чека только с кодом команды (без байта ошибки) или обрезанный
    /// успешный ответ: чек мог закрыться — исход неизвестен, чек НЕ аннулируется.
    #[tokio::test]
    async fn incomplete_close_receipt_reply_is_indeterminate_and_not_cancelled() {
        for reply in [vec![0xFF, 0x45], vec![0xFF, 0x45, 0x00, 30, 0, 0]] {
            let r = reply.clone();
            let (mut drv, log) = driver_with(Box::new(move |p| {
                p.starts_with(&CMD_CLOSE_RECEIPT).then(|| r.clone())
            }));
            let res = drv
                .execute(&receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]))
                .await;
            assert!(
                matches!(res, Err(OpenKkmError::Indeterminate(_))),
                "{reply:?}: {res:?}"
            );
            let log = sent(&log);
            let close_at = log
                .iter()
                .position(|p| p.starts_with(&CMD_CLOSE_RECEIPT))
                .unwrap_or(usize::MAX);
            assert!(
                !log.iter()
                    .skip(close_at)
                    .any(|p| p.first() == Some(&CMD_CANCEL_RECEIPT)),
                "чек аннулирован после закрытия: {log:?}"
            );
        }
    }

    #[tokio::test]
    async fn short_ff_error_response_is_reported_as_device_error() {
        let (mut drv, _) = driver_with(Box::new(|p| {
            p.starts_with(&CMD_CLOSE_RECEIPT).then(|| vec![0xFF, 0x4B])
        }));
        let res = drv
            .execute(&receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]))
            .await;
        assert!(
            matches!(res, Err(OpenKkmError::FiscalDevice { code: 0x4B, .. })),
            "{res:?}"
        );
    }

    // Находки 5, 1178/1174: типы TLV, чек коррекции, автооткрытие смены.
    #[tokio::test]
    async fn correction_receipt_uses_typed_tlv_and_correction_document_type() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let shift_open = Arc::new(AtomicBool::new(false));
        let sc = Arc::clone(&shift_open);
        let (mut drv, log) = driver_with(Box::new(move |p| match p.first() {
            Some(0x8D) if !sc.load(Ordering::SeqCst) => Some(vec![0x8D, 0x73]),
            Some(0xE0) => {
                sc.store(true, Ordering::SeqCst);
                None
            }
            _ => None,
        }));
        let mut req = receipt(2, vec![]);
        req.check_strings = None;
        req.time_zone = Some(2);
        req.internet_mode = Some(true);
        req.fiscal_doc_number_ref = Some(500);
        req.correction_type = Some(1);
        req.correction_description = Some("Акт коррекции".to_string());
        req.correction_base_date = Some("2026-12-22".to_string());
        req.correction_base_number = Some("АКТ-9".to_string());
        req.sum_tax22 = Some(122.0);
        req.cash_less_type1 = Some(122.0);
        let resp = drv
            .execute(&req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.check_number, Some(77));
        assert!(shift_open.load(Ordering::SeqCst));

        let log = sent(&log);
        let opens: Vec<_> = with_code(&log, &[0x8D]).collect();
        assert_eq!(
            opens.last().and_then(|p| p.get(5)),
            Some(&0x80),
            "коррекция прихода"
        );
        let fields = tlvs(&log, CMD_SEND_TLV);
        let get = |tag: u16| {
            fields
                .iter()
                .find(|f| f.tag == tag)
                .map(|f| f.value.clone())
        };
        assert_eq!(get(1125), Some(vec![1]));
        assert_eq!(get(1011), Some(vec![2]));
        assert_eq!(get(2040), Some(500u32.to_le_bytes().to_vec()));
        assert_eq!(get(1173), Some(vec![1]));
        assert_eq!(get(1177), None, "1177 в ФФД 1.2 не передаётся");
        let base = decode_tlv_list(&get(1174).unwrap_or_default()).unwrap_or_default();
        assert_eq!(base[0].tag, 1178);
        assert_eq!(base[0].value, 1_797_897_600u32.to_le_bytes().to_vec()); // 2026-12-22 00:00 UTC
        assert_eq!(base[1].tag, 1179);
        assert_eq!(base[1].decode_cp866(), "АКТ-9");
        // FF0C передаётся с паролем администратора
        assert!(with_code(&log, &CMD_SEND_TLV).all(|p| p[2..6] == 30u32.to_le_bytes()));
    }

    fn digital_ruble_receipt(id: Option<&str>) -> CommandRequest {
        let mut req = receipt(0, vec![item("Хлеб", 1.0, 300.0, 300.0, 22)]);
        req.cash = Some(50.0);
        // Сервер передаёт драйверу ElectronicPayment как итог тега 1081 (карта + цифровой рубль).
        req.electronic_payment = Some(250.0);
        req.digital_ruble = Some(200.0);
        req.non_cash_payments = Some(vec![
            openkkm_core::api::NonCashPaymentDetail {
                sum: 50.0,
                method: 1,
                id: Some("RRN-1".into()),
                additional_info: Some("AUTH=777".into()),
            },
            openkkm_core::api::NonCashPaymentDetail {
                sum: 200.0,
                method: openkkm_core::digital_ruble::NON_CASH_METHOD_DIGITAL_RUBLE,
                id: id.map(str::to_string),
                additional_info: None,
            },
        ]);
        req
    }

    // PAY-02: оплата цифровыми рублями — тег 1234 через FF0C, сумма в 1081 (FF45).
    #[tokio::test]
    async fn digital_ruble_sends_tag_1234_with_method_3() {
        let (mut drv, log) = driver();
        let resp = drv
            .execute(&digital_ruble_receipt(Some("DR-2026-1")))
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        let log = sent(&log);
        let fields = tlvs(&log, CMD_SEND_TLV);
        let all = fields
            .iter()
            .find(|f| f.tag == 1234)
            .map(|f| decode_tlv_list(&f.value).unwrap_or_default())
            .unwrap_or_default();
        assert_eq!(all.len(), 2, "по 1235 на каждую оплату");
        assert!(all.iter().all(|f| f.tag == 1235));
        let rec = |i: usize| decode_tlv_list(&all[i].value).unwrap_or_default();
        let get = |r: &[TlvField], tag: u16| r.iter().find(|f| f.tag == tag).cloned();
        let card = rec(0);
        assert_eq!(get(&card, 1236).map(|f| f.value), Some(vec![1]));
        assert_eq!(
            get(&card, 1238).map(|f| f.decode_cp866()),
            Some("AUTH=777".into())
        );
        let dr = rec(1);
        assert_eq!(get(&dr, 1082).and_then(|f| f.decode_u64_le()), Some(20_000));
        assert_eq!(get(&dr, 1236).map(|f| f.value), Some(vec![3]));
        assert_eq!(
            get(&dr, 1237).map(|f| f.decode_cp866()),
            Some("DR-2026-1".into())
        );
        assert!(get(&dr, 1238).is_none());
        // Закрытие чека: наличные 50, безналичные (тег 1081) 250 = карта 50 + цифровой рубль 200.
        let close = with_code(&log, &CMD_CLOSE_RECEIPT)
            .last()
            .cloned()
            .unwrap_or_default();
        assert_eq!(close[6..11], [0x88, 0x13, 0, 0, 0]);
        assert_eq!(close[11..16], [0xA8, 0x61, 0, 0, 0]);
    }

    /// Чек пробит, тег 1234 не передан, сумма безналичных — в теге 1081 (FF45).
    async fn assert_sent_without_tag_1234(req: &CommandRequest) {
        let (mut drv, log) = driver();
        assert!(drv.validate_check(req).is_ok());
        let resp = drv
            .execute(req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(resp.status, ExecuteStatus::Ok);
        let log = sent(&log);
        assert!(tlvs(&log, CMD_SEND_TLV).iter().all(|f| f.tag != 1234));
        let close = with_code(&log, &CMD_CLOSE_RECEIPT)
            .last()
            .cloned()
            .unwrap_or_default();
        assert_eq!(close[11..16], [0xA8, 0x61, 0, 0, 0], "тег 1081 = 250");
    }

    // Ревью п.5: запись 1235 без обязательного тега 1237 не отправляется никогда — ни для
    // цифрового рубля, ни для карты (терминал одобрил без RRN): весь тег 1234 не передаётся.
    #[tokio::test]
    async fn record_without_tag_1237_omits_whole_tag_1234() {
        assert_sent_without_tag_1234(&digital_ruble_receipt(None)).await;
        let mut req = digital_ruble_receipt(Some("DR"));
        if let Some(card) = req.non_cash_payments.as_mut().and_then(|v| v.first_mut()) {
            card.id = None;
        }
        assert_sent_without_tag_1234(&req).await;
    }

    // Ревью п.4: тег 1234 — сведения обо всех оплатах; неполный состав (нет записи карты,
    // 1082 = 200 при 1081 = 250) не передаётся.
    #[tokio::test]
    async fn incomplete_tag_1234_is_not_sent() {
        let mut req = digital_ruble_receipt(Some("DR"));
        if let Some(v) = req.non_cash_payments.as_mut() {
            v.remove(0);
        }
        assert_sent_without_tag_1234(&req).await;
    }

    // Без оплаты цифровыми рублями тег 1234 не передаётся (поведение до PAY-02).
    #[tokio::test]
    async fn card_only_details_keep_previous_behaviour() {
        let (mut drv, log) = driver();
        let mut req = digital_ruble_receipt(Some("DR"));
        req.digital_ruble = None;
        if let Some(v) = req.non_cash_payments.as_mut() {
            v.truncate(1);
        }
        drv.execute(&req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert!(tlvs(&sent(&log), CMD_SEND_TLV)
            .iter()
            .all(|f| f.tag != 1234));
    }

    // STD-06: с send_non_cash_details тег 1234 передаётся и для чека только с картой.
    #[tokio::test]
    async fn card_only_details_are_sent_when_enabled_in_settings() {
        let (mut drv, log) = driver();
        drv.settings.send_non_cash_details = true;
        let mut req = digital_ruble_receipt(None);
        req.digital_ruble = None;
        req.cash = Some(250.0);
        req.electronic_payment = Some(50.0);
        if let Some(v) = req.non_cash_payments.as_mut() {
            v.truncate(1);
        }
        drv.execute(&req)
            .await
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert!(tlvs(&sent(&log), CMD_SEND_TLV)
            .iter()
            .any(|f| f.tag == 1234));
    }

    // STD-06: реквизиты 2027 года отклоняются до оплаты и до обмена с ККТ.
    #[test]
    fn requirements_2027_are_rejected_without_io() {
        let (drv, log) = driver();
        let base = || item("Товар", 1.0, 10.0, 10.0, 20);
        let mut ausn = receipt(0, vec![base()]);
        ausn.tax_variant = Some("ausn_income".into());
        let mut distance = base();
        distance.distance_sale = Some(true);
        let mut currency = base();
        currency.digital_currency = Some(true);
        for (req, text) in [
            (ausn, "АУСН"),
            (receipt(0, vec![distance]), "дистанционной"),
            (receipt(0, vec![currency]), "цифровая валюта"),
        ] {
            let res = drv.validate_check(&req);
            assert!(
                matches!(&res, Err(OpenKkmError::InvalidRequest(m)) if m.contains(text)),
                "{text}: {res:?}"
            );
        }
        assert!(sent(&log).is_empty());
    }

    #[tokio::test]
    async fn correction_without_base_date_is_rejected_before_opening() {
        let (mut drv, log) = driver();
        let mut req = receipt(2, vec![]);
        req.sum_tax20 = Some(10.0);
        let res = drv.execute(&req).await;
        assert!(
            matches!(res, Err(OpenKkmError::InvalidRequest(_))),
            "{res:?}"
        );
        assert!(sent(&log).is_empty());
    }

    #[tokio::test]
    async fn too_long_tlv_value_is_rejected_with_clear_error() {
        let (mut drv, log) = driver();
        let mut req = receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]);
        req.client_address = Some("a".repeat(300));
        let res = drv.execute(&req).await;
        assert!(
            matches!(&res, Err(OpenKkmError::InvalidRequest(m)) if m.contains("1008")),
            "{res:?}"
        );
        assert!(sent(&log).is_empty());
    }

    #[tokio::test]
    async fn tlv_rejected_by_kkt_aborts_receipt() {
        let (mut drv, log) = driver_with(Box::new(|p| {
            p.starts_with(&CMD_SEND_TLV).then(|| vec![0xFF, 0x0C, 0x33])
        }));
        let mut req = receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]);
        req.client_address = Some("client@example.com".to_string());
        let res = drv.execute(&req).await;
        assert!(
            matches!(res, Err(OpenKkmError::FiscalDevice { code: 0x33, .. })),
            "{res:?}"
        );
        let log = sent(&log);
        assert_eq!(with_code(&log, &CMD_OPERATION_V2).count(), 0);
        assert!(log.iter().any(|p| p.first() == Some(&0x88)));
    }

    // Находка 7: коррекция без позиций — все 14 ставок.
    #[tokio::test]
    async fn correction_without_items_uses_all_tax_buckets() {
        let (mut drv, log) = driver();
        let mut req = receipt(2, vec![]);
        req.correction_base_date = Some("22.12.2026".to_string());
        req.sum_tax_none = Some(1.0);
        req.sum_tax0 = Some(2.0);
        req.sum_tax5 = Some(3.0);
        req.sum_tax7 = Some(4.0);
        req.sum_tax10 = Some(5.0);
        req.sum_tax18 = Some(6.0);
        req.sum_tax20 = Some(7.0);
        req.sum_tax22 = Some(8.0);
        req.sum_tax105 = Some(9.0);
        req.sum_tax107 = Some(10.0);
        req.sum_tax110 = Some(11.0);
        req.sum_tax118 = Some(12.0);
        req.sum_tax120 = Some(13.0);
        req.sum_tax122 = Some(14.0);
        let res = drv.execute(&req).await;
        assert!(res.is_ok(), "{res:?}");
        let log = sent(&log);
        let mut got: Vec<(u64, u8)> = with_code(&log, &CMD_OPERATION_V2)
            .map(|p| {
                let (_, _, _, amount, tax) = op_fields(p);
                (amount / 100, tax)
            })
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            vec![
                (1, 4),
                (2, 3),
                (3, 7),
                (4, 8),
                (5, 2),
                (6, 1),
                (7, 1),
                (8, 11),
                (9, 9),
                (10, 10),
                (11, 6),
                (12, 5),
                (13, 5),
                (14, 12),
            ]
        );
    }

    #[test]
    fn unknown_tax_rate_is_an_error() {
        assert!(map_tax_code(Some(13)).is_err());
        assert_eq!(map_tax_code(None).ok(), Some(4));
    }

    // Находка 6: маркировка передаётся в ККТ.
    #[tokio::test]
    async fn marking_code_is_checked_accepted_and_bound_to_position() {
        let (mut drv, log) = driver();
        let mut it = item("Молоко", 1.0, 89.9, 89.9, 10);
        it.good_code_data = Some(GoodCodeData {
            try_bar_code: Some(MARKING_CODE.to_string()),
            industry_props: Some("UUID=123&Time=1700000000".to_string()),
            ..Default::default()
        });
        let res = drv.execute(&receipt(1, vec![it])).await;
        assert!(res.is_ok(), "{res:?}");
        let log = sent(&log);
        let idx = |code: &[u8]| {
            log.iter()
                .position(|p| p.starts_with(code))
                .unwrap_or(usize::MAX)
        };
        let (check, accept, op, bind) = (
            idx(&CMD_CHECK_MARKING),
            idx(&CMD_ACCEPT_MARKING),
            idx(&CMD_OPERATION_V2),
            idx(&CMD_BIND_MARKING),
        );
        assert!(
            check < accept && accept < op && op < bind && bind < idx(&CMD_CLOSE_RECEIPT),
            "{log:?}"
        );
        let check_cmd = &log[check];
        assert_eq!(check_cmd[6], 3, "тег 2003: штучный товар возвращён");
        assert_eq!(check_cmd[7], 0, "тег 2102");
        assert_eq!(usize::from(check_cmd[8]), MARKING_CODE.len());
        assert_eq!(
            &check_cmd[10..10 + MARKING_CODE.len()],
            MARKING_CODE.as_bytes()
        );
        assert_eq!(&log[bind][7..], MARKING_CODE.as_bytes());
        let industry = tlvs(&log, CMD_SEND_TLV_OPERATION)
            .into_iter()
            .find(|f| f.tag == 1260)
            .map(|f| decode_tlv_list(&f.value).unwrap_or_default())
            .unwrap_or_default();
        let tags_1260: Vec<u16> = industry.iter().map(|f| f.tag).collect();
        assert_eq!(tags_1260, vec![1262, 1263, 1264, 1265]);
        assert_eq!(industry[3].decode_cp866(), "UUID=123&Time=1700000000");
    }

    #[tokio::test]
    async fn negative_marking_result_cancels_receipt() {
        let (mut drv, log) = driver_with(Box::new(|p| {
            p.starts_with(&CMD_ACCEPT_MARKING)
                .then(|| vec![0xFF, 0x69, 0x00, 0x05])
        }));
        let mut it = item("Молоко", 1.0, 89.9, 89.9, 10);
        it.good_code_data = Some(GoodCodeData {
            try_bar_code: Some(MARKING_CODE.to_string()),
            ..Default::default()
        });
        let res = drv.execute(&receipt(0, vec![it])).await;
        assert!(matches!(res, Err(OpenKkmError::Marking(_))), "{res:?}");
        let log = sent(&log);
        assert_eq!(with_code(&log, &CMD_OPERATION_V2).count(), 0);
        assert!(log.iter().any(|p| p.first() == Some(&0x88)));
    }

    /// Таблица 111: положительная проверка в ФН без ответа ОИСМ (3) — «[М]», продажа идёт;
    /// значения вне таблицы: 12 (ОИСМ ответил положительно) проходит, 13 (ФН — отрицательно)
    /// без AcceptOnBad не регистрируется.
    #[tokio::test]
    async fn marking_result_follows_table_111() {
        for (raw, registered) in [(0x03u8, true), (0x0C, true), (0x0D, false)] {
            let (mut drv, log) = driver_with(Box::new(move |p| {
                p.starts_with(&CMD_ACCEPT_MARKING)
                    .then(|| vec![0xFF, 0x69, 0x00, raw])
            }));
            let mut it = item("Молоко", 1.0, 89.9, 89.9, 10);
            it.good_code_data = Some(GoodCodeData {
                try_bar_code: Some(MARKING_CODE.to_string()),
                ..Default::default()
            });
            let res = drv.execute(&receipt(0, vec![it])).await;
            let log = sent(&log);
            if registered {
                assert!(res.is_ok(), "0x{raw:02X}: {res:?}");
                assert_eq!(with_code(&log, &CMD_OPERATION_V2).count(), 1);
            } else {
                assert!(
                    matches!(&res, Err(OpenKkmError::Marking(m)) if m.contains("не определён") && !m.contains("[М")),
                    "0x{raw:02X}: {res:?}"
                );
                assert_eq!(with_code(&log, &CMD_OPERATION_V2).count(), 0);
            }
        }
    }

    /// Ревью: кадр `FF 69 00` без байта тега 2106 не должен превращаться в «результат 0»
    /// и регистрировать позицию при AcceptOnBad = false: чек аннулируется до закрытия.
    #[tokio::test]
    async fn missing_2106_in_accept_reply_cancels_receipt() {
        for (code, short) in [
            (CMD_ACCEPT_MARKING, vec![0xFF, 0x69, 0x00]),
            (CMD_CHECK_MARKING, vec![0xFF, 0x61, 0x00, 0x0F, 0, 0, 0]),
            (CMD_BIND_MARKING, vec![0xFF, 0x67, 0x00]),
        ] {
            let reply = short.clone();
            let (mut drv, log) = driver_with(Box::new(move |p| {
                p.starts_with(&code).then(|| reply.clone())
            }));
            let mut it = item("Молоко", 1.0, 89.9, 89.9, 10);
            it.good_code_data = Some(GoodCodeData {
                try_bar_code: Some(MARKING_CODE.to_string()),
                ..Default::default()
            });
            let res = drv.execute(&receipt(0, vec![it])).await;
            assert!(
                matches!(&res, Err(OpenKkmError::Protocol { message, .. }) if message.contains("аннулирован")),
                "{short:02X?}: {res:?}"
            );
            let log = sent(&log);
            if code != CMD_BIND_MARKING {
                assert_eq!(
                    with_code(&log, &CMD_OPERATION_V2).count(),
                    0,
                    "{short:02X?}"
                );
            }
            assert!(log.iter().any(|p| p.first() == Some(&0x88)), "{short:02X?}");
            assert_eq!(
                with_code(&log, &[0xFF, 0x45]).count(),
                0,
                "чек не закрывался"
            );
        }
    }

    #[tokio::test]
    async fn unusable_marking_code_is_an_error_not_silently_dropped() {
        let (mut drv, log) = driver();
        let mut it = item("Молоко", 1.0, 89.9, 89.9, 10);
        it.good_code_data = Some(GoodCodeData {
            cis: Some("0104630106789996215Mfu".to_string()),
            ..Default::default()
        });
        let res = drv.execute(&receipt(0, vec![it])).await;
        assert!(matches!(res, Err(OpenKkmError::Marking(_))), "{res:?}");
        assert!(sent(&log).is_empty());
    }

    #[test]
    fn marking_result_bits() {
        // Таблица 111 приказа ФНС России № ЕД-7-20/662@: «[М+]» и «[М]» не блокируют,
        // «[М-]» блокирует без AcceptOnBad.
        for ok in [0x0F, 0x03, 0x00, 0x10, 0x13] {
            assert!(!marking_result_is_bad(ok), "0x{ok:02X}");
        }
        for bad in [0x01, 0x05, 0x07, 0x11] {
            assert!(marking_result_is_bad(bad), "0x{bad:02X}");
        }
        // Значения вне таблицы: блокируют только при отрицательной проверке по битам.
        for unknown_bad in [0x04, 0x0D] {
            assert!(marking_result_is_bad(unknown_bad), "0x{unknown_bad:02X}");
        }
        for unknown_pass in [0x02, 0x08, 0x0C, 0x1F, 0x20, 0xFF] {
            assert!(!marking_result_is_bad(unknown_pass), "0x{unknown_pass:02X}");
        }
    }

    // Находка 10: нефискальная печать пробрасывает ошибки.
    #[tokio::test]
    async fn non_fiscal_print_error_is_propagated() {
        let (mut drv, _) = driver_with(Box::new(|p| {
            (p.first() == Some(&0x17)).then(|| vec![0x17, 0x6B])
        }));
        let req = CommandRequest {
            command: "PrintDocument".to_string(),
            num_device: 1,
            check_strings: Some(vec![CheckString {
                print_text: Some(PrintString {
                    text: "Строка".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let res = drv.execute(&req).await;
        assert!(
            matches!(res, Err(OpenKkmError::FiscalDevice { code: 0x6B, .. })),
            "{res:?}"
        );
    }

    /// Находка ревью: validate_check (вызывается ДО эквайринга) отклоняет всё, что отклонит
    /// пробитие, и не обращается к ККТ.
    #[test]
    fn validate_check_rejects_invalid_receipts_without_io() {
        let (drv, log) = driver();
        let good = || {
            let mut r = receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 20)]);
            r.cash = Some(10.0);
            r
        };
        assert!(drv.validate_check(&good()).is_ok());

        let mut cases: Vec<(&str, CommandRequest)> = Vec::new();
        let mut marked = item("Обувь", 1.0, 10.0, 10.0, 20);
        marked.package_quantity = Some(2);
        marked.good_code_data = Some(GoodCodeData {
            try_bar_code: Some(MARKING_CODE.to_string()),
            ..Default::default()
        });
        cases.push(("PackageQuantity", receipt(0, vec![marked])));
        let mut short_code = item("Обувь", 1.0, 10.0, 10.0, 20);
        short_code.good_code_data = Some(GoodCodeData {
            cis: Some("0104630106789996215Mfu".to_string()),
            ..Default::default()
        });
        cases.push(("неполный КМ", receipt(0, vec![short_code])));
        let mut tax_variant = good();
        tax_variant.tax_variant = Some("7".to_string());
        cases.push(("TaxVariant", tax_variant));
        cases.push((
            "TypeCheck",
            receipt(5, vec![item("Товар", 1.0, 10.0, 10.0, 20)]),
        ));
        cases.push((
            "ставка НДС",
            receipt(0, vec![item("Товар", 1.0, 10.0, 10.0, 33)]),
        ));
        cases.push((
            "цена",
            receipt(0, vec![item("Товар", 1.0, -10.0, 10.0, 20)]),
        ));
        cases.push((
            "количество",
            receipt(0, vec![item("Товар", 0.0, 10.0, 10.0, 20)]),
        ));
        cases.push(("нет позиций", receipt(0, vec![])));
        cases.push((
            "коррекция без даты",
            receipt(2, vec![item("Товар", 1.0, 10.0, 10.0, 20)]),
        ));
        let mut agent = item("Товар", 1.0, 10.0, 10.0, 20);
        agent.agent_sign = Some(9);
        cases.push(("признак агента", receipt(0, vec![agent])));
        let mut tz = good();
        tz.time_zone = Some(12);
        cases.push(("TimeZone", tz));
        let mut cash = good();
        cash.cash = Some(f64::NAN);
        cases.push(("Cash", cash));

        for (what, req) in &cases {
            let res = drv.validate_check(req);
            assert!(res.is_err(), "{what}: {res:?}");
            assert_eq!(
                res.as_ref().err().map(ToString::to_string),
                drv.build_receipt_plan(req).err().map(|e| e.to_string()),
                "{what}: та же проверка, что и при пробитии"
            );
        }
        // Нефискальная печать и прочие команды чеком не проверяются.
        let mut non_fiscal = receipt(5, vec![]);
        non_fiscal.is_fiscal_check = Some(false);
        assert!(drv.validate_check(&non_fiscal).is_ok());
        assert!(drv
            .validate_check(&CommandRequest {
                command: "PayByPaymentCard".into(),
                tax_variant: Some("9".into()),
                ..Default::default()
            })
            .is_ok());
        assert!(sent(&log).is_empty(), "validate_check обращался к ККТ");
    }

    /// Timeout = u64::MAX не должен приводить к панике (переполнение Instant + Duration).
    #[tokio::test]
    async fn huge_timeout_does_not_panic() {
        let (mut drv, _) = driver();
        let req = CommandRequest {
            command: "OpenShift".to_string(),
            num_device: 1,
            timeout: Some(u64::MAX),
            ..Default::default()
        };
        let res = drv.execute(&req).await;
        assert!(res.is_ok(), "{res:?}");
        assert!(protocol::deadline_after(Duration::MAX) > tokio::time::Instant::now());
    }

    /// Ответ `0x10` по протоколу: 16 байт, флаги ККТ (младший байт) — байт 3, режим — байт 5.
    fn short_status(mode: u8, flags_lo: u8) -> Vec<u8> {
        let mut r = vec![0u8; 16];
        r[0] = CMD_SHORT_STATUS;
        r[2] = 30;
        r[3] = flags_lo;
        r[5] = mode;
        r
    }

    fn get_data_kkt() -> CommandRequest {
        CommandRequest {
            command: "GetDataKKT".to_string(),
            num_device: 1,
            ..Default::default()
        }
    }

    // Находка: неполный ответ / неизвестный режим не должен сохранять прежнее состояние смены.
    #[tokio::test]
    async fn short_status_requires_full_reply_and_resets_unknown_mode() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let stage = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&stage);
        let (mut drv, _) = driver_with(Box::new(move |p| {
            // Короткий (0x10) и полный (0x11) запросы состояния получают один и тот же ответ.
            let code = *p.first()?;
            if code != 0x10 && code != 0x11 {
                return None;
            }
            let mut r = match sc.load(Ordering::SeqCst) {
                0 => short_status(0x04, 0x82),     // смена закрыта, бумага есть
                1 => short_status(0x02, 0x00),     // смена открыта, бумаги нет
                2 => short_status(0x08, 0x82), // открытый документ: состояние смены не определено
                _ => vec![CMD_SHORT_STATUS, 0x00], // неполный ответ: только код и ошибка
            };
            r[0] = code;
            Some(r)
        }));
        let state = |r: &Result<CommandResponse>| {
            r.as_ref()
                .ok()
                .and_then(|c| c.info.as_ref())
                .map(|i| (i.session_state, i.paper_over))
        };

        let r = drv.execute(&get_data_kkt()).await;
        assert_eq!(state(&r), Some((1, false)), "{r:?}");

        stage.store(1, Ordering::SeqCst);
        let r = drv.execute(&get_data_kkt()).await;
        assert_eq!(state(&r), Some((2, true)), "{r:?}");

        stage.store(2, Ordering::SeqCst);
        let r = drv.execute(&get_data_kkt()).await;
        assert_eq!(state(&r), Some((0, false)), "неизвестный режим → 0: {r:?}");

        stage.store(1, Ordering::SeqCst);
        assert_eq!(
            state(&drv.execute(&get_data_kkt()).await).map(|s| s.0),
            Some(2)
        );
        stage.store(3, Ordering::SeqCst);
        let r = drv.execute(&get_data_kkt()).await;
        assert!(r.is_err(), "неполный ответ 0x10 должен быть ошибкой: {r:?}");
        assert_eq!(
            drv.cached_info.session_state, 0,
            "после неполного ответа прежнее состояние смены не сохраняется"
        );
    }

    /// Журнал записей в порт: (момент виртуального времени, байты).
    type FrameLog = Arc<Mutex<Vec<(tokio::time::Instant, Vec<u8>)>>>;

    /// Кадр перезагрузки: `STX 06 FE F3 00 00 00 00 LRC`, LRC = 06^FE^F3 = 0x0B.
    const REBOOT_FRAME: [u8; 9] = [0x02, 0x06, 0xFE, 0xF3, 0x00, 0x00, 0x00, 0x00, 0x0B];

    /// ККТ, которая после кадра перезагрузки не отвечает ни на что `silent_enq` запросов ENQ
    /// (перезагрузка), затем снова работает. Журнал: (момент виртуального времени, байты).
    fn rebooting_kkt(mode: u8, silent_enq: usize) -> (ShtrihDriver, FrameLog) {
        rebooting_kkt_with(mode, silent_enq, SendFault::None)
    }

    /// Сбой отправки команды перезагрузки.
    #[derive(Clone, Copy, PartialEq)]
    enum SendFault {
        None,
        /// После чтения состояния ККТ не отвечает на ENQ (рукопожатие перед кадром).
        EnqAfterStatus,
        /// Запись кадра перезагрузки в порт завершается ошибкой.
        FrameWrite,
    }

    fn rebooting_kkt_with(
        mode: u8,
        silent_enq: usize,
        fault: SendFault,
    ) -> (ShtrihDriver, FrameLog) {
        let (mock, log) = rebooting_mock(mode, silent_enq, fault, 0, None);
        (ShtrihDriver::new(cfg(), Box::new(mock)), log)
    }

    /// Порт, чтение из которого после установки флага `hang` не завершается (тайм-аут чтения
    /// не соблюдается — проверку ограничивает только срок ожидания перезагрузки).
    struct HangingTransport {
        inner: MockTransport,
        hang: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl ByteTransport for HangingTransport {
        fn endpoint(&self) -> String {
            self.inner.endpoint()
        }
        fn is_connected(&self) -> bool {
            self.inner.is_connected()
        }
        async fn connect(&mut self) -> Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&mut self) {
            self.inner.disconnect().await;
        }
        async fn purge_rx(&mut self) {
            self.inner.purge_rx().await;
        }
        async fn write_all(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
            self.inner.write_all(data, timeout).await
        }
        async fn read_some(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
            if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.inner.read_some(buf, timeout).await
        }
    }

    /// Заглушка ККТ для перезагрузки: `silent_enq` ENQ после кадра остаются без ответа,
    /// затем `error_answers` запросов состояния `0x10` получают ответ с кодом ошибки `0x50`;
    /// `hang` устанавливается при записи кадра перезагрузки.
    fn rebooting_mock(
        mode: u8,
        silent_enq: usize,
        fault: SendFault,
        error_answers: usize,
        hang: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> (MockTransport, FrameLog) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let log = Arc::new(Mutex::new(Vec::new()));
        let lc = Arc::clone(&log);
        let rebooted = AtomicBool::new(false);
        let status_read = AtomicBool::new(false);
        let silent = AtomicUsize::new(silent_enq);
        let errors = AtomicUsize::new(error_answers);
        let mock = MockTransport::with_responder("shtrih-reboot", move |w| {
            if let Ok(mut g) = lc.lock() {
                g.push((tokio::time::Instant::now(), w.to_vec()));
            }
            if w == REBOOT_FRAME {
                rebooted.store(true, Ordering::SeqCst);
                if let Some(h) = &hang {
                    h.store(true, Ordering::SeqCst);
                }
                return vec![];
            }
            if w == [protocol::ENQ] {
                if fault == SendFault::EnqAfterStatus && status_read.load(Ordering::SeqCst) {
                    return vec![MockAction::Timeout];
                }
                let left = silent.load(Ordering::SeqCst);
                if rebooted.load(Ordering::SeqCst) && left > 0 {
                    silent.store(left - 1, Ordering::SeqCst);
                    return vec![MockAction::Timeout];
                }
                return vec![MockAction::Bytes(vec![protocol::NAK])];
            }
            if w.first() == Some(&protocol::STX) && w.len() >= 4 {
                let payload = &w[2..w.len() - 1];
                let resp = match payload {
                    [CMD_SHORT_STATUS, ..]
                        if rebooted.load(Ordering::SeqCst) && errors.load(Ordering::SeqCst) > 0 =>
                    {
                        errors.fetch_sub(1, Ordering::SeqCst);
                        vec![CMD_SHORT_STATUS, 0x50]
                    }
                    [CMD_SHORT_STATUS, ..] => {
                        status_read.store(true, Ordering::SeqCst);
                        short_status(mode, 0x82)
                    }
                    _ => default_response(payload),
                };
                let mut out = vec![protocol::ACK];
                out.extend_from_slice(&protocol::encode_frame(&resp).unwrap_or_default());
                return vec![MockAction::Bytes(out)];
            }
            vec![]
        });
        if fault == SendFault::FrameWrite {
            mock.fail_write_of(REBOOT_FRAME.to_vec());
        }
        (mock, log)
    }

    /// Моменты проверок связи после кадра перезагрузки: первый ENQ каждой серии.
    fn probe_times(log: &[(tokio::time::Instant, Vec<u8>)]) -> Vec<Duration> {
        let Some(at) = log.iter().position(|(_, w)| w == &REBOOT_FRAME) else {
            return Vec::new();
        };
        let t0 = log[at].0;
        let mut probes: Vec<Duration> = Vec::new();
        for (t, w) in &log[at + 1..] {
            if w == &[protocol::ENQ] && probes.last().is_none_or(|p| t0 + *p != *t) {
                probes.push(*t - t0);
            }
        }
        probes
    }

    fn restart_request(timeout: Option<u64>) -> CommandRequest {
        CommandRequest {
            command: "RestartKKT".to_string(),
            num_device: 1,
            timeout,
            ..Default::default()
        }
    }

    /// Кадр перезагрузки — ровно `FE F3 00 00 00 00` с LRC; после кадра ответ не ждётся
    /// (никаких ENQ сразу после него): ранняя проверка через 3 с, связь восстанавливается по
    /// графику производителя — первая попытка через 10 с, далее каждые 5 с. Перерыв связи был,
    /// затем ККТ ответила — «перезагружена». Смена открыта — перезагрузка выполняется.
    #[tokio::test(start_paused = true)]
    async fn restart_sends_reboot_frame_without_waiting_and_reconnects_by_schedule() -> Result<()> {
        // Ранняя проверка и две попытки связи (по 3 ENQ каждая) остаются без ответа — ККТ ещё
        // загружается.
        let (mut drv, log) = rebooting_kkt(0x02, 9);
        let resp = drv.execute(&restart_request(Some(60))).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
        assert!(resp.message.contains("снова на связи"), "{}", resp.message);
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        let at = log.iter().position(|(_, w)| w == &REBOOT_FRAME);
        let Some(at) = at else {
            return Err(OpenKkmError::Internal(format!(
                "кадр перезагрузки не отправлен: {log:?}"
            )));
        };
        assert_eq!(
            log.iter().filter(|(_, w)| w == &REBOOT_FRAME).count(),
            1,
            "перезагрузка не повторяется"
        );
        assert!(
            !log.iter()
                .any(|(_, w)| w.get(2..4) == Some(&[0xFE, 0xED][..])),
            "команда DFU не отправляется"
        );
        assert_eq!(
            log.get(at.wrapping_sub(1)).map(|(_, w)| w.clone()),
            Some(vec![protocol::ENQ]),
            "перед кадром — ENQ (ожидание команды)"
        );
        let probes = probe_times(&log);
        assert_eq!(
            probes.first().copied(),
            Some(Duration::from_secs(3)),
            "после кадра ответ не ждётся, ранняя проверка — через 3 с: {probes:?}"
        );
        assert_eq!(
            probes,
            vec![
                Duration::from_secs(3),
                Duration::from_secs(10),
                Duration::from_secs(15),
                Duration::from_secs(20)
            ],
            "первая попытка по графику — через 10 с, далее каждые 5 с"
        );
        Ok(())
    }

    /// ККТ отвечала на каждую проверку без перерыва связи: перезагрузка не подтверждена —
    /// ошибка `NotConfirmed`, а не «перезагружена»; ожидание — до первой попытки по графику.
    #[tokio::test(start_paused = true)]
    async fn restart_without_gap_is_not_confirmed() {
        let (mut drv, log) = rebooting_kkt(0x02, 0);
        let res = drv.execute(&restart_request(Some(60))).await;
        assert!(
            matches!(&res, Err(OpenKkmError::NotConfirmed(m))
                if m.contains("перерыва связи не было") && m.contains("ККТ на связи")
                    && m.contains("кнопкой питания")),
            "{res:?}"
        );
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(log.iter().filter(|(_, w)| w == &REBOOT_FRAME).count(), 1);
        assert_eq!(
            probe_times(&log),
            vec![Duration::from_secs(3), Duration::from_secs(10)],
            "ранняя проверка и первая попытка по графику"
        );
    }

    /// Сбой отправки команды перезагрузки (ENQ без ответа или ошибка записи кадра): ошибка
    /// «команда не отправлена» с порядком действий, без ожидания и опроса ККТ.
    #[tokio::test(start_paused = true)]
    async fn restart_send_failure_is_error_without_polling() {
        for fault in [SendFault::EnqAfterStatus, SendFault::FrameWrite] {
            let (mut drv, log) = rebooting_kkt_with(0x02, 0, fault);
            let started = tokio::time::Instant::now();
            let res = drv.execute(&restart_request(Some(60))).await;
            assert!(
                matches!(&res, Err(OpenKkmError::DeviceInactive(m))
                    if m.contains("команда перезагрузки не отправлена")
                        && m.contains("кнопкой питания")),
                "{res:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "ожидания связи не было: {:?}",
                started.elapsed()
            );
            let log = log.lock().map(|g| g.clone()).unwrap_or_default();
            assert!(!log.iter().any(|(_, w)| w == &REBOOT_FRAME), "{log:?}");
            assert_eq!(
                log.last().map(|(_, w)| w.clone()),
                Some(vec![protocol::ENQ]),
                "после сбоя ККТ не опрашивается: {log:?}"
            );
        }
    }

    /// Открытый документ (режим 8): кадр перезагрузки не отправляется.
    #[tokio::test]
    async fn restart_refused_with_open_document() {
        let (mut drv, log) = rebooting_kkt(0x08, 0);
        let res = drv.execute(&restart_request(None)).await;
        assert!(
            matches!(&res, Err(OpenKkmError::InvalidRequest(m)) if m.contains("открыт документ")),
            "{res:?}"
        );
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(!log.iter().any(|(_, w)| w == &REBOOT_FRAME));
    }

    /// ККТ не вернулась за тайм-аут команды: ошибка с порядком действий, без повтора.
    #[tokio::test(start_paused = true)]
    async fn restart_not_back_in_time_reports_algorithm() {
        let (mut drv, log) = rebooting_kkt(0x04, usize::MAX);
        let res = drv.execute(&restart_request(Some(30))).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m))
                if m.contains("не ответила за 30 с") && m.contains("кнопкой питания")),
            "{res:?}"
        );
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(log.iter().filter(|(_, w)| w == &REBOOT_FRAME).count(), 1);
    }

    /// Ревью: ККТ ответила на раннюю проверку кодом ошибки (она на связи), затем нормальным
    /// состоянием — перерыва связи не было, перезагрузка не подтверждена.
    #[tokio::test(start_paused = true)]
    async fn restart_device_error_answer_is_not_a_gap() {
        let (mock, log) = rebooting_mock(0x02, 0, SendFault::None, 1, None);
        let mut drv = ShtrihDriver::new(cfg(), Box::new(mock));
        let res = drv.execute(&restart_request(Some(60))).await;
        assert!(
            matches!(&res, Err(OpenKkmError::NotConfirmed(m)) if m.contains("перерыва связи не было")),
            "{res:?}"
        );
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            probe_times(&log),
            vec![Duration::from_secs(3), Duration::from_secs(10)]
        );
    }

    /// Сбой связи (нет ответа на ENQ), затем нормальное состояние — «перезагружена».
    #[tokio::test(start_paused = true)]
    async fn restart_link_failure_then_answer_is_confirmed() -> Result<()> {
        let (mut drv, log) = rebooting_kkt(0x02, 3);
        let resp = drv.execute(&restart_request(Some(60))).await?;
        assert_eq!(resp.status, ExecuteStatus::Ok, "{resp:?}");
        assert!(resp.message.contains("снова на связи"), "{}", resp.message);
        // Ревью: проверки после перезагрузки — только `0x10`, без запроса модели `0xFC`
        // (его зависание засчитывалось бы как перерыв связи).
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        let at = log
            .iter()
            .position(|(_, w)| w == &REBOOT_FRAME)
            .ok_or_else(|| OpenKkmError::Internal("нет кадра перезагрузки".into()))?;
        let after: Vec<&Vec<u8>> = log[at + 1..]
            .iter()
            .map(|(_, w)| w)
            .filter(|w| w.first() == Some(&protocol::STX))
            .collect();
        assert!(!after.is_empty());
        assert!(
            after.iter().all(|w| w.get(2) == Some(&CMD_SHORT_STATUS)),
            "{after:02X?}"
        );
        Ok(())
    }

    /// После перерыва ККТ отвечает только кодом ошибки — «отвечает с ошибкой», не
    /// «перезагружена».
    #[tokio::test(start_paused = true)]
    async fn restart_error_answers_after_gap_are_reported() {
        let (mock, _log) = rebooting_mock(0x02, 3, SendFault::None, usize::MAX, None);
        let mut drv = ShtrihDriver::new(cfg(), Box::new(mock));
        let res = drv.execute(&restart_request(Some(60))).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m))
                if m.contains("снова отвечает, но с ошибкой") && m.contains("0x50")),
            "{res:?}"
        );
    }

    /// Ревью: ранняя проверка зависла и исчерпала срок команды — она обрывается по сроку,
    /// попытка по графику (10 с) не делается, ответ «не ответила за 5 с».
    #[tokio::test(start_paused = true)]
    async fn restart_slow_probe_is_bounded_by_budget() {
        let hang = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mock, log) = rebooting_mock(0x02, 0, SendFault::None, 0, Some(Arc::clone(&hang)));
        let mut drv = ShtrihDriver::new(cfg(), Box::new(HangingTransport { inner: mock, hang }));
        let started = tokio::time::Instant::now();
        let res = drv.execute(&restart_request(Some(5))).await;
        assert!(
            matches!(&res, Err(OpenKkmError::DeviceInactive(m)) if m.contains("не ответила за 5 с")),
            "{res:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
        let log = log.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            probe_times(&log),
            vec![Duration::from_secs(3)],
            "попытки после срока нет"
        );
    }

    #[test]
    fn reboot_blocker_modes() {
        assert!(reboot_blocker(0x02, 0).is_none());
        assert!(reboot_blocker(0x03, 0).is_none());
        assert!(reboot_blocker(0x04, 0).is_none());
        assert!(reboot_blocker(0x08, 0).is_some());
        assert!(
            reboot_blocker(0x18, 0).is_some(),
            "старший полубайт — статус режима"
        );
        assert!(reboot_blocker(0x0D, 0).is_some());
        assert!(reboot_blocker(0x02, 5).is_some());
    }
}
