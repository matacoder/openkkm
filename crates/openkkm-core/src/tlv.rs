use crate::error::{OpenKkmError, Result};
use encoding_rs::IBM866;

/// Standard FFD 1.05 / 1.1 / 1.2 fiscal TLV tag identifiers (Приказ ФНС России).
pub mod tags {
    pub const MONEY_TRANSFER_OPERATOR_ADDRESS: u16 = 1005;
    pub const CLIENT_ADDRESS: u16 = 1008;
    pub const ADDRESS_SETTLE: u16 = 1009;
    pub const DATE_TIME: u16 = 1012;
    pub const MONEY_TRANSFER_OPERATOR_VATIN: u16 = 1016;
    pub const INN: u16 = 1018;
    pub const SUM_TOTAL: u16 = 1020;
    pub const CASHIER_NAME: u16 = 1021;
    pub const QUANTITY: u16 = 1023;
    pub const MONEY_TRANSFER_OPERATOR_NAME: u16 = 1026;
    pub const ITEM_NAME: u16 = 1030;
    pub const CASH_SUM: u16 = 1031;
    pub const REG_NUMBER: u16 = 1037;
    pub const SHIFT_NUMBER: u16 = 1038;
    pub const FISCAL_DOCUMENT_NUMBER: u16 = 1040;
    pub const FN_NUMBER: u16 = 1041;
    pub const RECEIPT_NUMBER_IN_SHIFT: u16 = 1042;
    pub const ITEM_SUM: u16 = 1043;
    pub const PAYING_AGENT_OPERATION: u16 = 1044;
    pub const ORG_NAME: u16 = 1048;
    pub const CALCULATION_SIGN: u16 = 1054;
    pub const TAX_VARIANT: u16 = 1055;
    pub const ITEM_STLV: u16 = 1059;
    pub const PAYING_AGENT_PHONE: u16 = 1073;
    pub const RECEIVE_PAYMENTS_OPERATOR_PHONE: u16 = 1074;
    pub const MONEY_TRANSFER_OPERATOR_PHONE: u16 = 1075;
    pub const FISCAL_SIGN: u16 = 1077;
    pub const ITEM_PRICE: u16 = 1079;
    pub const ELECTRONIC_SUM: u16 = 1081;
    /// Приказ ФНС ЕД-7-20/236@: сумма оплаты безналичными (VLN, в составе 1235).
    pub const NON_CASH_PAYMENT_SUM: u16 = 1082;
    /// Приказ ФНС ЕД-7-20/236@: сведения обо всех оплатах по чеку безналичными (STLV).
    pub const NON_CASH_PAYMENTS_STLV: u16 = 1234;
    /// Приказ ФНС ЕД-7-20/236@: сведения об оплате безналичными (STLV, в составе 1234).
    pub const NON_CASH_PAYMENT_STLV: u16 = 1235;
    /// Приказ ФНС ЕД-7-20/236@: признак способа оплаты безналичными (byte).
    pub const NON_CASH_PAYMENT_METHOD: u16 = 1236;
    /// Приказ ФНС ЕД-7-20/236@: идентификаторы безналичной оплаты (строка до 256).
    pub const NON_CASH_PAYMENT_ID: u16 = 1237;
    /// Приказ ФНС ЕД-7-20/236@: дополнительные сведения о безналичной оплате (строка до 256).
    pub const NON_CASH_PAYMENT_ADDITIONAL: u16 = 1238;
    pub const USER_ATTRIBUTE_STLV: u16 = 1084;
    pub const USER_ATTRIBUTE_NAME: u16 = 1085;
    pub const USER_ATTRIBUTE_VALUE: u16 = 1086;
    pub const SENDER_EMAIL: u16 = 1117;
    pub const MARKING_CODE_1162: u16 = 1162;
    pub const MARKING_CODE_STLV_1163: u16 = 1163;
    pub const PURVEYOR_PHONE: u16 = 1171;
    pub const CORRECTION_TYPE: u16 = 1173;
    pub const CORRECTION_BASE_STLV: u16 = 1174;
    pub const CORRECTION_BASE_DATE: u16 = 1178;
    pub const CORRECTION_BASE_NUMBER: u16 = 1179;
    pub const PLACE_SETTLE: u16 = 1187;
    pub const ITEM_ADDITIONAL_ATTRIBUTE: u16 = 1191;
    pub const CHECK_ADDITIONAL_ATTRIBUTE: u16 = 1192;
    pub const VAT_RATE: u16 = 1199;
    pub const CASHIER_VATIN: u16 = 1203;
    pub const FFD_VERSION: u16 = 1209;
    pub const SIGN_CALCULATION_OBJECT: u16 = 1212;
    pub const SIGN_METHOD_CALCULATION: u16 = 1214;
    pub const ADVANCE_SUM: u16 = 1215;
    pub const CREDIT_SUM: u16 = 1216;
    pub const PROVISION_SUM: u16 = 1217;
    pub const AGENT_SIGN: u16 = 1222;
    pub const AGENT_DATA_STLV: u16 = 1223;
    pub const PURVEYOR_DATA_STLV: u16 = 1224;
    pub const PURVEYOR_NAME: u16 = 1225;
    pub const PURVEYOR_VATIN: u16 = 1226;
    pub const CLIENT_INFO: u16 = 1227;
    pub const CLIENT_INN: u16 = 1228;
    pub const EXCISE_AMOUNT: u16 = 1229;
    pub const COUNTRY_OF_ORIGIN: u16 = 1230;
    pub const CUSTOMS_DECLARATION: u16 = 1231;
    pub const INDUSTRY_ITEM_STLV: u16 = 1260;
    pub const INDUSTRY_FOIV_ID: u16 = 1262;
    pub const INDUSTRY_DOC_DATE: u16 = 1263;
    pub const INDUSTRY_DOC_NUMBER: u16 = 1264;
    pub const INDUSTRY_VALUE: u16 = 1265;
    pub const FRACTIONAL_QUANTITY_STLV: u16 = 1291;
    pub const FRACTIONAL_NUMERATOR: u16 = 1293;
    pub const FRACTIONAL_DENOMINATOR: u16 = 1294;
    pub const MARKING_CODE_RAW_2000: u16 = 2000;
    pub const MARKING_VALIDATION_RESULT_2106: u16 = 2106;
    pub const MEASURE_OF_QUANTITY_2108: u16 = 2108;
    pub const MARKING_PLANNED_STATUS_2003: u16 = 2003;
    pub const MARKING_PROCESSING_MODE_2102: u16 = 2102;
}

