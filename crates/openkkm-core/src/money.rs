//! Устойчивый к погрешности `f64` расчёт денежных сумм в копейках.
//!
//! Суммы приходят в JSON как числа с плавающей точкой (рубли). Прямое
//! `(x * 100.0).round()` даёт ошибки на значениях вида `0.3 * 0.95 = 0.28499…`.
//! Поэтому значение сначала округляется до миллионных долей (целое `i128`),
//! а дальнейшая арифметика ведётся в целых числах. Округление до копейки —
//! математическое, половина вверх (0.285 → 0.29), как принято для расчётов ФФД.

/// Миллионные доли единицы (рубля или штуки). `None` — NaN, бесконечность, переполнение.
fn micros(value: f64) -> Option<i128> {
    if !value.is_finite() {
        return None;
    }
    let scaled = (value * 1_000_000.0).round();
    if scaled.abs() >= 1e30 {
        return None;
    }
    Some(scaled as i128)
}

/// Деление с округлением половины от нуля.
fn div_round_half_away(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 {
        (n + half) / d
    } else {
        (n - half) / d
    }
}

fn to_i64(v: i128) -> Option<i64> {
    i64::try_from(v).ok()
}

/// Сумма в рублях → копейки (со знаком). `None` — NaN/бесконечность/переполнение.
pub fn to_kopecks_signed(value: f64) -> Option<i64> {
    to_i64(div_round_half_away(micros(value)?, 10_000))
}

/// Неотрицательная сумма в рублях → копейки. `None` — отрицательная, NaN, переполнение.
pub fn to_kopecks(value: f64) -> Option<i64> {
    let k = to_kopecks_signed(value)?;
    // -0.000001 после округления до копейки даёт 0 — это не отрицательная сумма.
    (k >= 0 && micros(value)? > -5_000).then_some(k)
}

/// Стоимость позиции `quantity × price` в копейках, половина вверх.
/// Оба множителя предварительно округляются до миллионных, произведение — точное.
pub fn line_kopecks(quantity: f64, price: f64) -> Option<i64> {
    let q = micros(quantity)?;
    let p = micros(price)?;
    let product = q.checked_mul(p)?; // единицы 1e-12 рубля
    let k = div_round_half_away(product, 10_000_000_000);
    if k < 0 {
        return None;
    }
    to_i64(k)
}

/// Копейки → рубли для вывода в JSON.
pub fn kopecks_to_rub(kopecks: i64) -> f64 {
    kopecks as f64 / 100.0
}

/// Нормализует сумму в рублях до двух знаков по тем же правилам округления.
pub fn round_rub(value: f64) -> Option<f64> {
    to_kopecks_signed(value).map(kopecks_to_rub)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_amounts_are_rounded_half_up_without_float_noise() {
        // Прямое (0.3 * 0.95 * 100).round() даёт 28 — регрессия.
        assert_eq!(((0.3_f64 * 0.95) * 100.0).round() as i64, 28);
        assert_eq!(line_kopecks(0.3, 0.95), Some(29));
        assert_eq!(line_kopecks(0.5, 0.57), Some(29));
        assert_eq!(line_kopecks(3.0, 33.33), Some(9999));
        assert_eq!(line_kopecks(1.005, 100.0), Some(10050));
        assert_eq!(line_kopecks(-1.0, 10.0), None);
        assert_eq!(line_kopecks(f64::NAN, 10.0), None);
    }

    #[test]
    fn kopecks_conversion() {
        assert_eq!(to_kopecks(0.285), Some(29));
        assert_eq!(to_kopecks(1.005), Some(101));
        assert_eq!(to_kopecks(0.29), Some(29));
        assert_eq!(to_kopecks(0.0), Some(0));
        assert_eq!(to_kopecks(-0.01), None);
        assert_eq!(to_kopecks(f64::NAN), None);
        assert_eq!(to_kopecks(f64::INFINITY), None);
        assert_eq!(to_kopecks(1e300), None);
        assert_eq!(to_kopecks_signed(-0.285), Some(-29));
        assert_eq!(round_rub(0.285), Some(0.29));
    }
}
