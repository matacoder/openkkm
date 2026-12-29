/// Скрывает номера карт, сохраняя последние четыре цифры и остальной текст.
pub fn mask_pan_only(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let mut end = i;
        let mut digits = end - start;
        let mut last = 0;
        loop {
            if (13..=19).contains(&digits) {
                last = end;
            }
            // Не присоединяем к карте код ошибки вроде ER3 или соседний RRN.
            if (end == i
                && (digits >= 13 || (digits < 4 && raw[..start].ends_with(char::is_alphabetic))))
                || digits >= 19
                || !matches!(bytes.get(end), Some(b' ' | b'-'))
            {
                break;
            }
            let next = end + 1;
            end = next;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) && end - next < 20 {
                end += 1;
            }
            let amount = bytes[next - 1] == b' '
                && matches!(bytes.get(end), Some(b'.' | b','))
                && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
            let next_group = matches!(bytes.get(end), Some(b' ' | b'-'))
                && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
            if end == next
                || end - next >= 13
                || (last != 0 && amount)
                || (digits >= 10 && next == i + 1 && next_group)
            {
                break;
            }
            digits += end - next;
        }
        if last != 0 {
            out.push_str(&raw[copied..start]);
            out.push_str("****");
            let mut tail = [0; 4];
            for (slot, digit) in tail.iter_mut().rev().zip(
                bytes[start..last]
                    .iter()
                    .rev()
                    .filter(|b| b.is_ascii_digit()),
            ) {
                *slot = *digit;
            }
            out.extend(tail.map(char::from));
            copied = last;
            i = last;
        }
    }
    out.push_str(&raw[copied..]);
    out
}
