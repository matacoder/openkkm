//! Чтение разрядности и версии файла из заголовков PE (DLL/EXE Windows) без загрузки
//! библиотеки: нужно диагностическому снимку телеметрии (какой `DualConnector.dll`
//! установлен на кассе и подходит ли он мосту нужной разрядности).

use serde::{Deserialize, Serialize};

/// Разрядность образа PE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeBitness {
    /// Машинный код x86 или сборка .NET с флагом `32BITREQUIRED`.
    X86,
    /// Машинный код x64 (или сборка .NET PE32+ под x64).
    X64,
    /// Машинный код ARM64.
    Arm64,
    /// Сборка .NET без привязки к разрядности (AnyCPU).
    AnyCpu,
    /// AnyCPU с флагом «предпочитать 32 бита».
    AnyCpu32Preferred,
    /// Заголовок не распознан.
    Unknown,
}

/// Сведения из заголовков PE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub bitness: PeBitness,
    /// Образ — сборка .NET (есть заголовок CLI).
    pub dotnet: bool,
    /// Версия файла из `VS_FIXEDFILEINFO`: четыре числа `a.b.c.d`.
    pub file_version: Option<[u16; 4]>,
}

const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
const PE32_MAGIC: u16 = 0x10b;
const PE32_PLUS_MAGIC: u16 = 0x20b;
const COMIMAGE_FLAGS_ILONLY: u32 = 0x1;
const COMIMAGE_FLAGS_32BITREQUIRED: u32 = 0x2;
const COMIMAGE_FLAGS_32BITPREFERRED: u32 = 0x2_0000;
/// Индекс каталога данных заголовка CLI (`IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR`).
const CLI_DIRECTORY: usize = 14;
/// Сигнатура `VS_FIXEDFILEINFO`.
const VS_FFI_SIGNATURE: [u8; 4] = 0xFEEF_04BD_u32.to_le_bytes();
/// Предел читаемого файла: больший файл считается нераспознанным.
pub const MAX_PE_FILE: u64 = 64 * 1024 * 1024;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Смещение в файле для RVA по таблице секций.
fn rva_to_offset(b: &[u8], sections: usize, count: usize, rva: u32) -> Option<usize> {
    for i in 0..count.min(96) {
        let sec = sections.checked_add(i.checked_mul(40)?)?;
        let virt_size = u32_at(b, sec + 8)?;
        let virt_addr = u32_at(b, sec + 12)?;
        let raw_size = u32_at(b, sec + 16)?;
        let raw_ptr = u32_at(b, sec + 20)?;
        let span = virt_size.max(raw_size);
        if rva >= virt_addr && rva < virt_addr.checked_add(span)? {
            return usize::try_from((rva - virt_addr).checked_add(raw_ptr)?).ok();
        }
    }
    None
}

/// Версия файла: первая структура `VS_FIXEDFILEINFO` (сигнатура и `dwStrucVersion` 1.0),
/// четыре числа `dwFileVersionMS`/`dwFileVersionLS`.
fn fixed_file_version(b: &[u8]) -> Option<[u16; 4]> {
    let mut start = 0;
    while let Some(pos) = b
        .get(start..)?
        .windows(4)
        .position(|w| w == VS_FFI_SIGNATURE)
    {
        let off = start + pos;
        if u32_at(b, off + 4) == Some(0x0001_0000) {
            let ms = u32_at(b, off + 8)?;
            let ls = u32_at(b, off + 12)?;
            let hi = |v: u32| u16::try_from(v >> 16).unwrap_or(u16::MAX);
            let lo = |v: u32| u16::try_from(v & 0xffff).unwrap_or(u16::MAX);
            return Some([hi(ms), lo(ms), hi(ls), lo(ls)]);
        }
        start = off + 1;
    }
    None
}

