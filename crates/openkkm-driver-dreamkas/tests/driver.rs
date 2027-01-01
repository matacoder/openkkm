use encoding_rs::IBM866;
use openkkm_core::{CommandRequest, DeviceDriver, OpenKkmError};
use openkkm_driver_dreamkas::DreamkasDriver;
use openkkm_transport::mock::{MockAction, MockState, MockTransport};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Log = Arc<Mutex<MockState>>;

fn answer(p: &[u8], error: &str, fields: &str) -> MockAction {
    let mut b = vec![2, p[5], p[6], p[7]];
    b.extend(error.bytes());
    b.extend(fields.replace('|', "\x1c").bytes());
    b.push(3);
    let sum = b[1..].iter().fold(0, |x, b| x ^ b);
    b.extend(format!("{sum:02X}").bytes());
    MockAction::Bytes(b)
}

async fn setup(fault: &'static str) -> Test<(DreamkasDriver, Log)> {
    let first = AtomicBool::new(true);
    let io = MockTransport::with_responder("Пирит", move |p| {
        if p == [5] {
            return vec![MockAction::Bytes(vec![6])];
        }
        let cmd = &p[6..8];
        let arg = p[8..].split(|b| *b == 28).next().unwrap_or_default();
        let fields = match (cmd, arg) {
            (b"00", _) if first.swap(false, Ordering::Relaxed) => "0|1|0|",
            (b"00", _) => "0|12|34|",
            (b"02", b"1") => "1|123|",
            (b"02", b"3") => "3|7700000000|",
            (b"02", b"4") => "4|987|",
            (b"02", b"14") => "14|311228|",
            (b"78", b"1") => "1|9280000000000012|",
            (b"78", b"6") => "6|12|1|4|",
            (b"78", b"7") => "7|2|3|10|281226|131415|",
            (b"78", b"22") => "22|4|4|",
            (b"78", b"14") => "14|1|1|4|1|4|",
            (b"31", _) if fault == "обрыв" => return vec![MockAction::Disconnect],
            (b"31", _) if fault == "таймаут" => return vec![MockAction::Timeout],
            (b"31", _) if fault == "неполный" => "1|2|",
            (b"42", _) if fault == "бумага" => return vec![answer(p, "08", "")],
            (b"31", _) => "1|2||17|12345|12|5|301226|101112|",
            _ => "",
        };
        vec![answer(p, "00", fields)]
    });
    io.set_max_read_chunk(1);
    let log = io.state.clone();
    let cfg = serde_json::from_value(
        json!({"num_device":1,"id_device":"П","name":"Касса","kind":"DreamkasPirit","dreamkas":{"cashier_name":"Иванов","cashier_inn":"123456789012"}}),
    )?;
    let mut drv = DreamkasDriver::new(cfg, Box::new(io));
    drv.init().await?;
    Ok((drv, log))
}

fn sent(log: &Log) -> Test<Vec<String>> {
    Ok(log
        .lock()
        .map_err(|_| "Блокировка")?
        .sent_frames
        .iter()
        .filter(|p| p.len() > 1)
        .map(|p| IBM866.decode(&p[6..p.len() - 3]).0.replace('\x1c', "|"))
        .collect())
}
fn check(t: i32, tax: i32) -> Test<CommandRequest> {
    Ok(serde_json::from_value(
        json!({"Command":"RegisterCheck","TypeCheck":t,"Cash":10,"CheckStrings":[{"Register":{"Name":"Чай","Quantity":2,"Price":5,"Amount":10,"Tax":tax}}]}),
    )?)
}

