//! Native-styled Settings Window and Gentle 5-Step Onboarding Wizard (HTML/CSS/JS, 100% offline).

pub const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>OpenKKM — Настройки и мастер подключения касс</title>
<style>
  :root {
    --bg: #f3f6fb;
    --surface: #ffffff;
    --surface2: #f8fafc;
    --surface3: #eef2f7;
    --border: #e2e8f0;
    --text: #0f172a;
    --muted: #475569;
    --accent: #0284c7;
    --accent-grad: linear-gradient(135deg, #0ea5e9 0%, #0d9488 100%);
    --accent-soft: rgba(2,132,199,.10);
    --ok: #16a34a;
    --ok-soft: rgba(22,163,74,.12);
    --warn: #d97706;
    --warn-soft: rgba(217,119,6,.13);
    --err: #dc2626;
    --err-soft: rgba(220,38,38,.12);
    --code-bg: #0f172a;
    --code-text: #e2e8f0;
    --shadow: 0 6px 24px rgba(15,23,42,.06);
    --radius: 14px;
  }
  :root[data-theme="dark"] {
    --bg: #0b1120;
    --surface: #131c31;
    --surface2: #0f172a;
    --surface3: #1b2740;
    --border: #24324d;
    --text: #e2e8f0;
    --muted: #94a3b8;
    --accent: #38bdf8;
    --accent-soft: rgba(56,189,248,.14);
    --ok: #22c55e;
    --ok-soft: rgba(34,197,94,.14);
    --warn: #f59e0b;
    --warn-soft: rgba(245,158,11,.15);
    --err: #ef4444;
    --err-soft: rgba(239,68,68,.15);
    --code-bg: #070c18;
    --code-text: #e2e8f0;
    --shadow: 0 10px 30px rgba(0,0,0,.35);
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font-family: "Segoe UI Variable", "Segoe UI", -apple-system, BlinkMacSystemFont, system-ui, Roboto, sans-serif;
    background: var(--bg);
    color: var(--text);
    line-height: 1.5;
    -webkit-font-smoothing: antialiased;
  }
  /* Top App Bar */
  .topbar {
    position: sticky; top: 0; z-index: 30;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 12px 22px;
    display: flex; align-items: center; justify-content: space-between; gap: 14px; flex-wrap: wrap;
    box-shadow: var(--shadow);
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .app-icon {
    width: 38px; height: 38px; border-radius: 11px;
    background: var(--accent-grad);
    display: grid; place-items: center; color: #fff; font-weight: 800; font-size: 15px;
    position: relative; box-shadow: 0 4px 12px rgba(14,165,233,.28);
  }
  .app-icon::after {
    content: ""; position: absolute; right: -2px; bottom: -2px;
    width: 11px; height: 11px; border-radius: 50%; background: #22c55e;
    border: 2px solid var(--surface);
  }
  .brand h1 { margin: 0; font-size: 17px; letter-spacing: -.01em; }
  .brand small { display: block; color: var(--muted); font-size: 12px; }
  .top-actions { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }

  .btn {
    display: inline-flex; align-items: center; justify-content: center; gap: 7px;
    padding: 8px 14px; border-radius: 9px; border: 1px solid var(--border);
    background: var(--surface2); color: var(--text);
    font-size: 13px; font-weight: 600; cursor: pointer; text-decoration: none;
    transition: .15s ease;
  }
  .btn:hover { border-color: var(--accent); color: var(--accent); }
  .btn:disabled { opacity: .55; cursor: not-allowed; }
  .btn.primary { background: var(--accent); border-color: var(--accent); color: #fff; }
  .btn.primary:hover { filter: brightness(1.07); color: #fff; }
  .btn.ok { background: var(--ok); border-color: var(--ok); color: #fff; }
  .btn.ok:hover { filter: brightness(1.07); color: #fff; }
  .btn.danger { color: var(--err); border-color: rgba(220,38,38,.35); }
  .btn.danger:hover { background: var(--err-soft); }
  .btn.sm { padding: 6px 11px; font-size: 12px; border-radius: 7px; }

  /* Main shell with sidebar navigation */
  .shell {
    max-width: 1220px; margin: 22px auto 60px; padding: 0 18px;
    display: grid; grid-template-columns: 230px 1fr; gap: 20px; align-items: start;
  }
  @media (max-width: 860px) { .shell { grid-template-columns: 1fr; } }
  .sidebar {
    background: var(--surface); border: 1px solid var(--border); border-radius: var(--radius);
    padding: 10px; box-shadow: var(--shadow); position: sticky; top: 76px;
  }
  .nav-item {
    width: 100%; display: flex; align-items: center; gap: 10px;
    padding: 10px 12px; border-radius: 10px; border: none; background: transparent;
    color: var(--text); font-size: 13.5px; font-weight: 600; cursor: pointer; text-align: left;
    margin-bottom: 3px; transition: .12s ease;
  }
  .nav-item:hover { background: var(--surface3); }
  .nav-item.active { background: var(--accent-soft); color: var(--accent); }
  .nav-sep { height: 1px; background: var(--border); margin: 8px 6px; }

  /* Cards & Badges */
  .card {
    background: var(--surface); border: 1px solid var(--border); border-radius: var(--radius);
    padding: 20px 22px; margin-bottom: 18px; box-shadow: var(--shadow);
  }
  .card-head {
    display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
    margin-bottom: 14px;
  }
  .card h2 { margin: 0; font-size: 17px; }
  .card p.sub { margin: 4px 0 0; color: var(--muted); font-size: 13px; }
  .badge {
    display: inline-flex; align-items: center; gap: 5px;
    padding: 3px 10px; border-radius: 999px; font-size: 11.5px; font-weight: 700;
  }
  .badge.ok { background: var(--ok-soft); color: var(--ok); }
  .badge.warn { background: var(--warn-soft); color: var(--warn); }
  .badge.err { background: var(--err-soft); color: var(--err); }
  .badge.info { background: var(--accent-soft); color: var(--accent); }

  .callout {
    background: var(--surface2); border: 1px solid var(--border); border-left: 4px solid var(--accent);
    border-radius: 10px; padding: 12px 15px; font-size: 13px; margin: 12px 0;
  }
  .callout.ok { border-left-color: var(--ok); }
  .callout.warn { border-left-color: var(--warn); }

  /* Device / Driver / Browser item cards */
  .grid-list { display: grid; grid-template-columns: 1fr; gap: 12px; }
  .item-card {
    background: var(--surface2); border: 1px solid var(--border); border-radius: 12px;
    padding: 15px 16px; display: flex; flex-direction: column; gap: 10px;
  }
  .item-row { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
  .item-title { font-weight: 700; font-size: 14.5px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .meta { font-size: 12.5px; color: var(--muted); }
  .meta code {
    font-family: ui-monospace, Consolas, monospace; font-size: 12px;
    background: var(--surface3); padding: 2px 6px; border-radius: 5px; color: var(--text);
  }
  input[type="text"], textarea, select {
    border: 1px solid var(--border); border-radius: 8px;
    background: var(--surface); color: var(--text);
    padding: 8px 11px; font-size: 13.5px; font-family: inherit;
  }
  input[type="text"]:focus, textarea:focus { outline: 2px solid var(--accent-soft); border-color: var(--accent); }
  textarea.code {
    width: 100%; min-height: 150px; background: var(--code-bg); color: var(--code-text);
    font-family: ui-monospace, Consolas, monospace; font-size: 12.5px;
  }
  pre.out {
    background: var(--code-bg); color: var(--code-text);
    padding: 12px 14px; border-radius: 10px; font-size: 12.5px;
    font-family: ui-monospace, Consolas, monospace; overflow: auto; max-height: 300px;
    white-space: pre-wrap; margin: 10px 0 0;
  }

  /* Toggle switch */
  .toggle-card {
    display: flex; align-items: flex-start; justify-content: space-between; gap: 16px;
    background: var(--surface2); border: 1px solid var(--border); border-radius: 12px;
    padding: 14px 16px; margin-bottom: 10px; cursor: pointer;
  }
  .toggle-card h4 { margin: 0 0 3px; font-size: 14px; }
  .toggle-card p { margin: 0; font-size: 12.5px; color: var(--muted); }
  .switch { position: relative; width: 44px; height: 24px; flex-shrink: 0; margin-top: 2px; }
  .switch input { opacity: 0; width: 0; height: 0; }
  .slider {
    position: absolute; inset: 0; background: #94a3b8; border-radius: 999px; transition: .2s;
  }
  .slider::before {
    content: ""; position: absolute; left: 3px; top: 3px; width: 18px; height: 18px;
    border-radius: 50%; background: #fff; transition: .2s;
  }
  .switch input:checked + .slider { background: var(--ok); }
  .switch input:checked + .slider::before { transform: translateX(20px); }

  /* Onboarding Wizard (Gentle 5-Step Flow) */
  .wizard-wrap {
    max-width: 860px; margin: 28px auto 60px; padding: 0 18px;
  }
  .wizard-card {
    background: var(--surface); border: 1px solid var(--border); border-radius: 18px;
    padding: 28px 30px; box-shadow: var(--shadow);
  }
  .stepper {
    display: grid; grid-template-columns: repeat(5, 1fr); gap: 8px; margin-bottom: 24px;
  }
  .step-pill {
    text-align: center; padding: 8px 6px; border-radius: 10px; font-size: 12px; font-weight: 600;
    background: var(--surface2); color: var(--muted); border: 1px solid var(--border);
    cursor: pointer; transition: .15s;
  }
  .step-pill.active { background: var(--accent-soft); color: var(--accent); border-color: var(--accent); }
  .step-pill.done { background: var(--ok-soft); color: var(--ok); border-color: rgba(22,163,74,.35); }
  .wiz-title { margin: 0 0 6px; font-size: 22px; }
  .wiz-lead { margin: 0 0 18px; color: var(--muted); font-size: 14px; }
  .wiz-footer {
    display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
    margin-top: 22px; padding-top: 16px; border-top: 1px solid var(--border);
  }
  .cand-card {
    display: flex; align-items: flex-start; gap: 14px;
    background: var(--surface2); border: 1.5px solid var(--border); border-radius: 12px;
    padding: 14px 16px; margin-bottom: 10px; transition: .15s;
  }
  .cand-card.selected { border-color: var(--accent); background: var(--accent-soft); }
  .cand-check { width: 20px; height: 20px; accent-color: var(--accent); margin-top: 3px; cursor: pointer; }
  .cand-body { flex: 1; }
  .label-row { display: flex; gap: 8px; align-items: center; margin-top: 8px; flex-wrap: wrap; }
  .label-row input { flex: 1; min-width: 220px; }

  .tab-pane { display: none; }
  .tab-pane.active { display: block; }
  .hidden { display: none !important; }
  .link-list { display: flex; gap: 8px; flex-wrap: wrap; margin-top: 6px; }
  .toast {
    position: fixed; right: 20px; bottom: 20px; z-index: 99;
    background: var(--code-bg); color: #fff; padding: 11px 16px; border-radius: 10px;
    font-size: 13px; font-weight: 600; box-shadow: 0 10px 28px rgba(0,0,0,.35);
    display: none;
  }
  .toast.show { display: block; }
</style>
</head>
<body>

<header class="topbar">
  <div class="brand">
    <div class="app-icon">KKM</div>
    <div>
      <h1>OpenKKM <span id="ver-pill" class="badge info">v0.2.0</span></h1>
      <small id="top-subtitle">Кассовый и эквайринговый сервер • АТОЛ ФФД 1.2 + INPAS SmartSale</small>
    </div>
  </div>
  <div class="top-actions">
    <button class="btn" onclick="openWizard(1)">✨ Мастер настройки</button>
    <a class="btn primary" href="/swagger" target="_blank">📘 Swagger API</a>
    <button class="btn" id="theme-btn" onclick="toggleTheme()" title="Переключить тему">🌓 Тема</button>
  </div>
</header>

<!-- ===================== ONBOARDING WIZARD (5 GENTLE STEPS) ===================== -->
<div id="wizard-view" class="wizard-wrap hidden">
  <div class="wizard-card">
    <div class="stepper">
      <div class="step-pill" id="sp-1" onclick="goStep(1)">1. Драйверы</div>
      <div class="step-pill" id="sp-2" onclick="goStep(2)">2. Кассы и сеть</div>
      <div class="step-pill" id="sp-3" onclick="goStep(3)">3. Система</div>
      <div class="step-pill" id="sp-4" onclick="goStep(4)">4. Браузеры</div>
      <div class="step-pill" id="sp-5" onclick="goStep(5)">5. Проверка</div>
    </div>

    <!-- STEP 1: DRIVERS -->
    <div id="wstep-1">
      <h2 class="wiz-title">Шаг 1. Проверка драйверов АТОЛ и INPAS</h2>
      <p class="wiz-lead">OpenKKM сам проверил компьютер: какие драйверы уже установлены, какая версия и нужно ли что-то докачать.</p>
      <div id="wiz-drivers-list" class="grid-list">Загрузка диагностики драйверов...</div>
      <div style="margin-top:12px;">
        <button class="btn" onclick="loadWizardDrivers()">🔄 Проверить драйверы снова</button>
      </div>
      <div class="wiz-footer">
        <button class="btn" onclick="closeWizard()">Пропустить и открыть настройки</button>
        <button class="btn primary" onclick="goStep(2)">Далее: поиск касс и терминалов →</button>
      </div>
    </div>

    <!-- STEP 2: DISCOVER & SELECT DEVICES WITH LABELS -->
    <div id="wstep-2" class="hidden">
      <h2 class="wiz-title">Шаг 2. Найденные кассы и терминалы</h2>
      <p class="wiz-lead">
        Мы просканировали USB-порты и локальную сеть. Напротив найденного оборудования уже стоят галочки —
        <b>снимите галочку с лишних сетевых устройств</b> (например, с соседней кассы) и задайте удобные названия (лейблы).
      </p>
      <div style="margin-bottom:12px;display:flex;gap:8px;flex-wrap:wrap;align-items:center;">
        <button class="btn" id="wiz-scan-btn" onclick="scanWizardDevices()">🔍 Искать кассы и терминалы заново</button>
        <span id="wiz-scan-note" class="meta"></span>
      </div>
      <div id="wiz-devices-list">Сканирование оборудования...</div>
      <div class="callout">
        <b>Подсказка:</b> Если не нашёлся банковский терминал INPAS (PAX S300 / Q25), убедитесь, что он подключён к той же сети и на его экране написано <i>«ОЖИДАНИЕ КОМАНДЫ ОТ ККМ»</i>.
      </div>
      <div class="wiz-footer">
        <button class="btn" onclick="goStep(1)">← Назад</button>
        <button class="btn primary" onclick="applyWizardDevicesAndNext()">Сохранить выбранные и продолжить →</button>
      </div>
    </div>

    <!-- STEP 3: AUTOSTART + AUTOUPDATE + TELEMETRY -->
    <div id="wstep-3" class="hidden">
      <h2 class="wiz-title">Шаг 3. Автозагрузка, обновления и диагностика</h2>
      <p class="wiz-lead">Подтвердите комфортные настройки работы OpenKKM. Вы сможете изменить любой пункт позже в окне настроек.</p>

      <label class="toggle-card">
        <div>
          <h4>🚀 Автозапуск при входе в систему (без прав администратора)</h4>
          <p>OpenKKM тихо запустится в системном трее при включении ПК (через HKCU Run / XDG Autostart — пароль администратора не требуется).</p>
        </div>
        <span class="switch"><input type="checkbox" id="wiz-autostart" checked /><span class="slider"></span></span>
      </label>

      <label class="toggle-card">
        <div>
          <h4>🔄 Автоматическая проверка обновлений (с проверкой SHA-256)</h4>
          <p>OpenKKM проверяет свежие релизы на GitHub и безопасно обновляется с проверкой контрольной суммы и откатом при ошибке.</p>
        </div>
        <span class="switch"><input type="checkbox" id="wiz-updater" checked /><span class="slider"></span></span>
      </label>

      <label class="toggle-card">
        <div>
          <h4>📡 Анонимная отправка ошибок (помогает быстро чинить баги)</h4>
          <p>Передаются только обезличенные коды ошибок оборудования. <b>Никаких ИНН, карт, ФИО, телефонов, сумм или товаров</b> — встроенный фильтр вырезает ПДн до отправки.</p>
        </div>
        <span class="switch"><input type="checkbox" id="wiz-telemetry" checked /><span class="slider"></span></span>
      </label>

      <div class="wiz-footer">
        <button class="btn" onclick="goStep(2)">← Назад</button>
        <button class="btn primary" onclick="applyWizardSystemAndNext()">Подтвердить и продолжить →</button>
      </div>
    </div>

    <!-- STEP 4: CHROME / YANDEX / EDGE EXTENSION -->
    <div id="wstep-4" class="hidden">
      <h2 class="wiz-title">Шаг 4. Расширение для браузеров (Chrome, Яндекс, Edge)</h2>
      <p class="wiz-lead">
        Если ваша кассовая программа работает прямо в браузере, настройте расширение OpenKKM в 1 клик (работает без прав администратора).
        Если интеграция идёт напрямую по <code>http://127.0.0.1:5893</code> — этот шаг можно просто пропустить.
      </p>
      <div id="wiz-browsers-box" class="grid-list">Поиск установленных браузеров...</div>
      <div style="margin-top:14px;display:flex;gap:10px;flex-wrap:wrap;">
        <button class="btn primary" onclick="installBrowsersNow(true)">🧩 Подготовить расширение и прописать мост (1 клик)</button>
        <button class="btn" onclick="openExtFolder()">📂 Открыть папку расширения</button>
      </div>
      <div id="wiz-browser-howto" class="callout ok hidden" style="margin-top:12px;">
        <b>Расширение готово!</b> Нажмите ниже на ваш браузер (Chrome / Яндекс Браузер / Edge), включите «Режим разработчика» вверху справа и нажмите <b>«Загрузить распакованное расширение»</b>, выбрав открывшуюся папку <code>openkkm-extension</code>.
      </div>
      <div class="wiz-footer">
        <button class="btn" onclick="goStep(3)">← Назад</button>
        <button class="btn primary" onclick="goStep(5)">Далее: тестовая печать →</button>
      </div>
    </div>

    <!-- STEP 5: READY + PRINT X REPORT -->
    <div id="wstep-5" class="hidden">
      <h2 class="wiz-title">🎉 Всё готово! Давайте напечатаем X-отчёт</h2>
      <p class="wiz-lead">
        OpenKKM настроен и работает в системном трее. Напечатайте контрольный X-отчёт (он <b>не закрывает смену</b> и абсолютно безопасен), чтобы убедиться, что касса отвечает идеально.
      </p>

      <div class="item-card" style="margin-bottom:14px;">
        <div class="item-row">
          <div>
            <div class="item-title">Быстрая проверка кассы</div>
            <div class="meta">Выберите устройство и нажмите «Напечатать X-отчёт»</div>
          </div>
          <select id="wiz-test-device"></select>
        </div>
        <div style="display:flex;gap:10px;flex-wrap:wrap;">
          <button class="btn ok" onclick="runWizardXReport()">🖨 Напечатать X-отчёт</button>
          <button class="btn" onclick="runWizardGetData()">📊 Проверить состояние ККТ (GetDataKKT)</button>
          <a class="btn" href="/swagger" target="_blank">📘 Открыть Swagger (все команды API)</a>
        </div>
        <pre id="wiz-test-out" class="out hidden"></pre>
      </div>

      <div class="wiz-footer">
        <button class="btn" onclick="goStep(4)">← Назад</button>
        <button class="btn primary" onclick="finishWizard()">Завершить и открыть настройки OpenKKM ✓</button>
      </div>
    </div>
  </div>
</div>

<!-- ===================== MAIN SETTINGS WINDOW ===================== -->
<div id="settings-view" class="shell hidden">
  <aside class="sidebar">
    <button class="nav-item active" data-tab="devices" onclick="switchTab('devices', this)">🖨 Устройства</button>
    <button class="nav-item" data-tab="drivers" onclick="switchTab('drivers', this)">🔌 Драйверы АТОЛ / INPAS</button>
    <button class="nav-item" data-tab="browsers" onclick="switchTab('browsers', this)">🌐 Браузер и расширение</button>
    <button class="nav-item" data-tab="system" onclick="switchTab('system', this)">⚙️ Система и обновления</button>
    <button class="nav-item" data-tab="tips" onclick="switchTab('tips', this)">💡 Подсказки и помощь</button>
    <div class="nav-sep"></div>
    <a class="nav-item" href="/swagger" target="_blank" style="text-decoration:none;">📘 Swagger API ↗</a>
    <button class="nav-item" onclick="openWizard(1)">✨ Запустить Мастер</button>
  </aside>

  <section>
    <!-- TAB: DEVICES -->
    <div id="tab-devices" class="tab-pane active">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Подключённые кассы и терминалы</h2>
            <p class="sub">Изолированные акторы + Plug &amp; Play самовосстановление при смене COM-порта или DHCP IP</p>
          </div>
          <div style="display:flex;gap:8px;flex-wrap:wrap;">
            <button class="btn primary" id="btn-discover" onclick="discoverNow()">🔍 Найти оборудование</button>
            <button class="btn" onclick="refreshAll()">↻ Обновить</button>
          </div>
        </div>
        <div id="devices-list" class="grid-list">Загрузка устройств...</div>
      </div>

      <div class="card">
        <div class="card-head">
          <div>
            <h2>Быстрая проверка команды (POST /Execute)</h2>
            <p class="sub">Для подробного описания всех 15+ команд с подсказками откройте <a href="/swagger" target="_blank" style="color:var(--accent);font-weight:600;">Swagger API</a></p>
          </div>
          <div style="display:flex;gap:6px;flex-wrap:wrap;">
            <button class="btn sm" onclick="preset('List')">List</button>
            <button class="btn sm" onclick="preset('XReport')">X-отчёт</button>
            <button class="btn sm" onclick="preset('GetDataKKT')">GetDataKKT</button>
            <button class="btn sm" onclick="preset('PayCard')">Оплата картой</button>
            <button class="btn sm" onclick="preset('Marking')">Код ЧЗ</button>
          </div>
        </div>
        <textarea id="cmd-json" class="code">{
  "Command": "List"
}</textarea>
        <div style="margin-top:10px;display:flex;gap:8px;align-items:center;">
          <button class="btn primary" onclick="execJson()">▶ Выполнить</button>
          <span id="exec-meta" class="meta"></span>
        </div>
        <pre id="cmd-out" class="out hidden"></pre>
      </div>
    </div>

    <!-- TAB: DRIVERS -->
    <div id="tab-drivers" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Драйверы АТОЛ и INPAS — проверка и ссылки</h2>
            <p class="sub">Автоматическая проверка наличия библиотек, точной версии ДТО 10 и USB-COM портов</p>
          </div>
          <button class="btn" onclick="loadDriversPanel()">🔄 Проверить снова</button>
        </div>
        <div id="drivers-panel" class="grid-list">Загрузка...</div>
      </div>
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Обнаруженные USB / COM порты</h2>
            <p class="sub">Автоматическая классификация по USB VID/PID</p>
          </div>
        </div>
        <div id="usb-ports-panel" class="meta">Загрузка...</div>
      </div>
    </div>

    <!-- TAB: BROWSERS -->
    <div id="tab-browsers" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Расширение для Chrome, Яндекс Браузера, Edge и Firefox</h2>
            <p class="sub">Регистрация Native Messaging в HKCU (без прав администратора) + готовое расширение Manifest V3</p>
          </div>
          <div style="display:flex;gap:8px;flex-wrap:wrap;">
            <button class="btn primary" onclick="installBrowsersNow(false)">🧩 Настроить в 1 клик</button>
            <button class="btn" onclick="openExtFolder()">📂 Папка расширения</button>
          </div>
        </div>
        <div id="browsers-panel" class="grid-list">Загрузка...</div>
      </div>
    </div>

    <!-- TAB: SYSTEM -->
    <div id="tab-system" class="tab-pane">
      <div class="card">
        <div class="card-head">
          <div>
            <h2>Системные параметры</h2>
            <p class="sub">Автозапуск без прав администратора, обновления и приватная телеметрия</p>
          </div>
        </div>

        <label class="toggle-card">
          <div>
            <h4>🚀 Автозапуск при входе в систему</h4>
            <p id="sys-autostart-desc">Проверка статуса...</p>
          </div>
          <span class="switch"><input type="checkbox" id="sys-autostart" onchange="toggleAutostart(this.checked)" /><span class="slider"></span></span>
        </label>

        <label class="toggle-card">
          <div>
            <h4>📡 Анонимная отправка ошибок (Opt-Out)</h4>
            <p id="sys-telemetry-desc">Только обезличенные коды ошибок на openkkm.mtkv.ru (без ИНН, карт, ФИО и чеков)</p>
          </div>
          <span class="switch"><input type="checkbox" id="sys-telemetry" onchange="toggleTelemetry(this.checked)" /><span class="slider"></span></span>
        </label>

        <div class="item-card" style="margin-top:12px;">
          <div class="item-row">
            <div>
              <div class="item-title">🔄 Автообновление OpenKKM (GitHub Releases + SHA-256)</div>
              <div id="sys-update-text" class="meta">Проверка статуса обновлений...</div>
            </div>
            <div style="display:flex;gap:8px;flex-wrap:wrap;">
              <button class="btn" onclick="checkUpdates()">Проверить обновления</button>
              <button class="btn ok hidden" id="btn-apply-update" onclick="applyUpdate()">Установить обновление</button>
            </div>
          </div>
        </div>
        <div class="item-card" style="margin-top:12px;">
          <div class="item-row">
            <div>
              <div class="item-title">👨‍💻 О разработчике</div>
              <div class="meta"><b>Денис Матаков</b> — автор OpenKKM • Сайты и связь: <a href="https://mtkv.ru" target="_blank" rel="noopener" style="color:var(--accent)">mtkv.ru</a> • <a href="https://dmtkv.ru" target="_blank" rel="noopener" style="color:var(--accent)">dmtkv.ru</a></div>
            </div>
            <div style="display:flex;gap:8px;flex-wrap:wrap;">
              <a class="btn sm" href="https://mtkv.ru" target="_blank" rel="noopener">mtkv.ru</a>
              <a class="btn sm" href="https://dmtkv.ru" target="_blank" rel="noopener">dmtkv.ru</a>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- TAB: TIPS -->
    <div id="tab-tips" class="tab-pane">
      <div class="card">
        <h2>Рекомендации и подсказки по оборудованию</h2>
        <div class="callout ok">
          <b>АТОЛ 55Ф / 22Ф / 30Ф / 77Ф (Платформа 5.0):</b> лучше всего работает по USB с установленным <b>ДТО 10 (x64)</b> — OpenKKM подключается через <code>USB Auto</code> без привязки к номеру COM-порта. Если порт занят другой программой — закройте старый кассовый софт и нажмите «Найти оборудование».
        </div>
        <div class="callout">
          <b>INPAS SmartSale (PAX S300 / PAX Q25 / Verifone):</b> для Ethernet-терминалов никаких сторонних драйверов ставить не нужно! Убедитесь, что терминал в той же локальной сети и на его экране написано <i>«ОЖИДАНИЕ КОМАНДЫ ОТ ККМ»</i>. При смене IP по DHCP OpenKKM сам найдёт терминал по MAC-адресу <code>C8:40:52</code>.
        </div>
        <div class="callout warn">
          <b>Двойные чеки и сбои сети:</b> всегда передавайте уникальный UUID в <code>IdCommand</code>. Если кассовая программа отправила чек повторно — OpenKKM вернёт сохранённый ответ (<code>Status = 5 / AlreadyDone</code>) без повторного пробития!
        </div>
        <div class="callout">
          <b>Иконка в системном трее:</b> правый клик по значку OpenKKM возле часов Windows открывает быстрое меню (Настройки, Мастер, Swagger, X-отчёт, Поиск оборудования, Выход). Левый клик мгновенно открывает это окно.
        </div>
        <div class="item-card" style="margin-top:14px;">
          <div class="item-row">
            <div>
              <div class="item-title">👨‍💻 Разработчик и контакты</div>
              <div class="meta"><b>Денис Матаков</b> • Обратная связь, внедрение, поддержка и индивидуальные доработки</div>
            </div>
            <div style="display:flex;gap:8px;flex-wrap:wrap;">
              <a class="btn sm primary" href="https://mtkv.ru" target="_blank" rel="noopener">🌐 mtkv.ru</a>
              <a class="btn sm" href="https://dmtkv.ru" target="_blank" rel="noopener">👤 dmtkv.ru</a>
              <a class="btn sm" href="https://github.com/matacoder/openkkm" target="_blank" rel="noopener">GitHub</a>
            </div>
          </div>
        </div>
      </div>
    </div>
  </section>
</div>

<div id="toast" class="toast"></div>
<footer style="text-align:center;color:var(--muted);font-size:12.5px;padding:12px 16px 26px;">
  OpenKKM • Разработчик: <b>Денис Матаков</b> •
  <a href="https://mtkv.ru" target="_blank" rel="noopener" style="color:var(--accent);text-decoration:none;">mtkv.ru</a> •
  <a href="https://dmtkv.ru" target="_blank" rel="noopener" style="color:var(--accent);text-decoration:none;">dmtkv.ru</a>
</footer>

<script>
let wizardStep = 1;
let wizardCandidates = [];
let currentDevices = [];
let currentPort = location.port || "5893";

function initTheme() {
  const saved = localStorage.getItem("openkkm_theme");
  const prefersDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
  const theme = saved || (prefersDark ? "dark" : "light");
  document.documentElement.setAttribute("data-theme", theme);
}
function toggleTheme() {
  const cur = document.documentElement.getAttribute("data-theme") || "light";
  const next = cur === "dark" ? "light" : "dark";
  document.documentElement.setAttribute("data-theme", next);
  localStorage.setItem("openkkm_theme", next);
}

function toast(msg) {
  const el = document.getElementById("toast");
  el.textContent = msg;
  el.classList.add("show");
  setTimeout(() => el.classList.remove("show"), 3200);
}

function esc(s) {
  return String(s == null ? "" : s)
    .replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}

function switchTab(id, btn) {
  document.querySelectorAll(".tab-pane").forEach(p => p.classList.remove("active"));
  document.querySelectorAll(".nav-item").forEach(n => n.classList.remove("active"));
  const pane = document.getElementById("tab-" + id);
  if (pane) pane.classList.add("active");
  if (btn) btn.classList.add("active");
  if (id === "drivers") loadDriversPanel();
  if (id === "browsers") loadBrowsersPanel();
  if (id === "system") loadSystemPanel();
}

/* ==================== WIZARD LOGIC ==================== */
function openWizard(step = 1) {
  document.getElementById("settings-view").classList.add("hidden");
  document.getElementById("wizard-view").classList.remove("hidden");
  goStep(step);
}
function closeWizard() {
  document.getElementById("wizard-view").classList.add("hidden");
  document.getElementById("settings-view").classList.remove("hidden");
  refreshAll();
}
function goStep(step) {
  wizardStep = step;
  for (let i = 1; i <= 5; i++) {
    document.getElementById("wstep-" + i).classList.toggle("hidden", i !== step);
    const pill = document.getElementById("sp-" + i);
    pill.classList.remove("active", "done");
    if (i < step) pill.classList.add("done");
    if (i === step) pill.classList.add("active");
  }
  if (step === 1) loadWizardDrivers();
  if (step === 2) scanWizardDevices();
  if (step === 4) loadWizardBrowsers();
  if (step === 5) loadWizardTestDevices();
}

function renderDriversHtml(report) {
  return (report.drivers || []).map(d => {
    const cls = d.status === "ok" ? "ok" : (d.status === "warn" ? "warn" : "err");
    const badgeText = d.installed
      ? ("Установлен ✓" + (d.version ? " • " + d.version : ""))
      : (d.id === "atol_dto10" && d.status === "warn"
          ? "Нужна x64 версия"
          : (d.status === "warn" ? (d.version || "Не подключено") : "Не установлен"));
    const linksHtml = (d.links || []).map(l =>
      `<a class="btn sm" href="${esc(l.url)}" target="_blank" rel="noopener">⬇ ${esc(l.label)}</a>`
    ).join("");
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">${esc(d.name)}</div>
          <span class="badge ${cls}">${esc(badgeText)}</span>
        </div>
        <div class="meta">${esc(d.summary)}</div>
        ${d.path ? `<div class="meta">Путь: <code>${esc(d.path)}</code></div>` : ""}
        <div class="callout ${d.installed ? "ok" : "warn"}" style="margin:2px 0;">
          <b>Рекомендация:</b> ${esc(d.recommendation)}
        </div>
        ${linksHtml ? `<div class="link-list">${linksHtml}</div>` : ""}
      </div>`;
  }).join("");
}

async function loadWizardDrivers() {
  const el = document.getElementById("wiz-drivers-list");
  el.innerHTML = "Проверка установленных драйверов...";
  const r = await fetch("/api/drivers");
  const data = await r.json();
  el.innerHTML = renderDriversHtml(data);
}

async function scanWizardDevices() {
  const listEl = document.getElementById("wiz-devices-list");
  const btn = document.getElementById("wiz-scan-btn");
  const note = document.getElementById("wiz-scan-note");
  btn.disabled = true;
  note.textContent = "Сканируем USB, COM и локальную сеть...";
  listEl.innerHTML = `<div class="item-card">Поиск подключённых касс АТОЛ и терминалов INPAS (обычно 2–4 сек)...</div>`;
  try {
    const r = await fetch("/api/wizard/scan", { method: "POST" });
    const data = await r.json();
    wizardCandidates = data.candidates || [];
    note.textContent = `Найдено устройств: ${wizardCandidates.length}`;
    renderWizardCandidates();
  } catch (e) {
    listEl.innerHTML = `<div class="callout warn">Не удалось выполнить сканирование: ${esc(e)}</div>`;
  } finally {
    btn.disabled = false;
  }
}

function renderWizardCandidates() {
  const el = document.getElementById("wiz-devices-list");
  if (!wizardCandidates.length) {
    el.innerHTML = `<div class="callout warn">Реальное оборудование пока не обнаружено. Вы можете подключить кассу позже (Plug &amp; Play подхватит её автоматически) или продолжить с эмуляторами для тестирования.</div>`;
    return;
  }
  el.innerHTML = wizardCandidates.map((c, idx) => {
    const isNet = c.is_network;
    const tag = isNet ? `<span class="badge info">Сеть (LAN)</span>` : (c.is_emulator ? `<span class="badge warn">Эмулятор</span>` : `<span class="badge ok">USB / COM</span>`);
    return `
      <div class="cand-card ${c.selected ? "selected" : ""}" id="cand-wrap-${idx}">
        <input class="cand-check" type="checkbox" ${c.selected ? "checked" : ""} onchange="toggleCand(${idx}, this.checked)" />
        <div class="cand-body">
          <div class="item-row">
            <div class="item-title">
              <span>${esc(c.kind_label)}</span>
              ${tag}
              <span class="meta">Слот №${c.num_device}</span>
            </div>
            <span class="meta">${esc(c.transport_summary)}</span>
          </div>
          <div class="meta" style="margin-top:4px;">${esc(c.details)}</div>
          <div class="label-row">
            <span class="meta">Лейбл (название):</span>
            <input type="text" value="${esc(c.label)}" oninput="wizardCandidates[${idx}].label = this.value" placeholder="Например: Касса 1 (Зал)" />
          </div>
        </div>
      </div>`;
  }).join("");
}

function toggleCand(idx, checked) {
  wizardCandidates[idx].selected = checked;
  document.getElementById("cand-wrap-" + idx).classList.toggle("selected", checked);
}

async function applyWizardDevicesAndNext() {
  const selected = wizardCandidates.filter(c => c.selected);
  const r = await fetch("/api/wizard/apply-devices", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ devices: selected })
  });
  const data = await r.json();
  if (!data.ok) {
    toast("Ошибка сохранения устройств: " + (data.error || ""));
    return;
  }
  toast(`Подключено устройств: ${selected.length}`);
  goStep(3);
}

async function applyWizardSystemAndNext() {
  const payload = {
    auto_start: document.getElementById("wiz-autostart").checked,
    updater_enabled: document.getElementById("wiz-updater").checked,
    telemetry_enabled: document.getElementById("wiz-telemetry").checked
  };
  await fetch("/api/wizard/apply-system", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload)
  });
  toast("Системные настройки применены");
  goStep(4);
}

function renderBrowsersHtml(st) {
  const list = (st.browsers || []).map(b => {
    const status = !b.installed
      ? `<span class="badge">Не найден</span>`
      : (b.host_registered ? `<span class="badge ok">Мост настроен ✓</span>` : `<span class="badge warn">Готов к настройке</span>`);
    const openBtn = b.installed
      ? `<button class="btn sm" onclick="openBrowserExt('${esc(b.id)}')">Открыть ${esc(b.extensions_url)}</button>`
      : "";
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">${esc(b.name)}</div>
          <div style="display:flex;gap:8px;align-items:center;">${status}${openBtn}</div>
        </div>
        <div class="meta">${b.installed ? esc(b.exe_path || "") : "Браузер не установлен на этом ПК"}</div>
      </div>`;
  }).join("");
  const extInfo = st.extension_ready
    ? `<div class="callout ok">Папка расширения Manifest V3 готова: <code>${esc(st.extension_dir)}</code></div>`
    : `<div class="callout">Нажмите «Подготовить расширение и прописать мост», чтобы создать расширение и прописать Native Host в HKCU без прав администратора.</div>`;
  return extInfo + list;
}

async function loadWizardBrowsers() {
  const r = await fetch("/api/browsers");
  const st = await r.json();
  document.getElementById("wiz-browsers-box").innerHTML = renderBrowsersHtml(st);
  document.getElementById("wiz-browser-howto").classList.toggle("hidden", !st.extension_ready);
}

async function installBrowsersNow(inWizard) {
  const r = await fetch("/api/browsers/install", { method: "POST" });
  const data = await r.json();
  if (!data.ok) {
    toast("Ошибка: " + (data.error || ""));
    return;
  }
  toast("Расширение и мост браузеров настроены (без прав админа)!");
  if (inWizard) {
    document.getElementById("wiz-browsers-box").innerHTML = renderBrowsersHtml(data.status);
    document.getElementById("wiz-browser-howto").classList.remove("hidden");
  } else {
    document.getElementById("browsers-panel").innerHTML = renderBrowsersHtml(data.status);
  }
}

async function openExtFolder() {
  const r = await fetch("/api/browsers/open-folder", { method: "POST" });
  const data = await r.json();
  if (!data.ok) toast(data.error || "Сначала нажмите «Настроить в 1 клик»");
}

async function openBrowserExt(id) {
  await fetch("/api/browsers/open-page/" + encodeURIComponent(id), { method: "POST" });
  toast("Открыта страница расширений браузера");
}

async function loadWizardTestDevices() {
  const r = await fetch("/api/devices");
  const data = await r.json();
  const sel = document.getElementById("wiz-test-device");
  const list = data.configs || [];
  sel.innerHTML = list.map(d => `<option value="${d.num_device}">№${d.num_device} — ${esc(d.name)}</option>`).join("")
    || `<option value="1">Устройство №1</option>`;
}

async function runWizardXReport() {
  const num = Number(document.getElementById("wiz-test-device").value || 1);
  const out = document.getElementById("wiz-test-out");
  out.classList.remove("hidden");
  out.textContent = "Отправка команды XReport (печать X-отчёта)...";
  const r = await fetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ Command: "XReport", NumDevice: num, IdCommand: "wiz-x-" + Date.now() })
  });
  const data = await r.json();
  out.textContent = JSON.stringify(data, null, 2);
  if (data.Status === 0) toast("X-отчёт успешно выполнен! ✓");
  else toast("Касса вернула ответ: " + (data.Error || "проверьте лог"));
}

async function runWizardGetData() {
  const num = Number(document.getElementById("wiz-test-device").value || 1);
  const out = document.getElementById("wiz-test-out");
  out.classList.remove("hidden");
  out.textContent = "Запрос GetDataKKT...";
  const r = await fetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ Command: "GetDataKKT", NumDevice: num })
  });
  const data = await r.json();
  out.textContent = JSON.stringify(data, null, 2);
}