/// Разбор заголовков PE из содержимого файла. `None` — это не образ PE.
pub fn parse_pe(b: &[u8]) -> Option<PeInfo> {
    if b.get(..2)? != b"MZ" {
        return None;
    }
    let pe = usize::try_from(u32_at(b, 0x3c)?).ok()?;
    if b.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let machine = u16_at(b, coff)?;
    let sections_count = usize::from(u16_at(b, coff + 2)?);
    let opt_size = usize::from(u16_at(b, coff + 16)?);
    let opt = coff + 20;
    let magic = u16_at(b, opt)?;
    let (dirs_off, dirs_count_off) = match magic {
        PE32_MAGIC => (opt + 96, opt + 92),
        PE32_PLUS_MAGIC => (opt + 112, opt + 108),
        _ => return None,
    };
    let dirs_count = usize::try_from(u32_at(b, dirs_count_off)?).ok()?;
    let sections = opt + opt_size;
    let cli = (dirs_count > CLI_DIRECTORY)
        .then(|| {
            let d = dirs_off + CLI_DIRECTORY * 8;
            Some((u32_at(b, d)?, u32_at(b, d + 4)?))
        })
        .flatten()
        .filter(|(rva, size)| *rva != 0 && *size != 0);
    let cor_flags = cli.and_then(|(rva, _)| {
        let off = rva_to_offset(b, sections, sections_count, rva)?;
        // IMAGE_COR20_HEADER: cb(4) + версии(2+2) + MetaData(8) + Flags(4).
        u32_at(b, off + 16)
    });
    let bitness = match (machine, magic, cor_flags) {
        (IMAGE_FILE_MACHINE_I386, PE32_MAGIC, Some(f)) => {
            if f & COMIMAGE_FLAGS_32BITREQUIRED != 0 && f & COMIMAGE_FLAGS_32BITPREFERRED != 0 {
                PeBitness::AnyCpu32Preferred
            } else if f & COMIMAGE_FLAGS_32BITREQUIRED != 0 || f & COMIMAGE_FLAGS_ILONLY == 0 {
                PeBitness::X86
            } else {
                PeBitness::AnyCpu
            }
        }
        (IMAGE_FILE_MACHINE_I386, _, _) => PeBitness::X86,
        (IMAGE_FILE_MACHINE_AMD64, _, _) => PeBitness::X64,
        (IMAGE_FILE_MACHINE_ARM64, _, _) => PeBitness::Arm64,
        _ => PeBitness::Unknown,
    };
    Some(PeInfo {
        bitness,
        dotnet: cli.is_some(),
        file_version: fixed_file_version(b),
    })
}

