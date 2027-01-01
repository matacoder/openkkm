import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

function script(file) {
  const page = readFileSync(new URL('../src/' + file, import.meta.url), 'utf8');
  return new vm.Script(page.match(/<script>([\s\S]*?)<\/script>/)[1], {filename:file});
}

test('Встроенные скрипты панели и справочника разбираются без ошибок', () => {
  script('ui.rs');
  script('swagger.rs');
});

test('Экран восстанавливает QR, игнорирует старые события и скрывает просроченную оплату', async () => {
  let stream, tick, now=0;
  const nodes = {h1:{},strong:{},img:{removeAttribute(key){delete this[key]}},small:{}};
  const active = {qr_id:'a',amount:250,expires_at:60000,svg:'<svg/>'};
  class EventSource {
    constructor(url){assert.equal(url,'/api/events/stream');stream=this}
    addEventListener(name,fn){assert.equal(name,'openkkm');this.receive=fn}
  }
  script('sbp_display.html').runInNewContext({
    document:{querySelector:key=>nodes[key]}, EventSource, Date:{now:()=>now},
    setInterval(fn){tick=fn},
    fetch:async url=>{assert.equal(url,'/api/sbp/active');return {json:async()=>active}}
  });
  const send = data => stream.receive({data:JSON.stringify(data)});
  await stream.onopen();
  assert.equal(nodes.img.hidden,false);
  assert.match(nodes.strong.textContent,/250/);
  assert.match(nodes.small.textContent,/1:00/);
  send({...active,type:'sbp_qr_created',qr_id:'b'});
  send({type:'sbp_qr_cancelled',qr_id:'a'});
  assert.equal(nodes.img.hidden,false);
  send({type:'sbp_qr_paid',qr_id:'b'});
  assert.equal(nodes.h1.textContent,'Оплата получена!');
  assert.equal(nodes.img.src,undefined);
  await stream.onopen();
  now=60001;
  tick();
  assert.equal(nodes.img.hidden,true);
  assert.match(nodes.h1.textContent,/истёк/);
});

function wizard(responses, extra = {}) {
  const page = readFileSync(new URL('../src/ui.rs', import.meta.url), 'utf8');
  const nodes = new Map();
  for (const [, id] of page.matchAll(/ id="([\w-]+)"/g)) {
    const classes = new Set();
    nodes.set(id, {
      value: '', style: {}, classList: {
        add: name => classes.add(name),
        remove: (...names) => names.forEach(name => classes.delete(name)),
        toggle: (name, enabled) => enabled ? classes.add(name) : classes.delete(name),
        contains: name => classes.has(name),
      },
      addEventListener() {}, querySelectorAll: () => [], querySelector: () => ({}),
      setAttribute() {}, removeAttribute() {}, scrollIntoView() {},
    });
  }
  const get = id => nodes.get(id);
  const calls = [];
  const context = vm.createContext({
    document: {getElementById: get, querySelectorAll: () => [], querySelector: () => null},
    window: {addEventListener() {}}, Headers, AbortSignal, AbortController, performance, setTimeout() {},
    setInterval: () => 1, clearInterval() {}, clearTimeout() {}, history: {replaceState() {}},
    fetch: async (url, options) => {
      calls.push({url, options});
      return Response.json(responses[url] ?? {});
    },
    ...extra,
  });
  const source = page.match(/<script>([\s\S]*?)<\/script>/)[1];
  vm.runInContext(source.replace('bootstrap();', ''), context);
  return {page, get, calls, context};
}

const settle = () => new Promise(resolve => setTimeout(resolve, 20));
const body = call => JSON.parse(call.options.body);

