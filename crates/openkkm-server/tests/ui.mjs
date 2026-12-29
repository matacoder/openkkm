import {test} from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const src=readFileSync(new URL("../src/ui.rs",import.meta.url),"utf8").replaceAll("\r\n","\n");
const script=src.split("<script>")[1].split("</script>")[0];
new vm.Script(script);
function section(start,end) {
  const pos=script.indexOf(start), stop=script.indexOf(end,pos);
  assert.ok(pos>=0 && stop>pos);
  return script.slice(pos,stop);
}
const ui=vm.createContext({setTimeout:fn=>fn()});
vm.runInContext([
  section("function esc(","(() =>"),
  section("function commandState(","async function executeWithPoll("),
  section("async function executeWithPoll(","async function runWizardDeviceCheck"),
  section("function renderParsedCommandResult(","function toggleAddDeviceForm"),
  section("let logLines =", "async function loadLogsPanel"),
  section("function fmtVer(", "async function saveUpdaterPolicy")
].join("\n"),ui);

test("Проверка связи обновляет статус и сохраняет результат при запоздалом опросе",async()=>{
  const list={}, result={};
  const devices=health=>({
    configs:[{num_device:2,name:"PAX S300",kind:"InpasSmartSale"}],
    snapshots:[{num_device:2,health}]
  });
  let release;
  const delayed=new Promise(resolve=>{release=resolve});
  const responses=[devices("Degraded"),delayed,devices("Online")];
  const ctx=vm.createContext({
    document:{getElementById:id=>({"devices-list":list,"dev-res-2":result}[id] || {})},
    apiJson:async path=>path==="/api/devices" ? responses.shift() : {alerts:[]},
    performance,esc:ui.esc,formatTransportLabel:()=>"",renderLinkRestart:()=>{},
    executeWithPoll:async()=>({Status:0}),commandState:ui.commandState,
    renderParsedCommandResult:ui.renderParsedCommandResult,toast:()=>{},showFailure:assert.fail
  });
  vm.runInContext([
    "let currentDevices=[]; const deviceCardResults={};",
    section("let lastDevicesSig","function renderLinkRestart("),
    section("async function quickCmd(","async function discoverNow(")
  ].join("\n"),ctx);
  await ctx.refreshAll();
  assert.match(list.innerHTML,/badge warn[^>]*>Degraded/);
  const poll=ctx.refreshAll(true);
  await ctx.quickCmd("DeviceTest",2);
  assert.match(list.innerHTML,/badge ok[^>]*>Online/);
  assert.match(result.innerHTML,/Выполнено/);
  assert.ok(list.innerHTML.includes(result.innerHTML));
  release(devices("Degraded"));
  await poll;
  assert.match(list.innerHTML,/badge ok[^>]*>Online/);
});

test("Карточка различает выполнение, отсутствие устройства и повтор",()=>{
  for(const [Status,label] of [[0,"Выполнено"],[1,"Выполняется"],[3,"Не найдено"],[5,"Ранее выполнено"]]){
    const html=ui.renderParsedCommandResult("DeviceTest",{Status,Error:"Нет кассы",Warning:"Сверка <img>",IdCommand:"test-42"},9);
    const card=html.split("<details>")[0];
    assert.ok(card.includes(label) && card.includes("Сверка &lt;img&gt;"));
    assert.ok(!html.includes("<img>"));
    if(Status===3) assert.ok(card.includes("Нет кассы") && !card.includes("badge ok"));
    if(Status===1) assert.ok(card.includes("test-42") && !card.includes("badge err"));
  }
});

test("После запуска отправляется только GetRezult, при обрыве сохраняется IdCommand",async()=>{
  for(const interrupted of [false,true]){
    const calls=[];
    ui.apiFetch=async (_,options)=>{
      const req=JSON.parse(options.body);
      calls.push(req.Command);
      if(calls.length===1)return {json:()=>({Status:1,IdCommand:"p-42"})};
      assert.equal(req.IdCommand,"p-42");
      if(interrupted)throw Error("Связь потеряна");
      return {json:()=>({Status:0,Rezult:{Status:5}})};
    };
    const result=await ui.executeWithPoll({Command:"PayByPaymentCard"});
    assert.deepEqual(calls,["PayByPaymentCard","GetRezult"]);
    assert.equal(result.Status,interrupted?1:5);
    assert.equal(result.IdCommand,"p-42");
  }
});

