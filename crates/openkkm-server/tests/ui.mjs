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
  section("function commandState(","function buildDeviceResultHtml"),
  section("async function executeWithPoll(","async function runWizardDeviceCheck"),
  section("function renderParsedCommandResult(","function toggleAddDeviceForm"),
  section("let logLines =", "async function loadLogsPanel")
].join("\n"),ui);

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
