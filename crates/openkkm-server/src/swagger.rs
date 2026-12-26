//! Built-in OpenAPI 3.1 specification (`/openapi.json`) and 100% offline interactive Swagger UI (`/swagger`)
//! in a clean, restraint-focused design without visual clutter.

use serde_json::{json, Value};

/// Build the complete Russian OpenAPI 3.1 specification for OpenKKM.
pub fn openapi_spec(port: u16) -> Value {
    let mut spec = json!({
        "components": {
            "securitySchemes": {"basicAuth": {"type":"http","scheme":"basic","description":"Логин и пароль, если авторизация включена в настройках сервера"}},
            "schemas": {
                "ExecuteResponse": {
                    "type": "object",
                    "description": "Ответ /Execute. Неизвестный исход приходит со Status=1 (как «выполняется») и признаком Indeterminate=true: чек или оплата могли пройти. Не повторяйте операцию с новым IdCommand — запросите GetRezult с тем же IdCommand и при необходимости выполните сверку с ККТ/терминалом.",
                    "properties": {
                        "Command": { "type": "string" },
                        "IdCommand": { "type": "string" },
                        "NumDevice": { "type": "integer" },
                        "Status": { "type": "integer", "enum": [0, 1, 2, 3, 4, 5], "description": "0 = выполнено, 1 = выполняется или исход неизвестен (см. Indeterminate), 2 = ошибка (операция не выполнена), 3 = устройство не найдено, 4 = команда не выполнялась, 5 = выполнено ранее (повтор IdCommand)" },
                        "Error": { "type": "string", "description": "Текст ошибки или причина неизвестного исхода" },
                        "Warning": { "type": "string", "description": "Предупреждение для кассира: возможный дубль без IdCommand, оплата прошла без чека, поздний результат терминала, результат не сохранён в журнале" },
                        "Message": { "type": "string", "description": "Пояснение: что делать дальше (например, «выполните сверку итогов»)" },
                        "Indeterminate": { "type": "boolean", "description": "Исход операции неизвестен (обрыв связи или тайм-аут после отправки команды устройству). Передаётся только со значением true" },
                        "RequiresReconciliation": { "type": "boolean", "description": "Перед повтором требуется сверка с ККТ/терминалом (возможно — аварийная отмена оплаты). Передаётся только со значением true" },
                        "ErrorKind": { "type": "string", "enum": ["Indeterminate", "IdCommandConflict", "DeviceBusy", "InvalidRequest", "ReconciliationRequired"], "description": "Машиночитаемый вид ошибки. Indeterminate — исход неизвестен; IdCommandConflict — IdCommand уже использован для другого запроса; DeviceBusy — устройство занято (для терминала — предыдущей операцией, выполните сверку итогов); InvalidRequest — запрос отклонён до выполнения; ReconciliationRequired — терминал не начнёт новую операцию до сверки итогов (Settlement)" },
                        "Rezult": { "type": "object", "description": "Для GetRezult: ответ исходной команды (в том числе Indeterminate и поздний результат терминала)" }
                    }
                }
            }
        },
        "openapi": "3.1.0",
        "info": {
            "title": "OpenKKM API — Кассовый и эквайринговый сервер на Rust",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Полный справочник API OpenKKM: фискальные чеки ФФД 1.2 (АТОЛ Платформа 5.0, НДС 5/7/10/20/22%), маркировка Честный ЗНАК (Разрешительный режим CDN + ТС ПИоТ + теги 1260/1265), банковский эквайринг INPAS SmartSale (PAX S300 / PAX Q25 / Verifone), асинхронное выполнение (Status=1 + GetRezult), мониторинг ОФД/ФН и локальный доверенный HTTPS. Разработчик: Денис Матаков (https://mtkv.ru, d@mtkv.ru).\n\nБезопасность браузерных запросов. Origin/CORS: запросы с заголовком Origin принимаются только от этого компьютера (localhost, 127.0.0.1, [::1]), от страниц самого сервера и от адресов из списка разрешённых источников (server.allowed_origins); пустой список означает «только этот компьютер». Программы без заголовка Origin (учётные системы, 1С) работают как раньше. Заголовок Host проверяется (защита от DNS rebinding). Изменяющие запросы /api/* из браузера дополнительно требуют источник этого компьютера и CSRF-токен Web UI в заголовке X-OpenKKM-CSRF (токен встроен в страницу в meta name=openkkm-csrf).\n\nНеизвестный исход. Если связь с ККТ или терминалом оборвалась после отправки команды, ответ приходит со Status=1, Indeterminate=true, RequiresReconciliation=true и ErrorKind=Indeterminate. Не повторяйте операцию с новым IdCommand: опрашивайте GetRezult с тем же IdCommand (терминал может прислать поздний результат) и выполните сверку. После ручной сверки чека на АТОЛ, если номер последнего ФД до операции неизвестен, снимите блокировку фискальных операций командой DoAdditionalAction с AdditionalActions=ConfirmFiscalReconciled.",
            "contact": {
                "name": "Денис Матаков (МТКВ)",
                "url": "https://mtkv.ru",
                "email": "d@mtkv.ru"
            }
        },
        "servers": [
            { "url": format!("http://127.0.0.1:{port}"), "description": "Локальный сервер OpenKKM" }
        ],
        "paths": {
            "/Execute": {
                "post": {
                    "summary": "Выполнение команд ККТ, маркировки и эквайринга",
                    "description": "Команды: List, XReport, OfdReport, OpenCashDrawer, OpenShift, CloseShift, RegisterCheck, DepositingCash, PaymentCash, GetCounters, GetDataCheck, GetDataKKT, ValidationMarkingCode, GetGoodCodeData, PayByPaymentCard, ReturnPaymentByPaymentCard, CancelPaymentByPaymentCard, Settlement, GetRezult, KkmRegOfd, RestartKKT, DoAdditionalAction.\n\nDoAdditionalAction для АТОЛ: AdditionalActions=ConfirmFiscalReconciled — подтверждение оператора после ручной сверки последнего документа в ФН; снимает блокировку новых фискальных операций, установленную после неизвестного исхода. Также CancelOpenedCheck и RestartKKT.\n\nНеизвестный исход приходит со Status=1 и Indeterminate=true (см. схему ExecuteResponse): запросите GetRezult с тем же IdCommand, не создавая новую операцию.",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["Command"],
                                    "properties": {
                                        "Command": { "type": "string" },
                                        "NumDevice": { "type": "integer" },
                                        "IdCommand": { "type": "string" },
                                        "Timeout": { "type": "integer", "description": "0 с IdCommand = асинхронный запуск (Status=1) + опрос GetRezult" },
                                        "AdditionalActions": { "type": "string", "description": "Для DoAdditionalAction: ConfirmFiscalReconciled (АТОЛ, снять блокировку после ручной сверки), CancelOpenedCheck, RestartKKT" }
                                    }
                                }
                            }
                        }
                    },
                    "responses": { "200": {
                        "description": "0 = Ок, 1 = Выполняется (Run) или исход неизвестен (Indeterminate=true), 5 = AlreadyDone из WAL, 2 = Ошибка",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ExecuteResponse" } } }
                    } }
                }
            },
            "/health": { "get": { "summary": "Доступность и версия сервера", "responses": { "200": { "description": "OK" } } } },
            "/api/alerts": { "get": { "summary": "Предупреждения по ОФД, сроку/памяти ФН и ленте", "responses": { "200": { "description": "Список алертов" } } } },
            "/api/drivers": { "get": { "summary": "Проверка драйверов АТОЛ ДТО 10 (точная версия) и INPAS", "responses": { "200": { "description": "Отчёт диагностики" } } } },
            "/api/devices": { "get": { "summary": "Список настроенных устройств", "responses": { "200": { "description": "OK" } } } },
            "/api/discover": { "post": { "summary": "Plug & Play поиск касс и терминалов (USB + LAN)", "responses": { "200": { "description": "OK" } } } },
            "/api/permit-regim": {
                "get": { "summary": "Текущие настройки Разрешительного режима ЧЗ", "responses": { "200": { "description": "OK" } } },
                "post": { "summary": "Обновить X-API-KEY и URL Локального модуля ТС ПИоТ без перезапуска", "responses": { "200": { "description": "OK" } } }
            },
            "/api/security": {
                "get": { "summary": "Настройки Basic Auth, CORS allowlist и HTTPS", "responses": { "200": { "description": "OK" } } },
                "post": { "summary": "Применить пароль, белый список доменов CORS и HTTPS-порт", "responses": { "200": { "description": "OK" } } }
            },
            "/api/tls/install-cert": { "post": { "summary": "Создать и установить доверенный localhost HTTPS-сертификат без прав админа", "responses": { "200": { "description": "OK" } } } },
            "/api/browsers": { "get": { "summary": "Статус Chrome / Яндекс / Edge / Firefox и расширения", "responses": { "200": { "description": "OK" } } } },
            "/api/browsers/install": { "post": { "summary": "Подготовить расширение Manifest V3 и Native Host в HKCU", "responses": { "200": { "description": "OK" } } } },
            "/api/autostart": { "get": { "summary": "Статус автозапуска (без прав админа)", "responses": { "200": { "description": "OK" } } } },
            "/api/telemetry": { "get": { "summary": "Статус анонимной отправки ошибок (Opt-Out)", "responses": { "200": { "description": "OK" } } } },
            "/api/update/status": { "get": { "summary": "Статус автообновления (GitHub Releases + SHA-256)", "responses": { "200": { "description": "Статус. Поле install_blocked_reason — почему обновление нельзя установить из интерфейса (только уведомление)" } } } }
        }
    });
    let paths = &mut spec["paths"];
    for (path, method, summary) in [
        (
            "/api/devices",
            "post",
            "Добавить устройство или изменить его настройки",
        ),
        (
            "/api/devices/{num}",
            "delete",
            "Удалить устройство по номеру",
        ),
        (
            "/api/diagnostics",
            "get",
            "Проверить службы, процессы и порты",
        ),
        (
            "/api/diagnostics/fix",
            "post",
            "Выполнить исправление и получить новый отчёт",
        ),
        ("/api/shortcuts", "get", "Проверить ярлыки"),
        ("/api/shortcuts", "post", "Создать или обновить ярлыки"),
        ("/api/logs", "get", "Просмотреть журнал с фильтром"),
        ("/api/logs/download/{file}", "get", "Скачать файл журнала"),
        (
            "/api/diag/archive",
            "get",
            "Скачать диагностический архив (ZIP) для поддержки: секреты скрыты, журналы обезличены. Из браузера — только со страницы OpenKKM этого компьютера и с X-OpenKKM-CSRF",
        ),
        ("/api/logs/open-folder", "post", "Открыть папку журналов"),
        (
            "/api/events/stream",
            "get",
            "Получать события openkkm по SSE",
        ),
        (
            "/api/wizard/status",
            "get",
            "Получить текущее состояние мастера",
        ),
        ("/api/wizard/scan", "post", "Найти устройства для настройки"),
        (
            "/api/wizard/apply-devices",
            "post",
            "Сохранить выбранные устройства",
        ),
        (
            "/api/wizard/apply-system",
            "post",
            "Сохранить системные параметры мастера",
        ),
        (
            "/api/wizard/complete",
            "post",
            "Завершить первичную настройку",
        ),
        (
            "/api/update/config",
            "post",
            "Изменить параметры автообновления",
        ),
        ("/api/update/check", "post", "Проверить наличие обновлений"),
        ("/api/update/apply", "post", "Установить обновление"),
        (
            "/api/browsers/open-folder",
            "post",
            "Открыть папку расширения",
        ),
        (
            "/api/browsers/open-page/{id}",
            "post",
            "Открыть страницу расширений браузера",
        ),
        (
            "/api/permit-regim/init-lm",
            "post",
            "Инициализировать локальный модуль",
        ),
        ("/api/ports", "get", "Перечислить порты"),
        ("/api/history", "get", "Получить историю команд"),
        ("/api/autostart", "post", "Изменить автозапуск"),
        ("/api/telemetry", "post", "Изменить настройку телеметрии"),
        (
            "/api/shutdown",
            "post",
            "Остановить сервер локальным запросом без заголовка Origin",
        ),
    ] {
        paths[path][method] =
            json!({"summary":summary,"responses":{"200":{"description":"Результат операции"}}});
    }
    paths["/api/shutdown"]["post"]["responses"]["409"] = json!({
        "description": "Выполняется фискальная или банковская операция — остановка отклонена, повторите после её завершения"
    });
    paths["/api/shutdown"]["post"]["responses"]["403"] =
        json!({"description": "Запрос из браузера (с заголовком Origin) отклонён"});
    for path in ["/execute", "/Execute/sync", "/Execute/async"] {
        paths[path] = paths["/Execute"].clone();
    }
    paths["/Execute/async"]["post"]["summary"] =
        json!("Запустить команду асинхронно при наличии IdCommand");
    for (path, method, name, kind) in [
        ("/api/devices/{num}", "delete", "num", "integer"),
        ("/api/logs/download/{file}", "get", "file", "string"),
        ("/api/browsers/open-page/{id}", "post", "id", "string"),
    ] {
        paths[path][method]["parameters"] =
            json!([{"name":name,"in":"path","required":true,"schema":{"type":kind}}]);
    }
    paths["/api/logs"]["get"]["parameters"] = json!([
        {"name":"file","in":"query","schema":{"type":"string"}},
        {"name":"filter","in":"query","schema":{"type":"string"}},
        {"name":"limit","in":"query","schema":{"type":"integer","minimum":0}}
    ]);
    for (path, mime) in [
        ("/api/events/stream", "text/event-stream"),
        ("/api/logs/download/{file}", "text/plain"),
        ("/api/diag/archive", "application/zip"),
    ] {
        paths[path]["get"]["responses"]["200"]["content"][mime] =
            json!({"schema":{"type":"string"}});
    }
    for (path, required, properties) in [
        (
            "/api/diagnostics/fix",
            vec!["action"],
            json!({"action":{"type":"string","example":"fix_all"},"target":{"type":["string","null"]}}),
        ),
        (
            "/api/wizard/apply-devices",
            vec!["devices"],
            json!({"devices":{"type":"array","items":{"type":"object"}}}),
        ),
        (
            "/api/wizard/apply-system",
            vec!["auto_start", "updater_enabled", "telemetry_enabled"],
            json!({"auto_start":{"type":"boolean"},"updater_enabled":{"type":"boolean"},"telemetry_enabled":{"type":"boolean"}}),
        ),
        (
            "/api/update/config",
            vec!["auto_apply"],
            json!({"auto_apply":{"type":"boolean"},"auto_apply_only_when_shift_closed":{"type":"boolean"},"check_interval_hours":{"type":"integer","minimum":0}}),
        ),
        (
            "/api/autostart",
            vec!["enabled"],
            json!({"enabled":{"type":"boolean"}}),
        ),
        (
            "/api/telemetry",
            vec!["enabled"],
            json!({"enabled":{"type":"boolean"}}),
        ),
    ] {
        paths[path]["post"]["requestBody"] = json!({"required":true,"content":{"application/json":{"schema":{"type":"object","required":required,"properties":properties}}}});
    }
    if let Some(routes) = paths.as_object_mut() {
        for (path, item) in routes {
            if let Some(operations) = item.as_object_mut() {
                for op in operations.values_mut() {
                    if path != "/health" {
                        op["security"] = json!([{"basicAuth":[]}]);
                        op["responses"]["401"] = json!({"description":"Требуется авторизация"});
                    }
                }
            }
        }
    }
    spec
}

