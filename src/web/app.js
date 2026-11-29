const PRESETS = [
  { k: 'base', label: 'Fabric API', desc: 'Library almost every Fabric mod needs.', mods: ['fabric-api'], on: true },
  { k: 'cross', label: 'Bedrock crossplay', desc: 'Geyser + Floodgate. Tablet, phone and console players join with their own Microsoft account, no Java copy needed.', mods: ['geyser', 'floodgate'], on: true },
  { k: 'via', label: 'Multi-version Java', desc: 'ViaFabric + ViaBackwards. Java clients on other versions can join.', mods: ['viafabric', 'viabackwards'], on: true },
  { k: 'voxy', label: 'Voxy LODs from the server', desc: 'Voxy Server Side + Chunky. Streams distant terrain to Voxy players. Players need Voxy and Voxy Server Side in their client. Pregenerate with /chunky radius 3000 then /chunky start.', mods: ['voxy-server-side', 'chunky'], on: true },
  { k: 'perf', label: 'Performance', desc: 'Lithium, FerriteCore, C2ME and ScalableLux (faster ticking, less RAM, multithreaded chunk generation and lighting). Vanilla behaviour stays intact.', mods: ['lithium', 'ferrite-core', 'c2me-fabric', 'scalablelux'], on: true },
  { k: 'admin', label: 'Admin tools', desc: 'spark (lag profiler, /spark tps) and Ledger (logs every block change, /ledger rollback undoes griefing).', mods: ['spark', 'ledger'], on: true },
  { k: 'qol', label: 'Skins and chat', desc: 'SkinRestorer (/skin set <name|url>) and No Chat Reports (unsigned chat, so Bedrock and older Via clients never hit chat validation kicks).', mods: ['skinrestorer', 'no-chat-reports'], on: true },
];
const PROPS = [
  ['view-distance', 'Render distance (chunks)', 'number'],
  ['simulation-distance', 'Simulation distance (chunks)', 'number'],
  ['difficulty', 'Difficulty', ['peaceful', 'easy', 'normal', 'hard']],
  ['gamemode', 'Default gamemode', ['survival', 'creative', 'adventure', 'spectator']],
  ['max-players', 'Max players', 'number'],
  ['motd', 'MOTD (server list text)', 'text'],
  ['level-seed', 'World seed (new worlds only)', 'text'],
  ['level-name', 'World folder', 'text'],
  ['hardcore', 'Hardcore', 'bool'],
  ['allow-flight', 'Allow flight', 'bool'],
  ['white-list', 'Whitelist', 'bool'],
  ['online-mode', 'Online mode (Mojang auth)', 'bool'],
  ['spawn-protection', 'Spawn protection radius', 'number'],
];
const $ = s => document.querySelector(s);
const h = (tag, attrs = {}, ...kids) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v !== false && v != null) e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat().filter(k => k != null));
  return e;
};
async function api(method, url, body) {
  const r = await fetch(url, { method, headers: { 'x-panel': '1', ...(body ? { 'content-type': 'application/json' } : {}) }, body: body && JSON.stringify(body) });
  const t = await r.text();
  if (!r.ok) throw new Error(t || r.statusText);
  return t ? JSON.parse(t) : null;
}
function toast(msg, ok) { const t = $('#toast'); t.textContent = msg; t.className = ok ? 'ok' : ''; t.hidden = false; clearTimeout(toast.t); toast.t = setTimeout(() => t.hidden = true, 6000); }
const safe = fn => async (...a) => { try { await fn(...a); } catch (e) { toast(e.message); } };

let meta = { versions: [], javas: [], prism: [], lan_ip: '', public_ip: '' }, metaP = null, listKey = '', servers = [], cur = null, detail = null, tab = 'console', logNext = 0;
let dirty = {}, cmdHist = [], cmdIdx = 0;

const fmtSize = b => b >= 1 << 30 ? (b / (1 << 30)).toFixed(1) + ' GB' : (b / (1 << 20)).toFixed(1) + ' MB';
const copyable = text => h('b', { class: 'copy', title: 'Click to copy', onclick: () => navigator.clipboard.writeText(text).then(() => toast(`Copied ${text}`, true)) }, text);
function setHash() { history.replaceState(null, '', cur ? `#${cur}/${tab}` : '#'); }

