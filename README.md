# OpenKKM — Быстрый и отказоустойчивый кассовый сервер на Rust

[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue.svg)](#лицензия)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-brightgreen.svg)](#установка-и-запуск)
[![Сайт](https://img.shields.io/badge/Сайт-openkkm.ru-1d4ed8.svg)](https://openkkm.ru)

**OpenKKM** — кроссплатформенный (Windows + Linux) кассовый и эквайринговый мост нового поколения, написанный на **Rust** для максимальной стабильности на торговых точках. Поддерживает онлайн-кассы **АТОЛ (Платформа 5.0 / ФФД 1.2)**, маркировку **Честный ЗНАК (Разрешительный режим + ТС ПИоТ)** и банковские терминалы **INPAS SmartSale (PAX S300, PAX Q25, Verifone)** в режиме полного **Plug & Play**.

🌐 **Сайт, скачивание последней версии и Swagger API:** [openkkm.ru](https://openkkm.ru)

🗺️ **Публичный план разработки и реестр официальных стандартов РФ:** [openkkm.ru/roadmap](https://openkkm.ru/roadmap) · [`docs/ROADMAP.md`](docs/ROADMAP.md) · [`docs/STANDARDS.md`](docs/STANDARDS.md) *(ежемесячный авто-аудит стандартов 1-го числа каждого месяца)*

📖 **Полная иллюстрированная HTML-инструкция со скриншотами и разбором ошибок:** [`docs/guide.html`](docs/guide.html)

![Главная панель OpenKKM](docs/screenshots/dashboard.png)

---

## Почему OpenKKM работает стабильно

| Проблема на кассе | Решение в OpenKKM |
|---|---|
| Зависания COM/USB и взаимные блокировки | **Per-Device Tokio Actors**: каждое устройство изолировано в собственном асинхронном акторе с FIFO-очередью — гонки на портах невозможны. |
| Смена COM-порта (`COM3 → COM7`) или DHCP IP терминала | **Полный Plug & Play (`openkkm-discovery`)**: автопоиск АТОЛ по USB (`fptr10` USB Auto + VID `0x2912`) и INPAS PAX по USB (`0x2FB8`) и LAN ARP (`C8:40:52`) с автоперепривязкой по заводскому номеру / `TerminalID`. |
| Двойное пробитие чека при повторном запросе | **Идемпотентность `IdCommand` + WAL на диске**: дубли возвращают сохранённый результат первой операции с её исходным `Status` даже после перезапуска сервера. |
| Падения процесса и утечки памяти | Запрет `unwrap()`, `expect()` и `panic!()` на уровне компилятора (`clippy = "deny"`), RAII-закрытие портов, отсутствие тяжёлого GUI. |
| Долгая диагностика сбоев на точках | **Анонимная наблюдаемость (opt-out)** с автоматической вырезкой ПДн (ИНН, карт, email, IP) + готовый Docker-коллектор для Dokploy с алертами в Telegram. |
| Ручное обновление парка касс | **Встроенное автообновление** через GitHub Releases: обязательная проверка **SHA-256** (fail-closed), подпись **Ed25519** файла `SHA256SUMS.txt`, атомарная замена бинарника с откатом ([`docs/RELEASE.md`](docs/RELEASE.md)). |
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
1. Скачайте `openkkm-server-windows-x86_64.exe` из раздела [Releases](https://github.com/matacoder/openkkm/releases/latest) (или с сайта [openkkm.ru](https://openkkm.ru)) и положите в любую папку пользователя (например, `C:\Users\Кассир\OpenKKM\`).
2. Просто запустите `openkkm-server-windows-x86_64.exe` (двойным кликом или из консоли):
   ```powershell
   .\openkkm-server-windows-x86_64.exe
   ```
   - **Автозапуск включится сам при первом запуске** (запись в `HKCU\...\Run` запускает саму программу в фоне, без чёрного окна — права администратора не требуются; на Linux создаётся `~/.config/autostart/openkkm.desktop`).
   - Отключить или проверить автозапуск можно галочкой в веб-панели или командой `openkkm-server-windows-x86_64.exe autostart on|off|status`.
   - Пробные сборки (отладочные, а на Windows — и запущенные из папки сборки Cargo) при запуске не меняют автозапуск и ярлыки установленной программы; включить автозапуск для них можно вручную.
   - **Plug & Play** сразу найдёт подключённые кассы АТОЛ и терминалы INPAS.
   - **Порт 5893 занят другой программой** (часто — другой локальный HTTP-сервер для кассы, который держит и COM/USB-порт ККТ): OpenKKM назовёт её — имя, путь, службу Windows — и спросит, остановить ли её и отключить автозапуск. Без ответа «Да» ничего не останавливается; при «Нет» OpenKKM подскажет, как выбрать другой порт (`port` в `[server]`). Вернуть отключённую программу: веб-панель → «Диагностика» → «Вернуть отключённую программу».
3. Откройте панель управления: **http://127.0.0.1:5893/**

### Установка как службы Windows (опционально, если есть права администратора)
```powershell
sc.exe create OpenKKM binPath= "C:\OpenKKM\openkkm-server.exe --config C:\OpenKKM\openkkm.toml service" start= auto
sc.exe failure OpenKKM reset= 60 actions= restart/5000/restart/5000/restart/10000
sc.exe start OpenKKM
```

### Linux: служба systemd (Ubuntu, Debian, Astra Linux SE, RHEL-совместимые, ALT)
**Пакетом:** `sudo apt install ./openkkm_<версия>_amd64.deb` (Debian, Ubuntu, Astra Linux) или `sudo dnf install ./openkkm-<версия>-1.x86_64.rpm` (RHEL, AlmaLinux, Rocky Linux, РЕД ОС, ALT) — служба, пользователь и правила udev ставятся сами, обновление и удаление — штатными `apt`/`dnf`, конфигурация и журнал команд при удалении сохраняются. Подробности — «Установка пакетом» в [`docs/LINUX.md`](docs/LINUX.md).

**Без пакетного менеджера** — скриптом `install.sh`. Скачайте `openkkm-server-linux-x86_64`, `openkkm-linux-x86_64-packaging.tar.gz` и `SHA256SUMS.txt` из [Releases](https://github.com/matacoder/openkkm/releases/latest), затем:
```bash
sha256sum -c SHA256SUMS.txt --ignore-missing
tar -xzf openkkm-linux-x86_64-packaging.tar.gz
sudo sh install.sh ./openkkm-server-linux-x86_64
```
Скрипт создаёт пользователя `openkkm` (группа `dialout`), конфигурацию `/etc/openkkm/openkkm.toml`, каталог данных `/var/lib/openkkm`, правила udev для АТОЛ и PAX и включает службу `openkkm`. Бинарник собран под glibc 2.28 и запускается на Astra Linux SE 1.7. Подробности, пользовательский запуск без root и режим ЗПС Astra Linux — в [`docs/LINUX.md`](docs/LINUX.md).

### Сборка из исходников (Windows / Linux)
На Linux для сборки нужны пакеты `libudev-dev` и `pkg-config` (`sudo apt-get install -y libudev-dev pkg-config`).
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

Стабильный контракт API `v1` (OpenAPI 3.1): [`docs/openapi/openkkm-v1.yaml`](docs/openapi/openkkm-v1.yaml). Правила версионирования и контрактные тесты описаны в [`docs/API.md`](docs/API.md).

---

## Обновления и релизы

- Релиз выпускается тегом `vX.Y.Z`: GitHub Actions собирает `openkkm-server-windows-x86_64.exe` и `openkkm-server-linux-x86_64`, пакеты `openkkm_<версия>_amd64.deb` и `openkkm-<версия>-1.x86_64.rpm`, публикует `SHA256SUMS.txt` и подпись `SHA256SUMS.txt.sig`.
- Программа устанавливает обновление только после проверки SHA-256: без `SHA256SUMS.txt`, при ошибке загрузки или несовпадении суммы обновление отклоняется.
- `[updater] self_install = false` — только уведомлять о новой версии. При установке службой systemd на Linux и в режиме ЗПС Astra Linux программа только уведомляет, а обновление выполняется пакетом новой версии или повторным запуском `install.sh`.
- Порядок выпуска, ключ подписи и его ротация — [`docs/RELEASE.md`](docs/RELEASE.md).

---

## Мониторинг парка касс для сетей (FLT-01)

Для сетей из 10–500 точек: OpenKKM на кассе может раз в несколько минут отправлять технический «пульс» (очередь ОФД, срок ФН, прошивка, ФФД, последняя ошибка) на **собственный сервер парка сети** `openkkm-fleet-server`, который показывает точки с проблемами и задаёт окна автообновления. Выключено по умолчанию, не связано с телеметрией ниже, чеки и персональные данные не передаются. Подробнее — [`docs/FLEET.md`](docs/FLEET.md).

---

## Анонимная наблюдаемость (Opt-Out)

OpenKKM отправляет обезличенные технические события на `https://openkkm.ru/api/v1/events`, чтобы команда могла мгновенно находить и чинить проблемы с прошивками и протоколами. Телеметрия включена по умолчанию.

- **Что отправляется:** только поля белого списка — случайный идентификатор установки, версия, ОС, тип события (`startup`, `heartbeat`, `error`, `init_error`, `discovery`), тип устройства, имя команды из белого списка, код ошибки, время выполнения и текст ошибки после очистки. Полный список — [`docs/TELEMETRY.md`](docs/TELEMETRY.md).
- **Что НИКОГДА не отправляется:** состав чеков, товары, суммы, номера карт, ФИО, ИНН и названия организаций, коды маркировки. Фильтр (`sanitize_error_message`) удаляет из текста ошибки длинные числа, коды маркировки, ФИО, e-mail, телефоны, IP-адреса, пути профилей и всё в кавычках. Сервер приёма видит IP-адрес отправителя.
- **Как отключить (любой способ):**
  1. Снять галочку «Отправлять анонимные отчёты об ошибках» в веб-панели `http://127.0.0.1:5893/`.
  2. Указать в `openkkm.toml`:
     ```toml
     [telemetry]
     enabled = false
     ```
  3. Запустить с переменной окружения `OPENKKM_TELEMETRY=0` — она имеет приоритет над веб-интерфейсом.
- `send_heartbeat = false` в `[telemetry]` — без регулярных heartbeat.

---

## Сервер сбора телеметрии для Dokploy

Готовый Docker-образ коллектора расположен в [`telemetry-collector/`](telemetry-collector/):
- `POST /api/v1/events` — приём анонимных событий и мгновенная пересылка ошибок в Telegram (`TELEGRAM_BOT_TOKEN` + `TELEGRAM_CHAT_ID`).
- `GET /` — публичная посадочная страница [openkkm.ru](https://openkkm.ru): скачивание последнего релиза, установка, ссылка на Swagger, блок о команде МТКВ (`crates/openkkm-telemetry-collector/assets/landing.html`; иконка-исходник в `docs/brand/`).
- Деплой: Dokploy application `openkkm-collector` (Docker Swarm, обновление start-first с healthcheck — без простоя; пересборка только при изменениях коллектора). На сайте переключатель светлой/тёмной темы (по умолчанию — системная).
- `GET /dashboard` — веб-дашборд ошибок в реальном времени. Вход: один раз открыть `/dashboard?token=<DASHBOARD_TOKEN>` (токен не короче 16 символов, без него дашборд отключён — 503); токен обменивается на cookie `HttpOnly; Secure; SameSite=Strict` и убирается из адреса. API дашборда — с заголовком `Authorization: Bearer <DASHBOARD_TOKEN>`.
- Защита приёма: тело не больше 16 КБ (413), `RATE_LIMIT_PER_MIN` (по умолчанию 60 событий в минуту с IP), `TRUST_PROXY=1` за обратным прокси, `ALERT_DEDUP_WINDOW_SECS` (подавление повторных алертов, 1800 с). Подробнее — [`docs/TELEMETRY.md`](docs/TELEMETRY.md).
- `GET /health` — проверка состояния для Dokploy.
- Касса шлёт `startup` при запуске и `heartbeat` (только версия и ОС) каждые 15 минут: касса без heartbeat дольше 20 минут — не работает или выключена. Отключается вместе со всей телеметрией (`OPENKKM_TELEMETRY=0`, Web UI) или `send_heartbeat = false`.
- При повторяющихся сбоях устройства (ошибка инициализации, две ошибки связи подряд за 30 минут, неизвестный исход операции) касса с включённой телеметрией сама отправляет `diag_snapshot` — обезличенный снимок: версия и разрядность `DualConnector.dll`, состояние службы DualConnector, занят ли COM-порт и категория владельца, проблемные проверки диагностики. Без путей, серийных номеров, адресов и названий сторонних программ; не чаще раза в 6 часов на ошибку и 5 в сутки. Состав — [`docs/TELEMETRY.md`](docs/TELEMETRY.md#диагностический-снимок-diag_snapshot).

---

## Частые ошибки и быстрое решение

| Ошибка | Что делать |
|---|---|
| `ATOL DTO10 open failed` / порт занят | Закройте другую кассовую программу, удерживающую COM/USB-порт, и переподключите кабель — Plug & Play восстановит связь автоматически. |
| `Порт 5893 занят другой программой` | OpenKKM при запуске называет программу и предлагает остановить её и отключить автозапуск (Windows) или печатает команду `systemctl disable --now <служба>` (Linux, `install.sh --stop-conflicting`). Либо укажите OpenKKM другой порт: `port` в секции `[server]`. Проверка есть и в «Диагностике». |
| `INPAS: тайм-аут ожидания STX` | Убедитесь, что экран PAX показывает *«ОЖИДАНИЕ КОМАНДЫ ОТ ККМ»*, и нажмите «Найти оборудование (Plug & Play)» в веб-панели для поиска нового IP по MAC `C8:40:52`. |
| Повтор с тем же `IdCommand` вернул прежний ответ | Это защита от двойного чека: запрос с данным `IdCommand` уже выполнен ранее, возвращён сохранённый ответ из WAL с исходным `Status`. Для новой операции передайте новый `IdCommand`. |
| `Смена превысила 24 часа` | Закройте смену (`CloseShift`) и откройте новую (`OpenShift`). |

---

## Разработчик и контакты

- **Автор:** Денис Матаков
- **Сайт:** [mtkv.ru](https://mtkv.ru)
- **Почта:** [d@mtkv.ru](mailto:d@mtkv.ru)
- **Репозиторий:** [github.com/matacoder/openkkm](https://github.com/matacoder/openkkm)

## Лицензия

Двойная лицензия **MIT** или **Apache-2.0**.
