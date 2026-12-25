//! Detection and one-click setup for Chromium-based browsers (Chrome, Yandex Browser, Edge, Brave, Opera)
//! and Firefox: generates a ready-to-load Manifest V3 extension + registers Native Messaging Hosts in HKCU
//! (works WITHOUT administrator rights) and opens the native Settings app window.

use crate::http::PAGE_ORIGIN_HEADER;
use openkkm_core::{OpenKkmError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const NATIVE_HOST_NAME: &str = "org.openkkm.bridge";

/// Публичный ключ (SubjectPublicKeyInfo, DER в base64) расширения OpenKKM.
///
/// Поле `"key"` в manifest.json фиксирует ID распакованного расширения: Chrome вычисляет его
/// как SHA-256 от DER публичного ключа, берёт первые 16 байт и кодирует каждую шестнадцатеричную
/// цифру буквой `'a' + v`. Закрытый ключ не нужен (расширение загружается распакованным,
/// .crx не подписывается), поэтому он не хранится нигде. Благодаря постоянному ID манифест
/// Native Messaging перечисляет в `allowed_origins` ровно наше расширение.
pub const EXTENSION_PUBLIC_KEY_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA59oEWno4QxLkT/llSxb7M7/W/0EmVNwyXdsA3Lp84LPvoYvDQRwKCrLaHl3OoJoC2iB9DRaF21+MtNZDjOQPqMVxVE4isoAD6regspn6iADrzsD7Ltosq/wCcLXbfoFARN5nWcwlfwDzx8nTLIFOUuptzEOtgoLsm+/rHibP5Yyu+eTo0KdWnms0JgtpI5gDYvqkIoTKl20x8OA0eQIN/sj0saD7nsRnfFt2HD9vnFXnS9kinurfSYhURAukbzgOjq7rqPM57G8rmmPWM4ua4wbCbAyoVLFdxhstORTbe86TQjStaa0AimGiMSBFyildBOEpPWgntbhLU5yb923OlwIDAQAB";

/// ID расширения Chrome, вычисленный из публичного ключа по алгоритму Chrome.
pub fn chrome_extension_id_from_key(public_key_b64: &str) -> Option<String> {
    use base64::Engine;
    let der = base64::engine::general_purpose::STANDARD
        .decode(public_key_b64.trim())
        .ok()?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &der);
    let mut id = String::with_capacity(32);
    for byte in digest.as_ref().iter().take(16) {
        for nibble in [byte >> 4, byte & 0x0f] {
            id.push(char::from(b'a' + nibble));
        }
    }
    Some(id)
}

/// ID встроенного расширения OpenKKM (постоянный для всех установок).
pub fn extension_id() -> String {
    chrome_extension_id_from_key(EXTENSION_PUBLIC_KEY_B64).unwrap_or_default()
}

/// Origin расширения OpenKKM (`chrome-extension://<id>`), используемый в fetch из service worker.
pub fn extension_origin() -> String {
    format!("chrome-extension://{}", extension_id())
}

/// Шаблоны `content_scripts.matches`: локальные страницы и источники из `allowed_origins`.
/// Порт в шаблонах Chrome не указывается (шаблон покрывает все порты хоста), точная проверка
/// источника с портом выполняется в background.js.
pub fn content_script_matches(allowed_origins: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ["localhost", "127.0.0.1"]
        .iter()
        .flat_map(|h| [format!("http://{h}/*"), format!("https://{h}/*")])
        .collect();
    for o in allowed_origins {
        let o = o.trim().trim_end_matches('/');
        let Some((scheme, rest)) = o.split_once("://") else {
            continue;
        };
        if scheme != "http" && scheme != "https" {
            continue;
        }
        let host = rest.rsplit_once(':').map_or(rest, |(h, port)| {
            if port.chars().all(|c| c.is_ascii_digit()) {
                h
            } else {
                rest
            }
        });
        let valid = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
        let pattern = format!("{scheme}://{}/*", host.to_ascii_lowercase());
        if valid && !out.contains(&pattern) {
            out.push(pattern);
        }
    }
    out
}