/// Single TLV element: `[tag: u16 LE][len: u16 LE][value: bytes]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvField {
    pub tag: u16,
    pub value: Vec<u8>,
}

impl TlvField {
    pub fn raw(tag: u16, value: Vec<u8>) -> Self {
        Self { tag, value }
    }

    pub fn u8(tag: u16, v: u8) -> Self {
        Self {
            tag,
            value: vec![v],
        }
    }

    pub fn u16(tag: u16, v: u16) -> Self {
        Self {
            tag,
            value: v.to_le_bytes().to_vec(),
        }
    }

    pub fn u32(tag: u16, v: u32) -> Self {
        Self {
            tag,
            value: v.to_le_bytes().to_vec(),
        }
    }

    /// Encode variable-length unsigned integer (VLN) in kopecks or integer units (1..8 bytes LE).
    pub fn vln(tag: u16, mut value: u64) -> Self {
        if value == 0 {
            return Self {
                tag,
                value: vec![0],
            };
        }
        let mut bytes = Vec::with_capacity(8);
        while value > 0 {
            bytes.push((value & 0xFF) as u8);
            value >>= 8;
        }
        Self { tag, value: bytes }
    }

    /// Encode fixed-point VLN (FVLN): `[decimals: u8][vln_le_bytes...]`.
    /// Used for quantities (e.g., tag 1023) and excise amounts.
    pub fn fvln(tag: u16, value: f64, decimals: u8) -> Self {
        let factor = 10f64.powi(i32::from(decimals));
        // Сначала до миллионных, чтобы двоичный «хвост» (0.285 = 0.28499999…) не терял единицу.
        let stable = (value.abs() * 1_000_000.0).round() / 1_000_000.0;
        let scaled = (stable * factor).round() as u64;
        let mut out = Vec::with_capacity(9);
        out.push(decimals);
        if scaled == 0 {
            out.push(0);
        } else {
            let mut v = scaled;
            while v > 0 {
                out.push((v & 0xFF) as u8);
                v >>= 8;
            }
        }
        Self { tag, value: out }
    }

    /// Encode monetary amount in rubles as kopecks VLN (standard FFD representation).
    pub fn money_kopecks(tag: u16, rubles: f64) -> Self {
        let kopecks = crate::money::to_kopecks_signed(rubles)
            .map(i64::unsigned_abs)
            .unwrap_or(0);
        Self::vln(tag, kopecks)
    }

    /// Encode string in CP866 (DOS Cyrillic, standard FNS TLV encoding).
    pub fn cp866(tag: u16, text: &str) -> Self {
        let (encoded, _, _) = IBM866.encode(text);
        Self {
            tag,
            value: encoded.into_owned(),
        }
    }

    /// Encode nested STLV container.
    pub fn stlv(tag: u16, children: &[TlvField]) -> Result<Self> {
        let value = encode_tlv_list(children)?;
        Ok(Self { tag, value })
    }

    pub fn decode_cp866(&self) -> String {
        let (decoded, _, _) = IBM866.decode(&self.value);
        decoded.into_owned()
    }

    pub fn decode_u64_le(&self) -> Option<u64> {
        if self.value.is_empty() || self.value.len() > 8 {
            return None;
        }
        let mut acc = 0u64;
        for (i, &b) in self.value.iter().enumerate() {
            acc |= u64::from(b) << (i * 8);
        }
        Some(acc)
    }