async function finishWizard() {
  await fetch("/api/wizard/complete", { method: "POST" });
  toast("Первичная настройка завершена!");
  if (location.pathname === "/setup") history.replaceState(null, "", "/");
  closeWizard();
}

/* ==================== MAIN SETTINGS LOGIC ==================== */
async function refreshAll() {
  const r = await fetch("/api/devices");
  const data = await r.json();
  currentDevices = data.configs || [];
  const snaps = data.snapshots || [];
  const listEl = document.getElementById("devices-list");

  if (!currentDevices.length) {
    listEl.innerHTML = `<div class="callout warn">Нет подключённых устройств. Нажмите «Найти оборудование» или запустите «Мастер настройки».</div>`;
    return;
  }

  listEl.innerHTML = currentDevices.map(cfg => {
    const snap = snaps.find(s => s.num_device === cfg.num_device);
    const health = snap ? snap.health : "Offline";
    const hCls = health === "Online" ? "ok" : (health === "Degraded" ? "warn" : "err");
    const tr = cfg.transport ? JSON.stringify(cfg.transport) : "";
    const isFiscal = cfg.kind === "Atol5" || cfg.kind === "KktEmulator";
    return `
      <div class="item-card">
        <div class="item-row">
          <div class="item-title">
            <span class="badge info">№${cfg.num_device}</span>
            <input type="text" value="${esc(cfg.name)}" id="dev-name-${cfg.num_device}" style="font-weight:700;min-width:240px;" />
            <button class="btn sm" onclick="renameDevice(${cfg.num_device})">💾 Лейбл</button>
          </div>
          <span class="badge ${hCls}">${esc(health)}</span>
        </div>
        <div class="meta">Тип: <code>${esc(cfg.kind)}</code> • Транспорт: <code>${esc(tr)}</code>${snap && snap.last_error ? ` • <span style="color:var(--err)">${esc(snap.last_error)}</span>` : ""}</div>
        <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center;">
          ${isFiscal ? `<button class="btn sm ok" onclick="quickX(${cfg.num_device})">🖨 X-отчёт</button>` : ""}
          <button class="btn sm" onclick="quickGetData(${cfg.num_device})">📊 Статус</button>
          <button class="btn sm danger" onclick="removeDevice(${cfg.num_device})">Удалить</button>
        </div>
      </div>`;
  }).join("");
}

