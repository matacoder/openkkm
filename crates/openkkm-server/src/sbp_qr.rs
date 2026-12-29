//! QR в байтовом режиме, коррекция M, маска 0.
// Для каждой версии: всего кодовых слов, число блоков и слов коррекции в блоке.
const VERSIONS: [(usize, usize, usize); 12] = [
    (26, 1, 10),
    (44, 1, 16),
    (70, 1, 26),
    (100, 2, 18),
    (134, 2, 24),
    (172, 4, 16),
    (196, 4, 18),
    (242, 4, 22),
    (292, 5, 22),
    (346, 5, 26),
    (404, 5, 30),
    (466, 8, 22),
];

fn mul(mut x: u8, mut y: u8) -> u8 {
    let mut z = 0;
    while y != 0 {
        if y & 1 != 0 {
            z ^= x
        }
        y >>= 1;
        x = (x << 1) ^ if x >= 128 { 0x1d } else { 0 };
    }
    z
}
fn parity(data: &[u8], n: usize) -> Vec<u8> {
    let mut poly = vec![1];
    let mut root = 1;
    for _ in 0..n {
        poly.push(0);
        for i in (1..poly.len()).rev() {
            poly[i] ^= mul(poly[i - 1], root)
        }
        root = mul(root, 2)
    }
    let mut rem = vec![0; n];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        rem[n - 1] = 0;
        for i in 0..n {
            rem[i] ^= mul(factor, poly[i + 1])
        }
    }
    rem
}
fn codewords(bytes: &[u8]) -> Result<(usize, Vec<u8>), &'static str> {
    let (index, &(total, count, ecc)) = VERSIONS
        .iter()
        .enumerate()
        .find(|(i, (t, c, e))| bytes.len() <= *t - c * e - if *i < 9 { 2 } else { 3 })
        .ok_or("Ссылка слишком длинная для QR версии 12")?;
    let cap = total - count * ecc;
    let mut data = vec![0; cap];
    let mut pos = 0;
    let mut push = |v: usize, n: usize| {
        for i in (0..n).rev() {
            data[pos / 8] |= (((v >> i) & 1) as u8) << (7 - pos % 8);
            pos += 1;
        }
    };
    push(4, 4);
    push(bytes.len(), if index < 9 { 8 } else { 16 });
    for &b in bytes {
        push(b as usize, 8)
    }
    for (i, b) in data[pos.div_ceil(8)..].iter_mut().enumerate() {
        *b = if i % 2 == 0 { 236 } else { 17 }
    }
    let mut blocks = Vec::new();
    let mut checks = Vec::new();
    let mut start = 0;
    for i in 0..count {
        let end = start + cap / count + usize::from(i >= count - cap % count);
        let block = &data[start..end];
        blocks.push(block);
        checks.push(parity(block, ecc));
        start = end;
    }
    let mut words = Vec::with_capacity(total);
    for i in 0..cap.div_ceil(count) {
        for b in &blocks {
            if let Some(v) = b.get(i) {
                words.push(*v)
            }
        }
    }
    for i in 0..ecc {
        for b in &checks {
            words.push(b[i])
        }
    }
    Ok((index + 1, words))
}

pub fn svg(text: &str) -> Result<String, &'static str> {
    use std::fmt::Write;
    let (v, words) = codewords(text.as_bytes())?;
    let n = 17 + 4 * v;
    let mut grid = vec![vec![None; n]; n];
    for i in 0..n {
        grid[6][i] = Some(i % 2 == 0);
        grid[i][6] = Some(i % 2 == 0)
    }
    for (x, y) in [(3, 3), (n - 4, 3), (3, n - 4)] {
        for (j, row) in grid.iter_mut().enumerate() {
            for (i, p) in row.iter_mut().enumerate() {
                let d = i.abs_diff(x).max(j.abs_diff(y));
                if d <= 4 {
                    *p = Some(d != 2 && d != 4)
                }
            }
        }
    }
    if v >= 2 {
        let centers = if v < 7 {
            vec![6, n - 7]
        } else {
            vec![6, [22, 24, 26, 28, 30, 32][v - 7], n - 7]
        };
        for &x in &centers {
            for &y in &centers {
                if (x == 6 && (y == 6 || y == n - 7)) || (y == 6 && x == n - 7) {
                    continue;
                }
                for j in 0usize..5 {
                    for i in 0usize..5 {
                        grid[y + j - 2][x + i - 2] = Some(i.abs_diff(2).max(j.abs_diff(2)) != 1)
                    }
                }
            }
        }
    }
    if v >= 7 {
        let mut rem = v;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1f25)
        }
        for i in 0..18 {
            let bit = Some(((v << 12 | rem) >> i) & 1 != 0);
            let a = n - 11 + i % 3;
            let b = i / 3;
            grid[a][b] = bit;
            grid[b][a] = bit
        }
    }
    // Формат M/0 после наложения маски формата.
    for i in 0..15 {
        let bit = Some((0x5412 >> i) & 1 != 0);
        let (x, y) = match i {
            0..=5 => (8, i),
            6 => (8, 7),
            7 => (8, 8),
            8 => (7, 8),
            _ => (14 - i, 8),
        };
        grid[y][x] = bit;
        if i < 8 {
            grid[8][n - 1 - i] = bit
        } else {
            grid[n - 15 + i][8] = bit
        }
    }
    grid[n - 8][8] = Some(true);
    let mut right = n - 1;
    let mut up = true;
    let mut k = 0;
    while right > 0 {
        if right == 6 {
            right = 5
        }
        for j in 0..n {
            let y = if up { n - 1 - j } else { j };
            for x in [right, right - 1] {
                if grid[y][x].is_none() {
                    let bit = words.get(k / 8).is_some_and(|b| b & (128 >> (k % 8)) != 0);
                    grid[y][x] = Some(bit ^ ((x + y) % 2 == 0));
                    k += 1;
                }
            }
        }
        up = !up;
        right = right.saturating_sub(2);
    }
    debug_assert_eq!(k / 8, words.len());
    let side = n + 8;
    let mut out = format!(
        r#"<svg viewBox="0 0 {side} {side}" xmlns="http://www.w3.org/2000/svg" shape-rendering="crispEdges"><rect width="100%" height="100%" fill="white"/><path d=""#
    );
    for (y, row) in grid.iter().enumerate() {
        let mut x = 0;
        while x < n {
            if row[x] != Some(true) {
                x += 1;
                continue;
            }
            let start = x;
            while x < n && row[x] == Some(true) {
                x += 1
            }
            let len = x - start;
            let _ = write!(out, "M{} {}h{len}v1h-{len}z", start + 4, y + 4);
        }
    }
    out.push_str("\"/></svg>");
    Ok(out)
}

#[test]
fn dimensions() {
    let link="https://qr.nspk.ru/AD100004BAL7227F9BNP6K1141740829?type=02&bank=100000000004&sum=25000&cur=RUB&crc=AB75";
    assert!(
        svg(link).is_ok_and(|s| s.starts_with("<svg viewBox=\"0 0 49 49\"")
            && s.contains("M4 4h7v1h-7z")
            && s.ends_with("</svg>"))
    );
    for len in 1..=287 {
        assert!(svg(&"a".repeat(len)).is_ok())
    }
    assert!(svg(&"a".repeat(288)).is_err());
}
