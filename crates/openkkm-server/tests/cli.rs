//! Проверки командной строки сервера: check-config и запуск с пустой конфигурацией.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

type TestResult = Result<(), String>;

fn server() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_openkkm-server"));
    cmd.env_remove("OPENKKM_CONFIG")
        .env("RUST_LOG", "error")
        .stdin(Stdio::null());
    cmd
}

fn temp_dir(tag: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("openkkm-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn check_config(path: &Path) -> Result<Output, String> {
    server()
        .arg("--config")
        .arg(path)
        .arg("check-config")
        .output()
        .map_err(|e| e.to_string())
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// Ревью 22 п.2: установщик проверяет конфигурацию командой check-config до остановки службы.
#[test]
fn check_config_accepts_valid_and_rejects_empty_broken_or_missing() -> TestResult {
    let dir = temp_dir("check")?;
    let cfg = dir.join("openkkm.toml");

    let missing = check_config(&cfg)?;
    assert!(!missing.status.success(), "отсутствующий файл принят");

    let init = server()
        .arg("--config")
        .arg(&cfg)
        .arg("init-config")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(init.status.success(), "init-config: {}", text(&init));
    let valid = check_config(&cfg)?;
    assert!(
        valid.status.success(),
        "корректная конфигурация отклонена: {}",
        text(&valid)
    );

    std::fs::write(&cfg, "").map_err(|e| e.to_string())?;
    let empty = check_config(&cfg)?;
    assert!(!empty.status.success(), "пустой файл принят");
    assert!(
        text(&empty).contains("пуст"),
        "непонятный текст: {}",
        text(&empty)
    );

    std::fs::write(&cfg, "[server\nport = ").map_err(|e| e.to_string())?;
    let broken = check_config(&cfg)?;
    assert!(!broken.status.success(), "повреждённый файл принят");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// Ревью 22 п.2: пустой файл конфигурации — ошибка запуска, а не конфигурация по умолчанию.
#[test]
fn run_with_empty_config_fails_instead_of_using_defaults() -> TestResult {
    let dir = temp_dir("run")?;
    let cfg = dir.join("openkkm.toml");
    std::fs::write(&cfg, "").map_err(|e| e.to_string())?;
    let mut child = server()
        .arg("--config")
        .arg(&cfg)
        .args(["run", "--silent", "--bind", "127.0.0.1", "--port", "0"])
        .env("OPENKKM_SUPERVISED", "systemd")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = std::fs::remove_dir_all(&dir);
    match status {
        Some(st) => {
            assert!(
                !st.success(),
                "сервер с пустой конфигурацией завершился успешно"
            );
            Ok(())
        }
        None => Err("сервер с пустой конфигурацией запустился с настройками по умолчанию".into()),
    }
}

// Ревью: `autostart on|off` пропускал ошибку чтения конфигурации и завершался успехом.
// Теперь повреждённая конфигурация — ненулевой код и сообщение, автозапуск не меняется.
// Только Unix: на Windows ошибка в коде изменила бы автозапуск (HKCU Run) машины, на
// которой идут тесты; там тот же путь проверяется модульным тестом с заглушкой.
#[cfg(unix)]
#[test]
fn autostart_cli_fails_on_unreadable_config_without_changing_autostart() -> TestResult {
    let dir = temp_dir("autostart")?;
    let cfg = dir.join("openkkm.toml");
    std::fs::write(&cfg, "[server\nport = ").map_err(|e| e.to_string())?;
    for action in ["on", "off"] {
        let out = server()
            .env("HOME", &dir)
            .arg("--config")
            .arg(&cfg)
            .arg("autostart")
            .arg(action)
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            !out.status.success(),
            "autostart {action}: успех при повреждённой конфигурации: {}",
            text(&out)
        );
        assert!(
            text(&out).contains("не изменён"),
            "autostart {action}: непонятный текст: {}",
            text(&out)
        );
        assert!(
            !dir.join(".config/autostart/openkkm.desktop").exists(),
            "autostart {action}: автозапуск изменён при ошибке чтения конфигурации"
        );
        assert_eq!(
            std::fs::read_to_string(&cfg).map_err(|e| e.to_string())?,
            "[server\nport = ",
            "конфигурация перезаписана"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