async function renameDevice(num) {
  const cfg = currentDevices.find(d => d.num_device === num);
  if (!cfg) return;
  const name = document.getElementById("dev-name-" + num).value.trim();
  if (!name) return;
  cfg.name = name;
  await fetch("/api/devices", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(cfg)
  });
  toast("Название устройства сохранено");
  refreshAll();
}

async function removeDevice(num) {
  await fetch("/api/devices/" + num, { method: "DELETE" });
  toast("Устройство №" + num + " удалено");
  refreshAll();
}

async function quickX(num) {
  const r = await fetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ Command: "XReport", NumDevice: num, IdCommand: "ui-x-" + Date.now() })
  });
  const data = await r.json();
  document.getElementById("cmd-out").classList.remove("hidden");
  document.getElementById("cmd-out").textContent = JSON.stringify(data, null, 2);
  toast(data.Status === 0 ? "X-отчёт напечатан ✓" : ("Ошибка: " + data.Error));
}

async function quickGetData(num) {
  const r = await fetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ Command: "GetDataKKT", NumDevice: num })
  });
  const data = await r.json();
  document.getElementById("cmd-out").classList.remove("hidden");
  document.getElementById("cmd-out").textContent = JSON.stringify(data, null, 2);
}

async function discoverNow() {
  const btn = document.getElementById("btn-discover");
  btn.disabled = true;
  try {
    const r = await fetch("/api/discover", { method: "POST" });
    const data = await r.json();
    toast("Plug & Play завершён. Найдено: " + (data.discovered || []).length);
    refreshAll();
  } finally {
    btn.disabled = false;
  }
}

