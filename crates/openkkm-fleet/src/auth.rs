//! Токены точек и вспомогательная криптография.
//!
//! В конфигурации сервера парка хранится только SHA-256 токена точки (`token_sha256`):
//! утечка файла конфигурации не раскрывает сами токены. Сравнение — за постоянное время.

use ring::digest::{digest, SHA256};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

/// Минимальная длина токена точки и токена администратора.
pub const MIN_TOKEN_LEN: usize = 24;

/// Нижний регистр hex.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// SHA-256 строки в hex.
pub fn sha256_hex(data: &str) -> String {
    hex(digest(&SHA256, data.as_bytes()).as_ref())
}

/// Сравнение за постоянное время (относительно содержимого; длина не скрывается).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Совпадает ли предъявленный токен с сохранённым хэшем. Хэши одной длины, поэтому
/// время сравнения не зависит ни от токена, ни от хэша.
pub fn token_matches(presented: &str, expected_sha256_hex: &str) -> bool {
    let actual = sha256_hex(presented);
    constant_time_eq(
        actual.as_bytes(),
        expected_sha256_hex.trim().to_ascii_lowercase().as_bytes(),
    )
}

/// Псевдоним заводского номера ККТ: HMAC-SHA-256 с ключом — токеном точки, первые
/// 16 hex-символов. Сервер парка видит устойчивый идентификатор устройства (замену ККТ
/// видно), но не сам номер; посторонний без токена номер не подберёт.
pub fn serial_pseudonym(token: &str, serial: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    let tag = hmac::sign(&key, serial.trim().as_bytes());
    let mut h = hex(tag.as_ref());
    h.truncate(16);
    h
}

/// Новый случайный токен (32 байта, hex — 64 символа).
pub fn generate_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "не удалось получить случайные данные".to_string())?;
    Ok(hex(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn token_match_is_exact_and_case_insensitive_for_hash() {
        let token = "point-token-0123456789abcdef";
        let hash = sha256_hex(token);
        assert!(token_matches(token, &hash));
        assert!(token_matches(token, &hash.to_uppercase()));
        assert!(!token_matches("point-token-0123456789abcdeX", &hash));
        assert!(!token_matches("", &hash));
        assert!(!token_matches(token, ""));
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn pseudonym_is_stable_keyed_and_short() {
        let a = serial_pseudonym("token-a", "00106107123456");
        assert_eq!(a.len(), 16);
        assert_eq!(a, serial_pseudonym("token-a", " 00106107123456 "));
        assert_ne!(a, serial_pseudonym("token-b", "00106107123456"));
        assert!(!a.contains("00106107"));
    }

    #[test]
    fn generated_tokens_are_long_and_unique() -> Result<(), String> {
        let a = generate_token()?;
        let b = generate_token()?;
        assert_eq!(a.len(), 64);
        assert!(a.len() >= MIN_TOKEN_LEN);
        assert_ne!(a, b);
        Ok(())
    }
}
