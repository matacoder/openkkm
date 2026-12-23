//! Built-in OpenAPI 3.1 specification (`/openapi.json`) and 100% offline interactive Swagger UI (`/swagger`)
//! explaining every OpenKKM capability, why it exists, practical tips, and live Try-It-Out execution.

use serde_json::{json, Value};

/// Build the complete Russian OpenAPI 3.1 specification for OpenKKM.
pub fn openapi_spec(port: u16) -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "OpenKKM API — Кассовый и эквайринговый сервер на Rust",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Полный интерактивный справочник всех возможностей OpenKKM: фискальные чеки ФФД 1.2 (АТОЛ Платформа 5.0), маркировка Честный ЗНАК (Разрешительный режим + ТС ПИоТ), банковский эквайринг INPAS SmartSale (PAX S300 / PAX Q25 / Verifone), Plug & Play автопоиск, драйверы, браузерный мост и автообновление. Разработчик: Денис Матаков (https://mtkv.ru, d@mtkv.ru).",
            "contact": {
                "name": "Денис Матаков",
                "url": "https://mtkv.ru",
                "email": "d@mtkv.ru"
            }
        },
        "servers": [
            { "url": format!("http://127.0.0.1:{port}"), "description": "Локальный сервер OpenKKM" }
        ],
        "tags": [
            { "name": "Фискальные операции (ККТ)", "description": "Чеки ФФД 1.2, смены, X/Z-отчёты, внесение/выплата наличных, печать слипов." },
            { "name": "Маркировка (Честный ЗНАК)", "description": "Разбор GS1 DataMatrix и проверка кодов маркировки по Разрешительному режиму." },
            { "name": "Банковский эквайринг (INPAS)", "description": "Оплата картой, возврат, отмена, сверка итогов на терминалах PAX S300 / Q25 / Verifone." },
            { "name": "Управление и диагностика", "description": "Plug & Play поиск, проверка версий драйверов, мастер настройки, браузеры, автозапуск и обновления." }
        ],
        "paths": {
            "/Execute": {
                "post": {
                    "tags": ["Фискальные операции (ККТ)", "Банковский эквайринг (INPAS)", "Маркировка (Честный ЗНАК)"],
                    "summary": "Универсальная точка выполнения команд ККТ и эквайринга",
                    "description": "Принимает JSON с полем `Command` (например: `List`, `XReport`, `OpenShift`, `CloseShift`, `RegisterCheck`, `PayByPaymentCard`, `ReturnPaymentByPaymentCard`, `Settlement`, `GetGoodCodeData`, `GetDataKKT`). Поддерживает идемпотентность по `IdCommand` — повторный запрос с тем же UUID вернёт кэшированный результат из WAL без двойного пробития!",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["Command"],
                                    "properties": {
                                        "Command": { "type": "string", "description": "Имя команды (List, XReport, RegisterCheck, PayByPaymentCard, Settlement и др.)" },
                                        "NumDevice": { "type": "integer", "description": "Номер слота устройства (0 = выбрать автоматически первое подходящее)" },
                                        "IdCommand": { "type": "string", "description": "Уникальный UUID операции для защиты от двойного пробития чека/списания" }
                                    }
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Результат выполнения команды (`Status: 0` = Ок, `Status: 5` = AlreadyDone из WAL, `Status: 2` = Ошибка)"
                        }
                    }
                }
            },
            "/health": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Проверка работоспособности сервера (Health Check)",
                    "description": "Возвращает версию OpenKKM и живой статус всех подключённых устройств (`Online` / `Degraded` / `Offline`).",
                    "responses": { "200": { "description": "Сервер работает" } }
                }
            },
            "/api/drivers": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Проверка драйверов АТОЛ ДТО 10 и INPAS SmartSale",
                    "description": "Проверяет наличие `fptr10.dll`/`libfptr10.so`, читает точную версию ДТО 10, проверяет встроенный Rust-драйвер INPAS и список USB-COM портов, отдаёт официальные ссылки на скачивание.",
                    "responses": { "200": { "description": "Диагностический отчёт драйверов" } }
                }
            },
            "/api/devices": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Список настроенных устройств и их метрик",
                    "responses": { "200": { "description": "Конфигурации и живые снимки устройств" } }
                },
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Добавить или обновить устройство (включая свой лейбл)",
                    "responses": { "200": { "description": "Устройство сохранено" } }
                }
            },
            "/api/discover": {
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Запустить Plug & Play поиск касс и терминалов (USB + LAN)",
                    "responses": { "200": { "description": "Список найденного оборудования" } }
                }
            },
            "/api/wizard/scan": {
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Предпросмотр найденного оборудования (без изменения настроек)",
                    "description": "Используется в Мастере настройки, чтобы пользователь сам отметил галочками нужные кассы/терминалы и дал им понятные лейблы.",
                    "responses": { "200": { "description": "Кандидаты на подключение" } }
                }
            },
            "/api/browsers": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Статус установленных браузеров (Chrome, Яндекс, Edge, Firefox) и расширения",
                    "responses": { "200": { "description": "Список браузеров и статус Native Host" } }
                }
            },
            "/api/browsers/install": {
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Подготовить расширение Manifest V3 и прописать Native Host в HKCU (без прав админа)",
                    "responses": { "200": { "description": "Интеграция с браузерами настроена" } }
                }
            },
            "/api/autostart": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Статус автозапуска (Windows HKCU Run / Linux XDG Autostart)",
                    "responses": { "200": { "description": "Статус автозапуска" } }
                },
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Включить или отключить автозапуск без прав администратора",
                    "responses": { "200": { "description": "Статус обновлён" } }
                }
            },
            "/api/telemetry": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Статус анонимной отправки ошибок (Opt-Out)",
                    "responses": { "200": { "description": "Настройки телеметрии" } }
                },
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Включить или отключить анонимную телеметрию",
                    "responses": { "200": { "description": "Настройки сохранены" } }
                }
            },
            "/api/update/status": {
                "get": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Текущий статус автообновления OpenKKM (GitHub Releases + SHA-256)",
                    "responses": { "200": { "description": "Статус обновлений" } }
                }
            },
            "/api/update/check": {
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Проверить наличие новой версии на GitHub",
                    "responses": { "200": { "description": "Результат проверки" } }
                }
            },
            "/api/update/apply": {
                "post": {
                    "tags": ["Управление и диагностика"],
                    "summary": "Скачать и атомарно установить новую версию с проверкой SHA-256",
                    "responses": { "200": { "description": "Результат установки" } }
                }
            }
        }
    })
}

