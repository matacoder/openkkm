//! Встроенная спецификация OpenAPI 3.1 (`/openapi.json`) и автономный справочник команд
//! (`/swagger`).
//!
//! Единственный источник спецификации — контракт v1 `docs/openapi/openkkm-v1.yaml`.
//! `openapi_v1.json` — тот же файл, заранее переведённый в JSON (без YAML-разборщика
//! в составе сервера). Контрактный тест `embedded_openapi_json_matches_yaml` сверяет их;
//! обновление: `OPENKKM_UPDATE_GOLDEN=1 cargo test -p openkkm-server --test contract`.

use serde_json::{json, Value};

/// Контракт v1 в JSON (см. описание модуля).
pub const OPENAPI_V1_JSON: &str = include_str!("openapi_v1.json");

/// Спецификация для `/openapi.json`: контракт v1, первый адрес сервера — порт этого экземпляра.
pub fn openapi_spec(port: u16) -> Result<Value, serde_json::Error> {
    let mut spec: Value = serde_json::from_str(OPENAPI_V1_JSON)?;
    if let Some(first) = spec
        .get_mut("servers")
        .and_then(Value::as_array_mut)
        .and_then(|servers| servers.first_mut())
        .and_then(Value::as_object_mut)
    {
        first.insert("url".into(), json!(format!("http://127.0.0.1:{port}")));
        first.insert("description".into(), json!("Этот сервер OpenKKM"));
    }
    Ok(spec)
}

