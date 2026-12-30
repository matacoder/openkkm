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

function wizard(responses) {
  const page = readFileSync(new URL('../src/ui.rs', import.meta.url), 'utf8');
  const nodes = new Map();
  for (const [, id] of page.matchAll(/ id="([\w-]+)"/g)) {
    const classes = new Set();
    nodes.set(id, {
      value: '', classList: {
        add: name => classes.add(name),
        remove: (...names) => names.forEach(name => classes.delete(name)),
        toggle: (name, enabled) => enabled ? classes.add(name) : classes.delete(name),
        contains: name => classes.has(name),
      },
      addEventListener() {}, querySelectorAll: () => [],
    });
  }
  const get = id => nodes.get(id);
  const calls = [];
  const context = vm.createContext({
    document: {getElementById: get, querySelectorAll: () => []},
    window: {addEventListener() {}}, Headers, AbortSignal, setTimeout() {},
    fetch: async (url, options) => {
      calls.push({url, options});
      return Response.json(responses[url]);
    },
  });
  const source = page.match(/<script>([\s\S]*?)<\/script>/)[1];
  vm.runInContext(source.replace('bootstrap();', ''), context);
  return {page, get, calls, context};
}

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