/// Self-contained offline-ready interactive Swagger UI page (`/swagger`).
pub const SWAGGER_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>OpenKKM — Swagger & Справочник API</title>
<style>
  :root {
    --bg: #f8fafc;
    --surface: #ffffff;
    --surface2: #f1f5f9;
    --border: #e2e8f0;
    --text: #0f172a;
    --muted: #475569;
    --accent: #0284c7;
    --accent-soft: rgba(2,132,199,.10);
    --ok: #16a34a;
    --ok-soft: rgba(22,163,74,.12);
    --warn: #d97706;
    --warn-soft: rgba(217,119,6,.12);
    --err: #dc2626;
    --code-bg: #0f172a;
    --code-text: #e2e8f0;
    --shadow: 0 4px 18px rgba(15,23,42,.06);
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #0b1120;
      --surface: #131c31;
      --surface2: #0f172a;
      --border: #25324b;
      --text: #e2e8f0;
      --muted: #94a3b8;
      --accent: #38bdf8;
      --accent-soft: rgba(56,189,248,.14);
      --ok: #22c55e;
      --ok-soft: rgba(34,197,94,.14);
      --warn: #f59e0b;
      --warn-soft: rgba(245,158,11,.14);
      --err: #ef4444;
      --code-bg: #070c18;
      --code-text: #e2e8f0;
      --shadow: 0 8px 28px rgba(0,0,0,.35);
    }
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font-family: "Segoe UI", -apple-system, BlinkMacSystemFont, system-ui, Roboto, sans-serif;
    background: var(--bg);
    color: var(--text);
    line-height: 1.55;
  }
  header {
    position: sticky; top: 0; z-index: 20;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 14px 24px;
    display: flex; align-items: center; justify-content: space-between; gap: 14px; flex-wrap: wrap;
    box-shadow: var(--shadow);
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .logo {
    width: 36px; height: 36px; border-radius: 10px;
    background: linear-gradient(135deg, #0ea5e9, #0d9488);
    display: grid; place-items: center; color: #fff; font-weight: 800; font-size: 15px;
  }
  .brand h1 { margin: 0; font-size: 18px; }
  .brand small { display: block; color: var(--muted); font-size: 12px; }
  .nav-actions { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .btn {
    display: inline-flex; align-items: center; gap: 6px;
    padding: 8px 14px; border-radius: 8px; border: 1px solid var(--border);
    background: var(--surface2); color: var(--text);
    text-decoration: none; font-size: 13px; font-weight: 600; cursor: pointer;
    transition: .15s ease;
  }
  .btn:hover { border-color: var(--accent); color: var(--accent); }
  .btn.primary { background: var(--accent); border-color: var(--accent); color: #fff; }
  .btn.primary:hover { filter: brightness(1.08); color: #fff; }
  .btn.ok { background: var(--ok); border-color: var(--ok); color: #fff; }

  main { max-width: 1200px; margin: 22px auto 60px; padding: 0 20px; }
  .hero-tip {
    background: var(--surface); border: 1px solid var(--border); border-left: 4px solid var(--accent);
    border-radius: 12px; padding: 16px 20px; margin-bottom: 18px; box-shadow: var(--shadow);
  }
  .hero-tip h2 { margin: 0 0 6px; font-size: 16px; }
  .hero-tip p { margin: 0; color: var(--muted); font-size: 13.5px; }

  .toolbar {
    display: flex; gap: 10px; flex-wrap: wrap; align-items: center; margin-bottom: 18px;
  }
  .search {
    flex: 1; min-width: 240px; padding: 10px 14px; border-radius: 10px;
    border: 1px solid var(--border); background: var(--surface); color: var(--text); font-size: 14px;
  }
  .pill {
    padding: 7px 13px; border-radius: 999px; border: 1px solid var(--border);
    background: var(--surface); color: var(--muted); font-size: 12.5px; font-weight: 600; cursor: pointer;
  }
  .pill.active { background: var(--accent-soft); color: var(--accent); border-color: var(--accent); }

  .op-card {
    background: var(--surface); border: 1px solid var(--border); border-radius: 12px;
    margin-bottom: 12px; overflow: hidden; box-shadow: var(--shadow);
  }
  .op-head {
    padding: 13px 18px; display: flex; align-items: center; gap: 12px; cursor: pointer;
    user-select: none;
  }
  .op-head:hover { background: var(--surface2); }
  .method {
    font-size: 11px; font-weight: 800; padding: 4px 9px; border-radius: 6px;
    min-width: 54px; text-align: center; letter-spacing: .04em;
  }
  .method.POST { background: var(--ok-soft); color: var(--ok); }
  .method.GET { background: var(--accent-soft); color: var(--accent); }
  .op-path { font-family: ui-monospace, Consolas, monospace; font-size: 13.5px; font-weight: 700; }
  .op-title { font-weight: 600; font-size: 14px; }
  .op-cat { margin-left: auto; font-size: 11.5px; color: var(--muted); background: var(--surface2); padding: 3px 9px; border-radius: 999px; }

  .op-body {
    display: none; border-top: 1px solid var(--border); padding: 16px 18px; background: var(--surface2);
  }
  .op-card.open .op-body { display: block; }
  .explain-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; margin-bottom: 14px; }
  @media (max-width: 780px) { .explain-grid { grid-template-columns: 1fr; } }
  .info-box {
    background: var(--surface); border: 1px solid var(--border); border-radius: 10px; padding: 12px 14px; font-size: 13px;
  }
  .info-box b { display: block; margin-bottom: 4px; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; color: var(--accent); }
  .info-box.tip b { color: var(--warn); }

  textarea {
    width: 100%; min-height: 150px; border-radius: 10px; border: 1px solid var(--border);
    background: var(--code-bg); color: var(--code-text);
    font-family: ui-monospace, Consolas, monospace; font-size: 12.5px; padding: 12px;
    resize: vertical;
  }
  .exec-row { display: flex; gap: 8px; margin-top: 10px; align-items: center; flex-wrap: wrap; }
  .resp-box {
    margin-top: 12px; background: var(--code-bg); color: var(--code-text);
    border-radius: 10px; padding: 12px; font-family: ui-monospace, Consolas, monospace;
    font-size: 12.5px; white-space: pre-wrap; max-height: 360px; overflow: auto;
    border: 1px solid var(--border); display: none;
  }
  .resp-box.show { display: block; }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="logo">API</div>
    <div>
      <h1>OpenKKM Swagger — Что умеет сервер и как этим пользоваться</h1>
      <small>Автономный интерактивный справочник OpenAPI 3.1 • Работает без интернета • Все команды можно проверить в 1 клик</small>
    </div>
  </div>
  <div class="nav-actions">
    <a class="btn" href="/">← Настройки OpenKKM</a>
    <a class="btn" href="/setup">Мастер настройки</a>
    <a class="btn" href="/openapi.json" target="_blank">Скачать openapi.json</a>
  </div>
</header>

<main>
  <div class="hero-tip">
    <h2>Как устроен API OpenKKM?</h2>
    <p>
      Все кассовые и эквайринговые операции выполняются через единый эндпоинт <code>POST /Execute</code> с JSON-полем <code>Command</code>.
      Передавайте уникальный UUID в <code>IdCommand</code> — OpenKKM сохранит результат в отказоустойчивом журнале (WAL) и гарантированно защитит от двойного чека или повторного списания с карты.
      Нажмите на любую карточку ниже, чтобы узнать <b>зачем нужна команда</b>, прочитать <b>рекомендации</b> и сразу выполнить её на вашем оборудовании.
    </p>
  </div>

  <div class="toolbar">
    <input id="search" class="search" placeholder="Поиск по командам (например: чек, маркировка, X-отчёт, карта, драйвер)..." oninput="renderList()" />
    <button class="pill active" data-cat="all" onclick="setCat('all', this)">Все</button>
    <button class="pill" data-cat="kkt" onclick="setCat('kkt', this)">Касса (ФФД 1.2)</button>
    <button class="pill" data-cat="marking" onclick="setCat('marking', this)">Честный ЗНАК</button>
    <button class="pill" data-cat="inpas" onclick="setCat('inpas', this)">Эквайринг INPAS</button>
    <button class="pill" data-cat="sys" onclick="setCat('sys', this)">Система и драйверы</button>
  </div>

  <div id="ops"></div>
  <footer style="text-align:center;color:var(--muted);font-size:12.5px;margin-top:26px;padding-top:16px;border-top:1px solid var(--border);">
    OpenKKM • Разработчик: <b>Денис Матаков</b> •
    <a href="https://mtkv.ru" target="_blank" rel="noopener" style="color:var(--accent);text-decoration:none;">mtkv.ru</a> •
    <a href="mailto:d@mtkv.ru" style="color:var(--accent);text-decoration:none;">d@mtkv.ru</a>
  </footer>
</main>

<script>
const OPS = [
  {
    id: "list", cat: "kkt", method: "POST", path: "/Execute", cmd: "List",
    title: "List — Список всех подключённых касс и терминалов",
    why: "Показывает все зарегистрированные ККТ и эквайринговые терминалы, их номера слотов (NumDevice), ИНН, заводские номера, статус связи и готовность ФН.",
    tip: "Вызывайте при старте вашей кассовой программы или сайта, чтобы узнать актуальные NumDevice (обычно №1 — АТОЛ, №2 — INPAS).",
    body: { Command: "List" }
  },
  {
    id: "xreport", cat: "kkt", method: "POST", path: "/Execute", cmd: "XReport",
    title: "XReport — Печать X-отчёта (без гашения смены)",
    why: "Печатает контрольный X-отчёт за текущую смену и проверяет, что касса включена, бумага заправлена и связь по USB/COM стабильна.",
    tip: "Абсолютно безопасная команда для проверки кассы после установки — она НЕ закрывает смену и НЕ отправляет лишних чеков в ОФД.",
    body: { Command: "XReport", NumDevice: 1, IdCommand: "test-x-001" }
  },
  {
    id: "getdata", cat: "kkt", method: "POST", path: "/Execute", cmd: "GetDataKKT",
    title: "GetDataKKT — Подробное состояние кассы, ФН и смены",
    why: "Возвращает статус смены (открыта/закрыта/истекли 24 часа), количество неотправленных документов в ОФД, дату окончания ФН, наличие бумаги и заводской номер.",
    tip: "Проверяйте поле SessionState перед открытием рабочего дня. Если SessionState = 3 (смена > 24 ч), выполните CloseShift.",
    body: { Command: "GetDataKKT", NumDevice: 1 }
  },
  {
    id: "openshift", cat: "kkt", method: "POST", path: "/Execute", cmd: "OpenShift",
    title: "OpenShift — Открытие кассовой смены",
    why: "Фискально открывает новую смену на ККТ и печатает отчёт об открытии смены с указанием ФИО и ИНН кассира.",
    tip: "Указывайте CashierName и CashierVATIN (12 цифр ИНН кассира) — это обязательное требование ФФД 1.2.",
    body: { Command: "OpenShift", NumDevice: 1, IdCommand: "shift-open-001", CashierName: "Иванова А.С.", CashierVATIN: "770708389300" }
  },
  {
    id: "check", cat: "kkt", method: "POST", path: "/Execute", cmd: "RegisterCheck",
    title: "RegisterCheck — Пробитие фискального чека (ФФД 1.2 + Маркировка + Карта)",
    why: "Главная рабочая команда: регистрирует чек продажи/возврата (TypeCheck: 0 = приход, 1 = возврат прихода), при необходимости автоматически проводит оплату по терминалу INPAS (PayByProcessing: true) и проверяет коды маркировки Честный ЗНАК.",
    tip: "ВСЕГДА передавайте новый UUID в IdCommand для каждого нового чека! Если сеть моргнёт и клиент отправит запрос повторно с тем же IdCommand, OpenKKM вернёт сохранённый ответ (Status = 5) без двойного чека.",
    body: {
      Command: "RegisterCheck",
      NumDevice: 1,
      IdCommand: "check-demo-001",
      IsFiscalCheck: true,
      TypeCheck: 0,
      CashierName: "Иванова А.С.",
      CashierVATIN: "770708389300",
      ElectronicPayment: 189.90,
      PayByProcessing: true,
      NumDeviceByProcessing: 2,
      CheckStrings: [{
        Register: {
          Name: "Молоко 3.2% 1л",
          Quantity: 1,
          Price: 189.90,
          Amount: 189.90,
          Tax: 10,
          SignMethodCalculation: 4,
          SignCalculationObject: 33,
          MeasureOfQuantity: 0,
          GoodCodeData: {
            BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
          }
        }
      }]
    }
  },
  {
    id: "closeshift", cat: "kkt", method: "POST", path: "/Execute", cmd: "CloseShift",
    title: "CloseShift — Закрытие смены (Z-отчёт)",
    why: "Закрывает текущую кассовую смену, формирует Z-отчёт и выгружает итоги в ОФД.",
    tip: "В конце рабочего дня сначала выполните сверку итогов на банковском терминале (Settlement), а затем CloseShift на ККТ.",
    body: { Command: "CloseShift", NumDevice: 1, IdCommand: "shift-close-001", CashierName: "Иванова А.С." }
  },
  {
    id: "deposit", cat: "kkt", method: "POST", path: "/Execute", cmd: "DepositingCash",
    title: "DepositingCash / PaymentCash — Внесение и выплата наличных",
    why: "Учитывает размен (внесение в денежный ящик) или инкассацию (выплату наличных из кассы).",
    tip: "Для выплаты (инкассации) замените Command на PaymentCash.",
    body: { Command: "DepositingCash", NumDevice: 1, IdCommand: "cash-in-001", Amount: 5000.00 }
  },
  {
    id: "marking", cat: "marking", method: "POST", path: "/Execute", cmd: "GetGoodCodeData",
    title: "GetGoodCodeData — Разбор GS1 DataMatrix и проверка Честный ЗНАК",
    why: "Разбирает отсканированный код маркировки (GTIN, серийный номер, криптохвост 91/92) и при включённом Разрешительном режиме проверяет его через ЧЗ CDN или Локальный модуль (ТС ПИоТ).",
    tip: "Если сканер штрихкода настроен с заменой GS (0x1D) на пробел — OpenKKM умеет корректно распознавать оба формата.",
    body: {
      Command: "GetGoodCodeData",
      BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
    }
  },
  {
    id: "paycard", cat: "inpas", method: "POST", path: "/Execute", cmd: "PayByPaymentCard",
    title: "PayByPaymentCard — Оплата банковской картой на терминале INPAS (PAX)",
    why: "Отправляет сумму на терминал PAX S300 / PAX Q25 / Verifone по бинарному протоколу SmartSale, ждёт прикладывания карты и возвращает RRN, код авторизации и готовый банковский слип.",
    tip: "На экране терминала PAX должно быть написано «ОЖИДАНИЕ КОМАНДЫ ОТ ККМ». OpenKKM сам дозапрашивает банковский слип (Op 63), если терминал не прислал его сразу.",
    body: { Command: "PayByPaymentCard", NumDevice: 2, IdCommand: "pay-card-001", Amount: 250.00 }
  },
  {
    id: "returncard", cat: "inpas", method: "POST", path: "/Execute", cmd: "ReturnPaymentByPaymentCard",
    title: "ReturnPaymentByPaymentCard — Возврат средств на банковскую карту",
    why: "Оформляет возврат по банковскому терминалу INPAS (по RRN / номеру ссылки).",
    tip: "Передайте RRN из исходного чека оплаты для быстрого возврата без ввода вручную.",
    body: { Command: "ReturnPaymentByPaymentCard", NumDevice: 2, IdCommand: "ret-card-001", Amount: 250.00, RRNCode: "123456789012" }
  },
  {
    id: "settlement", cat: "inpas", method: "POST", path: "/Execute", cmd: "Settlement",
    title: "Settlement — Сверка итогов на банковском терминале INPAS",
    why: "Закрывает банковский день на терминале PAX и печатает/возвращает итоговый слип по безналичным операциям.",
    tip: "Выполняйте в конце смены до закрытия кассовой смены (CloseShift).",
    body: { Command: "Settlement", NumDevice: 2, IdCommand: "settle-001" }
  },
  {
    id: "drivers", cat: "sys", method: "GET", path: "/api/drivers", cmd: "",
    title: "GET /api/drivers — Проверка драйверов АТОЛ ДТО 10 и INPAS",
    why: "Автоматически определяет, установлен ли fptr10.dll / libfptr10.so, читает его точную версию, проверяет встроенный драйвер INPAS и список USB-COM портов.",
    tip: "Используйте для быстрой диагностики новой кассы перед началом работы.",
    body: null
  },
  {
    id: "health", cat: "sys", method: "GET", path: "/health", cmd: "",
    title: "GET /health — Живой статус сервера и всех устройств",
    why: "Мгновенная проверка, что OpenKKM запущен и все кассы/терминалы в статусе Online.",
    tip: "Подходит для систем мониторинга и проверки связи с кассой из вашей учётной системы.",
    body: null
  },
  {
    id: "discover", cat: "sys", method: "POST", path: "/api/discover", cmd: "",
    title: "POST /api/discover — Принудительный Plug & Play поиск (USB + LAN)",
    why: "Запускает внеочередное сканирование USB-портов и локальной сети (ARP) для поиска подключённых АТОЛ и PAX терминалов.",
    tip: "Полезно, если вы только что подключили новый терминал по Ethernet и не хотите ждать 3 секунды.",
    body: {}
  },
  {
    id: "browsers", cat: "sys", method: "GET", path: "/api/browsers", cmd: "",
    title: "GET /api/browsers — Статус Chrome / Яндекс Браузера / Edge и расширения",
    why: "Показывает обнаруженные на ПК браузеры, статус регистрации Native Messaging Host и готовность расширения OpenKKM.",
    tip: "Установить интеграцию в 1 клик без прав админа можно через POST /api/browsers/install или Мастер настройки.",
    body: null
  }
];

let activeCat = "all";

function setCat(cat, el) {
  activeCat = cat;
  document.querySelectorAll(".pill").forEach(p => p.classList.remove("active"));
  el.classList.add("active");
  renderList();
}

function escapeHtml(s) {
  return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;");
}

function renderList() {
  const q = document.getElementById("search").value.trim().toLowerCase();
  const container = document.getElementById("ops");
  const filtered = OPS.filter(op => {
    if (activeCat !== "all" && op.cat !== activeCat) return false;
    if (!q) return true;
    return (op.title + " " + op.why + " " + op.tip + " " + op.path + " " + op.cmd).toLowerCase().includes(q);
  });

  container.innerHTML = filtered.map((op, idx) => {
    const bodyText = op.body ? JSON.stringify(op.body, null, 2) : "";
    const catName = { kkt: "Касса (ФФД 1.2)", marking: "Честный ЗНАК", inpas: "Эквайринг INPAS", sys: "Система" }[op.cat] || "";
    return `
      <div class="op-card ${idx === 0 ? "open" : ""}" id="card-${op.id}">
        <div class="op-head" onclick="document.getElementById('card-${op.id}').classList.toggle('open')">
          <span class="method ${op.method}">${op.method}</span>
          <span class="op-path">${escapeHtml(op.path)}</span>
          <span class="op-title">${escapeHtml(op.title)}</span>
          <span class="op-cat">${catName}</span>
        </div>
        <div class="op-body">
          <div class="explain-grid">
            <div class="info-box"><b>Зачем это нужно</b>${escapeHtml(op.why)}</div>
            <div class="info-box tip"><b>Рекомендация / Подсказка</b>${escapeHtml(op.tip)}</div>
          </div>
          ${op.body !== null ? `<textarea id="body-${op.id}">${escapeHtml(bodyText)}</textarea>` : ""}
          <div class="exec-row">
            <button class="btn primary" onclick="runOp('${op.id}')">▶ Выполнить сейчас (Try it out)</button>
            <button class="btn" onclick="copyCurl('${op.id}')">Скопировать cURL</button>
            ${op.body && op.body.IdCommand ? `<button class="btn" onclick="freshUuid('${op.id}')">Новый IdCommand</button>` : ""}
            <span id="meta-${op.id}" style="font-size:12px;color:var(--muted)"></span>
          </div>
          <pre id="resp-${op.id}" class="resp-box"></pre>
        </div>
      </div>`;
  }).join("");
}

function freshUuid(id) {
  const ta = document.getElementById("body-" + id);
  if (!ta) return;
  try {
    const obj = JSON.parse(ta.value);
    obj.IdCommand = (crypto.randomUUID ? crypto.randomUUID() : ("cmd-" + Date.now()));
    ta.value = JSON.stringify(obj, null, 2);
  } catch {}
}

function copyCurl(id) {
  const op = OPS.find(x => x.id === id);
  if (!op) return;
  const url = `${location.origin}${op.path}`;
  let cmd = `curl -X ${op.method} ${url}`;
  if (op.method === "POST") {
    const ta = document.getElementById("body-" + id);
    const body = ta ? ta.value.replace(/\s+/g, " ") : "{}";
    cmd += ` -H "Content-Type: application/json" -d '${body}'`;
  }
  navigator.clipboard?.writeText(cmd);
  const meta = document.getElementById("meta-" + id);
  if (meta) { meta.textContent = "Команда cURL скопирована в буфер!"; setTimeout(() => meta.textContent = "", 2500); }
}

async function runOp(id) {
  const op = OPS.find(x => x.id === id);
  if (!op) return;
  const respEl = document.getElementById("resp-" + id);
  const metaEl = document.getElementById("meta-" + id);
  respEl.classList.add("show");
  respEl.textContent = "Выполнение запроса...";
  const t0 = performance.now();
  try {
    const opts = { method: op.method, headers: {} };
    if (op.method === "POST") {
      const ta = document.getElementById("body-" + id);
      opts.headers["Content-Type"] = "application/json";
      opts.body = ta ? ta.value : "{}";
    }
    const r = await fetch(op.path, opts);
    const ms = Math.round(performance.now() - t0);
    const text = await r.text();
    let pretty = text;
    try { pretty = JSON.stringify(JSON.parse(text), null, 2); } catch {}
    metaEl.textContent = `HTTP ${r.status} • ${ms} мс`;
    respEl.textContent = pretty;
  } catch (e) {
    metaEl.textContent = "Ошибка сети";
    respEl.textContent = String(e);
  }
}

renderList();
</script>
</body>
</html>
"##;