/// Точные источники (со схемой и портом), которым background.js разрешает обращаться к кассе.
fn extension_allowed_origins(allowed_origins: &[String]) -> Vec<String> {
    allowed_origins
        .iter()
        .map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase())
        .filter(|o| {
            o.strip_prefix("http://")
                .or_else(|| o.strip_prefix("https://"))
                .is_some_and(|rest| {
                    !rest.is_empty()
                        && rest.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')
                        })
                })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserStatus {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub host_registered: bool,
    pub extensions_url: String,
    pub exe_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserIntegrationStatus {
    pub browsers: Vec<BrowserStatus>,
    pub extension_dir: String,
    pub extension_ready: bool,
    pub host_manifest_dir: String,
    pub host_name: String,
    pub addin_found: bool,
}

fn exe_base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn extension_dir() -> PathBuf {
    exe_base_dir().join("openkkm-extension")
}

pub fn host_manifest_dir() -> PathBuf {
    exe_base_dir().join("browser-host")
}

fn find_addin_exe() -> Option<PathBuf> {
    let dir = exe_base_dir();
    #[cfg(windows)]
    let names = ["openkkm-addin.exe", "openkkm-addin-windows-x86_64.exe"];
    #[cfg(not(windows))]
    let names = ["openkkm-addin", "openkkm-addin-linux-x86_64"];

    for n in names {
        let p = dir.join(n);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Detect installed Chromium/Firefox browsers and Native Messaging registration state.
pub fn inspect_browsers() -> BrowserIntegrationStatus {
    let ext_dir = extension_dir();
    let manifest_dir = host_manifest_dir();
    let browsers = detect_os_browsers();
    BrowserIntegrationStatus {
        browsers,
        extension_dir: ext_dir.display().to_string(),
        extension_ready: ext_dir.join("manifest.json").exists(),
        host_manifest_dir: manifest_dir.display().to_string(),
        host_name: NATIVE_HOST_NAME.to_string(),
        addin_found: find_addin_exe().is_some(),
    }
}

/// Generate the ready-to-load Manifest V3 Chrome/Yandex/Edge extension and register
/// Native Messaging manifests at user level (HKCU on Windows, ~/.config on Linux — NO admin required).
pub fn install_browser_integration(port: u16) -> Result<BrowserIntegrationStatus> {
    install_browser_integration_with_origins(port, &[])
}

/// То же, что [`install_browser_integration`], но расширение пускает к кассе также страницы
/// из `allowed_origins` (по умолчанию — только локальные страницы).
pub fn install_browser_integration_with_origins(
    port: u16,
    allowed_origins: &[String],
) -> Result<BrowserIntegrationStatus> {
    let ext_dir = extension_dir();
    write_extension_bundle_with_origins(&ext_dir, port, allowed_origins)?;

    let manifest_dir = host_manifest_dir();
    std::fs::create_dir_all(&manifest_dir).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось создать каталог манифестов {}: {e}",
            manifest_dir.display()
        ))
    })?;

    let addin_path = find_addin_exe().unwrap_or_else(|| {
        #[cfg(windows)]
        {
            exe_base_dir().join("openkkm-addin.exe")
        }
        #[cfg(not(windows))]
        {
            exe_base_dir().join("openkkm-addin")
        }
    });

    let (chrome_manifest, firefox_manifest) = native_host_manifests(&addin_path);

    let chrome_manifest_path = manifest_dir.join("openkkm_chrome_host.json");
    let firefox_manifest_path = manifest_dir.join("openkkm_firefox_host.json");

    let chrome_json = serde_json::to_string_pretty(&chrome_manifest).map_err(|e| {
        OpenKkmError::Internal(format!("Ошибка сериализации манифеста Chrome: {e}"))
    })?;
    let firefox_json = serde_json::to_string_pretty(&firefox_manifest).map_err(|e| {
        OpenKkmError::Internal(format!("Ошибка сериализации манифеста Firefox: {e}"))
    })?;

    std::fs::write(&chrome_manifest_path, chrome_json)
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось записать манифест Chrome: {e}")))?;
    std::fs::write(&firefox_manifest_path, firefox_json)
        .map_err(|e| OpenKkmError::Storage(format!("Не удалось записать манифест Firefox: {e}")))?;

    #[cfg(windows)]
    {
        let failed = register_native_hosts(&chrome_manifest_path, &firefox_manifest_path);
        let mut status = inspect_browsers();
        for browser in &mut status.browsers {
            browser.host_registered &= !failed.contains(&browser.id.as_str());
        }
        Ok(status)
    }
    #[cfg(not(windows))]
    {
        register_native_hosts(&chrome_manifest_path, &firefox_manifest_path);
        Ok(inspect_browsers())
    }
}

