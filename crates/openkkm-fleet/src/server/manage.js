'use strict';
const byId = id => document.getElementById(id);
const panel = byId('manage'), result = byId('result'), secret = byId('secret');
const point = byId('point').elements, group = byId('group').elements, bulk = byId('bulk').elements;
const token = secret.querySelector('input');
let config, busy = false;
for (const node of panel.querySelectorAll('.window')) node.append(byId('window').content.cloneNode(true));
setInterval(() => { if (!panel.open && secret.hidden) location.reload(); }, 60000);

async function api(path, method = 'GET', data) {
    const response = await fetch('/api/v1/manage/' + path, {
        method, headers: {'Content-Type':'application/json'}, body: JSON.stringify(data)
    });
    const reply = await response.json();
    if (!response.ok) throw new Error(reply.error || 'Запрос отклонён');
    return reply;
}
function fill(fields, w) {
    fields.start.value = w?.start.trim().padStart(5,'0') || '';
    fields.end.value = w?.end.trim().padStart(5,'0') || '';
    fields.days.value = w?.days.join(',') || '';
    fields.offset.value = w?.utc_offset_minutes ?? 180;
}
function readWindow(fields) {
    const start = fields.start.value, end = fields.end.value;
    if (!start && !end) return null;
    if (!start || !end || !fields.offset.value) throw new Error('Заполните время и смещение от UTC');
    const days = fields.days.value.trim() ? fields.days.value.split(',').map(Number) : [];
    return {start, end, days, utc_offset_minutes: Number(fields.offset.value)};
}
function selectPoint() {
    const p = config?.points.find(item => item.id === point.key.value);
    point.titleText.value = p?.name || '';
    point.group.value = p?.group || '';
    byId('pause').textContent = p?.muted_until ? 'Пауза до ' + new Date(p.muted_until).toLocaleString('ru') : '';
    fill(point, p?.update_window);
}
function selectGroup() {
    const key = group.key.value;
    fill(group, config && Object.hasOwn(config.groups,key) ? config.groups[key].update_window : null);
}
point.key.oninput = selectPoint;
group.key.oninput = selectGroup;
bulk.operation.onchange = () => {
    byId('minutes').hidden = bulk.operation.value !== 'mute';
    byId('target').hidden = bulk.operation.value !== 'move_group';
    byId('bulk').querySelector('.window').hidden = bulk.operation.value !== 'set_window';
};
async function refresh() {
    config = await api('config');
    const names = Object.keys(config.groups);
    byId('names').replaceChildren(...names.map(n => new Option(n,n)));
    byId('ids').replaceChildren(...config.points.map(p => new Option(p.name,p.id)));
    for (const select of [point.group, bulk.group, bulk.target]) {
        const previous = select.value;
        select.replaceChildren(new Option('Без группы',''), ...names.map(n => new Option(n,n)));
        if (names.includes(previous)) select.value = previous;
    }
    selectPoint();
    selectGroup();
}
async function run(action) {
    if (busy) return;
    if (!secret.hidden && !confirm('Вы скопировали токен? После продолжения он будет скрыт.')) return;
    byId('hide').onclick();
    busy = true;
    try {
        result.textContent = 'Загрузка…';
        const reply = await action();
        if (reply?.token) {
            token.value = reply.token;
            secret.hidden = false;
        }
        await refresh();
        result.textContent = reply ? (reply.affected == null ? 'Изменения сохранены.' : 'Обработано точек: ' + reply.affected) : '';
    } catch (e) {
        result.textContent = e instanceof TypeError || e instanceof SyntaxError ? 'Не удалось получить ответ сервера' : e.message;
    } finally { busy = false; }
}
panel.ontoggle = () => { if (panel.open && !config) run(() => null); };
byId('hide').onclick = () => { token.value = ''; secret.hidden = true; };
byId('copy').onclick = async () => {
    token.select();
    try { await navigator.clipboard.writeText(token.value); result.textContent = 'Токен скопирован.'; }
    catch { result.textContent = 'Скопируйте выделенный токен вручную.'; }
};
function submit(id, action) {
    byId(id).onsubmit = e => { e.preventDefault(); run(action); };
}
const pointPath = () => 'points/' + encodeURIComponent(point.key.value);
const groupPath = () => 'groups/' + encodeURIComponent(group.key.value);
submit('point', () => api(pointPath(), 'PUT', {
    name: point.titleText.value, group: point.group.value || null, update_window: readWindow(point),
    generate_token: !config.points.some(p => p.id === point.key.value)
}));
submit('group', () => api(groupPath(), 'PUT', {update_window: readWindow(group)}));
byId('rotate').onclick = () => {
    if (point.key.value && confirm('Старый токен сразу перестанет действовать. Продолжить?'))
        run(() => api(pointPath() + '/rotate-token','POST'));
};
byId('removePoint').onclick = () => {
    if (point.key.value && confirm('Удалить точку и всю её историю?')) run(() => api(pointPath(),'DELETE'));
};
byId('removeGroup').onclick = () => {
    if (group.key.value && confirm('Удалить группу и отвязать её точки?'))
        run(() => api(groupPath(),'DELETE',{detach_points:true}));
};
submit('bulk', () => {
    const data = {action:bulk.operation.value};
    if (bulk.group.value) data.group = bulk.group.value;
    if (bulk.ids.value.trim()) data.point_ids = bulk.ids.value.split(',').map(s => s.trim());
    if (!!data.group === !!data.point_ids) throw new Error('Выберите группу или укажите список точек');
    if (data.action === 'mute') data.minutes = bulk.minutes.valueAsNumber;
    if (data.action === 'move_group') data.target_group = bulk.target.value;
    if (data.action === 'set_window') data.update_window = readWindow(bulk);
    if (!confirm('Применить операцию ко всем выбранным точкам?')) return;
    return api('bulk','POST',data);
});
