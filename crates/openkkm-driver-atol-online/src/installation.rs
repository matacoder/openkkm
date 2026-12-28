//! Постоянный идентификатор установки OpenKKM для `external_id` облачной кассы.
//!
//! Две установки OpenKKM могут работать с одной группой ККТ АТОЛ Онлайн, а их учётные
//! системы — выдавать одинаковые `IdCommand`. Без идентификатора установки второй чек
//! получил бы `external_id` первого, сервис ответил бы ошибкой 33, и драйвер принял бы чужой
//! чек за свой. Идентификатор создаётся один раз случайным и хранится в каталоге данных
//! рядом с журналом команд (`<data_dir>/atol_online_installation_id`): он не меняется при
//! обновлении программы и пересохранении настроек.

use openkkm_core::{OpenKkmError, Result};
use std::path::Path;

/// Имя файла идентификатора в каталоге данных.
pub const FILE_NAME: &str = "atol_online_installation_id";

/// Длина идентификатора: 16 случайных байт в шестнадцатеричной записи.
const LEN: usize = 32;

fn valid(id: &str) -> bool {
    id.len() == LEN && id.chars().all(|c| c.is_ascii_hexdigit())
}

fn generate() -> Result<String> {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0u8; LEN / 2];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| OpenKkmError::Internal("нет источника случайных чисел".into()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Идентификатор только для этого запуска (каталог данных не задан, например в тестах).
/// После перезапуска он другой: повтор неизвестного исхода с прежним `IdCommand` создаст
/// новый документ, поэтому в рабочей установке каталог данных обязателен.
pub fn ephemeral() -> Result<String> {
    generate()
}

fn storage(path: &Path, what: &str, e: &std::io::Error) -> OpenKkmError {
    OpenKkmError::Storage(format!(
        "идентификатор установки для АТОЛ Онлайн ({}): {what}: {e}",
        path.display()
    ))
}

fn read_existing(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| storage(path, "не прочитан", &e))?;
    let id = text.trim().to_ascii_lowercase();
    if valid(&id) {
        Ok(id)
    } else {
        Err(OpenKkmError::Storage(format!(
            "файл идентификатора установки для АТОЛ Онлайн {} повреждён. Восстановите его \
             из резервной копии каталога данных. Удаляйте файл, только если в личном \
             кабинете АТОЛ Онлайн нет чеков этой установки с невыясненным исходом: новый \
             идентификатор меняет external_id чеков",
            path.display()
        )))
    }
}

/// Читает идентификатор из каталога данных или создаёт его при первом запуске.
pub fn load_or_create(data_dir: &Path) -> Result<String> {
    let path = data_dir.join(FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return read_existing(&path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage(&path, "недоступен", &e)),
    }
    std::fs::create_dir_all(data_dir).map_err(|e| storage(&path, "каталог не создан", &e))?;
    let id = generate()?;
    // Запись во временный файл и ссылка на него под постоянным именем: файл с этим именем
    // либо отсутствует, либо записан целиком; уже существующий не перезаписывается.
    let tmp = data_dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
    {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp).map_err(|e| storage(&tmp, "не создан", &e))?;
        f.write_all(format!("{id}\n").as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| storage(&tmp, "не записан", &e))?;
    }
    let linked = std::fs::hard_link(&tmp, &path);
    let result = match linked {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_existing(&path),
        // Файловая система без жёстких ссылок: переименование (файла ещё нет — проверено выше).
        Err(_) => std::fs::rename(&tmp, &path)
            .map(|()| id)
            .map_err(|e| storage(&path, "не сохранён", &e)),
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "openkkm-ao-inst-{}-{}",
            std::process::id(),
            ephemeral().unwrap_or_default()
        ))
    }

    #[test]
    fn created_once_and_survives_restart() -> TestResult {
        let dir = temp_dir();
        let a = load_or_create(&dir)?;
        assert!(valid(&a), "{a}");
        // Повторный запуск (обновление программы, пересохранение настроек) — тот же id.
        assert_eq!(load_or_create(&dir)?, a);
        assert_eq!(std::fs::read_to_string(dir.join(FILE_NAME))?.trim(), a);
        // Временных файлов не осталось.
        let names: Vec<_> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        // Другой каталог данных — другая установка.
        let other = temp_dir();
        assert_ne!(load_or_create(&other)?, a);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other);
        Ok(())
    }

    #[test]
    fn damaged_file_is_an_error_not_silently_replaced() -> TestResult {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(FILE_NAME), "garbage")?;
        let err = load_or_create(&dir).err().ok_or("нет ошибки")?;
        assert!(err.to_string().contains("повреждён"), "{err}");
        assert_eq!(std::fs::read_to_string(dir.join(FILE_NAME))?, "garbage");
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