/// Self-contained offline interactive Swagger UI (`/swagger`), matching the clean editorial palette.
pub const SWAGGER_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>OpenKKM — Swagger &amp; Справочник API</title>
<style>
  :root {
    --bg: #fafaf8;
    --surface: #ffffff;
    --subtle: #f3f2ee;
    --ink: #141518;
    --muted: #5c606b;
    --line: #e5e4df;
    --line-strong: #d3d1c9;
    --accent: #1d4ed8;
    --accent-hover: #1e40af;
    --link: #1d4ed8;
    --accent-tint: rgba(29,78,216,.08);
    --ok: #15803d;
    --ok-tint: rgba(21,128,61,.10);
    --warn: #b45309;
    --code-bg: #111318;
    --code-fg: #e6e8ee;
  }
  @media (prefers-color-scheme: dark) {
    :root:not([data-theme="light"]) {
      --bg: #0d0e11;
      --surface: #14161b;
      --subtle: #1a1d24;
      --ink: #f2f3f5;
      --muted: #9aa0ad;
      --line: #252832;
      --line-strong: #353947;
      --accent: #2563eb;
      --accent-hover: #3b82f6;
      --link: #60a5fa;
      --accent-tint: rgba(37,99,235,.16);
      --ok: #4ade80;
      --ok-tint: rgba(74,222,128,.12);
      --warn: #fbbf24;
      --code-bg: #090a0d;
      --code-fg: #e6e8ee;
    }
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font: 14.5px/1.55 "Segoe UI Variable", "Segoe UI", -apple-system, BlinkMacSystemFont, Inter, system-ui, sans-serif;
    background: var(--bg);
    color: var(--ink);
    -webkit-font-smoothing: antialiased;
  }
  a { color: var(--link); text-decoration: none; }
  a:hover { text-decoration: underline; }
  header {
    position: sticky; top: 0; z-index: 20;
    background: color-mix(in srgb, var(--surface) 92%, transparent);
    backdrop-filter: blur(12px);
    border-bottom: 1px solid var(--line);
    padding: 0 24px; height: 58px;
    display: flex; align-items: center; justify-content: space-between; gap: 14px;
  }
  .brand { display: flex; align-items: center; gap: 10px; }
  .mark {
    width: 28px; height: 28px; border-radius: 7px; background: var(--ink); color: var(--bg);
    display: grid; place-items: center; font-weight: 700; font-size: 11px;
  }
  .brand h1 { margin: 0; font-size: 15.5px; letter-spacing: -.01em; }
  .brand small { display: block; color: var(--muted); font-size: 12px; }
  .nav-actions { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .btn {
    display: inline-flex; align-items: center; gap: 6px;
    padding: 7px 13px; border-radius: 8px; border: 1px solid var(--line-strong);
    background: var(--surface); color: var(--ink);
    font: 600 13px/1.2 inherit; cursor: pointer; text-decoration: none;
  }
  .btn:hover { border-color: var(--ink); text-decoration: none; }
  .btn.primary { background: var(--accent); border-color: var(--accent); color: #fff; }
  .btn.primary:hover { background: var(--accent-hover); border-color: var(--accent-hover); color: #fff; }

  main { max-width: 1100px; margin: 24px auto 60px; padding: 0 20px; }
  .hero-tip {
    background: var(--surface); border: 1px solid var(--line); border-left: 3px solid var(--accent);
    border-radius: 10px; padding: 16px 20px; margin-bottom: 18px;
  }
  .hero-tip h2 { margin: 0 0 6px; font-size: 16px; }
  .hero-tip p { margin: 0; color: var(--muted); font-size: 13.5px; }
  code {
    font: 12.5px/1.4 ui-monospace, Consolas, monospace;
    background: var(--subtle); border: 1px solid var(--line); padding: 1px 6px; border-radius: 5px; color: var(--ink);
  }

  .toolbar { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-bottom: 16px; }
  .search {
    flex: 1; min-width: 240px; padding: 9px 13px; border-radius: 8px;
    border: 1px solid var(--line-strong); background: var(--surface); color: var(--ink); font: 14px inherit;
  }
  .pill {
    padding: 7px 13px; border-radius: 8px; border: 1px solid var(--line);
    background: var(--surface); color: var(--muted); font: 600 12.5px inherit; cursor: pointer;
  }
  .pill.active { background: var(--accent-tint); color: var(--link); border-color: var(--accent); }

  .op-card {
    background: var(--surface); border: 1px solid var(--line); border-radius: 10px;
    margin-bottom: 10px; overflow: hidden;
  }
  .op-head {
    padding: 12px 16px; display: flex; align-items: center; gap: 12px; cursor: pointer; user-select: none;
  }
  .op-head:hover { background: var(--subtle); }
  .method {
    font-size: 11px; font-weight: 700; padding: 3px 8px; border-radius: 6px;
    min-width: 50px; text-align: center; letter-spacing: .04em;
  }
  .method.POST { background: var(--ok-tint); color: var(--ok); }
  .method.GET { background: var(--accent-tint); color: var(--link); }
  .op-path { font: 700 13px ui-monospace, Consolas, monospace; }
  .op-title { font-weight: 600; font-size: 14px; }
  .op-cat { margin-left: auto; font-size: 11.5px; color: var(--muted); background: var(--subtle); border: 1px solid var(--line); padding: 2px 9px; border-radius: 999px; }

  .op-body { display: none; border-top: 1px solid var(--line); padding: 16px; background: var(--bg); }
  .op-card.open .op-body { display: block; }
  .explain-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; margin-bottom: 12px; }
  @media (max-width: 780px) { .explain-grid { grid-template-columns: 1fr; } }
  .info-box {
    background: var(--surface); border: 1px solid var(--line); border-radius: 8px; padding: 12px 14px; font-size: 13px; color: var(--muted);
  }
  .info-box b { display: block; margin-bottom: 4px; font-size: 11.5px; text-transform: uppercase; letter-spacing: .05em; color: var(--ink); }
  .info-box.tip b { color: var(--warn); }

  textarea {
    width: 100%; min-height: 145px; border-radius: 8px; border: 1px solid var(--line);
    background: var(--code-bg); color: var(--code-fg);
    font: 12.5px/1.5 ui-monospace, Consolas, monospace; padding: 12px; resize: vertical;
  }
  .exec-row { display: flex; gap: 8px; margin-top: 10px; align-items: center; flex-wrap: wrap; }
  .resp-box {
    margin-top: 10px; background: var(--code-bg); color: var(--code-fg);
    border-radius: 8px; padding: 12px; font: 12.5px/1.45 ui-monospace, Consolas, monospace;
    white-space: pre-wrap; max-height: 360px; overflow: auto;
    border: 1px solid var(--line); display: none;
  }
  .resp-box.show { display: block; }
  footer {
    text-align: center; color: var(--muted); font-size: 12.5px;
    margin-top: 28px; padding-top: 16px; border-top: 1px solid var(--line);
  }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="mark">API</div>
    <div>
      <h1>OpenKKM Swagger — Справочник команд</h1>
      <small>OpenAPI 3.1 · Работает автономно без интернета · Живая проверка в 1 клик</small>
    </div>
  </div>
  <div class="nav-actions">
    <a class="btn" href="/">← Настройки</a>
    <a class="btn" href="/setup">Мастер</a>
    <a class="btn" href="/openapi.json" target="_blank">openapi.json</a>
  </div>
</header>

<main>
  <div class="hero-tip">
    <h2>Как устроен API OpenKKM</h2>
    <p>
      Кассовые, маркировочные и эквайринговые операции вызываются через <code>POST /Execute</code> с полем <code>Command</code>.
      Передавайте уникальный UUID в <code>IdCommand</code> — журнал WAL гарантирует отсутствие двойных чеков (<code>Status = 5</code>).
      Для длинных оплат по карте передавайте <code>Timeout: 0</code> — сервер сразу вернёт <code>Status = 1 (Run)</code>, а итог можно забрать через <code>GetRezult</code>.
    </p>
  </div>

  <div class="toolbar">
    <input id="search" class="search" placeholder="Поиск по командам (чек, НДС 22, маркировка, ОФД, X-отчёт, карта, HTTPS)..." oninput="renderList()" />
    <button class="pill active" data-cat="all" onclick="setCat('all', this)">Все</button>
    <button class="pill" data-cat="kkt" onclick="setCat('kkt', this)">Касса (ФФД 1.2)</button>
    <button class="pill" data-cat="marking" onclick="setCat('marking', this)">Честный ЗНАК</button>
    <button class="pill" data-cat="inpas" onclick="setCat('inpas', this)">Эквайринг INPAS</button>
    <button class="pill" data-cat="sys" onclick="setCat('sys', this)">Система и HTTPS</button>
  </div>

  <div id="ops"></div>

  <footer>
    OpenKKM · Разработчик: <b>Денис Матаков</b> ·
    <a href="https://mtkv.ru" target="_blank" rel="noopener">mtkv.ru</a> ·
    <a href="mailto:d@mtkv.ru">d@mtkv.ru</a>
  </footer>
</main>

<script>
const _tp = new URLSearchParams(location.search).get("theme");
if (_tp === "light" || _tp === "dark") document.documentElement.setAttribute("data-theme", _tp);
const OPS = [
  {
    id: "print_sbp_qr", cat: "inpas", method: "POST", path: "/Execute", cmd: "PrintSbpQr",
    title: "PrintSbpQr — Печать QR-кода оплаты СБП на чековой ленте",
    why: "Печатает QR-код Системы быстрых платежей (ссылка CodeQR + сумма + подсказка) на ККТ АТОЛ или Штрих-М. Для вывода QR на экране терминала INPAS/Сбербанк передавайте OnSBP: true в PayByPaymentCard.",
    tip: "Удобно, если терминал без экрана или клиент платит по QR с предчека.",
    body: { Command: "PrintSbpQr", NumDevice: 1, Amount: 1250.0, CodeQR: "https://qr.nspk.ru/AD100004BAL7227F9BNP6K1G3J4K5L6M" }
  },
  {
    id: "get_weight", cat: "sys", method: "POST", path: "/Execute", cmd: "GetWeight",
    title: "GetWeight — Считать вес с электронных весов (Масса-К / Штрих-Принт)",
    why: "Возвращает точный вес в килограммах (Weight) с подключённых по COM/TCP торговых весов.",
    tip: "Добавьте весы во вкладке «Устройства → + Добавить вручную» (протокол massa_k или shtrih_print).",
    body: { Command: "GetWeight", NumDevice: 3 }
  },
  {
    id: "read_barcode", cat: "sys", method: "POST", path: "/Execute", cmd: "ReadBarcode",
    title: "ReadBarcode — Считать штрихкод с COM-сканера (и поток SSE /api/events/stream)",
    why: "Считывает штрихкод с подключённого COM-сканера и автоматически транслирует событие в браузер по Server-Sent Events (GET /api/events/stream).",
    tip: "В веб-кассе подключитесь через new EventSource('http://127.0.0.1:5893/api/events/stream').",
    body: { Command: "ReadBarcode", NumDevice: 4, Timeout: 10 }
  },
  {
    id: "close_shift_settle", cat: "kkt", method: "POST", path: "/Execute", cmd: "CloseShiftWithSettlement",
    title: "CloseShiftWithSettlement — Закрыть смену ККТ + сверка итогов INPAS",
    why: "Одной командой снимает Z-отчёт на кассе АТОЛ, делает сверку итогов (Settlement) на терминале INPAS и печатает банковский слип сверки на чековой ленте.",
    tip: "Используйте в конце рабочего дня. Передавайте уникальный IdCommand.",
    body: { Command: "CloseShiftWithSettlement", NumDevice: 1, CashierName: "Иванова А.С.", IdCommand: "eod-001" }
  },
  {
    id: "print_slip", cat: "inpas", method: "POST", path: "/Execute", cmd: "PrintSlip",
    title: "PrintSlip — Печать банковского слипа на ленте ККТ АТОЛ",
    why: "Печатает текст банковского слипа (например, от PAX S300/Q25 без встроенного принтера) на чековой ленте фискального регистратора с автоотрезом.",
    tip: "При оплате с PayByProcessing=true и PrintSlipAfterCheck=true слип печатается автоматически.",
    body: { Command: "PrintSlip", NumDevice: 1, NumberCopies: 1, TopString: "=== БАНКОВСКИЙ ЧЕК ===\nСумма: 1250.00 RUB\nОДОБРЕНО" }
  },
  {
    id: "list", cat: "kkt", method: "POST", path: "/Execute", cmd: "List",
    title: "List — Список всех подключённых касс и терминалов",
    why: "Возвращает слоты (NumDevice), ИНН, серийники, статус связи, ФН и ошибки ОФД по каждому устройству.",
    tip: "Вызывайте при старте учётной системы, чтобы узнать актуальные номера устройств.",
    body: { Command: "List" }
  },
  {
    id: "xreport", cat: "kkt", method: "POST", path: "/Execute", cmd: "XReport",
    title: "XReport — Печать X-отчёта (без гашения смены)",
    why: "Безопасная проверка связи, бумаги и итогов смены без закрытия смены.",
    tip: "Рекомендуется после подключения новой кассы; алиас ReportX также поддерживается.",
    body: { Command: "XReport", NumDevice: 1, IdCommand: "test-x-001" }
  },
  {
    id: "ofd", cat: "kkt", method: "POST", path: "/Execute", cmd: "OfdReport",
    title: "OfdReport — Статус обмена с ОФД и неотправленные документы",
    why: "Показывает количество неотправленных документов в ОФД и дату первого застрявшего документа.",
    tip: "Также проверяется автоматически в /api/alerts (предупредит заранее до 30-дневной блокировки ФН).",
    body: { Command: "OfdReport", NumDevice: 1, IdCommand: "ofd-001" }
  },
  {
    id: "getdata", cat: "kkt", method: "POST", path: "/Execute", cmd: "GetDataKKT",
    title: "GetDataKKT — Подробное состояние кассы, ФН и смены",
    why: "Состояние смены (SessionState: 1=закрыта, 2=открыта, 3=истекли 24ч), срок ФН, бумага и прошивка.",
    tip: "Если SessionState = 3, сначала выполните CloseShift.",
    body: { Command: "GetDataKKT", NumDevice: 1 }
  },
  {
    id: "openshift", cat: "kkt", method: "POST", path: "/Execute", cmd: "OpenShift",
    title: "OpenShift — Открытие кассовой смены",
    why: "Открывает новую смену на ККТ с указанием ФИО и ИНН кассира.",
    tip: "Для ФФД 1.2 передавайте CashierName и CashierVATIN (12 цифр).",
    body: { Command: "OpenShift", NumDevice: 1, IdCommand: "shift-open-001", CashierName: "Иванова А.С.", CashierVATIN: "770708389300" }
  },
  {
    id: "check", cat: "kkt", method: "POST", path: "/Execute", cmd: "RegisterCheck",
    title: "RegisterCheck — Фискальный чек (ФФД 1.2, НДС 5/7/10/20/22%, ЧЗ, карта)",
    why: "Пробивает приход/возврат/коррекцию, при PayByProcessing=true проводит оплату по INPAS, проверяет КМ в ЧЗ и автоматически подставляет теги 1260/1265.",
    tip: "Поддерживаются ставки Tax: -1 (без НДС), 0, 5, 7, 10, 20, 22, 105, 107, 110, 120, 122. Всегда передавайте уникальный IdCommand.",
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
    why: "Закрывает смену, формирует Z-отчёт и отправляет итоги в ОФД.",
    tip: "Перед CloseShift выполните сверку итогов на терминале (Settlement).",
    body: { Command: "CloseShift", NumDevice: 1, IdCommand: "shift-close-001", CashierName: "Иванова А.С." }
  },
  {
    id: "drawer", cat: "kkt", method: "POST", path: "/Execute", cmd: "OpenCashDrawer",
    title: "OpenCashDrawer / DepositingCash / PaymentCash",
    why: "Открывает денежный ящик либо фиксирует внесение/выплату наличных.",
    tip: "Для внесения используйте Command: DepositingCash с полем Amount, для инкассации — PaymentCash.",
    body: { Command: "OpenCashDrawer", NumDevice: 1, IdCommand: "drawer-001" }
  },
  {
    id: "counters", cat: "kkt", method: "POST", path: "/Execute", cmd: "GetCounters",
    title: "GetCounters / GetDataCheck — Счётчики смены и чтение чека из ФН",
    why: "GetCounters возвращает итоги выручки за смену; GetDataCheck (с FiscalNumber) читает сохранённый документ из ФН.",
    tip: "Удобно для сверки итогов с 1С/CRM без печати бумажного отчёта.",
    body: { Command: "GetCounters", NumDevice: 1 }
  },
  {
    id: "marking", cat: "marking", method: "POST", path: "/Execute", cmd: "GetGoodCodeData",
    title: "GetGoodCodeData — Разбор GS1 DataMatrix и проверка ЧЗ",
    why: "Парсит GTIN, серийник, криптохвост 91/92 и проверяет код в ЧЗ CDN (с автопингом узлов) или Локальном модуле ТС ПИоТ, возвращая тег 1265.",
    tip: "Понимает как стандартный разделитель GS (0x1D), так и пробелы от сканеров.",
    body: {
      Command: "GetGoodCodeData",
      BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
    }
  },
  {
    id: "valmarks", cat: "marking", method: "POST", path: "/Execute", cmd: "ValidationMarkingCode",
    title: "ValidationMarkingCode — Предпроверка списка кодов маркировки",
    why: "Позволяет проверить сразу несколько кодов в Разрешительном режиме до открытия чека и получить IndustryProps (тег 1265).",
    tip: "Настройте X-API-KEY и URL ТС ПИоТ на вкладке «Честный ЗНАК» в окне настроек.",
    body: {
      Command: "ValidationMarkingCode",
      GoodCodeDatas: [{
        Name: "Молоко 3.2%",
        BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
      }]
    }
  },
  {
    id: "paycard", cat: "inpas", method: "POST", path: "/Execute", cmd: "PayByPaymentCard",
    title: "PayByPaymentCard — Оплата картой на INPAS (PAX S300 / Q25)",
    why: "Отправляет сумму на терминал по встроенному протоколу SmartSale, возвращает RRN, код авторизации и слип.",
    tip: "Передайте Timeout: 0 для немедленного асинхронного ответа (Status=1) и опроса результата через GetRezult.",
    body: { Command: "PayByPaymentCard", NumDevice: 2, IdCommand: "pay-card-001", Amount: 250.00 }
  },
  {
    id: "getrezult", cat: "inpas", method: "POST", path: "/Execute", cmd: "GetRezult",
    title: "GetRezult — Получение результата асинхронной команды по IdCommand",
    why: "Возвращает Status=1 пока команда выполняется, и финальный результат из WAL после завершения.",
    tip: "Идеально для долгих банковских оплат в веб-приложениях и 1С.",
    body: { Command: "GetRezult", IdCommand: "pay-card-001" }
  },
  {
    id: "returncard", cat: "inpas", method: "POST", path: "/Execute", cmd: "ReturnPaymentByPaymentCard",
    title: "ReturnPaymentByPaymentCard / Settlement — Возврат и сверка итогов",
    why: "Возврат средств на карту (по RRN) или закрытие банковского дня (Settlement) на терминале INPAS.",
    tip: "Для сверки итогов укажите Command: Settlement.",
    body: { Command: "Settlement", NumDevice: 2, IdCommand: "settle-001" }
  },
  {
    id: "alerts", cat: "sys", method: "GET", path: "/api/alerts", cmd: "",
    title: "GET /api/alerts — Предупреждения ОФД, ФН и чековой ленты",
    why: "Мгновенно сообщает о застрявших документах ОФД, скором окончании ФН (<= 14 дней) и конце бумаги.",
    tip: "Можно опрашивать из внешнего мониторинга (Uptime Kuma / Zabbix).",
    body: null
  },
  {
    id: "drivers", cat: "sys", method: "GET", path: "/api/drivers", cmd: "",
    title: "GET /api/drivers — Диагностика драйверов АТОЛ ДТО 10 и INPAS",
    why: "Читает точную версию fptr10.dll / libfptr10.so, проверяет встроенный драйвер INPAS и список USB-COM портов.",
    tip: "Показывает предупреждение, если установлена 32-битная версия ДТО 10 вместо x64.",
    body: null
  },
  {
    id: "health", cat: "sys", method: "GET", path: "/health", cmd: "",
    title: "GET /health — Доступность сервера",
    why: "Проверка доступности и версии OpenKKM.",
    tip: "Подходит для healthcheck вашей кассовой программы.",
    body: null
  },
  {
    id: "tls", cat: "sys", method: "POST", path: "/api/tls/install-cert", cmd: "",
    title: "POST /api/tls/install-cert — Локальный доверенный HTTPS без админа",
    why: "Генерирует сертификат localhost и устанавливает его в хранилище текущего пользователя Windows (certutil -user).",
    tip: "Убирает ошибки браузера при обращении HTTPS-сайтов на https://localhost:5894/Execute.",
    body: { https_port: 5894 }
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
            <div class="info-box tip"><b>Рекомендация</b>${escapeHtml(op.tip)}</div>
          </div>
          ${op.body !== null ? `<textarea id="body-${op.id}">${escapeHtml(bodyText)}</textarea>` : ""}
          <div class="exec-row">
            <button class="btn primary" onclick="runOp('${op.id}')">Выполнить</button>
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
  if (meta) { meta.textContent = "cURL скопирован"; setTimeout(() => meta.textContent = "", 2500); }
}
async function runOp(id) {
  const op = OPS.find(x => x.id === id);
  if (!op) return;
  const respEl = document.getElementById("resp-" + id);
  const metaEl = document.getElementById("meta-" + id);
  respEl.classList.add("show");
  respEl.textContent = "Выполнение...";
  const t0 = performance.now();
  try {
    const opts = { method: op.method, headers: {} };
    const csrf = document.querySelector('meta[name="openkkm-csrf"]');
    if (csrf) opts.headers["X-OpenKKM-CSRF"] = csrf.getAttribute("content") || "";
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
    metaEl.textContent = `HTTP ${r.status} · ${ms} мс`;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_http_routes_and_authentication() {
        let spec = openapi_spec(5893);
        assert_eq!(
            spec["components"]["securitySchemes"]["basicAuth"]["scheme"],
            "basic"
        );
        for line in include_str!("http.rs").lines() {
            let Some(route) = line.trim().strip_prefix(".route(\"") else {
                continue;
            };
            let Some((path, handlers)) = route.split_once('"') else {
                continue;
            };
            if !path.starts_with("/api/")
                && !path.to_ascii_lowercase().starts_with("/execute")
                && path != "/health"
            {
                continue;
            }
            for method in ["get", "post", "delete"] {
                if handlers.contains(&format!("{method}(")) {
                    assert!(
                        spec["paths"][path][method]["responses"].is_object(),
                        "{method} {path}"
                    );
                }
            }
        }
        assert!(
            spec["paths"]["/api/diagnostics/fix"]["post"]["security"][0]["basicAuth"].is_array()
        );
        assert!(spec["paths"]["/api/wizard/status"]["get"]["security"][0]["basicAuth"].is_array());
    }

    #[test]
    fn documents_indeterminate_outcome_and_browser_security() {
        let spec = openapi_spec(5893);
        let props = &spec["components"]["schemas"]["ExecuteResponse"]["properties"];
        for field in [
            "Indeterminate",
            "RequiresReconciliation",
            "ErrorKind",
            "Warning",
            "Status",
        ] {
            assert!(props[field].is_object(), "{field}");
        }
        let kinds = props["ErrorKind"]["enum"].to_string();
        for kind in ["Indeterminate", "DeviceBusy", "ReconciliationRequired"] {
            assert!(kinds.contains(kind), "{kind}");
        }
        for path in ["/Execute", "/Execute/async"] {
            assert_eq!(
                spec["paths"][path]["post"]["responses"]["200"]["content"]["application/json"]
                    ["schema"]["$ref"],
                "#/components/schemas/ExecuteResponse"
            );
        }
        let execute = spec["paths"]["/Execute"]["post"]["description"].to_string();
        assert!(execute.contains("ConfirmFiscalReconciled") && execute.contains("GetRezult"));
        let info = spec["info"]["description"].to_string();
        for needle in [
            "X-OpenKKM-CSRF",
            "только этот компьютер",
            "Status=1",
            "Origin",
        ] {
            assert!(info.contains(needle), "{needle}");
        }
        assert!(spec["paths"]["/api/shutdown"]["post"]["responses"]["409"].is_object());
    }
}