/// Читает файл (не больше [`MAX_PE_FILE`]) и разбирает заголовки PE.
pub fn read_pe_info(path: &std::path::Path) -> Option<PeInfo> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PE_FILE {
        return None;
    }
    parse_pe(&std::fs::read(path).ok()?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn put_u16(b: &mut [u8], off: usize, v: u16) {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn put_u32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Минимальный синтетический образ PE: одна секция `.text` (RVA 0x1000, в файле с
    /// 0x200), при `cor_flags` — заголовок CLI в начале секции, при `version` —
    /// `VS_FIXEDFILEINFO` с этой версией.
    pub(crate) fn synthetic_pe(
        machine: u16,
        plus: bool,
        cor_flags: Option<u32>,
        version: Option<[u16; 4]>,
    ) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[0] = b'M';
        b[1] = b'Z';
        let pe = 0x80;
        put_u32(&mut b, 0x3c, pe as u32);
        b[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let coff = pe + 4;
        put_u16(&mut b, coff, machine);
        put_u16(&mut b, coff + 2, 1);
        let opt_size: u16 = if plus { 240 } else { 224 };
        put_u16(&mut b, coff + 16, opt_size);
        let opt = coff + 20;
        put_u16(&mut b, opt, if plus { PE32_PLUS_MAGIC } else { PE32_MAGIC });
        let (dirs, count) = if plus {
            (opt + 112, opt + 108)
        } else {
            (opt + 96, opt + 92)
        };
        put_u32(&mut b, count, 16);
        let sec = opt + usize::from(opt_size);
        b[sec..sec + 5].copy_from_slice(b".text");
        put_u32(&mut b, sec + 8, 0x200);
        put_u32(&mut b, sec + 12, 0x1000);
        put_u32(&mut b, sec + 16, 0x200);
        put_u32(&mut b, sec + 20, 0x200);
        if let Some(flags) = cor_flags {
            put_u32(&mut b, dirs + CLI_DIRECTORY * 8, 0x1000);
            put_u32(&mut b, dirs + CLI_DIRECTORY * 8 + 4, 72);
            put_u32(&mut b, 0x200, 72);
            put_u32(&mut b, 0x200 + 16, flags);
        }
        if let Some([a, bb, c, d]) = version {
            let v = 0x300;
            b[v..v + 4].copy_from_slice(&VS_FFI_SIGNATURE);
            put_u32(&mut b, v + 4, 0x0001_0000);
            put_u32(&mut b, v + 8, (u32::from(a) << 16) | u32::from(bb));
            put_u32(&mut b, v + 12, (u32::from(c) << 16) | u32::from(d));
        }
        b
    }

    #[test]
    fn reads_bitness_and_version_from_synthetic_headers() {
        let cases = [
            (IMAGE_FILE_MACHINE_I386, false, None, PeBitness::X86, false),
            (IMAGE_FILE_MACHINE_AMD64, true, None, PeBitness::X64, false),
            (
                IMAGE_FILE_MACHINE_ARM64,
                true,
                None,
                PeBitness::Arm64,
                false,
            ),
            (
                IMAGE_FILE_MACHINE_I386,
                false,
                Some(COMIMAGE_FLAGS_ILONLY),
                PeBitness::AnyCpu,
                true,
            ),
            (
                IMAGE_FILE_MACHINE_I386,
                false,
                Some(COMIMAGE_FLAGS_ILONLY | COMIMAGE_FLAGS_32BITREQUIRED),
                PeBitness::X86,
                true,
            ),
            (
                IMAGE_FILE_MACHINE_I386,
                false,
                Some(
                    COMIMAGE_FLAGS_ILONLY
                        | COMIMAGE_FLAGS_32BITREQUIRED
                        | COMIMAGE_FLAGS_32BITPREFERRED,
                ),
                PeBitness::AnyCpu32Preferred,
                true,
            ),
            (
                IMAGE_FILE_MACHINE_AMD64,
                true,
                Some(COMIMAGE_FLAGS_ILONLY),
                PeBitness::X64,
                true,
            ),
        ];
        for (machine, plus, flags, bitness, dotnet) in cases {
            let img = synthetic_pe(machine, plus, flags, Some([2, 1, 30, 7]));
            let info = parse_pe(&img);
            assert_eq!(
                info,
                Some(PeInfo {
                    bitness,
                    dotnet,
                    file_version: Some([2, 1, 30, 7]),
                }),
                "{machine:#x} {flags:?}"
            );
        }
        let no_ver = parse_pe(&synthetic_pe(IMAGE_FILE_MACHINE_I386, false, None, None));
        assert_eq!(no_ver.and_then(|i| i.file_version), None);
    }

    #[test]
    fn rejects_garbage_and_truncated_headers() {
        assert_eq!(parse_pe(b""), None);
        assert_eq!(parse_pe(b"MZ"), None);
        assert_eq!(parse_pe(&[0u8; 512]), None);
        let img = synthetic_pe(IMAGE_FILE_MACHINE_I386, false, Some(1), Some([1, 0, 0, 0]));
        for cut in [0x40, 0x84, 0x90, 0x100] {
            let _ = parse_pe(&img[..cut]);
        }
        let mut bad = img.clone();
        put_u32(&mut bad, 0x3c, u32::MAX);
        assert_eq!(parse_pe(&bad), None);
        let mut bad_magic = img;
        put_u16(&mut bad_magic, 0x80 + 24, 0x1234);
        assert_eq!(parse_pe(&bad_magic), None);
    }
}