/// Манифесты Native Messaging для Chromium-браузеров и Firefox.
/// В `allowed_origins` указан точный ID нашего расширения (см. [`EXTENSION_PUBLIC_KEY_B64`]).
pub fn native_host_manifests(addin_path: &Path) -> (serde_json::Value, serde_json::Value) {
    let chrome = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "OpenKKM Native Messaging Bridge",
        "path": addin_path.display().to_string(),
        "type": "stdio",
        "allowed_origins": [
            format!("{}/", extension_origin())
        ]
    });
    let firefox = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "OpenKKM Native Messaging Bridge",
        "path": addin_path.display().to_string(),
        "type": "stdio",
        "allowed_extensions": [
            "openkkm-bridge@openkkm.org"
        ]
    });
    (chrome, firefox)
}

/// Write a clean, self-contained Manifest V3 extension compatible with Chrome, Yandex Browser, Edge, Opera, and Brave.
pub fn write_extension_bundle(ext_dir: &Path, port: u16) -> Result<()> {
    write_extension_bundle_with_origins(ext_dir, port, &[])
}

/// Генерация расширения с явным списком разрешённых внешних источников.
pub fn write_extension_bundle_with_origins(
    ext_dir: &Path,
    port: u16,
    allowed_origins: &[String],
) -> Result<()> {
    std::fs::create_dir_all(ext_dir).map_err(|e| {
        OpenKkmError::Storage(format!(
            "Не удалось создать папку расширения {}: {e}",
            ext_dir.display()
        ))
    })?;

    let manifest = serde_json::json!({
        "manifest_version": 3,
        "name": "OpenKKM — Кассовый мост",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Подключает веб-приложения к локальному кассовому и эквайринговому серверу OpenKKM (АТОЛ, INPAS, ФФД 1.2).",
        "key": EXTENSION_PUBLIC_KEY_B64,
        "permissions": ["storage"],
        "host_permissions": [
            format!("http://127.0.0.1:{port}/*"),
            format!("http://localhost:{port}/*")
        ],
        "action": {
            "default_title": "OpenKKM — Статус кассового сервера",
            "default_popup": "popup.html"
        },
        "background": {
            "service_worker": "background.js"
        },
        "content_scripts": [
            {
                "matches": content_script_matches(allowed_origins),
                "js": ["content.js"],
                "run_at": "document_start"
            }
        ]
    });

    let manifest_str = serde_json::to_string_pretty(&manifest)
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка генерации manifest.json: {e}")))?;
    std::fs::write(ext_dir.join("manifest.json"), manifest_str)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи manifest.json: {e}")))?;

    let allowed_json = serde_json::to_string(&extension_allowed_origins(allowed_origins))
        .map_err(|e| OpenKkmError::Internal(format!("Ошибка генерации background.js: {e}")))?;
    let background_js = format!(
        r#"// OpenKKM Manifest V3 background service worker
const DEFAULT_URL = "http://127.0.0.1:{port}";
// Страницы, которым разрешено отправлять команды кассе (кроме локальных).
const ALLOWED_ORIGINS = {allowed_json};
const LOCAL_ORIGIN = /^https?:\/\/(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$/i;

function senderOrigin(sender) {{
  if (sender && sender.origin) return String(sender.origin).toLowerCase();
  try {{ return new URL(sender.url).origin.toLowerCase(); }} catch (_) {{ return ""; }}
}}

function isExtensionPage(sender) {{
  return !!sender && sender.id === chrome.runtime.id && !sender.tab &&
    String(sender.url || "").startsWith(`chrome-extension://${{chrome.runtime.id}}/`);
}}

function isAllowedPage(sender) {{
  if (!sender || sender.id !== chrome.runtime.id) return false;
  if (isExtensionPage(sender)) return true;
  const origin = senderOrigin(sender);
  return LOCAL_ORIGIN.test(origin) || ALLOWED_ORIGINS.includes(origin);
}}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {{
  if (msg && msg.type === "OPENKKM_EXECUTE") {{
    if (!isAllowedPage(sender)) {{
      sendResponse({{ ok: false, error: "Страница не входит в список разрешённых источников OpenKKM" }});
      return false;
    }}
    // Сервер сверяет исходную страницу с текущим списком разрешённых источников.
    const pageOrigin = isExtensionPage(sender)
      ? `chrome-extension://${{chrome.runtime.id}}`
      : senderOrigin(sender);
    fetch(`${{DEFAULT_URL}}/Execute`, {{
      method: "POST",
      headers: {{ "Content-Type": "application/json", "{PAGE_ORIGIN_HEADER}": pageOrigin }},
      body: JSON.stringify(msg.payload || {{}})
    }})
      .then((r) => r.json())
      .then((data) => sendResponse({{ ok: true, data }}))
      .catch((err) => sendResponse({{ ok: false, error: String(err) }}));
    return true;
  }}
  if (msg && msg.type === "OPENKKM_HEALTH") {{
    if (!isExtensionPage(sender)) {{
      sendResponse({{ ok: false, error: "Недоступно" }});
      return false;
    }}
    fetch(`${{DEFAULT_URL}}/health`)
      .then((r) => r.json())
      .then((data) => sendResponse({{ ok: true, data }}))
      .catch((err) => sendResponse({{ ok: false, error: String(err) }}));
    return true;
  }}
  return false;
}});
"#
    );
    std::fs::write(ext_dir.join("background.js"), background_js)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи background.js: {e}")))?;

    let content_js = r#"// OpenKKM page bridge: exposes window.OpenKKM.execute(cmd) via postMessage
// Принимаются только сообщения самой страницы (не из фреймов и не из других окон).
window.addEventListener("message", (ev) => {
  if (ev.source !== window || ev.origin !== window.location.origin) return;
  if (!ev.data || ev.data.source !== "openkkm-page") return;
  const { id, payload } = ev.data;
  chrome.runtime.sendMessage({ type: "OPENKKM_EXECUTE", payload }, (resp) => {
    window.postMessage(
      { source: "openkkm-ext", id, resp: resp || { ok: false, error: "Нет ответа от расширения" } },
      window.location.origin
    );
  });
});
"#;
    std::fs::write(ext_dir.join("content.js"), content_js)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи content.js: {e}")))?;

    let popup_html = format!(
        r#"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<title>OpenKKM</title>
<style>
  body {{ font-family: system-ui, -apple-system, "Segoe UI", sans-serif; margin: 0; padding: 14px; width: 300px; background: #0f172a; color: #e2e8f0; }}
  h3 {{ margin: 0 0 8px; font-size: 15px; display: flex; align-items: center; gap: 8px; }}
  .dot {{ width: 10px; height: 10px; border-radius: 50%; background: #94a3b8; display: inline-block; }}
  .dot.ok {{ background: #22c55e; }}
  .dot.err {{ background: #ef4444; }}
  .box {{ background: #1e293b; border: 1px solid #334155; border-radius: 8px; padding: 10px; font-size: 12px; margin-bottom: 10px; }}
  a.btn {{ display: block; text-align: center; text-decoration: none; background: #0284c7; color: #fff; padding: 8px 10px; border-radius: 8px; font-size: 13px; font-weight: 600; margin-top: 6px; }}
  a.btn.sec {{ background: #334155; }}
</style>
</head>
<body>
  <h3><span id="dot" class="dot"></span> OpenKKM</h3>
  <div id="info" class="box">Проверка связи с 127.0.0.1:{port}...</div>
  <a class="btn" href="http://127.0.0.1:{port}/" target="_blank">Открыть настройки</a>
  <a class="btn sec" href="http://127.0.0.1:{port}/swagger" target="_blank">Swagger / Документация API</a>
  <script src="popup.js"></script>
</body>
</html>
"#
    );
    std::fs::write(ext_dir.join("popup.html"), popup_html)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи popup.html: {e}")))?;

    // Данные сервера выводятся только через textContent (без innerHTML).
    let popup_js = r#"chrome.runtime.sendMessage({ type: "OPENKKM_HEALTH" }, (res) => {
  const dot = document.getElementById("dot");
  const info = document.getElementById("info");
  info.textContent = "";
  if (res && res.ok && res.data) {
    dot.className = "dot ok";
    const title = document.createElement("b");
    title.textContent = "Сервер работает";
    info.appendChild(title);
    info.appendChild(document.createTextNode(` (v${String(res.data.version || "")})`));
    const devices = Array.isArray(res.data.devices) ? res.data.devices : [];
    const lines = devices.map(d => `• №${String(d.num_device)} ${String(d.name)} (${String(d.health)})`);
    if (!lines.length) lines.push("Устройства не настроены");
    for (const line of lines) {
      info.appendChild(document.createElement("br"));
      info.appendChild(document.createTextNode(line));
    }
  } else {
    dot.className = "dot err";
    info.textContent = "Сервер OpenKKM не отвечает. Запустите openkkm-server.";
  }
});
"#;
    std::fs::write(ext_dir.join("popup.js"), popup_js)
        .map_err(|e| OpenKkmError::Storage(format!("Ошибка записи popup.js: {e}")))?;

    Ok(())
}

/// Open the folder containing the generated Chrome/Yandex/Edge extension in the OS file manager.
pub fn open_extension_folder() -> Result<()> {
    let dir = extension_dir();
    if !dir.exists() {
        return Err(OpenKkmError::Storage(
            "Папка расширения ещё не создана. Нажмите «Подготовить расширение».".to_string(),
        ));
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(&dir)
            .spawn()
            .map_err(|e| OpenKkmError::Storage(format!("Не удалось открыть Проводник: {e}")))?;
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
    }
    Ok(())
}

/// Open a URL in a clean native app-style window (Edge / Chrome / Yandex `--app=` mode),
/// falling back to the system default browser.
pub fn open_settings_window(url: &str) {
    #[cfg(windows)]
    {
        let browsers = detect_os_browsers();
        // Prefer Edge -> Chrome -> Yandex -> Brave for crisp native `--app=` window without tabs clutter
        let order = ["edge", "chrome", "yandex", "brave"];
        for id in order {
            if let Some(b) = browsers.iter().find(|x| x.id == id && x.installed) {
                if let Some(ref exe) = b.exe_path {
                    if std::process::Command::new(exe)
                        .args([&format!("--app={url}"), "--window-size=1180,820"])
                        .spawn()
                        .is_ok()
                    {
                        return;
                    }
                }
            }
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Open a specific browser's extensions page (e.g. `chrome://extensions` or `browser://extensions`).
pub fn open_browser_extensions_page(browser_id: &str) -> Result<()> {
    let browsers = detect_os_browsers();
    let Some(b) = browsers
        .into_iter()
        .find(|x| x.id == browser_id && x.installed)
    else {
        return Err(OpenKkmError::InvalidRequest(format!(
            "Браузер '{browser_id}' не найден на этом компьютере"
        )));
    };
    if let Some(exe) = b.exe_path {
        std::process::Command::new(exe)
            .arg(&b.extensions_url)
            .spawn()
            .map_err(|e| OpenKkmError::Internal(format!("Не удалось открыть браузер: {e}")))?;
    }
    Ok(())
}

#[cfg(windows)]
fn detect_os_browsers() -> Vec<BrowserStatus> {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".to_string());
    let pf86 = std::env::var("ProgramFiles(x86)")
        .unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());

    let defs: &[(&str, &str, &str, &str, Vec<String>)] = &[
        (
            "chrome",
            "Google Chrome",
            "chrome://extensions",
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
                format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
                format!(r"{local}\Google\Chrome\Application\chrome.exe"),
            ],
        ),
        (
            "yandex",
            "Яндекс Браузер",
            "browser://extensions",
            r"HKCU\Software\Yandex\YandexBrowser\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{local}\Yandex\YandexBrowser\Application\browser.exe"),
                format!(r"{pf86}\Yandex\YandexBrowser\Application\browser.exe"),
                format!(r"{pf}\Yandex\YandexBrowser\Application\browser.exe"),
            ],
        ),
        (
            "edge",
            "Microsoft Edge",
            "edge://extensions",
            r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
                format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
            ],
        ),
        (
            "brave",
            "Brave",
            "brave://extensions",
            r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{pf}\BraveSoftware\Brave-Browser\Application\brave.exe"),
                format!(r"{local}\BraveSoftware\Brave-Browser\Application\brave.exe"),
            ],
        ),
        (
            "opera",
            "Opera",
            "opera://extensions",
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{local}\Programs\Opera\opera.exe"),
                format!(r"{pf}\Opera\opera.exe"),
            ],
        ),
        (
            "firefox",
            "Mozilla Firefox",
            "about:addons",
            r"HKCU\Software\Mozilla\NativeMessagingHosts\org.openkkm.bridge",
            vec![
                format!(r"{pf}\Mozilla Firefox\firefox.exe"),
                format!(r"{pf86}\Mozilla Firefox\firefox.exe"),
            ],
        ),
    ];

    defs.iter()
        .map(|(id, name, ext_url, reg_key, paths)| {
            let found = paths.iter().find(|p| Path::new(p).exists()).cloned();
            BrowserStatus {
                id: (*id).to_string(),
                name: (*name).to_string(),
                installed: found.is_some(),
                host_registered: reg_key_exists(
                    reg_key,
                    &host_manifest_dir().join(if *id == "firefox" {
                        "openkkm_firefox_host.json"
                    } else {
                        "openkkm_chrome_host.json"
                    }),
                ),
                extensions_url: (*ext_url).to_string(),
                exe_path: found,
            }
        })
        .collect()
}

#[cfg(windows)]
fn reg_key_exists(key: &str, manifest: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    manifest.is_file()
        && std::process::Command::new("reg")
            .args(["query", key, "/f", &manifest.to_string_lossy(), "/d", "/e"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

#[cfg(windows)]
fn register_native_hosts(chrome_manifest: &Path, firefox_manifest: &Path) -> Vec<&'static str> {
    use std::os::windows::process::CommandExt;
    let mut failed = Vec::new();
    for (id, subkey) in [
        ("chrome", r"Google\Chrome"),
        ("yandex", r"Yandex\YandexBrowser"),
        ("edge", r"Microsoft\Edge"),
        ("brave", r"BraveSoftware\Brave-Browser"),
        ("firefox", "Mozilla"),
    ] {
        let key = format!(r"HKCU\Software\{subkey}\NativeMessagingHosts\{NATIVE_HOST_NAME}");
        let manifest = if id == "firefox" {
            firefox_manifest
        } else {
            chrome_manifest
        };
        let result = std::process::Command::new("reg.exe")
            .args([
                "add",
                &key,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &manifest.to_string_lossy(),
                "/f",
            ])
            .creation_flags(0x0800_0000)
            .output();
        if !result.is_ok_and(|out| out.status.success()) {
            tracing::warn!(browser = id, "Не удалось зарегистрировать нативный хост");
            failed.push(id);
            if id == "chrome" {
                failed.push("opera");
            }
        }
    }
    failed
}

#[cfg(not(windows))]
fn detect_os_browsers() -> Vec<BrowserStatus> {
    let home = std::env::var("HOME").unwrap_or_default();
    let defs: &[(&str, &str, &str, &str, &[&str])] = &[
        (
            "chrome",
            "Google Chrome",
            "chrome://extensions",
            ".config/google-chrome/NativeMessagingHosts/org.openkkm.bridge.json",
            &["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable"],
        ),
        (
            "chromium",
            "Chromium",
            "chrome://extensions",
            ".config/chromium/NativeMessagingHosts/org.openkkm.bridge.json",
            &["/usr/bin/chromium", "/usr/bin/chromium-browser"],
        ),
        (
            "yandex",
            "Яндекс Браузер",
            "browser://extensions",
            ".config/yandex-browser/NativeMessagingHosts/org.openkkm.bridge.json",
            &["/usr/bin/yandex-browser", "/usr/bin/yandex-browser-stable"],
        ),
        (
            "firefox",
            "Mozilla Firefox",
            "about:addons",
            ".mozilla/native-messaging-hosts/org.openkkm.bridge.json",
            &["/usr/bin/firefox"],
        ),
    ];

    defs.iter()
        .map(|(id, name, ext_url, rel_manifest, bins)| {
            let found = bins
                .iter()
                .find(|p| Path::new(p).exists())
                .map(|s| (*s).to_string());
            let registered = PathBuf::from(&home).join(rel_manifest).exists();
            BrowserStatus {
                id: (*id).to_string(),
                name: (*name).to_string(),
                installed: found.is_some(),
                host_registered: registered,
                extensions_url: (*ext_url).to_string(),
                exe_path: found,
            }
        })
        .collect()
}

#[cfg(not(windows))]
fn register_native_hosts(chrome_manifest: &Path, firefox_manifest: &Path) {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let targets = [
        (
            ".config/google-chrome/NativeMessagingHosts",
            chrome_manifest,
        ),
        (".config/chromium/NativeMessagingHosts", chrome_manifest),
        (
            ".config/yandex-browser/NativeMessagingHosts",
            chrome_manifest,
        ),
        (".mozilla/native-messaging-hosts", firefox_manifest),
    ];
    for (dir_rel, src) in targets {
        let dir = PathBuf::from(&home).join(dir_rel);
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::copy(src, dir.join(format!("{NATIVE_HOST_NAME}.json")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    #[test]
    fn extension_id_is_derived_from_embedded_key_like_chrome() {
        // Эталон получен независимо: sha256(DER) | head -c 32 | tr 0-9a-f a-p.
        assert_eq!(extension_id(), "gfgegkbibglpojnficdeadglobcinlkf");
        assert!(extension_id().chars().all(|c| ('a'..='p').contains(&c)));
        assert_eq!(chrome_extension_id_from_key("не base64"), None);
    }

    #[test]
    fn native_host_manifest_allows_only_our_extension() {
        let (chrome, firefox) = native_host_manifests(Path::new("C:/OpenKKM/openkkm-addin.exe"));
        assert_eq!(
            chrome["allowed_origins"],
            serde_json::json!(["chrome-extension://gfgegkbibglpojnficdeadglobcinlkf/"])
        );
        assert!(!chrome.to_string().contains("placeholder"));
        assert_eq!(
            firefox["allowed_extensions"],
            serde_json::json!(["openkkm-bridge@openkkm.org"])
        );
    }

    #[test]
    fn extension_manifest_has_key_and_narrow_content_script_matches() {
        let tmp = std::env::temp_dir().join(format!("openkkm_ext_sec_{}", uuid::Uuid::new_v4()));
        let allowed = vec![
            "https://pos.example.ru:8443/".to_string(),
            "moz-extension://abc".to_string(),
            "https://bad host".to_string(),
        ];
        assert!(write_extension_bundle_with_origins(&tmp, 5893, &allowed).is_ok());
        let manifest: serde_json::Value =
            serde_json::from_str(&read(&tmp, "manifest.json")).unwrap_or_default();
        assert_eq!(manifest["key"], EXTENSION_PUBLIC_KEY_B64);
        let matches: Vec<String> = manifest["content_scripts"][0]["matches"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert!(!matches
            .iter()
            .any(|m| m == "http://*/*" || m == "https://*/*"));
        assert!(matches.contains(&"http://localhost/*".to_string()));
        assert!(matches.contains(&"https://pos.example.ru/*".to_string()));
        assert_eq!(matches.len(), 5, "{matches:?}");

        let bg = read(&tmp, "background.js");
        assert!(bg.contains("sender.id !== chrome.runtime.id"));
        assert!(bg.contains(r#"const ALLOWED_ORIGINS = ["https://pos.example.ru:8443"];"#));
        assert!(bg.contains("isAllowedPage(sender)"));
        assert!(!bg.contains("_sender"));
        // Сервер сверяет исходную страницу с текущим allowed_origins.
        assert!(
            bg.contains(r#""x-openkkm-page-origin": pageOrigin"#),
            "{bg}"
        );
        assert!(bg.contains("senderOrigin(sender)"));

        let content = read(&tmp, "content.js");
        assert!(content.contains("ev.source !== window"));
        assert!(content.contains("ev.origin !== window.location.origin"));
        assert!(!content.contains(r#""*""#));

        let popup = read(&tmp, "popup.js");
        assert!(!popup.contains("innerHTML"));
        assert!(popup.contains("textContent"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn default_bundle_only_targets_local_pages() {
        let tmp = std::env::temp_dir().join(format!("openkkm_ext_def_{}", uuid::Uuid::new_v4()));
        assert!(write_extension_bundle(&tmp, 5893).is_ok());
        let bg = read(&tmp, "background.js");
        assert!(bg.contains("const ALLOWED_ORIGINS = [];"));
        assert_eq!(
            content_script_matches(&[]),
            vec![
                "http://localhost/*",
                "https://localhost/*",
                "http://127.0.0.1/*",
                "https://127.0.0.1/*"
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn generates_valid_mv3_extension_bundle() {
        let tmp = std::env::temp_dir().join(format!("openkkm_ext_test_{}", uuid::Uuid::new_v4()));
        let res = write_extension_bundle(&tmp, 5893);
        assert!(res.is_ok());
        assert!(tmp.join("manifest.json").exists());
        assert!(tmp.join("background.js").exists());
        assert!(tmp.join("content.js").exists());
        assert!(tmp.join("popup.html").exists());
        assert!(tmp.join("popup.js").exists());
        let manifest_text = std::fs::read_to_string(tmp.join("manifest.json")).unwrap_or_default();
        assert!(manifest_text.contains("\"manifest_version\": 3"));
        assert!(manifest_text.contains("127.0.0.1:5893"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