test("Лента и исходный журнал экранируют данные, поиск охватывает все страницы",()=>{
  const elements={"log-lines-box":{classList:{toggle(){}}},"log-search":{value:""},"log-raw":{},"log-more":{}};
  ui.document={getElementById:id=>elements[id]};
  ui.line="2026-12-24 09:12:34.120 [CHECK  ] OK     dev=#1 (<img>) cmd=RegisterCheck ms=45 type=Возврат продажи card=11 check#=33";
  vm.runInContext('logLines=Array(100).fill(line).concat(["<svg>уникальная"]);renderLogs()',ui);
  const box=elements["log-lines-box"];
  assert.equal(box.innerHTML.match(/class="log-row"/g).length,100);
  for(const part of ["09:12:34","Чек","&lt;img&gt;","Возврат продажи","45 мс"])assert.ok(box.innerHTML.includes(part));
  assert.equal(elements["log-more"].hidden,false);
  elements["log-search"].value="УНИКАЛЬНАЯ";
  elements["log-raw"].checked=true;
  ui.renderLogs(true);
  assert.equal(box.innerHTML,"&lt;svg&gt;уникальная");
  assert.equal(elements["log-more"].hidden,true);
});

test("Отсутствие результата опроса отображается нейтрально",()=>{
  const row = level => ui.logEvent("2026-12-25 12:00:00 "+level+" dev=#1 (Сервер) cmd=GetRezult ms=0");
  const missing = row("[SYSTEM ] NOT_FOUND");
  assert.match(missing,/Не найдена/);
  assert.doesNotMatch(missing,/badge err|>ERR</);
  assert.match(row("[ERROR  ] ERR"),/badge err/);
  assert.match(row("[ERROR  ] NOT_FOUND"),/badge err/);
});

test("Неизвестный исход показывается как «требуется сверка», а не «выполняется»",()=>{
  const data={Status:1,Indeterminate:true,RequiresReconciliation:true,ErrorKind:"Indeterminate",
    Error:"Тайм-аут <b>терминала</b>",IdCommand:"u-1"};
  const html=ui.renderParsedCommandResult("PayByPaymentCard",data,5);
  assert.match(html,/Исход неизвестен/);
  assert.match(html,/требуется сверка/);
  assert.ok(html.includes("u-1") && html.includes("Тайм-аут &lt;b&gt;терминала&lt;/b&gt;"));
  assert.doesNotMatch(html,/>Выполняется</);
  const dev=ui.buildDeviceResultHtml(false,"PayByPaymentCard",data,true);
  assert.equal(dev.ok,false);
  assert.match(dev.html,/требуется сверка/);
  // Подсказка «выполните сверку итогов» для занятого терминала.
  const busy=ui.renderParsedCommandResult("PayByPaymentCard",{Status:2,ErrorKind:"ReconciliationRequired",
    Error:"Ошибка эквайрингового терминала (код RECONCILE)",Message:"Выполните сверку итогов (Settlement)"},1);
  assert.ok(busy.includes("Выполните сверку итогов") && busy.includes("RECONCILE"));
  const rec=ui.renderParsedCommandResult("RegisterCheck",{Status:0,RequiresReconciliation:true,Warning:"Журнал"},1);
  assert.match(rec,/Требуется сверка/);
});

test("Опрос GetRezult переносит признак неизвестного исхода",async()=>{
  let n=0;
  ui.apiFetch=async()=>{
    n++;
    if(n===1)return {json:()=>({Status:1,IdCommand:"q-1"})};
    if(n===2)return {json:()=>({Status:0,Rezult:{Status:1,Indeterminate:true,Error:"нет ответа"}})};
    return {json:()=>({Status:0,Rezult:{Status:0,RrnCode:"1"}})};
  };
  const res=await ui.executeWithPoll({Command:"PayByPaymentCard"});
  assert.equal(res.Status,0);
  assert.equal(res.IdCommand,"q-1");
  n=0;
  ui.apiFetch=async()=>{
    n++;
    if(n===1)return {json:()=>({Status:1,IdCommand:"q-2"})};
    if(n===2)return {json:()=>({Status:0,Rezult:{Status:1,Indeterminate:true,Error:"нет ответа"}})};
    throw Error("обрыв");
  };
  const unknown=await ui.executeWithPoll({Command:"PayByPaymentCard"});
  assert.equal(unknown.Indeterminate,true);
  assert.equal(unknown.IdCommand,"q-2");
});

