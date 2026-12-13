// Plain JS, no bundler. All text from items goes through textContent (items can come from other devices).
const KIND_LABEL = { event: 'นัด', task: 'งาน', expense: 'ใช้จ่าย', habit: 'นิสัย', note: 'โน้ต' };
const $ = (id) => document.getElementById(id);
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
const bkk = (d) => new Intl.DateTimeFormat('en-CA', { timeZone: 'Asia/Bangkok' }).format(d); // YYYY-MM-DD
let items = [];
let pendingDraft = null;
let statusTimer;

function say(msg, isError = false) {
  const s = $('status');
  s.textContent = msg;
  s.className = isError ? 'error' : '';
  clearTimeout(statusTimer);
  if (!isError) statusTimer = setTimeout(() => (s.textContent = ''), 4000);
}
const fail = (e) => say(String(e), true);

const when = (i) => i.start_at || i.due_at || null;
const dayKey = (i) => when(i)?.slice(0, 10) ?? null; // the item's own calendar date
const clock = (i) => {
  const t = when(i)?.slice(11, 16);
  return !t || t === '00:00' || i.all_day ? '' : t;
};

function dayLabel(key) {
  const today = bkk(new Date());
  const tomorrow = bkk(new Date(Date.now() + 86400000));
  if (key === today) return 'วันนี้';
  if (key === tomorrow) return 'พรุ่งนี้';
  return new Intl.DateTimeFormat('th-TH', { weekday: 'short', day: 'numeric', month: 'short', timeZone: 'Asia/Bangkok' })
    .format(new Date(key + 'T12:00:00+07:00'));
}

function isNow(i) {
  if (i.kind !== 'event' || !i.start_at || !i.end_at) return false;
  const n = Date.now();
  return Date.parse(i.start_at) <= n && n < Date.parse(i.end_at);
}

function groups() {
  const today = bkk(new Date());
  const g = new Map();
  const add = (k, label, i, cls = '') => {
    if (!g.has(k)) g.set(k, { label, cls, items: [] });
    g.get(k).items.push(i);
  };
  const sorted = [...items].sort((a, b) => (when(a) || '9').localeCompare(when(b) || '9'));
  for (const i of sorted) {
    if (i.done_at) continue; // done tasks are out of the way
    const k = dayKey(i);
    if (!k) add('~', 'ไม่มีวันที่', i);
    else if (k < today && i.kind === 'task') add('0', 'เลยกำหนด', i, 'overdue');
    else if (k >= today) add(k, dayLabel(k), i);
    // past events and expenses are history; the list is for what is next
  }
  return [...g.entries()].sort(([a], [b]) => (a === '~') - (b === '~') || a.localeCompare(b)).map(([, v]) => v);
}

function row(i) {
  const li = document.createElement('li');
  li.className = 'item' + (isNow(i) ? ' now' : '');
  const t = document.createElement('time');
  t.textContent = clock(i);
  const check = document.createElement('button');
  check.type = 'button';
  check.className = 'check';
  check.hidden = i.kind !== 'task';
  check.setAttribute('aria-label', 'เสร็จแล้ว ' + i.title);
  check.onclick = () => invoke('set_done', { id: i.id, done: true }).then(refresh, fail);
  const title = document.createElement('span');
  title.className = 'title';
  title.textContent = i.title;
  const meta = document.createElement('span');
  meta.className = 'meta';
  meta.textContent = i.amount != null ? `${i.amount} ${i.currency || ''}`.trim() : KIND_LABEL[i.kind] || i.kind;
  const del = document.createElement('button');
  del.className = 'del';
  del.type = 'button';
  del.setAttribute('aria-label', 'ลบ ' + i.title);
  del.innerHTML = '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M6 6l12 12M18 6L6 18"/></svg>';
  del.onclick = () => invoke('delete_item', { id: i.id }).then(refresh, fail);
  li.append(check.hidden ? t : check, title, meta, del);
  if (!check.hidden) check.textContent = clock(i);
  return li;
}

const FERN = '<svg viewBox="0 0 16 16" shape-rendering="crispEdges" aria-hidden="true"><path fill="currentColor" d="M7 1h2v2h2v2h2v2h-2V5H9v2h2v2H9V7H7v2H5V7h2V5H5v2H3V5h2V3h2z M7 9h2v6H7z"/></svg>';
const EXAMPLES = ['พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม.', 'ศุกร์หน้า ส่งรายงาน', 'กาแฟ 65 บาท', 'tomorrow 9am gym'];

function headline() {
  const today = bkk(new Date());
  const left = items.filter((i) => !i.done_at && dayKey(i) === today && (i.kind === 'task' || (i.end_at || i.start_at) >= new Date().toISOString().slice(0, 16)));
  const next = left.find((i) => when(i)) || left[0];
  const late = items.filter((i) => !i.done_at && i.kind === 'task' && dayKey(i) && dayKey(i) < today).length;
  $('h-main').textContent = left.length ? `วันนี้มี ${left.length} อย่าง` : late ? `ค้างอยู่ ${late} งาน` : 'วันนี้ว่าง';
  $('h-sub').textContent = next ? `ถัดไป ${clock(next)} ${next.title}`.replace('  ', ' ') : late ? 'เริ่มจากอันที่เลยกำหนด' : 'พิมพ์อะไรสักอย่างเพื่อเริ่ม';
}