#[tokio::test]
async fn status_and_shifts() -> Test {
    let (mut d, log) = setup("").await?;
    let request = |name: &str| CommandRequest {
        command: name.into(),
        ..Default::default()
    };
    let out = d.execute(&request("GetDataKKT")).await?;
    assert_eq!(out.session_number, Some(12));
    assert!(out.message.contains("документа 2"));
    let i = out.info.ok_or("Нет сведений")?;
    assert_eq!(i.session_state, 3);
    assert_eq!(i.ffd_version, "1.2");
    assert_eq!(i.fn_date_end, "2028-12-31");
    assert_eq!(i.kkt_number, "123");
    assert_eq!(i.reg_number, "987");
    assert_eq!(i.ofd_num_error_doc, 3);
    for cmd in [
        "OpenShift",
        "XReport",
        "CloseShift",
        "OpenCashDrawer",
        "CancelCheck",
    ] {
        d.execute(&request(cmd)).await?;
    }
    let rows = sent(&log)?;
    assert_eq!(rows.iter().filter(|s| s.starts_with("10")).count(), 1);
    assert!(rows.ends_with(&[
        "23123456789012&Иванов|".into(),
        "20123456789012&Иванов|".into(),
        "21123456789012&Иванов|0|".into(),
        "80150|".into(),
        "32".into()
    ]));
    Ok(())
}

#[tokio::test]
async fn receipts_and_vat() -> Test {
    let (mut d, log) = setup("").await?;
    for (t, kind, n, tax, index) in [
        (0, 2, 1, 20, 0),
        (1, 3, 2, 10, 1),
        (10, 6, 3, 0, 2),
        (11, 7, 4, -1, 3),
        (0, 2, 1, 120, 4),
        (1, 3, 2, 110, 5),
    ] {
        let mut r = check(t, tax)?;
        if t == 1 {
            r.electronic_payment = r.cash.take()
        }
        let out = d.execute(&r).await?;
        assert_eq!(out.check_number, Some(17));
        assert_eq!(out.session_number, Some(12));
        assert_eq!(out.session_check_number, Some(5));
        assert_eq!(
            out.qr_code,
            Some(format!(
                "t=20261230T1011&s=10.00&fn=9280000000000012&i=17&fp=12345&n={n}"
            ))
        );
        let rows = sent(&log)?;
        let tail = &rows[rows.len() - 4..];
        assert!(tail[0].starts_with(&format!("30{kind}|")));
        assert!(tail[1].starts_with(&format!("42Чай||2|5.00|{index}|")));
        assert_eq!(tail[2], if t == 1 { "471|10.00|" } else { "470|10.00|" });
    }
    Ok(())
}

#[tokio::test]
async fn unsupported_before_open() -> Test {
    let (mut d, log) = setup("").await?;
    let before = sent(&log)?;
    for tax in [5, 7, 22, 105, 107, 122] {
        let r = check(0, tax)?;
        assert!(d.validate_check(&r).is_err());
        assert!(d.execute(&r).await.is_err());
    }
    let mut r = check(0, 20)?;
    r.internet_mode = Some(true);
    assert!(d.execute(&r).await.is_err());
    // STD-06: реквизиты 2027 года отклоняются с понятной причиной и без обмена с ККТ.
    for (kind, text) in [
        ("ausn", "АУСН"),
        ("distance", "дистанционной"),
        ("currency", "цифровая валюта"),
    ] {
        let mut r = check(0, 20)?;
        r.tax_variant = (kind == "ausn").then(|| "ausn_income".to_string());
        for item in r
            .check_strings
            .iter_mut()
            .flatten()
            .filter_map(|l| l.register.as_mut())
        {
            item.distance_sale = Some(kind == "distance");
            item.digital_currency = Some(kind == "currency");
        }
        let error = d
            .validate_check(&r)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            error.contains("Касса Дримкас") && error.contains(text),
            "{error}"
        );
        assert!(d.execute(&r).await.is_err());
    }
    assert_eq!(sent(&log)?, before);
    Ok(())
}

#[tokio::test]
async fn corrections_and_payments() -> Test {
    let (mut d, log) = setup("").await?;
    for (t, bits) in [(2, 5), (3, 69), (12, 7), (13, 71)] {
        let mut r = check(t, 20)?;
        r.correction_base_date = Some("2026-12-29".into());
        r.correction_base_number = Some("Акт".into());
        r.correction_type = Some(1);
        r.tax_variant = Some("1".into());
        r.cash = None;
        r.credit = Some(3.0);
        r.advance_payment = Some(2.0);
        r.cash_provision = Some(5.0);
        r.client_info = Some("Иванов".into());
        r.client_inn = Some("123456789012".into());
        d.execute(&r).await?;
        let rows = sent(&log)?;
        assert!(rows.contains(&format!("58123456789012&Иванов||||||{bits}|291226|Акт|")));
        assert!(rows.contains(&"4713|2.00|".into()));
        assert!(rows.contains(&"4714|3.00|".into()));
        assert!(rows.contains(&"4715|5.00|".into()));
        assert!(rows
            .last()
            .is_some_and(|s| s.ends_with("|Иванов|123456789012|")));
    }
    Ok(())
}

