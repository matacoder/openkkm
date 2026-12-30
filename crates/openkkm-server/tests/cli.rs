//! Проверки командной строки сервера: check-config и запуск с пустой конфигурацией.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

type TestResult = Result<(), String>;

fn server() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_openkkm-server"));
    cmd.env_remove("OPENKKM_CONFIG")
        .env("OPENKKM_TELEMETRY", "0")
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

/// Запустить `run` и дождаться завершения (не дольше 20 с). `None` — сервер запустился.
fn run_until_exit(mut cmd: Command) -> Result<Option<(bool, String)>, String> {
    let mut child = cmd
        .args(["run", "--silent", "--bind", "127.0.0.1", "--port", "0"])
        .env("OPENKKM_SUPERVISED", "systemd")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            let mut err = String::new();
            if let Some(mut s) = child.stderr.take() {
                use std::io::Read;
                let _ = s.read_to_string(&mut err);
            }
            return Ok(Some((st.success(), err)));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// Ревью: при исчезновении конфигурации установленная служба запускалась с настройками по
// умолчанию — с другим каталогом данных и пустым журналом команд. Явный путь
// (`--config` или `OPENKKM_CONFIG`) к отсутствующему файлу — ошибка запуска.
#[test]
fn run_with_missing_explicit_config_fails_instead_of_using_defaults() -> TestResult {
    let dir = temp_dir("missing")?;
    let cfg = dir.join("openkkm.toml");
    let mut by_arg = server();
    by_arg.arg("--config").arg(&cfg);
    let mut by_env = server();
    by_env.env("OPENKKM_CONFIG", &cfg);
    for (name, cmd) in [("--config", by_arg), ("OPENKKM_CONFIG", by_env)] {
        let Some((ok, err)) = run_until_exit(cmd)? else {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(format!(
                "{name}: сервер без файла конфигурации запустился с настройками по умолчанию"
            ));
        };
        assert!(!ok, "{name}: успешное завершение без конфигурации");
        assert!(
            err.contains("файл конфигурации не найден") && err.contains("init-config"),
            "{name}: непонятный текст: {err}"
        );
        assert!(!cfg.exists(), "{name}: файл конфигурации создан");
        assert!(!dir.join("data").exists(), "{name}: создан каталог данных");
    }
    // init-config по-прежнему создаёт файл.
    let init = server()
        .arg("--config")
        .arg(&cfg)
        .arg("init-config")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(init.status.success(), "init-config: {}", text(&init));
    assert!(cfg.is_file(), "init-config не создал файл");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Свободный TCP-порт, на котором никто не слушает (сервер «не запущен»).
fn free_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    l.local_addr().map(|a| a.port()).map_err(|e| e.to_string())
}

fn zip_names_and_text(path: &Path) -> Result<(Vec<String>, String), String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let (mut names, mut all) = (Vec::new(), String::new());
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
        names.push(f.name().map_err(|e| e.to_string())?.to_string());
        f.read_to_string(&mut all).map_err(|e| e.to_string())?;
    }
    Ok((names, all))
}

// UX-01: команда diag собирает архив без работающего сервера; секреты в него не попадают.
#[test]
fn diag_writes_archive_without_running_server() -> TestResult {
    let dir = temp_dir("diag")?;
    let cfg_path = dir.join("openkkm.toml");
    let data = dir.join("data");
    std::fs::create_dir_all(data.join("logs")).map_err(|e| e.to_string())?;
    std::fs::write(
        data.join("logs").join("openkkm-2026-12-26.log"),
        "2026-12-26 10:00:00.000 [ERROR  ] ERR    err=\"ИНН 500100732259\"\n",
    )
    .map_err(|e| e.to_string())?;
    let mut cfg = openkkm_core::config::AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.port = free_port()?;
    cfg.server.data_dir = data.display().to_string();
    cfg.server.auth_password = "CLI-SECRET-PASS".into();
    cfg.permit_regim.lm_chz_password = "CLI-SECRET-LM".into();
    cfg.save(&cfg_path).map_err(|e| e.to_string())?;

    // Без --offline: сервер не отвечает — архив собирается с диска; вывод в каталог.
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let run = server()
        .arg("--config")
        .arg(&cfg_path)
        .arg("diag")
        .arg("--output")
        .arg(&out_dir)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(run.status.success(), "diag: {}", text(&run));
    // Пароль задан — запрос к серверу не выполняется (пароль не отправляется).
    assert!(
        text(&run).contains("Авторизация включена: архив собран из файлов"),
        "{}",
        text(&run)
    );
    let archives: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(archives.len(), 1, "{archives:?}");
    let name = archives[0]
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    assert!(
        name.starts_with("openkkm-diag-") && name.ends_with(".zip"),
        "{name}"
    );
    let (names, all) = zip_names_and_text(&archives[0])?;
    for expected in [
        "config.json",
        "system.json",
        "data_dir.json",
        "logs/openkkm-2026-12-26.log",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "нет {expected}: {names:?}"
        );
    }
    for leak in ["CLI-SECRET-PASS", "CLI-SECRET-LM", "500100732259"] {
        assert!(!all.contains(leak), "{leak} в архиве");
    }

    // --offline и явное имя файла.
    let file = dir.join("support.zip");
    let offline = server()
        .arg("--config")
        .arg(&cfg_path)
        .arg("diag")
        .arg("--offline")
        .arg("-o")
        .arg(&file)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        offline.status.success(),
        "diag --offline: {}",
        text(&offline)
    );
    assert!(text(&offline).contains("support.zip"), "{}", text(&offline));
    assert!(zip_names_and_text(&file)?
        .0
        .iter()
        .any(|n| n == "README.txt"));

    // Существующий файл (архив, конфигурация) не перезаписывается: код 1, файл не изменён.
    for target in [&file, &cfg_path] {
        let before = std::fs::read(target).map_err(|e| e.to_string())?;
        let again = server()
            .arg("--config")
            .arg(&cfg_path)
            .arg("diag")
            .arg("--offline")
            .arg("-o")
            .arg(target)
            .output()
            .map_err(|e| e.to_string())?;
        assert_eq!(again.status.code(), Some(1), "{}", text(&again));
        assert!(text(&again).contains("уже существует"), "{}", text(&again));
        assert_eq!(
            std::fs::read(target).map_err(|e| e.to_string())?,
            before,
            "{} перезаписан",
            target.display()
        );
    }

    // Повреждённая конфигурация — ошибка, а не архив с настройками по умолчанию.
    std::fs::write(&cfg_path, "[server\nport = ").map_err(|e| e.to_string())?;
    let broken = server()
        .arg("--config")
        .arg(&cfg_path)
        .arg("diag")
        .arg("--offline")
        .arg("-o")
        .arg(dir.join("broken.zip"))
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        !broken.status.success(),
        "архив собран по повреждённой конфигурации"
    );
    assert!(!dir.join("broken.zip").exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
