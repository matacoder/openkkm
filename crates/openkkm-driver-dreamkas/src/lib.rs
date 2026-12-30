//! Дримкас Вики Принт / Пирит. Один экземпляр обслуживает единственный актор ККТ.
mod document;
pub mod protocol;

use async_trait::async_trait;
use chrono::{Local, NaiveDate, NaiveDateTime, Utc};
use openkkm_core::{
    api::{KktInfo, UnitListItem},
    config::DreamkasConfig,
    CommandRequest, CommandResponse, DeviceConfig, DeviceDriver, OpenKkmError as Error, Result,
    TransportConfig,
};
use openkkm_transport::ByteTransport;
use protocol::malformed;
use std::time::Duration;

pub struct DreamkasDriver {
    config: DeviceConfig,
    settings: DreamkasConfig,
    io: Box<dyn ByteTransport>,
    id: u8,
    timeout: Duration,
    info: KktInfo,
}

fn field(data: &[String], index: usize) -> Result<&str> {
    data.get(index)
        .map(String::as_str)
        .ok_or_else(|| malformed("Неполный ответ ККТ"))
}
fn number(data: &[String], index: usize) -> Result<u64> {
    let value = field(data, index)?;
    if value.is_empty() {
        return Ok(0);
    }
    value
        .parse()
        .map_err(|_| malformed("Некорректное число в ответе ККТ"))
}
fn version(code: u64) -> String {
    match code {
        2 => "1.05".into(),
        4 => "1.2".into(),
        _ => String::new(),
    }
}
fn date(raw: &str) -> String {
    NaiveDate::parse_from_str(raw, "%d%m%y")
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}
fn session(flags: u64) -> u8 {
    if flags & 8 != 0 {
        3
    } else if flags & 4 != 0 {
        2
    } else {
        1
    }
}

fn receipt(
    resp: &mut CommandResponse,
    data: &[String],
    fn_number: &str,
    n: u8,
    total: u64,
) -> Result<()> {
    let fd = number(data, 3)?;
    let fp = field(data, 4)?;
    let shift = number(data, 5)?;
    let check = number(data, 6)?;
    let dt = NaiveDateTime::parse_from_str(
        &format!("{}{}", field(data, 7)?, field(data, 8)?),
        "%d%m%y%H%M%S",
    )
    .map_err(|_| malformed("Нет даты и времени закрытия чека"))?;
    if fd == 0
        || shift == 0
        || check == 0
        || fp.is_empty()
        || !fp.bytes().all(|b| b.is_ascii_digit())
        || fn_number.is_empty()
    {
        return Err(malformed("Нет фискальных реквизитов закрытого чека"));
    }
    resp.check_number = Some(fd);
    resp.session_number = Some(shift);
    resp.session_check_number = Some(check);
    resp.qr_code = Some(format!(
        "t={}&s={}&fn={fn_number}&i={fd}&fp={fp}&n={n}",
        dt.format("%Y%m%dT%H%M"),
        document::rub(total)
    ));
    Ok(())
}

impl DreamkasDriver {
    pub fn new(config: DeviceConfig, io: Box<dyn ByteTransport>) -> Self {
        Self {
            settings: config.dreamkas.clone().unwrap_or_default(),
            config,
            io,
            id: 0x20,
            timeout: Duration::from_secs(5),
            info: KktInfo::default(),
        }
    }

    // Актор повторяет безопасный опрос после сброса порта без отдельного init.
    async fn ensure_ready(&mut self) -> Result<()> {
        if !self.io.is_connected() || self.info.kkt_number.is_empty() {
            self.init().await?;
        }
        Ok(())
    }

    async fn send(&mut self, cmd: u8, args: &[String]) -> Result<Vec<String>> {
        let request = protocol::frame(&self.settings.comm_password, self.id, cmd, args)?;
        self.id = if self.id == 0xf0 { 0x20 } else { self.id + 1 };
        let result = tokio::time::timeout(
            self.timeout,
            protocol::exchange(self.io.as_mut(), &request, cmd, self.timeout),
        )
        .await
        .unwrap_or_else(|_| {
            Err(Error::Timeout {
                timeout_ms: self.timeout.as_millis() as u64,
                context: format!("Пирит 0x{cmd:02X}"),
            })
        });
        match result {
            Err(e) if cmd == 0x31 && !matches!(e, Error::FiscalDevice { .. }) => {
                Err(Error::Indeterminate(format!(
                    "Нет подтверждения закрытия документа. Проверьте ФН перед повтором. {e}"
                )))
            }
            other => other,
        }
    }

    async fn query(&mut self, cmd: u8, index: u8) -> Result<Vec<String>> {
        let data = self.send(cmd, &[index.to_string()]).await?;
        if number(&data, 0)? != u64::from(index) {
            return Err(malformed("Неверный номер запроса в ответе"));
        }
        Ok(data)
    }

