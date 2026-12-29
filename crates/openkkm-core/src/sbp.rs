//! Платёжные ссылки НСПК. Контрольное поле проверяется по формату.
use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SbpPaymentStatus {
    New,
    Pending,
    Paid,
    Cancelled,
    Expired,
    Error,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SbpLink<'a> {
    pub qrc_id: &'a str,
    pub qr_type: &'a str,
    pub bank: &'a str,
    pub sum: u64,
    pub cur: &'a str,
    pub crc: &'a str,
}
pub fn parse_sbp_url(url: &str) -> Result<SbpLink<'_>, &'static str> {
    let err = "Некорректная ссылка СБП";
    let (host, tail) = url
        .strip_prefix("https://")
        .and_then(|v| v.split_once('/'))
        .ok_or(err)?;
    let (id, query) = tail.split_once('?').ok_or(err)?;
    if !matches!(host, "qr.nspk.ru" | "qr-test.nspk.ru" | "sub.nspk.ru")
        || !(1..=64).contains(&id.len())
        || !id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(err);
    }
    let mut fields = std::collections::BTreeMap::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').ok_or(err)?;
        if k.is_empty()
            || v.is_empty()
            || !k
                .bytes()
                .chain(v.bytes())
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || fields.insert(k, v).is_some()
        {
            return Err(err);
        }
    }
    let get = |k: &str| fields.get(k).copied().ok_or(err);
    let link = SbpLink {
        qrc_id: id,
        qr_type: get("type")?,
        bank: get("bank")?,
        sum: get("sum")?.parse().map_err(|_| err)?,
        cur: get("cur")?,
        crc: get("crc")?,
    };
    if !matches!(link.qr_type, "01" | "02")
        || link.bank.len() != 12
        || !link.bank.bytes().all(|b| b.is_ascii_digit())
        || link.sum == 0
        || link.cur != "RUB"
        || link.crc.len() != 4
        || !link.crc.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(err);
    }
    Ok(link)
}
#[test]
fn payment_link() {
    let url="https://qr.nspk.ru/AD100004BAL7227F9BNP6K1141740829?type=02&bank=100000000004&sum=25000&cur=RUB&crc=AB75";
    assert_eq!(parse_sbp_url(url).map(|p| p.sum), Ok(25000));
    for bad in [
        "http://qr.nspk.ru",
        "https://qr.nspk.ru.evil",
        "https://user@qr.nspk.ru",
    ] {
        assert!(parse_sbp_url(&url.replace("https://qr.nspk.ru", bad)).is_err())
    }
    assert!(parse_sbp_url(&format!("{url}&sum=1")).is_err());
}