function render() {
  headline();
  const list = $('list');
  list.replaceChildren();
  const gs = groups();
  if (!gs.length) {
    const p = document.createElement('div');
    p.className = 'empty';
    p.innerHTML = FERN + '<b>ยังไม่มีอะไรรออยู่</b>พิมพ์หนึ่งบรรทัด Fern จัดให้ว่าจะไปอยู่ตรงไหน';
    list.append(p);
    return;
  }
  for (const g of gs) {
    const h = document.createElement('h2');
    h.className = 'day ' + g.cls;
    h.textContent = g.label;
    const ul = document.createElement('ul');
    ul.className = 'plain';
    ul.append(...g.items.map(row));
    list.append(h, ul);
  }
}

async function refresh() {
  items = await invoke('list_items').catch((e) => (fail(e), items));
  render();
}

// ---- adding ----
function showDraft(out) {
  pendingDraft = out.item;
  $('draft-notes').textContent = out.notes.join(' · ');
  $('draft-kind').value = out.item.kind;
  $('draft-title').value = out.item.title;
  const w = when(out.item);
  $('draft-when').textContent = w ? `${w.slice(0, 10)} ${clock(out.item)}`.trim() : 'ไม่มีวันที่';
  $('draft').hidden = false;
  $('draft-title').focus();
}
function hideDraft() {
  pendingDraft = null;
  $('draft').hidden = true;
  $('text').focus();
}
async function save(item) {
  await invoke('save_item', { item });
  say('บันทึกแล้ว: ' + item.title);
  await refresh();
}

async function onAdd(e) {
  e.preventDefault();
  const text = $('text').value.trim();
  if (!text) return;
  $('text').disabled = true;
  try {
    const out = await invoke('parse_text', { text });
    if (out.draft) showDraft(out);
    else await save(out.item);
    $('text').value = '';
  } catch (err) {
    fail(err);
  } finally {
    $('text').disabled = false;
    if ($('draft').hidden) $('text').focus();
  }
}

async function onDraftSave(e) {
  e.preventDefault();
  const item = { ...pendingDraft, kind: $('draft-kind').value, title: $('draft-title').value.trim() || pendingDraft.title };
  hideDraft();
  await save(item).catch(fail);
}

// ---- settings ----
const FIELDS = ['ai_endpoint', 'ai_model', 'event_target', 'reminders_target'];

async function openSettings() {
  const s = await invoke('get_settings').catch(fail);
  if (!s) return;
  const f = $('settings-form');
  for (const k of FIELDS) f.elements[k].value = s[k] || '';
  $('ai-key').value = '';
  $('google-state').textContent = s.google_signed_in ? 'เข้าสู่ระบบ Google แล้ว' : 'ยังไม่ได้เข้าสู่ระบบ';
  $('sync-state').textContent = s.pending ? `รอส่ง ${s.pending} รายการ` : 'ไม่มีรายการค้างส่ง';
  const problems = await invoke('problems').catch(() => []);
  $('problems').replaceChildren(...problems.map((p) => Object.assign(document.createElement('li'), { textContent: `${p.target} ${p.op}: ${p.error}` })));
  $('settings').showModal();
}

async function onSettingsClose() {
  if ($('settings').returnValue !== 'save') return;
  const f = $('settings-form');
  const values = Object.fromEntries(FIELDS.map((k) => [k, f.elements[k].value]));
  await invoke('save_settings', { values, key: $('ai-key').value }).then(() => say('บันทึกการตั้งค่าแล้ว'), fail);
}

async function runSync() {
  $('sync').disabled = true;
  $('sync-state').textContent = 'กำลังซิงก์…';
  try {
    const r = await invoke('sync_now');
    $('sync-state').textContent = [...r.lines, r.error].filter(Boolean).join(' · ');
  } catch (e) {
    $('sync-state').textContent = String(e);
  } finally {
    $('sync').disabled = false;
    refresh();
  }
}

async function login() {
  $('google-state').textContent = 'เปิดเบราว์เซอร์เพื่อเข้าสู่ระบบ…';
  await invoke('google_login').then(() => ($('google-state').textContent = 'เข้าสู่ระบบ Google แล้ว'), (e) => ($('google-state').textContent = String(e)));
}

function boot() {
  const kind = $('draft-kind');
  for (const [k, v] of Object.entries(KIND_LABEL)) kind.append(new Option(v, k));
  $('today').textContent = new Intl.DateTimeFormat('th-TH', { weekday: 'long', day: 'numeric', month: 'long', timeZone: 'Asia/Bangkok' }).format(new Date());
  for (const ex of EXAMPLES) {
    const c = Object.assign(document.createElement('button'), { type: 'button', className: 'chip', textContent: ex });
    c.onclick = () => { $('text').value = ex; $('text').focus(); };
    $('hints').append(c);
  }
  $('sync-quick').onclick = async () => {
    $('sync-quick').classList.add('spin');
    await invoke('sync_now').then((r) => say(r.error || r.lines.join(' · ') || 'ซิงก์แล้ว', !!r.error), fail);
    $('sync-quick').classList.remove('spin');
    refresh();
  };
  $('apple').hidden = !/Mac/i.test(navigator.platform);
  $('add').addEventListener('submit', onAdd);
  $('draft').addEventListener('submit', onDraftSave);
  $('draft-cancel').onclick = hideDraft;
  $('open-settings').onclick = openSettings;
  $('settings').addEventListener('close', onSettingsClose);
  $('sync').onclick = runSync;
  $('google-login').onclick = login;
  window.addEventListener('focus', () => { if (!$('settings').open && $('draft').hidden) $('text').focus(); refresh(); });
  window.__TAURI__.event?.listen('synced', refresh); // background sync finished
  refresh();
}

if (window.__TAURI__) boot(); // outside Tauri (e.g. a browser preview) call boot() after providing window.__TAURI__