test("Лента журнала выделяет записи INDETERMINATE",()=>{
  const row=ui.logEvent("2026-12-25 12:00:00 [CARD   ] INDETERMINATE dev=#2 (Терминал) cmd=PayByPaymentCard ms=60000");
  assert.match(row,/badge warn">Сверка</);
  assert.doesNotMatch(row,/>INFO</);
});

test("Причина запрета установки обновления видна рядом с кнопкой",()=>{
  const mk=()=>({textContent:"",title:"",disabled:false,checked:false,classList:{set:new Set(["hidden"]),
    add(c){this.set.add(c)},remove(c){this.set.delete(c)},toggle(c,on){on?this.set.add(c):this.set.delete(c)}}});
  const els={"sys-update-text":mk(),"btn-apply-update":mk(),"sys-update-blocked":mk(),"sys-upd-auto":mk(),"sys-upd-shift":mk()};
  ui.document={getElementById:id=>els[id]};
  ui.renderUpdateStatus({update_available:true,latest_version:"0.9.0",current_version:"0.8.0",
    install_blocked_reason:"каталог программы недоступен для записи"});
  assert.match(els["sys-update-blocked"].textContent,/недоступен для записи/);
  assert.equal(els["sys-update-blocked"].classList.set.has("hidden"),false);
  assert.equal(els["btn-apply-update"].disabled,true);
  ui.renderUpdateStatus({update_available:true,latest_version:"0.9.0",current_version:"0.8.0"});
  assert.equal(els["sys-update-blocked"].classList.set.has("hidden"),true);
  assert.equal(els["btn-apply-update"].disabled,false);
});

test("Ошибка проверки обновлений не выдаётся за актуальную версию",()=>{
  const mk=()=>({textContent:"",title:"",disabled:false,checked:false,classList:{set:new Set(),
    add(c){this.set.add(c)},remove(c){this.set.delete(c)},toggle(c,on){on?this.set.add(c):this.set.delete(c)}}});
  const els={"sys-update-text":mk(),"btn-apply-update":mk(),"sys-update-blocked":mk(),"sys-upd-auto":mk(),"sys-upd-shift":mk()};
  ui.document={getElementById:id=>els[id]};
  const failed={update_available:false,current_version:"0.8.0",checked_at:"2026-12-26T09:00:00Z",
    last_error:"GitHub Releases вернул статус 403 Forbidden"};
  ui.renderUpdateStatus(failed);
  const text=els["sys-update-text"].textContent;
  assert.match(text,/^Не удалось проверить обновления: GitHub Releases вернул статус 403/);
  assert.doesNotMatch(text,/актуальная/);
  assert.equal(els["btn-apply-update"].classList.set.has("hidden"),true);
  assert.match(ui.updateCheckSummary(failed),/^Не удалось проверить обновления/);
  assert.match(ui.updateCheckSummary({update_available:false,current_version:"0.8.0",checked_at:"2026-12-26T09:00:00Z"}),
    /^Установлена актуальная версия v0\.8\.0$/);
  assert.doesNotMatch(ui.updateCheckSummary({update_available:false,current_version:"0.8.0"}),/актуальная/);
});

test("Диагностический архив скачивается с CSRF-запросом и именем из Content-Disposition",async()=>{
  vm.runInContext([
    section("function fmtSize(","let logLines ="),
    section("function diagFileName(","async function bootstrap(")
  ].join("\n"),ui);
  const calls=[], clicked=[], toasts=[];
  const btn={disabled:false,textContent:"Собрать диагностический архив"};
  ui.apiFetch=async(url,opts)=>{
    calls.push(url);
    assert.equal(btn.disabled,true);
    assert.equal(opts.cache,"no-store");
    return {headers:{get:h=>h==="Content-Disposition"?'attachment; filename="openkkm-diag-2026-12-26-101010.zip"':null},
      blob:async()=>({size:2048})};
  };
  ui.URL={createObjectURL:()=>"blob:diag",revokeObjectURL(){}};
  ui.document={createElement:()=>({click(){clicked.push(this.download)},remove(){}}),body:{appendChild(){}}};
  ui.toast=m=>toasts.push(m);
  ui.showFailure=e=>{throw e;};
  await ui.downloadDiagArchive(btn);
  assert.deepEqual(calls,["/api/diag/archive"]);
  assert.deepEqual(clicked,["openkkm-diag-2026-12-26-101010.zip"]);
  assert.match(toasts[0],/openkkm-diag-2026-12-26-101010\.zip \(2,0 КБ\)/);
  assert.equal(btn.disabled,false);
  assert.equal(btn.textContent,"Собрать диагностический архив");
  assert.equal(ui.diagFileName(null),"openkkm-diag.zip");
  // Ошибка сервера показывается, кнопка разблокируется.
  const failures=[];
  ui.showFailure=e=>failures.push(String(e));
  ui.apiFetch=async()=>{throw new Error("Неверный CSRF-токен");};
  await ui.downloadDiagArchive(btn);
  assert.match(failures[0],/CSRF/);
  assert.equal(btn.disabled,false);
});

test("Перезапуск связи с терминалом: кнопка блокируется, шаги выводятся как текст",async()=>{
  const ctx=vm.createContext({});
  vm.runInContext(section("let restartLinkSupported","const deviceCardResults"),ctx);
  // Кнопка только у терминалов и только когда сервер в Windows.
  assert.equal(ctx.canRestartLink({kind:"InpasSmartSale"}),false);
  vm.runInContext("restartLinkSupported=true",ctx);
  assert.equal(ctx.canRestartLink({kind:"InpasSmartSale"}),true);
  assert.equal(ctx.canRestartLink({kind:"InpasSmartSale",enabled:false}),false);
  assert.equal(ctx.canRestartLink({kind:"Atol5"}),false);
  const make=tag=>{
    const el={tag,children:[],style:{},className:"",_text:"",
      appendChild(c){this.children.push(c);return c;},
      set textContent(v){this._text=String(v);this.children=[];},
      get textContent(){return this._text+this.children.map(c=>c.textContent).join("");},
      set innerHTML(_){throw new Error("innerHTML запрещён");}};
    return el;
  };
  const box=make("div"), btn={disabled:false};
  ctx.document={
    getElementById:id=>id==="dev-link-7"?box:(id==="btn-restart-link-7"?btn:null),
    createElement:make,
    createTextNode:t=>({textContent:String(t)})
  };
  ctx.confirm=()=>true;
  const toasts=[]; ctx.toast=m=>toasts.push(m); ctx.showFailure=()=>{}; ctx.refreshAll=()=>{};
  let release;
  ctx.apiFetch=async(url,opts)=>{
    assert.equal(url,"/api/devices/7/restart-link");
    assert.equal(opts.method,"POST");
    assert.equal(btn.disabled,true);
    assert.match(box.textContent,/Перезапуск связи с терминалом…/);
    await new Promise(r=>{release=r;});
    return {json:async()=>({ok:false,link_ok:false,message:"1. Отключите кабель <img src=x>",
      steps:[{name:"Перезапуск USB-устройства COM5",ok:false,result:"<b>код 5</b>"}]})};
  };
  const run=ctx.restartTerminalLink(7);
  await new Promise(r=>setImmediate(r));
  // Повторное нажатие во время перезапуска игнорируется.
  await ctx.restartTerminalLink(7);
  release();
  await run;
  assert.equal(btn.disabled,false);
  const text=box.textContent;
  assert.ok(text.includes("<b>код 5</b>") && text.includes("<img src=x>"));
  assert.ok(text.includes("Перезапуск USB-устройства COM5 — ошибка"));
  assert.deepEqual(toasts,["Связь с терминалом не восстановлена"]);
});

test("Расширенная диагностика сохраняет метку и отправляет снимок только после подтверждения", async () => {
  const calls = [], messages = [];
  const controls = {
    "sys-telemetry": {checked:true}, "sys-telemetry-verbose": {checked:true},
    "sys-telemetry-label": {value:" Тверь "}, "sys-telemetry-save": {}
  };
  const ctx = vm.createContext({
    document:{getElementById:id=>controls[id]}, confirm:()=>false,
    apiJson:async (path,options)=>calls.push({path,options}),
    loadSystemPanel:async()=>{}, toast:msg=>messages.push(msg), showFailure:assert.fail
  });
  vm.runInContext(section("async function saveDiagnostics(", "async function checkUpdates("),ctx);
  await ctx.saveDiagnostics();
  assert.equal(calls[0].path,"/api/telemetry");
  assert.deepEqual(JSON.parse(calls[0].options.body),{enabled:true,verbose_diagnostics:true,diagnostic_label:"Тверь"});
  await ctx.sendDiagnostics({});
  assert.equal(calls.length,1);
  ctx.confirm=()=>true;
  await ctx.sendDiagnostics({});
  assert.equal(calls[1].path,"/api/telemetry/diag-now");
  assert.equal(calls[1].options.method,"POST");
  assert.equal(messages.at(-1),"Диагностический снимок отправлен");
});