#[tokio::test]
async fn cash_and_printing() -> Test {
    let (mut d, log) = setup("").await?;
    for name in ["DepositingCash", "PaymentCash", "PrintSbpQr"] {
        d.execute(&CommandRequest {
            command: name.into(),
            amount: Some(12.34),
            code_qr: Some("СБП".into()),
            ..Default::default()
        })
        .await?;
    }
    let r = serde_json::from_value(
        json!({"Command":"PrintDocument","CheckStrings":[{"PrintText":{"Text":"Слип"}},{"BarCode":{"BarcodeType":"QR","Barcode":"СБП"}}]}),
    )?;
    d.execute(&r).await?;
    let rows = sent(&log)?;
    for prefix in ["304|", "305|", "301|", "40Слип|"] {
        assert!(rows.iter().any(|s| s.starts_with(prefix)))
    }
    assert_eq!(rows.iter().filter(|s| *s == "48|12.34|").count(), 2);
    assert_eq!(rows.iter().filter(|s| *s == "410|8|0|8|СБП|").count(), 2);
    Ok(())
}

#[tokio::test]
async fn lost_close_is_never_repeated() -> Test {
    for fault in ["обрыв", "таймаут", "неполный"] {
        let (mut d, log) = setup(fault).await?;
        assert!(matches!(
            d.execute(&check(0, 20)?).await,
            Err(OpenKkmError::Indeterminate(_))
        ));
        let rows = sent(&log)?;
        assert_eq!(rows.iter().filter(|s| s.starts_with("31")).count(), 1);
        assert!(!rows.contains(&"32".into()));
    }
    Ok(())
}
#[tokio::test]
async fn rejected_item_cancelled() -> Test {
    let (mut d, log) = setup("бумага").await?;
    assert!(matches!(
        d.execute(&check(0, 20)?).await,
        Err(OpenKkmError::FiscalDevice { code: 8, .. })
    ));
    assert!(sent(&log)?.ends_with(&["32".into()]));
    Ok(())
}

#[tokio::test]
async fn buyer_and_fiscal_tags() -> Test {
    use openkkm_core::api::CheckProp;
    let (mut d, log) = setup("").await?;
    let mut r = check(0, 20)?;
    r.check_props = Some(vec![
        CheckProp {
            teg: 1243,
            prop: "01011990".into(),
            ..Default::default()
        },
        CheckProp {
            teg: 1254,
            prop: "Москва".into(),
            ..Default::default()
        },
        CheckProp {
            teg: 1192,
            prop: "Тест".into(),
            ..Default::default()
        },
    ]);
    d.execute(&r).await?;
    let rows = sent(&log)?;
    assert!(rows.contains(&"571192|0|Реквизит|Тест|".into()));
    assert!(rows
        .last()
        .is_some_and(|s| s.ends_with("|01011990||||Москва|")));
    for teg in 1234..=1238 {
        r.check_props = Some(vec![CheckProp {
            teg,
            prop: "1".into(),
            ..Default::default()
        }]);
        assert!(d.validate_check(&r).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn poll_reconnects_without_replaying_receipt() -> Test {
    let (mut d, log) = setup("").await?;
    d.execute(&check(0, 20)?).await?;
    d.reset_connection().await;
    let out = d
        .execute(&CommandRequest {
            command: "GetDataKKT".into(),
            ..Default::default()
        })
        .await?;
    assert_eq!(out.info.ok_or("Нет данных")?.ffd_version_fn, "1.2");
    assert_eq!(
        sent(&log)?.iter().filter(|s| s.starts_with("31")).count(),
        1
    );
    assert_eq!(
        log.lock()
            .map_err(|_| "Блокировка")?
            .sent_frames
            .iter()
            .filter(|p| p.as_slice() == [5])
            .count(),
        2
    );
    Ok(())
}