async function loadDriversPanel() {
  const r = await fetch("/api/drivers");
  const data = await r.json();
  document.getElementById("drivers-panel").innerHTML = renderDriversHtml(data);
  const ports = data.usb_ports || [];
  document.getElementById("usb-ports-panel").innerHTML = ports.length
    ? ports.map(p => `• <code>${esc(p.port_name)}</code> — ${esc(p.vendor_guess)} ${p.vid ? `(VID ${esc(p.vid)} PID ${esc(p.pid || "")})` : ""} ${p.product ? esc(p.product) : ""}`).join("<br>")
    : "Активные USB-COM порты сейчас не обнаружены.";
}

async function loadBrowsersPanel() {
  const r = await fetch("/api/browsers");
  const st = await r.json();
  document.getElementById("browsers-panel").innerHTML = renderBrowsersHtml(st);
}

async function loadSystemPanel() {
  const [asR, telR, updR] = await Promise.all([
    fetch("/api/autostart"),
    fetch("/api/telemetry"),
    fetch("/api/update/status")
  ]);
  const asD = await asR.json();
  const telD = await telR.json();
  const updD = await updR.json();
  document.getElementById("sys-autostart").checked = !!asD.enabled;
  document.getElementById("sys-autostart-desc").textContent = (asD.enabled ? "Включён: " : "Отключён • ") + (asD.method || "");
  document.getElementById("sys-telemetry").checked = !!telD.enabled;
  document.getElementById("sys-telemetry-desc").textContent = telD.enabled
    ? `Включена (отправка обезличенных ошибок на ${telD.endpoint})`
    : "Отключена пользователем";
  renderUpdateStatus(updD);
}