/// Self-contained offline interactive Swagger UI (`/swagger`), matching the clean editorial palette.
pub const SWAGGER_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>OpenKKM: справочник API</title>
<script data-theme-init>
// Тема та же, что в панели настроек: адрес страницы, сохранённый выбор, затем система.
(() => {
  const ok = t => t === "light" || t === "dark";
  const asked = new URLSearchParams(location.search).get("theme");
  let saved = null;
  try { saved = localStorage.getItem("openkkm_theme"); } catch {}
  const system = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
  document.documentElement.setAttribute("data-theme", ok(asked) ? asked : ok(saved) ? saved : system);
})();
</script>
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
  :root[data-theme="dark"] {
    color-scheme: dark;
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

  .callout {
    background: var(--subtle); border: 1px solid var(--line); border-left: 3px solid var(--line-strong);
    border-radius: 8px; padding: 12px 16px; margin: 12px 0; font-size: 13px; color: var(--muted);
  }
  .callout b { color: var(--ink); }
  .callout .btn { margin-top: 12px; }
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
  .op-path, .op-title { min-width: 0; overflow-wrap: anywhere; }
  @media (max-width: 640px) {
    header { position: static; height: auto; flex-wrap: wrap; padding: 12px; }
    main { margin-top: 12px; padding: 0 12px; }
    .search { flex-basis: 100%; min-width: 0; }
    .btn, .pill { min-height: 44px; }
    .op-head { flex-wrap: wrap; gap: 6px 10px; }
    .op-title { flex-basis: 100%; }
    .op-cat { margin-left: 0; }
  }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="mark">API</div>
    <div>
      <h1>Справочник API</h1>
      <small>Для разработчиков. Работает без интернета, команды можно выполнить прямо здесь</small>
    </div>
  </div>
  <div class="nav-actions">
    <a class="btn" href="/">← Настройки</a>
    <a class="btn" href="/setup">Мастер настройки</a>
    <a class="btn" href="/openapi.json" target="_blank">openapi.json</a>
  </div>
</header>

<main>
  <div class="hero-tip">
    <h2>Как устроен API OpenKKM</h2>
    <p>
      Кассовые, маркировочные и эквайринговые операции вызываются через <code>POST /Execute</code> с полем <code>Command</code>.
      Передавайте уникальный UUID в <code>IdCommand</code>: повтор запроса с тем же <code>IdCommand</code> не выполняет операцию заново, а возвращает сохранённый ответ с исходным <code>Status</code> — двойного чека не будет.
      Для длинных оплат по карте передавайте <code>WaitTimeout: 0</code> (или вызывайте <code>POST /Execute/async</code>) — сервер сразу вернёт <code>Status = 1 (Run)</code>, а итог можно забрать через <code>GetRezult</code>.
      Полный контракт — <a href="/openapi.json" target="_blank">openapi.json</a>.
    </p>
  </div>

  <div class="toolbar">
    <input id="search" class="search" placeholder="Поиск по командам (чек, НДС 22, маркировка, ОФД, X-отчёт, карта, HTTPS)…" aria-label="Поиск по командам" oninput="renderList()" />
    <button class="pill active" data-cat="all" onclick="setCat('all', this)">Все</button>
    <button class="pill" data-cat="kkt" onclick="setCat('kkt', this)">Касса (ФФД 1.2)</button>
    <button class="pill" data-cat="marking" onclick="setCat('marking', this)">Честный ЗНАК</button>
    <button class="pill" data-cat="sbp" onclick="setCat('sbp', this)">Прямой СБП</button>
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
const OPS = [
  {
    id: "sbp_0", cat: "sbp", method: "POST", path: "/Execute", cmd: "CreateSbpQr", title: "CreateSbpQr — Создать динамический QR",
    why: "Показывает ссылку на экране покупателя и возвращает её в QRCode.",
    tip: "Сначала включите СБП в настройках системы. Для теста выберите эмулятор.",
    body: { Command: "CreateSbpQr", Amount: 250, PrintQr: false }
  },
  {
    id: "sbp_1", cat: "sbp", method: "POST", path: "/Execute", cmd: "GetSbpStatus", title: "GetSbpStatus — Проверить оплату",
    why: "Возвращает состояние оплаты и идентификатор операции.",
    tip: "Подставьте SbpQrId из ответа CreateSbpQr. Для каждого опроса используйте новый IdCommand.",
    body: { Command: "GetSbpStatus", SbpQrId: "AD100004BAL7227F9BNP6K1141740829" }
  },
  {
    id: "sbp_2", cat: "sbp", method: "POST", path: "/Execute", cmd: "CancelSbpQr", title: "CancelSbpQr — Отменить QR",
    why: "Отменяет активный QR, если банк поддерживает отмену.",
    tip: "Для Точка Банка дождитесь истечения срока QR и сверьте статус.",
    body: { Command: "CancelSbpQr", SbpQrId: "AD100004BAL7227F9BNP6K1141740829" }
  },
  {
    id: "sbp_3", cat: "sbp", method: "POST", path: "/Execute", cmd: "PayBySbp", title: "PayBySbp — Дождаться оплаты по СБП",
    why: "После подтверждения оплаты пробивает чек по переданным позициям.",
    tip: "Для новой покупки замените IdCommand. При повторе той же операции сохраните его.",
    body: { Command: "PayBySbp", IdCommand: "sbp-demo-1", NumDevice: 1, Amount: 250, PrintQr: false, TypeCheck: 0, CheckStrings: [{Register:{Name:"Товар", Quantity:1, Price:250, Tax:22}}] }
  },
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
    tip: "Добавьте весы во вкладке «Устройства» кнопкой «Добавить вручную» и выберите модель: Масса-К или Штрих-Принт.",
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
    id: "check2027ausn", cat: "kkt", method: "POST", path: "/Execute", cmd: "RegisterCheck",
    title: "RegisterCheck — АУСН и дистанционная продажа маркированного товара (2027)",
    why: "Для проверки учётной системы: TaxVariant «ausn_income» или «ausn_income_outcome», в позиции — DistanceSale: true вместе с кодом маркировки.",
    tip: "Пока принимает только эмулятор ККТ. Остальные кассы отклонят чек до оплаты и объяснят причину.",
    body: {
      Command: "RegisterCheck",
      NumDevice: 1,
      IdCommand: "check-2027-001",
      TypeCheck: 0,
      TaxVariant: "ausn_income",
      Cash: 189.90,
      CheckStrings: [{
        Register: {
          Name: "Молоко 3.2% 1л",
          Quantity: 1,
          Price: 189.90,
          Amount: 189.90,
          Tax: -1,
          SignMethodCalculation: 4,
          SignCalculationObject: 33,
          MeasureOfQuantity: 0,
          DistanceSale: true,
          GoodCodeData: {
            BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk="
          }
        }
      }]
    }
  },
  {
    id: "check2027currency", cat: "kkt", method: "POST", path: "/Execute", cmd: "RegisterCheck",
    title: "RegisterCheck — Продажа цифровой валюты (2027)",
    why: "Предмет расчёта «цифровая валюта»: DigitalCurrency: true в позиции вместо SignCalculationObject.",
    tip: "Это не оплата цифровыми рублями — её передают в поле DigitalRuble. Пока принимает только эмулятор ККТ.",
    body: {
      Command: "RegisterCheck",
      NumDevice: 1,
      IdCommand: "check-2027-002",
      TypeCheck: 0,
      Cash: 1000,
      CheckStrings: [{ Register: { Name: "Цифровая валюта", Quantity: 1, Price: 1000, Amount: 1000, Tax: -1, SignMethodCalculation: 4, DigitalCurrency: true } }]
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
    tip: "Передайте WaitTimeout: 0 (или вызовите /Execute/async) для немедленного ответа со Status=1 и опроса результата через GetRezult с тем же IdCommand.",
    body: { Command: "PayByPaymentCard", NumDevice: 2, IdCommand: "pay-card-001", Amount: 250.00 }
  },
  {
    id: "getrezult", cat: "inpas", method: "POST", path: "/Execute", cmd: "GetRezult",
    title: "GetRezult — Получение результата асинхронной команды по IdCommand",
    why: "Ответ GetRezult приходит со Status=0, ответ исходной команды — в поле Rezult: пока команда выполняется, Rezult.Status=1, после завершения — сохранённый итог. IdCommand не найден — Status=3.",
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
function resetFilters() {
  document.getElementById("search").value = "";
  setCat("all", document.querySelector('.pill[data-cat="all"]'));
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
  if (!filtered.length) {
    container.innerHTML = '<div class="callout"><b>Команд не найдено</b><div>Измените запрос или сбросьте фильтры.</div><button class="btn" onclick="resetFilters()">Показать все команды</button></div>';
    return;
  }
  container.innerHTML = filtered.map((op, idx) => {
    const bodyText = op.body ? JSON.stringify(op.body, null, 2) : "";
    const catName = { kkt: "Касса (ФФД 1.2)", marking: "Честный ЗНАК", sbp: "Прямой СБП", inpas: "Эквайринг INPAS", sys: "Система" }[op.cat] || "";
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
  respEl.textContent = "Выполняется…";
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
    fn serves_contract_with_local_port_and_optional_auth() -> Result<(), serde_json::Error> {
        let spec = openapi_spec(6001)?;
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(spec["servers"][0]["url"], "http://127.0.0.1:6001");
        // Basic Auth необязателен: требуется, только если в настройках задан пароль.
        assert_eq!(spec["security"], json!([{}, {"basicAuth": []}]));
        assert_eq!(spec["paths"]["/health"]["get"]["security"], json!([]));
        for path in ["/", "/setup", "/swagger", "/openapi.json", "/Execute/async"] {
            assert!(spec["paths"][path].is_object(), "{path}");
        }
        let status = spec["components"]["schemas"]["ExecuteStatus"]["enum"].clone();
        assert_eq!(status, json!([0, 1, 2, 3, 4, 5, 6]));
        Ok(())
    }

    #[test]
    fn reference_page_does_not_promise_status_5() {
        assert!(!SWAGGER_HTML.contains("Status = 5"));
        assert!(SWAGGER_HTML.contains("WaitTimeout: 0"));
    }
}