    pub fn decode_fvln(&self) -> Option<f64> {
        let (&decimals, rest) = self.value.split_first()?;
        if rest.is_empty() || rest.len() > 8 {
            return None;
        }
        let mut acc = 0u64;
        for (i, &b) in rest.iter().enumerate() {
            acc |= u64::from(b) << (i * 8);
        }
        Some((acc as f64) / 10f64.powi(i32::from(decimals)))
    }
}

/// Encode a slice of TLV fields to binary FNS format.
pub fn encode_tlv_list(fields: &[TlvField]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    for field in fields {
        let len = u16::try_from(field.value.len()).map_err(|_| OpenKkmError::Protocol {
            protocol: "TLV".to_string(),
            message: format!("TLV tag {} payload exceeds 65535 bytes", field.tag),
        })?;
        buf.extend_from_slice(&field.tag.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&field.value);
    }
    Ok(buf)
}

/// Decode binary FNS TLV buffer into fields.
pub fn decode_tlv_list(mut data: &[u8]) -> Result<Vec<TlvField>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        if data.len() < 4 {
            return Err(OpenKkmError::Protocol {
                protocol: "TLV".to_string(),
                message: format!("Truncated TLV header ({} trailing bytes)", data.len()),
            });
        }
        let tag = u16::from_le_bytes([data[0], data[1]]);
        let len = usize::from(u16::from_le_bytes([data[2], data[3]]));
        data = &data[4..];
        if data.len() < len {
            return Err(OpenKkmError::Protocol {
                protocol: "TLV".to_string(),
                message: format!(
                    "Truncated TLV value for tag {tag}: expected {len} bytes, got {}",
                    data.len()
                ),
            });
        }
        out.push(TlvField {
            tag,
            value: data[..len].to_vec(),
        });
        data = &data[len..];
    }
    Ok(out)
}

/// Map fiscal API tax code (-1, 0, 5, 7, 10, 18, 20, 22, 105, 107, 110, 118, 120, 122)
/// to FFD tag 1199 VAT code.
pub fn kkm_tax_to_ffd_vat(tax: i32) -> u8 {
    match tax {
        20 | 18 => 1,
        10 => 2, // НДС 10%
        120 | 118 => 3,
        22 => 11,
        122 => 12,
        110 => 4,  // НДС 10/110
        0 => 5,    // НДС 0%
        5 => 7,    // НДС 5% (УСН 2025+)
        7 => 8,    // НДС 7% (УСН 2025+)
        105 => 9,  // НДС 5/105
        107 => 10, // НДС 7/107
        _ => 6,    // Без НДС (-1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vat_rates_tag_1199() {
        for (rate, expected) in [
            (20, 1),
            (10, 2),
            (120, 3),
            (110, 4),
            (0, 5),
            (-1, 6),
            (5, 7),
            (7, 8),
            (105, 9),
            (107, 10),
            (22, 11),
            (122, 12),
        ] {
            assert_eq!(kkm_tax_to_ffd_vat(rate), expected, "Ставка {rate}");
        }
    }

    #[test]
    fn roundtrip_nested_stlv_cp866_vln_fvln() {
        let item = TlvField::stlv(
            tags::ITEM_STLV,
            &[
                TlvField::cp866(tags::ITEM_NAME, "Молоко 3.2%"),
                TlvField::money_kopecks(tags::ITEM_PRICE, 89.50),
                TlvField::fvln(tags::QUANTITY, 1.5, 3),
                TlvField::money_kopecks(tags::ITEM_SUM, 134.25),
                TlvField::u8(tags::VAT_RATE, kkm_tax_to_ffd_vat(10)),
            ],
        );
        assert!(item.is_ok());
        let item = item.unwrap_or_else(|_| unreachable!());
        let encoded = encode_tlv_list(&[item]).unwrap_or_default();
        let decoded = decode_tlv_list(&encoded).unwrap_or_default();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].tag, tags::ITEM_STLV);
        let children = decode_tlv_list(&decoded[0].value).unwrap_or_default();
        assert_eq!(children.len(), 5);
        assert_eq!(children[0].decode_cp866(), "Молоко 3.2%");
        assert_eq!(children[1].decode_u64_le(), Some(8950));
        assert_eq!(children[2].decode_fvln(), Some(1.5));
        assert_eq!(children[3].decode_u64_le(), Some(13425));
        assert_eq!(children[4].decode_u64_le(), Some(2));
    }
}

#[cfg(test)]
mod rounding_tests {
    use super::TlvField;

    #[test]
    fn money_and_fvln_do_not_lose_unit_on_binary_tail() {
        // 0.3 × 0.95 = 0.28499999… в f64: должно кодироваться как 29 копеек.
        let f = TlvField::money_kopecks(1043, 0.3 * 0.95);
        assert_eq!(f.value, vec![29]);
        // 1.005 = 1.00499999… → 1.005 при трёх знаках.
        let q = TlvField::fvln(1023, 1.005, 3);
        assert_eq!(q.value, vec![3, 0xED, 0x03]); // 1005
        assert_eq!(TlvField::money_kopecks(1043, f64::NAN).value, vec![0]);
    }
}