test('Каждая кнопка страницы вызывает существующую функцию', () => {
  const {page, context} = wizard({});
  const names = new Set([...page.matchAll(/ on(?:click|change|input|submit)="(\w+)\(/g)].map(m => m[1]));
  assert.ok(names.size > 40);
  for (const name of names) assert.equal(typeof context[name], 'function', name);
});

test('Шапка не дублирует меню, команды для специалистов свёрнуты', () => {
  const {page} = wizard({});
  const topbar = page.split('<header class="topbar">')[1].split('</header>')[0];
  assert.match(topbar, /class="btn tint hidden" id="top-update"/);
  assert.doesNotMatch(topbar, /swagger|openWizard/);
  assert.match(page, /<details class="fold" id="specialist-fold">/);
  assert.doesNotMatch(page, /лейбл/i);
});

test('Обновление видно в шапке и полосе, «Позже» действует только для этой версии', async () => {
  const store = new Map();
  const status = {current_version: '0.9.7', latest_version: '0.9.8', update_available: true};
  const {get, calls, context} = wizard({'/api/update/status': status, '/api/update/check': {current_version: '0.9.8'}}, {
    sessionStorage: {getItem: key => store.get(key) ?? null, setItem: (key, value) => store.set(key, value)},
  });
  const hidden = id => get(id).classList.contains('hidden');
  context.renderUpdateStatus(status);
  assert.equal(get('top-update-text').textContent, 'Обновить до v0.9.8');
  assert.equal(get('top-update-short').textContent, 'Обновить');
  assert.equal(get('sys-update-title').textContent, 'Доступна новая версия v0.9.8');
  assert.equal(get('btn-check-update').className, 'btn');
  assert.equal(hidden('update-banner'), false);
  assert.equal(get('update-banner-apply').textContent, 'Установить');

  context.renderUpdateStatus({...status, install_blocked_reason: 'нет прав на запись'});
  assert.equal(get('update-banner-apply').textContent, 'Подробнее');
  context.openUpdateCard(true);
  await settle();
  assert.equal(calls.some(c => c.url === '/api/update/apply'), false);
  assert.equal(hidden('update-banner'), true, 'на вкладке «Система» полосу заменяет карточка');

  context.switchTab('devices');
  assert.equal(hidden('update-banner'), false);
  context.snoozeUpdate();
  context.renderUpdateStatus(status);
  assert.equal(hidden('update-banner'), true);
  context.renderUpdateStatus({...status, latest_version: '0.9.9'});
  assert.equal(hidden('update-banner'), false);

  context.renderUpdateStatus({current_version: '0.9.8', checked_at: '2026-12-31T09:12:00Z'});
  assert.equal(hidden('update-banner'), true);
  assert.equal(get('top-update-text').textContent, 'Проверить обновления');
  assert.equal(get('top-update-short').textContent, 'Обновления');
  assert.equal(get('sys-update-title').textContent, 'Установлена актуальная версия');
  await context.topUpdateClick();
  assert.equal(calls.filter(c => c.url === '/api/update/check').length, 1);
});

test('При открытой смене обновление ставится только после согласия', async () => {
  let accept = false;
  const prompts = [];
  const status = {current_version: '0.9.7', latest_version: '0.9.8', update_available: true, deferred_until_shift_closed: true};
  const {get, calls, context} = wizard({'/api/update/apply': {ok: true, message: 'Готово'}}, {
    window: {addEventListener() {}, confirm: text => { prompts.push(text); return accept; }},
  });
  const applied = () => calls.filter(c => c.url === '/api/update/apply');
  context.renderUpdateStatus(status);
  assert.match(get('sys-update-notice-title').textContent, /Смена открыта/);
  assert.match(get('sys-update-notice-text').textContent, /После закрытия смены нажмите «Установить сейчас»/);
  assert.doesNotMatch(get('sys-update-notice-text').textContent, /установится само/);
  context.renderUpdateStatus({...status, auto_apply: true});
  assert.match(get('sys-update-notice-text').textContent, /установится само/);
  assert.doesNotMatch(get('sys-update-notice-text').textContent, /нажмите «Установить сейчас»/);
  await context.installUpdate();
  assert.equal(applied().length, 0);
  accept = true;
  await Promise.all([context.installUpdate(), context.installUpdate()]);
  assert.equal(applied().length, 1, 'повторное нажатие не запускает вторую установку');
  assert.deepEqual(body(applied()[0]), {force: true});
  assert.match(prompts[0], /Смена открыта/);
  assert.equal(get('btn-apply-update').textContent, 'Установить сейчас');
});

test('Время проверки обновлений пишется словами', () => {
  const {context} = wizard({});
  const now = new Date(2026, 11, 31, 18, 0);
  assert.equal(context.fmtCheckedAt(new Date(2026, 11, 31, 9, 12).toISOString(), now), 'сегодня в 09:12');
  assert.equal(context.fmtCheckedAt(new Date(2026, 11, 30, 9, 5).toISOString(), now), '30.12.2026 в 09:05');
  assert.equal(context.fmtCheckedAt(null, now), '');
});

test('Устройство удаляется только после подтверждения', async () => {
  let accept = false;
  const prompts = [];
  const {calls, context} = wizard({}, {
    window: {addEventListener() {}, confirm: text => { prompts.push(text); return accept; }},
  });
  vm.runInContext('currentDevices = [{num_device: 2, name: "Терминал у входа"}]', context);
  await context.removeDevice(2);
  assert.equal(calls.length, 0);
  assert.match(prompts[0], /Терминал у входа/);
  accept = true;
  await context.removeDevice(2);
  assert.equal(calls[0].url, '/api/devices/2');
  assert.equal(calls[0].options.method, 'DELETE');
});

test('Карточка устройства написана по-русски и подсказывает следующий шаг', () => {
  const {context} = wizard({});
  const cfg = {num_device: 1, name: 'Касса <1>', kind: 'Atol5', transport: {type: 'serial', port: 'COM5'}};
  const offline = context.renderDeviceCard(cfg, {num_device: 1, health: 'Offline', last_error: '<b>нет порта</b>'});
  for (const part of ['Нет связи', 'Касса АТОЛ · порт COM5', 'Касса &lt;1&gt;', '&lt;b&gt;нет порта', 'Проверьте питание и кабель', '>Диагностика<', 'Удалить…']) {
    assert.ok(offline.includes(part), part);
  }
  assert.doesNotMatch(offline, /Offline|Atol5/);
  const online = context.renderDeviceCard(cfg, {num_device: 1, health: 'Online'});
  assert.match(online, /badge ok">На связи/);
  assert.doesNotMatch(online, />Диагностика</);
  assert.match(online, /id="dev-more-1" class="[^"]* hidden"/);
  assert.equal(context.devicesSummary([cfg, {num_device: 2}], [{num_device: 1, health: 'Online'}]), '1 из 2 устройств на связи');
});

test('Карточка кассы показывает метку требования, ФФД и устаревшую прошивку', () => {
  const {context} = wizard({});
  const alerts = [
    {num_device: 1, kind: 'firmware_outdated', badge: 'Обновите прошивку'},
    {num_device: 2, kind: 'ffd_outdated', badge: 'Чужая метка'},
  ];
  const card = (kind, health, list) => context.renderDeviceCard({num_device: 1, name: 'Касса', kind},
    {num_device: 1, health, unit_info: {FFDVersion: '1.2', FirmwareVersion: '5.8.0'}}, list);
  const online = card('Atol5', 'Online', alerts);
  assert.match(online, /Касса АТОЛ[^<]* · ФФД 1\.2 · Прошивка 5\.8\.0</);
  assert.match(online, /<div class="badges"><span class="badge warn">Обновите прошивку<\/span><\/div>/);
  assert.doesNotMatch(online, /Чужая метка/);
  assert.doesNotMatch(card('Atol5', 'Online', []), /Прошивка|class="badges"/);
  assert.doesNotMatch(card('Atol5', 'Offline', []), /ФФД/);
  assert.doesNotMatch(card('ShtrihM', 'Online', []), /ФФД/);
});

test('Длинная кнопка перезапуска терминала занимает отдельную строку', () => {
  const {context} = wizard({});
  vm.runInContext('restartLinkSupported = true', context);
  const cfg = {num_device: 2, name: 'Терминал', kind: 'InpasSmartSale'};
  const more = context.renderDeviceCard(cfg, {num_device: 2, health: 'Online'}).split('id="dev-more-2"')[1];
  assert.match(more, /^[^>]*>\s*<button class="btn full" id="btn-restart-link-2"[\s\S]*Переименовать[\s\S]*Удалить…/);
  const offline = context.renderDeviceCard(cfg, {num_device: 2, health: 'Offline'}).split('id="dev-more-2"')[0];
  assert.match(offline, /class="btn full"[^>]*>Проверить связь<[\s\S]*class="btn full" id="btn-restart-link-2"/);
});

test('Кнопка мобильного меню сразу показывает значок раздела', () => {
  const {page} = wizard({});
  const icon = page.match(/data-tab="devices"[^>]*>\s*(<svg[\s\S]*?<\/svg>)/)[1];
  assert.ok(page.includes(`<span id="nav-current">${icon} Устройства</span>`));
});

test('На телефоне подпись обновления понятна, а области нажатия не меньше 44 точек', () => {
  const {page} = wizard({});
  const css = page.match(/<style>([\s\S]*?)<\/style>/)[1];
  const phone = css.split('@media (max-width: 640px) {\n    .topbar')[1].split('\n  }\n')[0];
  assert.match(page, /class="wide" id="top-update-text">Проверить обновления<[\s\S]*?class="narrow" id="top-update-short">Обновления</);
  assert.match(phone, /\.narrow \{ display: inline; \}/);
  assert.match(phone, /\.log-tools label \{ min-height: 44px; \}/);
  assert.match(css, /max-width: 420px\) \{ \.brand-title \{ display: none; \}/);
  assert.match(css, /#help-topics > \.card \{[^}]*padding: 0;/);
  assert.match(css, /#help-topics summary \{ min-height: 44px; padding: var\(--pad\);/);
});

test('Галочка устройства в мастере обёрнута в область нажатия', () => {
  const {get, context} = wizard({});
  vm.runInContext('wizardCandidates = [{kind: "Atol5", kind_label: "АТОЛ", selected: true}]', context);
  context.renderWizardCandidates();
  assert.match(get('wiz-devices-list').innerHTML, /<label class="cand-hit"><input class="cand-check"[^>]*><\/label>/);
});

test('Пустой поиск в логах предлагает сбросить фильтры', () => {
  const {get, context} = wizard({});
  get('log-raw').checked = true;
  get('log-search').value = 'нет такого';
  context.renderLogs(true);
  assert.match(get('log-lines-box').innerHTML, /^<div class="callout">[\s\S]*onclick="resetLogFilters\(\)">Показать все записи/);
  assert.equal(get('log-lines-box').classList.contains('raw'), false);
  get('log-search').value = '';
  context.renderLogs(true);
  assert.match(get('log-lines-box').innerHTML, /^<div class="callout"><b>Записей пока нет/);
});

test('Пустой поиск в справочнике API сбрасывается кнопкой', () => {
  const nodes = {search: {value: 'нет такой команды'}, ops: {}};
  const pill = {classList: {add() {}, remove() {}}};
  const context = vm.createContext({document: {
    getElementById: id => nodes[id], querySelectorAll: () => [pill], querySelector: () => pill,
  }});
  script('swagger.rs').runInContext(context);
  assert.match(nodes.ops.innerHTML, /^<div class="callout">[\s\S]*onclick="resetFilters\(\)">Показать все команды/);
  context.resetFilters();
  assert.equal(nodes.search.value, '');
  assert.match(nodes.ops.innerHTML, /class="op-card open"/);
});

test('Выключение функций сохраняет их настройки и ключи', async () => {
  const {get, calls, context} = wizard({
    '/api/fleet': {ok: true, status: {enabled: false}},
    '/api/sbp': {ok: true},
    '/api/permit-regim': {ok: true},
  });
  const hidden = id => get(id).classList.contains('hidden');

  context.renderFleetStatus({enabled: true, server: 'https://fleet.example.ru', token_set: true});
  assert.equal(hidden('fleet-fields'), false);
  get('fleet-enabled').checked = false;
  await context.toggleFleet(get('fleet-enabled'));
  assert.deepEqual(body(calls.at(-1)), {enabled: false});
  assert.equal(hidden('fleet-fields'), true);
  assert.equal(get('fleet-server-url').value, 'https://fleet.example.ru');
  get('fleet-enabled').checked = true;
  await context.toggleFleet(get('fleet-enabled'));
  assert.equal(calls.length, 1, 'включение ждёт кнопки «Сохранить»');
  assert.equal(get('fleet-badge').textContent, 'Не сохранено');

  vm.runInContext('savedSbp = {enabled: true, provider: "Tochka", merchant_id: "M1"}', context);
  await context.toggleSbp(get('sbp-enabled'));
  assert.deepEqual(body(calls.at(-1)), {enabled: false, provider: 'Tochka', merchant_id: 'M1', secret_token: ''});
  assert.equal(hidden('sbp-fields'), true);

  vm.runInContext('savedPermit = {enabled: true, api_key: "••••••••", local_module_url: "https://localhost:51401"}', context);
  get('pr-enabled').checked = false;
  await context.togglePermitRegim();
  assert.deepEqual(body(calls.at(-1)), {enabled: false, api_key: '••••••••', local_module_url: 'https://localhost:51401'});
  assert.equal(hidden('marking-fields'), true);
});

test('Мастер без выбранных устройств не стирает уже настроенные', async () => {
  const {get, calls, context} = wizard({'/api/wizard/apply-devices': {ok: true}});
  const applied = () => calls.filter(c => c.url === '/api/wizard/apply-devices').length;
  context.renderWizardCandidates();
  assert.match(get('wiz-next-2').textContent, /Продолжить без устройств/);
  await context.applyWizardDevicesAndNext();
  vm.runInContext('wizardCandidates = [{kind: "Atol5", selected: false}]', context);
  await context.applyWizardDevicesAndNext();
  assert.equal(applied(), 0);
  assert.equal(get('wstep-3').classList.contains('hidden'), false);
  vm.runInContext('wizardCandidates = [{kind: "Atol5", selected: true}]', context);
  await context.applyWizardDevicesAndNext();
  assert.equal(applied(), 1);
});

test('Справочник API открывается в той же теме, что и панель', () => {
  const page = readFileSync(new URL('../src/swagger.rs', import.meta.url), 'utf8');
  const source = page.match(/<script data-theme-init>([\s\S]*?)<\/script>/)[1];
  const theme = (search, saved, dark) => {
    let value;
    vm.runInNewContext(source, {
      URLSearchParams, location: {search}, localStorage: {getItem: () => saved},
      window: {matchMedia: () => ({matches: dark})},
      document: {documentElement: {setAttribute: (_, next) => { value = next; }}},
    });
    return value;
  };
  assert.equal(theme('', 'dark', false), 'dark');
  assert.equal(theme('', null, true), 'dark');
  assert.equal(theme('', null, false), 'light');
  assert.equal(theme('?theme=light', 'dark', true), 'light');
});

test('Шаг 4 загружает HTTPS и браузеры, после установки оба экрана показывают готовность', async () => {
  const {page, get, calls, context} = wizard({
    '/api/browsers': {browsers: []},
    '/api/security': {https_port: 6443, tls_cert_path: null},
    '/api/tls/install-cert': {ok: true, result: {https_port: 6443, trusted_installed: true}},
  });
  const step = page.split('id="wstep-4"')[1].split('id="wstep-5"')[0];
  assert.match(step, /Шаг 4. Браузеры и локальный HTTPS-сертификат/);
  assert.match(step, /onclick="installTrustedHttps\(true\)">Установить HTTPS-сертификат[\s\S]*wiz-browser-install-btn/);
  context.goStep(4);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls.map(c => c.url).sort(), ['/api/browsers', '/api/security']);
  assert.match(get('wiz-tls-status').textContent, /ещё не установлен/);
  assert.equal(get('wiz-install-tls').disabled, false);
  await context.installTrustedHttps(true);
  const {url, options} = calls.at(-1);
  assert.equal(url, '/api/tls/install-cert');
  assert.equal(options.method, 'POST');
  assert.deepEqual(JSON.parse(options.body), {https_port: 6443});
  assert.match(get('wiz-tls-status').textContent, /✓ Готово.*порт 6443/);
  assert.equal(get('tls-badge').className, 'badge ok');
  assert.equal(get('wiz-install-tls').classList.contains('hidden'), true);
});

test('Отказ в доверии оставляет возможность повторить установку даже при наличии файла', async () => {
  const {get, context} = wizard({
    '/api/security': {https_port: 5894, tls_cert_path: 'local.crt', trusted_installed: false},
    '/api/tls/install-cert': {ok: true, result: {https_port: 5894, trusted_installed: false, message: 'Установка отменена'}},
  });
  await context.installTrustedHttps(true);
  assert.match(get('wiz-tls-status').textContent, /Установка отменена/);
  await context.loadSecurityPanel(true);
  assert.match(get('wiz-tls-status').textContent, /не подтверждено/);
  assert.equal(get('wiz-install-tls').classList.contains('hidden'), false);
  assert.equal(get('wiz-install-tls').disabled, false);
});

test('Мастер отличает служебный порт от ошибки настроенного устройства', async () => {
  const checks = [
    {id: 'busy-com-COM3', severity: 'info', title: 'Служебный'},
    {id: 'busy-com-COM4', severity: 'warn', title: 'Посторонний'},
    {id: 'busy-com-COM5', severity: 'error', title: 'Настроенный'},
    {id: 'port-owner-5893', severity: 'warn', title: 'Конфликт HTTP'},
  ];
  const {get, context} = wizard({'/api/diagnostics': {checks}});
  await context.loadWizardConflicts();
  assert.doesNotMatch(get('wiz-conflicts-box').innerHTML, /Служебный/);
  assert.match(get('wiz-conflicts-box').innerHTML, /Посторонний/);
  vm.runInContext('wizardCandidates = [{is_emulator:true}]', context);
  await context.loadWizardConflicts(true);
  assert.match(get('wiz-step2-conflicts').innerHTML, /Посторонний/);
  vm.runInContext('wizardCandidates = [{is_emulator:false}]', context);
  await context.loadWizardConflicts(true);
  const result = get('wiz-step2-conflicts').innerHTML;
  assert.doesNotMatch(result, /Служебный|Посторонний/);
  assert.match(result, /Настроенный/);
  assert.match(result, /Конфликт HTTP/);
  context.renderDiagnosticsReport({checks, overall: 'error'});
  assert.match(get('diag-checks-list').innerHTML, /badge info">Информация/);
});

test('При повторном входе Мастер показывает доверенный сертификат и не меняет поля формы', async () => {
  const {get, context, calls} = wizard({
    '/api/security': {https_port: 5894, tls_cert_path: 'local.crt', trusted_installed: true},
  });
  get('sec-user').value = 'кассир';
  await context.loadSecurityPanel(true);
  assert.match(get('wiz-tls-status').textContent, /Доверенный HTTPS-сертификат уже установлен \(порт 5894\)/);
  assert.equal(get('wiz-install-tls').classList.contains('hidden'), true);
  assert.equal(get('sec-user').value, 'кассир');
  assert.equal(calls.length, 1);
});
