# OpenKKM — Быстрый и отказоустойчивый кассовый сервер на Rust

[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue.svg)](#лицензия)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-brightgreen.svg)](#установка-и-запуск)
[![Сайт](https://img.shields.io/badge/Сайт-openkkm.mtkv.ru-1d4ed8.svg)](https://openkkm.mtkv.ru)

**OpenKKM** — кроссплатформенный (Windows + Linux) кассовый и эквайринговый мост нового поколения, написанный на **Rust** для максимальной стабильности на торговых точках. Поддерживает онлайн-кассы **АТОЛ (Платформа 5.0 / ФФД 1.2)**, маркировку **Честный ЗНАК (Разрешительный режим + ТС ПИоТ)** и банковские терминалы **INPAS SmartSale (PAX S300, PAX Q25, Verifone)** в режиме полного **Plug & Play**.

🌐 **Сайт, скачивание последней версии и Swagger API:** [openkkm.mtkv.ru](https://openkkm.mtkv.ru)

🗺️ **Публичный план разработки и реестр официальных стандартов РФ:** [openkkm.mtkv.ru/roadmap](https://openkkm.mtkv.ru/roadmap) · [`docs/ROADMAP.md`](docs/ROADMAP.md) · [`docs/STANDARDS.md`](docs/STANDARDS.md) *(ежемесячный авто-аудит стандартов 1-го числа каждого месяца)*

📖 **Полная иллюстрированная HTML-инструкция со скриншотами и разбором ошибок:** [`docs/guide.html`](docs/guide.html)

![Главная панель OpenKKM](docs/screenshots/dashboard.png)

---

## Почему OpenKKM работает стабильно

| Проблема на кассе | Решение в OpenKKM |
|---|---|
| Зависания COM/USB и взаимные блокировки | **Per-Device Tokio Actors**: каждое устройство изолировано в собственном асинхронном акторе с FIFO-очередью — гонки на портах невозможны. |
| Смена COM-порта (`COM3 → COM7`) или DHCP IP терминала | **Полный Plug & Play (`openkkm-discovery`)**: автопоиск АТОЛ по USB (`fptr10` USB Auto + VID `0x2912`) и INPAS PAX по USB (`0x2FB8`) и LAN ARP (`C8:40:52`) с автоперепривязкой по заводскому номеру / `TerminalID`. |
| Двойное пробитие чека при повторном запросе | **Идемпотентность `IdCommand` + WAL на диске**: дубли возвращают кэшированный результат (`Status = 5` / `AlreadyDone`) даже после перезапуска сервера. |
| Падения процесса и утечки памяти | Запрет `unwrap()`, `expect()` и `panic!()` на уровне компилятора (`clippy = "deny"`), RAII-закрытие портов, отсутствие тяжёлого GUI. |
| Долгая диагностика сбоев на точках | **Анонимная наблюдаемость (opt-out)** с автоматической вырезкой ПДн (ИНН, карт, email, IP) + готовый Docker-коллектор для Dokploy с алертами в Telegram. |
| Ручное обновление парка касс | **Встроенное автообновление** через GitHub Releases с проверкой контрольной суммы **SHA-256** и атомарной заменой бинарника с откатом. |
| Сложная первичная настройка для кассира | **Нежный 5-шаговый Мастер установки** + нативная иконка в трее Windows + проверка версий драйверов АТОЛ/INPAS со ссылками + установка расширения Chrome/Яндекс/Edge в 1 клик + встроенный **Swagger API** (`/swagger`). |

---

## Скриншоты интерфейса

### 5-шаговый мастер настройки и диагностика драйверов
![Мастер настройки OpenKKM](docs/screenshots/wizard_drivers.png)

### Интерактивный Swagger API (`/swagger`)
![Swagger OpenKKM](docs/screenshots/swagger.png)

### Журнал логов чеков, смен, оплат и ошибок (с авторотацией)
![Журнал логов OpenKKM](docs/screenshots/console_check.png)

### Сервер анонимной наблюдаемости (`openkkm-telemetry-collector`)
![Дашборд телеметрии](docs/screenshots/telemetry_collector.png)

---

## Установка и запуск

### Готовый релиз (Windows — работает БЕЗ прав администратора!)
1. Скачайте `openkkm-server-windows-x86_64.exe` из раздела [Releases](https://github.com/matacoder/openkkm/releases/latest) (или с сайта [openkkm.mtkv.ru](https://openkkm.mtkv.ru)) и положите в любую папку пользователя (например, `C:\Users\Кассир\OpenKKM\`).
2. Просто запустите `openkkm-server-windows-x86_64.exe` (двойным кликом или из консоли):
   ```powershell
   .\openkkm-server-windows-x86_64.exe
   ```
   - **Автозапуск включится сам при первом запуске** (через `HKCU\...\Run` + скрытый лаунчер `openkkm-autostart.vbs` без чёрного окна — права администратора не требуются; на Linux создаётся `~/.config/autostart/openkkm.desktop`).
   - Отключить или проверить автозапуск можно галочкой в веб-панели или командой `openkkm-server-windows-x86_64.exe autostart on|off|status`.
   - **Plug & Play** сразу найдёт подключённые кассы АТОЛ и терминалы INPAS.
3. Откройте панель управления: **http://127.0.0.1:5893/**

### Установка как службы Windows (опционально, если есть права администратора)
```powershell
sc.exe create OpenKKM binPath= "C:\OpenKKM\openkkm-server.exe --config C:\OpenKKM\openkkm.toml service" start= auto
sc.exe failure OpenKKM reset= 60 actions= restart/5000/restart/5000/restart/10000
sc.exe start OpenKKM
```

### Сборка из исходников (Windows / Linux)
```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
```

---

## Примеры HTTP JSON API (`POST /Execute`)

```bash
# Список подключённых устройств
curl -X POST http://127.0.0.1:5893/Execute \
  -H "Content-Type: application/json" \
  -d '{"Command":"List"}'

# Оплата картой на терминале INPAS (устройство №2)
curl -X POST http://127.0.0.1:5893/Execute \
  -H "Content-Type: application/json" \
  -d '{"Command":"PayByPaymentCard","NumDevice":2,"Amount":250.00,"IdCommand":"pay-001"}'
```

---

## Анонимная наблюдаемость (Opt-Out)

OpenKKM отправляет обезличенные отчёты об ошибках на `https://openkkm.mtkv.ru/api/v1/events`, чтобы команда могла мгновенно находить и чинить проблемы с прошивками и протоколами.

- **Что НИКОГДА не отправляется:** ИНН, названия организаций, ФИО кассиров, email/телефоны клиентов, номера карт, суммы, товары, коды маркировки, локальные IP-адреса. Встроенный фильтр (`sanitize_error_message`) принудительно заменяет их на `[NUM]`, `[EMAIL]`, `[IP]`, `[PATH]`.
- **Как отключить (любой способ):**
  1. Снять галочку «Отправлять анонимные отчёты об ошибках» в веб-панели `http://127.0.0.1:5893/`.
  2. Указать в `openkkm.toml`:
     ```toml
     [telemetry]
     enabled = false
     ```
  3. Запустить с переменной окружения `OPENKKM_TELEMETRY=0`.

---

## Сервер сбора телеметрии для Dokploy

Готовый Docker-образ коллектора расположен в [`telemetry-collector/`](telemetry-collector/):
- `POST /api/v1/events` — приём анонимных событий и мгновенная пересылка ошибок в Telegram (`TELEGRAM_BOT_TOKEN` + `TELEGRAM_CHAT_ID`).
- `GET /` — публичная посадочная страница [openkkm.mtkv.ru](https://openkkm.mtkv.ru): скачивание последнего релиза, установка, ссылка на Swagger, блок о команде МТКВ (`crates/openkkm-telemetry-collector/assets/landing.html`; иконка-исходник в `docs/brand/`).
- Деплой: Dokploy application `openkkm-collector` (Docker Swarm, обновление start-first с healthcheck — без простоя; пересборка только при изменениях коллектора). На сайте переключатель светлой/тёмной темы (по умолчанию — системная).
- `GET /?token=<DASHBOARD_TOKEN>` — веб-дашборд ошибок в реальном времени.
- `GET /health` — проверка состояния для Dokploy.
- Касса шлёт `startup` при запуске и `heartbeat` (только версия и ОС) каждые 15 минут: касса без heartbeat дольше 20 минут — не работает или выключена. Отключается вместе со всей телеметрией (`OPENKKM_TELEMETRY=0`, Web UI) или `send_heartbeat = false`.

---

## Частые ошибки и быстрое решение

| Ошибка | Что делать |
|---|---|
| `ATOL DTO10 open failed` / порт занят | Закройте другую кассовую программу, удерживающую COM/USB-порт, и переподключите кабель — Plug & Play восстановит связь автоматически. |
| `INPAS: тайм-аут ожидания STX` | Убедитесь, что экран PAX показывает *«ОЖИДАНИЕ КОМАНДЫ ОТ ККМ»*, и нажмите «Найти оборудование (Plug & Play)» в веб-панели для поиска нового IP по MAC `C8:40:52`. |
| `Status = 5 (AlreadyDone)` | Это защита от двойного чека: запрос с данным `IdCommand` уже выполнен ранее, возвращён кэш из WAL. |
| `Смена превысила 24 часа` | Закройте смену (`CloseShift`) и откройте новую (`OpenShift`). |

---

## Разработчик и контакты

- **Автор:** Денис Матаков
- **Сайт:** [mtkv.ru](https://mtkv.ru)
- **Почта:** [d@mtkv.ru](mailto:d@mtkv.ru)
- **Репозиторий:** [github.com/matacoder/openkkm](https://github.com/matacoder/openkkm)

## Лицензия

Двойная лицензия **MIT** или **Apache-2.0**.
