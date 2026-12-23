/// Встроенная легковесная панель управления OpenKKM (без внешних зависимостей).
pub const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>OpenKKM — Панель управления кассовым сервером</title>
  <style>
    :root { --bg:#0b1120; --card:#131c31; --card2:#0f172a; --border:#25324b; --text:#e2e8f0; --muted:#94a3b8; --accent:#38bdf8; --ok:#22c55e; --err:#ef4444; --warn:#f59e0b; }
    * { box-sizing: border-box; }
    body { margin:0; font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif; background:var(--bg); color:var(--text); }
    header { padding:16px 28px; border-bottom:1px solid var(--border); display:flex; align-items:center; justify-content:space-between; background:#070c18; }
    header h1 { margin:0; font-size:19px; display:flex; align-items:center; gap:10px; letter-spacing:.01em; }
    .badge { font-size:12px; padding:3px 9px; border-radius:999px; font-weight:600; display:inline-block; }
    .ok { background:rgba(34,197,94,.18); color:var(--ok); border:1px solid rgba(34,197,94,.35); }
    .err { background:rgba(239,68,68,.18); color:var(--err); border:1px solid rgba(239,68,68,.35); }
    .warn { background:rgba(245,158,11,.18); color:var(--warn); border:1px solid rgba(245,158,11,.35); }
    .info { background:rgba(56,189,248,.16); color:var(--accent); border:1px solid rgba(56,189,248,.35); }
    main { max-width:1320px; margin:22px auto; padding:0 22px 40px; display:grid; grid-template-columns:1fr 1fr; gap:20px; }
    @media (max-width: 960px) { main { grid-template-columns: 1fr; } }
    .card { background:var(--card); border:1px solid var(--border); border-radius:12px; padding:18px 20px; box-shadow:0 8px 24px rgba(0,0,0,.22); }
    .card h2 { margin:0 0 14px; font-size:14px; color:var(--accent); text-transform:uppercase; letter-spacing:.05em; display:flex; align-items:center; justify-content:space-between; }
    table { width:100%; border-collapse:collapse; font-size:13px; }
    th, td { text-align:left; padding:9px 8px; border-bottom:1px solid var(--border); vertical-align:middle; }
    th { color:var(--muted); font-weight:600; font-size:12px; text-transform:uppercase; }
    button { background:#0284c7; color:#fff; border:none; padding:8px 13px; border-radius:7px; cursor:pointer; font-size:13px; font-weight:500; transition:background .15s; }
    button:hover { background:#0369a1; }
    button.sec { background:#27344e; }
    button.sec:hover { background:#354666; }
    button.okbtn { background:#15803d; }
    button.okbtn:hover { background:#166534; }
    button.danger { background:#b91c1c; }
    .row { display:flex; gap:8px; flex-wrap:wrap; margin-bottom:12px; align-items:center; }
    input, select, textarea { background:var(--card2); color:var(--text); border:1px solid var(--border); border-radius:7px; padding:8px 10px; font-size:13px; }
    textarea { width:100%; min-height:175px; font-family: ui-monospace, Consolas, monospace; font-size:12px; line-height:1.45; }
    pre { background:#070c18; border:1px solid var(--border); border-radius:8px; padding:12px 14px; overflow:auto; max-height:310px; font-size:12px; margin:0; line-height:1.45; }
    .full { grid-column: 1 / -1; }
    .note { font-size:12px; color:var(--muted); line-height:1.5; margin-top:6px; }
    label.toggle { display:flex; align-items:center; gap:10px; cursor:pointer; font-size:13px; padding:10px 12px; background:var(--card2); border:1px solid var(--border); border-radius:8px; }
    label.toggle input { width:17px; height:17px; accent-color:#38bdf8; }
    .statgrid { display:grid; grid-template-columns:repeat(3,1fr); gap:10px; margin-bottom:12px; }
    .stat { background:var(--card2); border:1px solid var(--border); border-radius:8px; padding:10px 12px; }
    .stat .k { font-size:11px; color:var(--muted); text-transform:uppercase; }
    .stat .v { font-size:16px; font-weight:700; margin-top:4px; }
  </style>
</head>
<body>
  <header>
    <h1>OpenKKM <span class="badge ok">Rust Engine</span> <span class="badge info">Plug &amp; Play</span></h1>
    <div id="srvInfo" style="font-size:13px;color:var(--muted)">Загрузка...</div>
  </header>
  <main>
    <section class="card full">
      <h2>
        <span>Подключённое оборудование (Per-Device Actors)</span>
        <span id="portsLabel" style="font-size:12px;color:var(--muted);text-transform:none;font-weight:400"></span>
      </h2>
      <div class="row">
        <button class="okbtn" onclick="discoverNow()">Найти оборудование (Plug &amp; Play USB + LAN)</button>
        <button class="sec" onclick="refreshAll()">Обновить статус</button>
        <button class="sec" onclick="quickCmd('List', 0)">Запрос List</button>
        <button class="sec" onclick="quickCmd('GetServerData', 0)">Статус сервера</button>
      </div>
      <table>
        <thead>
          <tr><th>№</th><th>Устройство</th><th>Категория / Драйвер</th><th>Интерфейс</th><th>Статус</th><th>Команд / Ошибок</th><th>Действия</th></tr>
        </thead>
        <tbody id="devBody"></tbody>
      </table>
    </section>

    <section class="card">
      <h2>Ручное добавление устройства (АТОЛ 5.x / INPAS)</h2>
      <div class="row">
        <input id="fNum" type="number" min="1" value="3" style="width:72px" title="Номер устройства" />
        <input id="fName" value="АТОЛ 55Ф" style="flex:1" placeholder="Название устройства" />
        <select id="fKind">
          <option value="Atol5">АТОЛ 5.x (ККТ ФФД 1.2)</option>
          <option value="InpasSmartSale">INPAS SmartSale (PAX S300/Q25)</option>
          <option value="KktEmulator">Эмулятор ККТ</option>
          <option value="GateEmulator">Эмулятор Эквайринга</option>
        </select>
      </div>
      <div class="row">
        <select id="fTrType" onchange="toggleTrFields()">
          <option value="usbauto">USB (Автопоиск АТОЛ)</option>
          <option value="serial">COM / USB-Serial</option>
          <option value="tcp">TCP / Ethernet</option>
          <option value="virtual">Virtual (Эмулятор)</option>
        </select>
        <input id="fPort" value="COM3" style="width:130px;display:none" placeholder="COM3 или /dev/ttyACM0" />
        <input id="fBaud" type="number" value="115200" style="width:100px;display:none" placeholder="Скорость" />
        <input id="fHost" value="192.168.1.50" style="width:140px;display:none" placeholder="IP адрес" />
        <input id="fTcpPort" type="number" value="5555" style="width:90px;display:none" placeholder="Порт" />
      </div>
      <div class="row">
        <input id="fTid" value="00000001" style="width:150px" placeholder="INPAS TerminalID" />
        <button onclick="saveDevice()">Сохранить устройство</button>
      </div>
      <p class="note">
        При включённом Plug &amp; Play OpenKKM сам находит АТОЛ по USB и терминалы INPAS PAX по USB/LAN и автоматически восстанавливает связь при смене COM-порта или IP-адреса.
      </p>
    </section>

    <section class="card">
      <h2>Наблюдаемость и Автообновление</h2>
      <div class="statgrid">
        <div class="stat"><div class="k">Текущая версия</div><div class="v" id="updCur">...</div></div>
        <div class="stat"><div class="k">Последний релиз</div><div class="v" id="updLatest">—</div></div>
        <div class="stat"><div class="k">Телеметрия</div><div class="v" id="telBadge">...</div></div>
      </div>
      <div class="row">
        <button onclick="checkUpdate()">Проверить обновления</button>
        <button class="okbtn" id="btnApplyUpd" style="display:none" onclick="applyUpdate()">Установить обновление</button>
      </div>
      <label class="toggle">
        <input type="checkbox" id="chkTelemetry" onchange="toggleTelemetry()" />
        <span>Отправлять анонимные отчёты об ошибках (без ИНН, ФИО, карт и чеков)</span>
      </label>
      <label class="toggle" style="margin-top:8px">
        <input type="checkbox" id="chkAutostart" onchange="toggleAutostart()" />
        <span>Автозапуск при входе в систему (работает без прав администратора)</span>
      </label>
      <p class="note" id="telNote">
        Сервер наблюдаемости: ... — все персональные данные, ИНН, номера карт и ФН автоматически вырезаются до отправки. Вы можете отключить отправку в любой момент.
      </p>
    </section>

    <section class="card full">
      <h2>Консоль проверки POST /Execute (JSON API)</h2>
      <div class="row">
        <button class="sec" onclick="loadSample('check')">Тест: Чек ФФД 1.2 + Маркировка</button>
        <button class="sec" onclick="loadSample('inpas')">Тест: Оплата картой INPAS</button>
        <button class="sec" onclick="loadSample('mark')">Тест: Разбор КМ (Честный ЗНАК)</button>
        <button class="sec" onclick="loadSample('xreport')">Тест: X-отчёт</button>
        <button onclick="sendCustom()">Выполнить команду</button>
      </div>
      <div style="display:grid;grid-template-columns:1fr 1fr;gap:14px">
        <textarea id="jsonIn"></textarea>
        <pre id="jsonOut">{}</pre>
      </div>
    </section>
  </main>
<script>
const guid = () => crypto.randomUUID ? crypto.randomUUID() : Math.random().toString(16).slice(2) + Date.now();
function toggleTrFields() {
  const t = document.getElementById('fTrType').value;
  document.getElementById('fPort').style.display = t === 'serial' ? '' : 'none';
  document.getElementById('fBaud').style.display = t === 'serial' ? '' : 'none';
  document.getElementById('fHost').style.display = t === 'tcp' ? '' : 'none';
  document.getElementById('fTcpPort').style.display = t === 'tcp' ? '' : 'none';
}
async function execApi(payload) {
  const res = await fetch('/Execute', { method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(payload) });
  const data = await res.json();
  document.getElementById('jsonOut').textContent = JSON.stringify(data, null, 2);
  return data;
}
async function discoverNow() {
  document.getElementById('jsonOut').textContent = 'Сканирование USB/COM и локальной сети (АТОЛ / INPAS PAX)...';
  const res = await fetch('/api/discover', { method:'POST' }).then(r=>r.json());
  document.getElementById('jsonOut').textContent = JSON.stringify(res, null, 2);
  refreshAll();
}
async function quickCmd(cmd, num) {
  await execApi({ Command: cmd, NumDevice: num, IdCommand: guid() });
  refreshAll();
}
async function refreshAll() {
  const [h, p, tel, upd, auto] = await Promise.all([
    fetch('/health').then(r=>r.json()),
    fetch('/api/ports').then(r=>r.json()),
    fetch('/api/telemetry').then(r=>r.json()),
    fetch('/api/update/status').then(r=>r.json()),
    fetch('/api/autostart').then(r=>r.json())
  ]);
  document.getElementById('srvInfo').textContent = `${h.server} v${h.version} • Порт 5893 • Устройств: ${h.devices.length}`;
  document.getElementById('portsLabel').textContent = 'Доступные COM-порты: ' + (p.ports.length ? p.ports.join(', ') : 'нет');
  document.getElementById('updCur').textContent = 'v' + upd.current_version;
  document.getElementById('updLatest').textContent = upd.latest_version || 'актуальна';
  document.getElementById('btnApplyUpd').style.display = upd.update_available ? '' : 'none';
  document.getElementById('chkTelemetry').checked = !!tel.enabled;
  document.getElementById('chkAutostart').checked = !!auto.enabled;
  document.getElementById('telBadge').textContent = tel.enabled ? 'Включена' : 'Отключена';
  document.getElementById('telNote').textContent = `Эндпоинт: ${tel.endpoint} • Анонимный ID: ${tel.instance_id.slice(0,8)}… — ИНН, ФИО, номера карт и чеки никогда не отправляются.`;

  const tb = document.getElementById('devBody');
  tb.innerHTML = '';
  for (const d of h.devices) {
    const cls = d.health === 'Online' ? 'ok' : (d.health === 'Degraded' ? 'warn' : 'err');
    const tr = document.createElement('tr');
    tr.innerHTML = `
      <td><b>${d.num_device}</b></td>
      <td><b>${d.name}</b><br><span style="font-size:11px;color:var(--muted)">${d.last_error||d.unit_info.KktNumber||'Готово к работе'}</span></td>
      <td>${d.unit_info.TypeDevice}<br><span style="font-size:11px;color:var(--muted)">${d.unit_info.IdTypeDevice}</span></td>
      <td>${d.unit_info.IP ? d.unit_info.IP + ':' : ''}${d.unit_info.Port}</td>
      <td><span class="badge ${cls}">${d.health}</span></td>
      <td>${d.total_commands} / ${d.failed_commands}</td>
      <td>
        <button class="sec" onclick="quickCmd('DeviceTest', ${d.num_device})">Тест</button>
        <button class="danger" onclick="delDevice(${d.num_device})">Удалить</button>
      </td>`;
    tb.appendChild(tr);
  }
}
async function toggleTelemetry() {
  const enabled = document.getElementById('chkTelemetry').checked;
  const res = await fetch('/api/telemetry', { method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({ enabled }) }).then(r=>r.json());
  document.getElementById('jsonOut').textContent = JSON.stringify(res, null, 2);
  refreshAll();
}
async function toggleAutostart() {
  const enabled = document.getElementById('chkAutostart').checked;
  const res = await fetch('/api/autostart', { method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({ enabled }) }).then(r=>r.json());
  document.getElementById('jsonOut').textContent = JSON.stringify(res, null, 2);
  refreshAll();
}
async function checkUpdate() {
  document.getElementById('jsonOut').textContent = 'Проверка новых релизов на GitHub...';
  const res = await fetch('/api/update/check', { method:'POST' }).then(r=>r.json());
  document.getElementById('jsonOut').textContent = JSON.stringify(res, null, 2);
  refreshAll();
}
async function applyUpdate() {
  document.getElementById('jsonOut').textContent = 'Загрузка, проверка SHA-256 и установка обновления...';
  const res = await fetch('/api/update/apply', { method:'POST' }).then(r=>r.json());
  document.getElementById('jsonOut').textContent = JSON.stringify(res, null, 2);
  refreshAll();
}
async function saveDevice() {
  const t = document.getElementById('fTrType').value;
  let transport = { type: 'virtual' };
  if (t === 'usbauto') transport = { type: 'usbauto' };
  if (t === 'serial') transport = { type:'serial', port: document.getElementById('fPort').value, baud_rate: +document.getElementById('fBaud').value, timeout_ms: 5000 };
  if (t === 'tcp') transport = { type:'tcp', host: document.getElementById('fHost').value, port: +document.getElementById('fTcpPort').value, timeout_ms: 5000 };
  const kind = document.getElementById('fKind').value;
  const cfg = {
    num_device: +document.getElementById('fNum').value,
    id_device: guid(),
    name: document.getElementById('fName').value,
    kind,
    enabled: true,
    transport,
    atol: kind === 'Atol5' ? {} : null,
    inpas: kind === 'InpasSmartSale' ? { terminal_id: document.getElementById('fTid').value } : null
  };
  await fetch('/api/devices', { method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(cfg) });
  refreshAll();
}
async function delDevice(num) {
  await fetch('/api/devices/' + num, { method:'DELETE' });
  refreshAll();
}
function loadSample(kind) {
  const samples = {
    check: { Command:'RegisterCheck', NumDevice:1, IdCommand:guid(), IsFiscalCheck:true, TypeCheck:0, CashierName:'Иванов И.И.', ElectronicPayment:100.0, PayByProcessing:true, NumDeviceByProcessing:2, CheckStrings:[{ Register:{ Name:'Молоко 3.2%', Quantity:1, Price:100.0, Amount:100.0, Tax:10, SignMethodCalculation:4, SignCalculationObject:33, MeasureOfQuantity:0, GoodCodeData:{ BarCode:'010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=' } } }] },
    inpas: { Command:'PayByPaymentCard', NumDevice:2, IdCommand:guid(), Amount:250.0, ReceiptNumber:'POS-1' },
    mark: { Command:'GetGoodCodeData', BarCode:'010463010678999621VI3)2oZSN_nXf\u001d91EE06\u001d92qb+DR9KnvMyxLaK+lTQweY+e2rWD85W+QrauD1pVzTk=' },
    xreport: { Command:'XReport', NumDevice:1, IdCommand:guid() }
  };
  document.getElementById('jsonIn').value = JSON.stringify(samples[kind], null, 2);
}
async function sendCustom() {
  try {
    const obj = JSON.parse(document.getElementById('jsonIn').value);
    await execApi(obj);
    refreshAll();
  } catch (e) {
    document.getElementById('jsonOut').textContent = 'Ошибка JSON: ' + e.message;
  }
}
loadSample('check');
refreshAll();
if (location.search.includes('demo=check')) {
  setTimeout(() => { sendCustom().then(() => window.scrollTo(0, document.body.scrollHeight)); }, 400);
}
</script>
</body>
</html>
"##;