function renderUpdateStatus(st) {
  const txt = document.getElementById("sys-update-text");
  const btn = document.getElementById("btn-apply-update");
  if (st.update_available && st.latest_version) {
    txt.textContent = `Доступна новая версия v${st.latest_version} (текущая v${st.current_version})`;
    btn.classList.remove("hidden");
  } else {
    txt.textContent = `Установлена актуальная версия v${st.current_version}` + (st.last_error ? ` (${st.last_error})` : "");
    btn.classList.add("hidden");
  }
}

async function toggleAutostart(enabled) {
  await fetch("/api/autostart", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ enabled })
  });
  toast(enabled ? "Автозапуск включён (без прав админа)" : "Автозапуск отключён");
  loadSystemPanel();
}

async function toggleTelemetry(enabled) {
  await fetch("/api/telemetry", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ enabled })
  });
  toast(enabled ? "Анонимная диагностика включена" : "Анонимная диагностика отключена");
  loadSystemPanel();
}

async function checkUpdates() {
  const r = await fetch("/api/update/check", { method: "POST" });
  renderUpdateStatus(await r.json());
  toast("Проверка обновлений завершена");
}

async function applyUpdate() {
  const r = await fetch("/api/update/apply", { method: "POST" });
  const data = await r.json();
  toast(data.ok ? (data.message || "Обновление установлено!") : ("Ошибка: " + data.error));
}

