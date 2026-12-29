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