function fmtUp(s) { if (s == null) return ''; const m = Math.floor(s / 60); return m < 60 ? `${m}m` : `${Math.floor(m / 60)}h ${m % 60}m`; }

function renderList() {
  const key = JSON.stringify([cur, servers]);
  if (key === listKey) return;
  listKey = key;
  const l = $('#list'); l.replaceChildren();
  for (const s of servers) l.append(h('div', { class: 'srv' + (s.id === cur ? ' sel' : ''), onclick: () => select(s.id) },
    h('span', { class: 'dot ' + s.status }), h('b', {}, s.cfg.name), h('small', {}, `${s.cfg.mc_version} · ${s.status}${s.rss_mb ? ` · ${s.rss_mb} MB` : ''}`)));
  if (!servers.length) l.append(h('div', { class: 'hint', style: 'padding:12px' }, 'No servers yet.'));
}

async function refresh() {
  servers = await api('GET', '/api/servers');
  renderList();
  const s = servers.find(x => x.id === cur);
  if (s && detail) { Object.assign(detail, { status: s.status, rss_mb: s.rss_mb, uptime: s.uptime, pending: s.pending }); updateTop(); }
}

const select = safe(async id => {
  cur = id; logNext = 0; dirty = {};
  detail = await api('GET', `/api/servers/${id}`);
  if (cur !== id) return; // another server was clicked meanwhile
  setHash(); renderList(); renderMain();
});

function act(a, body) {
  return safe(async () => {
    await api('POST', `/api/servers/${cur}/${a}`, body);
    setTimeout(safe(refresh), 300);
    if (a === 'open' || a === 'play') return;
    if (tab !== 'console') { tab = 'console'; setHash(); renderMain(); }
  })();
}

let topEl = {}, prismPick = '';
function renderTop() {
  const c = detail.cfg, ip = meta.lan_ip || '…';
  const match = meta.prism.filter(p => p.mc === c.mc_version && p.loader === 'fabric');
  const prismSel = h('select', { style: 'width:auto', 'aria-label': 'Prism instance' },
    (match.length ? match : meta.prism).map(p => h('option', { value: p.id }, `${p.name} (${p.mc})`)));
  if ([...prismSel.options].some(o => o.value === prismPick)) prismSel.value = prismPick;
  prismSel.onchange = () => prismPick = prismSel.value;
  const btn = (label, a, cls) => h('button', { class: cls, onclick: () => act(a) }, label);
  topEl = {
    badge: h('span', { class: 'badge' }),
    pending: h('span', { class: 'badge', title: 'Version or mods changed. Applied on next start.' }, 'changes pending'),
    ram: h('span'),
    start: btn('Start', 'start', 'primary'), stop: btn('Stop', 'stop'), restart: btn('Restart', 'restart'), kill: btn('Kill', 'kill', 'danger'),
  };
  const el = h('div', { class: 'top' },
    h('div', {},
      h('div', { style: 'display:flex;gap:10px;align-items:center' }, h('h2', {}, c.name), topEl.badge, topEl.pending),
      h('div', { class: 'addr' }, 'Java ', copyable(`${ip}:${c.port}`),
        c.mods.includes('geyser') ? [' · Bedrock ', copyable(`${ip}:${c.bedrock_port}`)] : null,
        ` · Fabric ${c.mc_version}`, topEl.ram)),
    h('div', { class: 'actions' }, topEl.start, topEl.stop, topEl.restart, topEl.kill,
      meta.prism.length ? [prismSel, h('button', { onclick: () => act('play', { instance: prismSel.value }) }, 'Play')] : null,
      btn('Backup', 'backup'), btn('Folder', 'open')));
  updateTop();
  return el;
}

function updateTop() {
  if (!topEl.badge?.isConnected) return;
  const d = detail, st = d.status, live = ['running', 'starting'].includes(st);
  topEl.badge.className = 'badge ' + st;
  topEl.badge.textContent = st + (d.uptime != null ? ' ' + fmtUp(d.uptime) : '');
  topEl.pending.hidden = !d.pending;
  topEl.ram.textContent = d.rss_mb ? ` · ${d.rss_mb} MB RAM` : '';
  topEl.start.disabled = st !== 'stopped';
  topEl.stop.disabled = topEl.restart.disabled = !live;
  topEl.kill.disabled = st === 'stopped';
}