    async fn value(&mut self, cmd: u8, index: u8) -> Result<String> {
        Ok(field(&self.query(cmd, index).await?, 1)?.into())
    }

    async fn refresh(&mut self) -> Result<(u64, u64, u64, u64)> {
        let mut status = self.send(0x00, &[]).await?;
        if number(&status, 1)? & 1 != 0 {
            let now = Local::now();
            self.send(
                0x10,
                &[
                    now.format("%d%m%y").to_string(),
                    now.format("%H%M%S").to_string(),
                ],
            )
            .await?;
            status = self.send(0x00, &[]).await?;
        }
        let flags = number(&status, 1)?;
        let doc = number(&status, 2)?;
        let fatal = number(&status, 0)?;
        let kkt_number = self.value(0x02, 1).await?;
        let inn_organization = self.value(0x02, 3).await?;
        let reg_number = self.value(0x02, 4).await?;
        let fn_date_end = date(&self.value(0x02, 14).await?);
        let fn_number = self.value(0x78, 1).await?;
        let shift = self.query(0x78, 6).await?;
        let ofd = self.query(0x78, 7).await?;
        let ffd = self.query(0x78, 14).await?;
        let pending = number(&ofd, 2)?;
        let exchange = number(&ofd, 1)?;
        let ffd_version = version(number(&ffd, 3)?);
        let ffd_version_fn = if ffd_version == "1.2" {
            version(number(&self.query(0x78, 22).await?, 1)?)
        } else {
            ffd_version.clone()
        };
        self.info = KktInfo {
            kkt_number,
            inn_organization,
            reg_number,
            fn_date_end,
            fn_number,
            session_state: session(flags),
            fn_is_fiscal: flags & 0x32 == 0 && fatal == 0,
            ffd_version_fn,
            ffd_version,
            ffd_version_kkt: version(number(&ffd, 5)?),
            ofd_num_error_doc: pending,
            ofd_error: if pending > 0 && exchange & 1 == 0 {
                "Нет соединения с ОФД".into()
            } else {
                String::new()
            },
            ofd_date_error_doc: ofd.get(4).map(|d| date(d)).unwrap_or_default(),
            ..Default::default()
        };
        Ok((number(&shift, 1)?, doc, fatal, exchange))
    }