function preset(name) {
  const map = {
    List: { Command: "List" },
    XReport: { Command: "XReport", NumDevice: 1, IdCommand: "x-" + Date.now() },
    GetDataKKT: { Command: "GetDataKKT", NumDevice: 1 },
    PayCard: { Command: "PayByPaymentCard", NumDevice: 2, Amount: 250.00, IdCommand: "pay-" + Date.now() },
    Marking: { Command: "GetGoodCodeData", BarCode: "010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=" }
  };
  document.getElementById("cmd-json").value = JSON.stringify(map[name] || { Command: "List" }, null, 2);
}

async function execJson() {
  const out = document.getElementById("cmd-out");
  const meta = document.getElementById("exec-meta");
  out.classList.remove("hidden");
  out.textContent = "Выполнение...";
  const t0 = performance.now();
  const r = await fetch("/Execute", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: document.getElementById("cmd-json").value
  });
  const ms = Math.round(performance.now() - t0);
  const data = await r.json();
  meta.textContent = `HTTP ${r.status} • ${ms} мс`;
  out.textContent = JSON.stringify(data, null, 2);
}

async function bootstrap() {
  initTheme();
  try {
    const r = await fetch("/api/wizard/status");
    const st = await r.json();
    if (st.version) document.getElementById("ver-pill").textContent = "v" + st.version;
    if (st.port) currentPort = st.port;
    const forceSetup = location.pathname === "/setup";
    if (forceSetup || !st.onboarding_completed) {
      openWizard(1);
    } else {
      document.getElementById("settings-view").classList.remove("hidden");
      refreshAll();
      if (location.hash === "#drivers") {
        const b = document.querySelector('[data-tab="drivers"]');
        if (b) switchTab("drivers", b);
      }
    }
  } catch {
    document.getElementById("settings-view").classList.remove("hidden");
    refreshAll();
  }
}
bootstrap();
</script>
</body>
</html>
"##;