function renderMain() {
  const m = $('#main');
  if (!detail) { m.replaceChildren(h('div', { class: 'empty' }, h('div', {}, 'No server selected.'))); return; }
  const tabs = h('div', { class: 'tabs', role: 'tablist' }, Object.keys(VIEWS).map(t =>
    h('button', { role: 'tab', class: t === tab ? 'on' : '', 'aria-selected': t === tab ? 'true' : 'false', onclick: () => { tab = t; select(cur); } }, t[0].toUpperCase() + t.slice(1))));
  const view = h('div', { class: 'view' });
  m.replaceChildren(renderTop(), tabs, view);
  VIEWS[tab](view);
}

function lineClass(l) {
  if (l.startsWith('[panel]')) return /ERROR/.test(l) ? 'e' : /WARN/.test(l) ? 'w' : 'p';
  if (l.startsWith('> ')) return 'c';
  if (/\b(ERROR|FATAL|Exception)\b/.test(l)) return 'e';
  if (/\bWARN\b/.test(l)) return 'w';
  return '';
}

function viewConsole(v) {
  const log = h('pre', { id: 'log' });
  const inp = h('input', { placeholder: 'Server command, e.g. op YourName, whitelist add Name, list, say hi', autocomplete: 'off' });
  inp.addEventListener('keydown', safe(async e => {
    if (e.key === 'ArrowUp') { cmdIdx = Math.max(0, cmdIdx - 1); inp.value = cmdHist[cmdIdx] ?? ''; e.preventDefault(); }
    if (e.key === 'ArrowDown') { cmdIdx = Math.min(cmdHist.length, cmdIdx + 1); inp.value = cmdHist[cmdIdx] ?? ''; e.preventDefault(); }
    if (e.key !== 'Enter' || !inp.value.trim()) return;
    const cmd = inp.value.trim().replace(/^\//, ''); inp.value = '';
    cmdHist.push(cmd); cmdIdx = cmdHist.length;
    await api('POST', `/api/servers/${cur}/command`, { cmd });
    pollLog();
  }));
  v.append(h('div', { id: 'console' }, log, inp));
  logNext = 0; pollLog();
}

let polling = false;
async function pollLog() {
  const log = $('#log');
  if (!log || !cur || polling || document.hidden) return;
  polling = true;
  try {
    const id = cur, r = await api('GET', `/api/servers/${id}/logs?since=${logNext}`);
    if (id !== cur || !$('#log')) return;
    const stick = log.scrollTop + log.clientHeight >= log.scrollHeight - 30;
    const frag = document.createDocumentFragment();
    for (const raw of r.lines) {
      const l = raw.replace(/\x1b\[[0-9;]*m/g, '');
      frag.append(h('span', { class: lineClass(l) }, l + '\n'));
    }
    log.append(frag);
    while (log.childNodes.length > 5000) log.firstChild.remove();
    logNext = r.next;
    if (stick) log.scrollTop = log.scrollHeight;
  } catch (e) { /* server may be gone */ } finally { polling = false; }
}

function field(key, label, type, value, onchange) {
  let input;
  if (Array.isArray(type)) input = h('select', {}, type.map(o => h('option', { value: o, selected: o === value }, o)));
  else if (type === 'bool') input = h('select', {}, ['true', 'false'].map(o => h('option', { value: o, selected: o === value }, o)));
  else input = h('input', { type, value: value ?? '' });
  if ((type === 'bool' || Array.isArray(type)) && value == null) input.value = '';
  input.id = 'f-' + key;
  input.addEventListener('change', () => onchange(input.value));
  return h('div', {}, h('label', { for: input.id }, label), input);
}

function viewPlayers(v) {
  const d = detail, c = d.cfg, props = Object.fromEntries(d.props);
  const opIds = new Set(d.ops.map(o => o.uuid)), wlIds = new Set(d.whitelist.map(o => o.uuid));
  const all = new Map([...d.whitelist, ...d.ops].map(p => [p.uuid, p.name]));
  const send = safe(async body => {
    await api('POST', `/api/servers/${cur}/players`, body);
    setTimeout(() => select(cur), d.status === 'stopped' ? 0 : 1000);
  });
  const name = h('input', { placeholder: 'Java name or Bedrock gamertag', autocomplete: 'off' });
  const ed = h('select', { style: 'width:auto' }, h('option', { value: '' }, 'Java'), h('option', { value: '1' }, 'Bedrock'));
  const add = () => name.value.trim() && send({ list: 'whitelist', name: name.value, bedrock: !!ed.value });
  name.addEventListener('keydown', e => e.key === 'Enter' && add());
  const ip = meta.public_ip || '<your public IP>', cross = c.mods.includes('geyser');
  v.append(
    h('section', {}, h('h3', {}, 'Whitelist and operators'),
      props['white-list'] === 'false' ? h('div', { class: 'note' }, 'Whitelist is off: anyone with the address can join. Turn it on in Settings.') : null,
      h('div', { style: 'display:flex;gap:8px;margin-bottom:12px' }, name, ed, h('button', { class: 'primary', onclick: add }, 'Whitelist')),
      h('table', {}, [...all].map(([uuid, n]) => h('tr', {},
        h('td', {}, n, h('small', { class: 'hint' }, uuid.startsWith('00000000-0000-0000-') ? '  Bedrock' : '  Java')),
        h('td', { style: 'text-align:right' },
          opIds.has(uuid) ? h('span', { class: 'badge running', style: 'margin-right:8px' }, 'op') : null,
          h('button', { onclick: () => send({ list: 'ops', uuid, name: n, remove: opIds.has(uuid) }) }, opIds.has(uuid) ? 'Deop' : 'Make op'), ' ',
          wlIds.has(uuid)
            ? h('button', { class: 'danger', onclick: () => send({ list: 'whitelist', uuid, name: n, remove: true }) }, 'Remove')
            : h('button', { onclick: () => send({ list: 'whitelist', uuid, name: n }) }, 'Whitelist'))))),
      all.size ? null : h('p', { class: 'hint' }, 'Nobody yet. Add yourself first.'),
      h('p', { class: 'hint' }, 'Bedrock names show as .Gamertag in game. A Bedrock player who never joined any Geyser server is unknown: let them try to join once, then add them.')),
    h('section', {}, h('h3', {}, 'How friends join'),
      h('div', { class: 'mono' },
        h('div', {}, `Java     ${meta.lan_ip}:${c.port}  (LAN)   ${ip}:${c.port}  (internet)`),
        cross ? h('div', {}, `Bedrock  ${meta.lan_ip} port ${c.bedrock_port}  (LAN)   ${ip} port ${c.bedrock_port}  (internet)`) : null),
      h('p', { class: 'hint' }, `Internet play: forward TCP ${c.port}` + (cross ? ` and TCP+UDP ${c.bedrock_port} (Bedrock needs both since NetherNet)` : '') +
        ' on your router to ' + meta.lan_ip + ', and open the same ports in firewalld. Behind CGNAT, or no router access: use a playit.gg tunnel.'),
      cross ? h('p', { class: 'hint' }, 'Bedrock: Servers → Add Server, Bedrock 26.40 or newer. On first join the game asks to trust the server: accept.') : null));
}

function viewSettings(v) {
  const d = detail, c = structuredClone(d.cfg);
  const props = Object.fromEntries(d.props);
  dirty = {};
  const setC = k => val => { c[k] = ['memory_mb', 'port', 'bedrock_port'].includes(k) ? Number(val) : val; };
  const setP = k => val => { dirty[k] = val; };
  const javaOpts = [['', 'Auto (by Minecraft version)'], ...meta.javas.map(j => [j.path, `Java ${j.major} · ${j.path}`])];
  const javaSel = h('select', { id: 'f-java' }, javaOpts.map(([p, l]) => h('option', { value: p, selected: p === c.java }, l)));
  javaSel.addEventListener('change', () => c.java = javaSel.value);
  const verSel = h('select', { id: 'f-ver' }, [...new Set([c.mc_version, ...meta.versions])].map(x => h('option', { value: x, selected: x === c.mc_version }, x)));
  verSel.addEventListener('change', () => c.mc_version = verSel.value);
  const known = new Set(PROPS.map(p => p[0]).concat('server-port'));
  const others = d.props.filter(([k]) => !known.has(k));
  const save = safe(async () => {
    if (c.mc_version !== d.cfg.mc_version && !confirm(`Change ${d.cfg.mc_version} → ${c.mc_version}?\n\nThe world is upgraded on next start and cannot be downgraded afterwards. The panel backs it up automatically first.`)) return;
    await api('PUT', `/api/servers/${cur}`, { cfg: c, props: dirty });
    await select(cur); toast(d.status === 'stopped' ? 'Saved.' : 'Saved. Restart the server to apply.', true);
  });
  const del = safe(async () => {
    if (prompt(`Type "${d.cfg.name}" to delete this server and its world permanently.`) !== d.cfg.name) return;
    await api('DELETE', `/api/servers/${cur}`);
    cur = null; detail = null; setHash(); await refresh(); renderMain();
  });
  v.append(
    d.status !== 'stopped' ? h('div', { class: 'note' }, 'The server is running. Saved changes apply after a restart.') : null,
    h('section', {}, h('h3', {}, 'Server'),
      h('div', { class: 'grid' },
        field('name', 'Display name', 'text', c.name, setC('name')),
        h('div', {}, h('label', { for: 'f-ver' }, 'Minecraft version'), verSel),
        field('loader', 'Fabric loader (blank = latest)', 'text', c.loader_version, setC('loader_version')),
        field('mem', 'Memory (MB)', 'number', c.memory_mb, setC('memory_mb')),
        field('port', 'Java port (TCP)', 'number', c.port, setC('port')),
        field('bport', 'Bedrock port (TCP+UDP)', 'number', c.bedrock_port, setC('bedrock_port')),
        h('div', { style: 'grid-column:1/-1' }, h('label', { for: 'f-java' }, 'Java runtime'), javaSel),
        h('div', { style: 'grid-column:1/-1' }, field('jvm', 'Extra JVM arguments', 'text', c.jvm_args, setC('jvm_args'))))),
    h('section', {}, h('h3', {}, 'Gameplay'),
      h('div', { class: 'grid' }, PROPS.map(([k, l, t]) => field(k, l, t, props[k], setP(k)))),
      h('p', { class: 'hint' }, 'Fields stay blank until the server has started once and written its defaults.')),
    others.length ? h('section', {}, h('h3', {}, 'All other server.properties'),
      h('table', {}, others.map(([k, val]) => {
        const i = h('input', { value: val }); i.addEventListener('change', () => dirty[k] = i.value);
        return h('tr', {}, h('td', {}, k), h('td', {}, i));
      }))) : null,
    h('div', { style: 'display:flex;justify-content:space-between' },
      h('button', { class: 'danger', onclick: del, disabled: d.status !== 'stopped' }, 'Delete server'),
      h('button', { class: 'primary', onclick: save }, 'Save settings')));
}

function viewMods(v) {
  const d = detail, c = d.cfg;
  const saveMods = safe(async mods => {
    await api('PUT', `/api/servers/${cur}`, { cfg: { ...c, mods }, props: {} });
    await select(cur);
  });
  const has = m => c.mods.includes(m);
    const results = h('div');
  const q = h('input', { placeholder: `Search Modrinth (server-side Fabric mods for ${c.mc_version})` });
  q.addEventListener('keydown', safe(async e => {
    if (e.key !== 'Enter') return;
    results.replaceChildren(h('p', { class: 'hint' }, 'Searching…'));
    const hits = await api('GET', `/api/mods/search?q=${encodeURIComponent(q.value)}&mc=${encodeURIComponent(c.mc_version)}`);
    results.replaceChildren(...hits.map(x => h('div', { class: 'hit' },
      h('img', { src: x.icon || '', alt: '', loading: 'lazy' }),
      h('div', {}, h('b', {}, x.title), h('small', {}, x.description)),
      h('button', { disabled: has(x.slug), onclick: () => saveMods([...c.mods, x.slug]) }, has(x.slug) ? 'Added' : 'Add'))));
    if (!hits.length) results.append(h('p', { class: 'hint' }, 'No matches.'));
  }));
  v.append(
    d.pending ? h('div', { class: 'note' }, 'Mod list changed. Mods are downloaded on the next start (or press Install now).') : null,
    h('section', {}, h('h3', {}, 'Bundles'),
      PRESETS.map(p => {
        const on = p.mods.every(has);
        const cb = h('input', { type: 'checkbox', checked: on });
        cb.addEventListener('change', () => saveMods(cb.checked ? [...new Set([...c.mods, ...p.mods])] : c.mods.filter(m => !p.mods.includes(m))));
        return h('label', { class: 'preset' }, cb, h('div', {}, h('b', {}, p.label), h('span', {}, p.desc)));
      })),
    h('section', {}, h('h3', {}, 'Managed mods (Modrinth)'),
      h('div', { class: 'chips' }, c.mods.map(m => h('span', { class: 'chip' }, m, h('button', { title: 'Remove', onclick: () => saveMods(c.mods.filter(x => x !== m)) }, '×')))),
      h('p', { class: 'hint' }, 'Required dependencies install automatically. The newest build for this Minecraft version is used.'),
      h('div', { style: 'margin-top:10px' }, h('button', { disabled: d.status !== 'stopped', onclick: () => act('install') }, 'Install / update now'))),
    h('section', {}, h('h3', {}, 'Add from Modrinth'), q, results),
    h('section', {}, h('h3', {}, 'Installed jars'),
      d.jars.length ? h('div', { class: 'mono' }, d.jars.map(j => h('div', {}, (d.managed.includes(j) ? '● ' : '○ ') + j))) : h('p', { class: 'hint' }, 'None yet.'),
      h('p', { class: 'hint' }, `● managed by the panel · ○ dropped in by hand (kept as-is). Folder: ${d.dir}/mods`)));
}

function viewBackups(v) {
  const d = detail;
  v.append(h('section', {}, h('h3', {}, 'World backups'),
    d.backups.length ? h('table', {}, d.backups.map(b => h('tr', {},
      h('td', {}, b.name), h('td', {}, fmtSize(b.size)), h('td', { style: 'text-align:right' }, new Date(b.at * 1000).toLocaleString()))))
      : h('p', { class: 'hint' }, 'No backups yet.'),
    h('p', { class: 'hint' }, `Saved in ${meta.data_dir || 'data'}/backups/${d.id}. A backup is also made automatically before a Minecraft version change. To restore: stop the server, then extract the archive into the server folder in place of the world folder.`),
    h('div', { style: 'margin-top:10px' }, h('button', { class: 'primary', onclick: () => act('backup') }, 'Back up now'))));
}

const VIEWS = { console: viewConsole, players: viewPlayers, settings: viewSettings, mods: viewMods, backups: viewBackups };

async function openNew() {
  $('#newDlg').showModal();
  await metaP;
  const sel = $('#nVer'); sel.replaceChildren(...meta.versions.map(v => h('option', { value: v }, v)));
  const pr = $('#nPrism');
  pr.replaceChildren(h('option', { value: '' }, '(none)'), ...meta.prism.filter(p => p.loader === 'fabric').map(p => h('option', { value: p.mc }, `${p.name} (${p.mc})`)));
  pr.onchange = () => { if (pr.value) { if (![...sel.options].some(o => o.value === pr.value)) sel.prepend(h('option', { value: pr.value }, pr.value)); sel.value = pr.value; } };
  $('#nPresets').replaceChildren(...PRESETS.map(p => h('label', { class: 'preset' }, h('input', { type: 'checkbox', checked: p.on, 'data-k': p.k }), h('div', {}, h('b', {}, p.label), h('span', {}, p.desc)))));
}

$('#newBtn').onclick = safe(openNew);
$('#newCancel').onclick = () => $('#newDlg').close();
$('#newForm').addEventListener('submit', safe(async e => {
  e.preventDefault();
  const mods = PRESETS.filter(p => $(`#nPresets [data-k="${p.k}"]`).checked).flatMap(p => p.mods);
  const r = await api('POST', '/api/servers', { name: $('#nName').value, mc_version: $('#nVer').value, memory_mb: Number($('#nMem').value), mods, eula: $('#nEula').checked, owner: $('#nOwner').value });
  $('#newDlg').close(); await refresh(); await select(r.id);
}));

(async () => {
  // Servers render right away; the network-backed meta (versions, public IP) arrives in parallel.
  metaP = api('GET', '/api/meta').then(m => {
    meta = m;
    $('#lan').textContent = `LAN ${meta.lan_ip}` + (meta.public_ip ? ` · Internet ${meta.public_ip}` : '');
    if (detail && tab !== 'console') renderMain(); else if (detail) $('#main .top')?.replaceWith(renderTop());
  }).catch(e => toast(e.message));
  await refresh();
  const [hid, htab] = decodeURIComponent(location.hash.slice(1)).split('/');
  if (Object.hasOwn(VIEWS, htab ?? '')) tab = htab;
  const first = servers.find(s => s.id === hid) ?? servers[0];
  if (first) await select(first.id);
  setInterval(() => document.hidden || safe(refresh)(), 2000);
  setInterval(pollLog, 1000);
})().catch(e => toast(e.message));