    async fn run_document(&mut self, r: &CommandRequest, out: &mut CommandResponse) -> Result<()> {
        let plan = document::build(r, &self.settings, self.info.ffd_version == "1.2")?;
        if plan.fiscal.is_some()
            && (self.info.fn_number.is_empty()
                || self.info.ffd_version.is_empty()
                || !self.info.fn_is_fiscal)
        {
            return Err(Error::DeviceInactive(
                "Проверьте фискальный режим, номер ФН и версию ФФД".into(),
            ));
        }
        if r.cancel_opened_check == Some(true) && number(&self.send(0, &[]).await?, 2)? & 15 != 0 {
            self.send(0x32, &[]).await?;
        }
        let copies = if matches!(r.command.as_str(), "PrintSlip" | "PrintDocument") {
            r.number_copies.unwrap_or(1).clamp(1, 3)
        } else {
            1
        };
        for _ in 0..copies {
            for (idx, (cmd, args)) in plan.commands.iter().enumerate() {
                let data = match self.send(*cmd, args).await {
                    Ok(data) => data,
                    Err(e) => {
                        // До подтверждения открытия чужой документ не трогаем. После потери
                        // ответа на закрытие нельзя аннулировать или повторно отправлять чек.
                        if idx != 0 && !matches!(e, Error::Indeterminate(_)) {
                            let _ = self.send(0x32, &[]).await;
                        }
                        return Err(e);
                    }
                };
                if *cmd == 0x31 {
                    if let Some((n, total)) = plan.fiscal {
                        receipt(out, &data, &self.info.fn_number, n, total).map_err(|e| {
                            Error::Indeterminate(format!("Проверьте последний чек в ФН. {e}"))
                        })?
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl DeviceDriver for DreamkasDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }
    async fn init(&mut self) -> Result<()> {
        self.info = KktInfo::default();
        self.timeout = Duration::from_secs(5);
        self.io.ensure_connected(3).await?;
        protocol::probe(self.io.as_mut(), self.timeout).await?;
        self.refresh().await?;
        Ok(())
    }
    fn validate_check(&self, r: &CommandRequest) -> Result<()> {
        if r.command == "RegisterCheck" && r.is_fiscal_check != Some(false) {
            document::build(r, &self.settings, self.info.ffd_version == "1.2")?;
        }
        Ok(())
    }
    async fn prepare_check(&mut self, r: &CommandRequest) -> Result<()> {
        self.ensure_ready().await?;
        self.validate_check(r)?;
        if r.command == "RegisterCheck" && r.is_fiscal_check != Some(false) {
            let status = self.send(0x00, &[]).await?;
            let flags = number(&status, 1)?;
            // Фатальные ошибки, незавершённый старт или закрытие смены,
            // нефискальный режим, просроченная смена, закрытый или незарегистрированный ФН.
            if number(&status, 0)? != 0
                || flags & 0x13b != 0
                || self.info.fn_number.is_empty()
                || self.info.ffd_version.is_empty()
            {
                return Err(Error::DeviceInactive(
                    "Проверьте флаги ККТ, состояние смены и ФН до оплаты".into(),
                ));
            }
            if number(&status, 2)? & 15 != 0 && r.cancel_opened_check != Some(true) {
                return Err(Error::DeviceInactive(
                    "Перед оплатой завершите открытый документ".into(),
                ));
            }
        }
        Ok(())
    }
    async fn execute(&mut self, r: &CommandRequest) -> Result<CommandResponse> {
        self.ensure_ready().await?;
        self.timeout = Duration::from_secs(r.timeout.unwrap_or(30).clamp(1, 120));
        let mut out = CommandResponse::ok(
            &r.command,
            r.id_command.clone().unwrap_or_default(),
            self.config.num_device,
        );
        match r.command.as_str() {
            "GetDataKKT" | "DeviceTest" | "OfdReport" => {
                let (shift, doc, fatal, ofd) = self.refresh().await?;
                out.info = Some(self.info.clone());
                out.session_number = Some(shift);
                out.message = format!("Тип открытого документа {} (0 — закрыт), состояние {}, фатальные флаги {fatal}, флаги ОФД {ofd}", doc & 15, doc >> 4);
            }
            "OpenShift" | "CloseShift" | "XReport" | "ReportX" => {
                let cmd = match r.command.as_str() {
                    "OpenShift" => 0x23,
                    "CloseShift" => 0x21,
                    _ => 0x20,
                };
                let mut args = vec![document::operator(r, &self.settings)?];
                if cmd == 0x21 {
                    args.push("0".into())
                }
                self.send(cmd, &args).await?;
            }
            "OpenCashDrawer" | "PrintOpenCashDrawer" => {
                self.send(0x80, &["150".into()]).await?;
            }
            "CancelCheck" => {
                self.send(0x32, &[]).await?;
            }
            "RegisterCheck" | "PrintDocument" | "PrintSlip" | "PrintSbpQr" | "DepositingCash"
            | "PaymentCash" => {
                self.run_document(r, &mut out).await?;
                if matches!(r.command.as_str(), "DepositingCash" | "PaymentCash") {
                    out.cash = r.amount
                }
            }
            other => {
                return Err(Error::UnsupportedCommand(format!(
                    "Пирит не поддерживает {other}"
                )))
            }
        }
        Ok(out)
    }
    fn list_item(&self, active: bool) -> UnitListItem {
        let c = &self.config;
        let i = &self.info;
        let (ip, port) = match &c.transport {
            TransportConfig::Serial {
                port, baud_rate, ..
            } => (String::new(), format!("{port}@{baud_rate}")),
            TransportConfig::Tcp { host, port, .. } => (host.clone(), port.to_string()),
            _ => Default::default(),
        };
        UnitListItem {
            num_device: c.num_device,
            id_device: c.id_device.clone(),
            on_off: c.enabled,
            active,
            type_device: c.kind.kkm_type_device().into(),
            id_type_device: c.kind.kkm_id_type_device().into(),
            ip,
            port,
            name_device: c.name.clone(),
            unit_name: c.name.clone(),
            add_date: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            kkt_number: i.kkt_number.clone(),
            inn: i.inn_organization.clone(),
            inn_kkm: i.inn_organization.clone(),
            reg_number: i.reg_number.clone(),
            fn_number: i.fn_number.clone(),
            fn_date_end: i.fn_date_end.clone(),
            fn_is_fiscal: i.fn_is_fiscal,
            ofd_error: i.ofd_error.clone(),
            ofd_num_error_doc: i.ofd_num_error_doc,
            ofd_date_error_doc: i.ofd_date_error_doc.clone(),
            ffd_version: i.ffd_version.clone(),
            ffd_version_kkt: i.ffd_version_kkt.clone(),
            ffd_version_fn: i.ffd_version_fn.clone(),
            is_register_check: true,
            ..Default::default()
        }
    }
    async fn reset_connection(&mut self) {
        self.io.disconnect().await;
        self.info = KktInfo::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shift_and_versions() {
        assert_eq!([session(0), session(4), session(12)], [1, 2, 3]);
        assert_eq!(version(2), "1.05");
        assert_eq!(version(4), "1.2");
        assert!(version(0).is_empty());
    }
}
