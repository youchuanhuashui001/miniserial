const $ = id => document.getElementById(id);
const icon = name => `<svg aria-hidden="true"><use href="#icon-${name}"/></svg>`;
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const endings = { none: '', lf: '\n', cr: '\r', crlf: '\r\n' };
const defaultCommands = [
  { id: '1', name: '查看系统信息', group: '系统命令', body: 'uname -a', format: 'text', ending: 'lf' },
  { id: '2', name: '查看内存', group: '系统命令', body: 'free -m', format: 'text', ending: 'lf' },
  { id: '3', name: '查看磁盘空间', group: '系统命令', body: 'df -h', format: 'text', ending: 'lf' },
  { id: '4', name: '查看内核日志', group: '系统命令', body: 'dmesg | tail -20', format: 'text', ending: 'lf' },
  { id: '5', name: 'Flash ID', group: '硬件调试', body: 'sf probe', format: 'text', ending: 'lf' },
  { id: '6', name: '读取寄存器', group: '硬件调试', body: 'devmem 0x10000000', format: 'text', ending: 'lf' },
  { id: '7', name: '版本查询', group: 'AT 指令', body: 'AT+GMR', format: 'text', ending: 'crlf' },
];
function readStorage(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; }
}
function persist(key, value) {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch { toast('无法写入本地存储'); }
}
let commands = readStorage('miniserial.commands', defaultCommands);
let history = readStorage('miniserial.history', []);
let settings = readStorage('miniserial.settings', { port: '/dev/ttyUSB0', baud: '115200', bits: '8', parity: 'N', stop: '1', flow: 'None', fontSize: '13', localEcho: false, rts: true, dtr: true, encoding: 'UTF-8' });
let connected = false;
let serviceAvailable = null;
let connectionBusy = false;
let reconnecting = false;
let fileSending = false;
let repeatGeneration = 0;
let inputBusy = false;
let cursor = 0;
let backendInstance = null;
let historyTarget = 0;
let rxOffset = 0;
let txOffset = 0;
let terminalSend = Promise.resolve();
let connectedAt = Date.now();
let viewMode = 'terminal';
let sendMode = 'text';
let editingId = null;
let paused = false;
let received = 0;
let transmitted = 0;
let logs = [];
let retainedBytes = 0;
const maxLogRecords = 10000;
const maxLogBytes = 8 * 1024 * 1024;
let repeatTimer = null;
let toastTimer = null;
let renderedLength = 0;
let displayEncoding = null;
let textDecoders = {};
let ansiStates = {};
const configIds = ['port', 'baud', 'bits', 'parity', 'stop', 'flow'];
const preferenceIds = ['fontSize', 'localEcho', 'rts', 'dtr', 'encoding', 'autoReconnect'];
for (const id of [...configIds, ...preferenceIds]) {
  const control = $(id);
  if (settings[id] !== undefined) {
    if (control.type === 'checkbox') control.checked = settings[id];
    else control.value = settings[id];
  }
  control.addEventListener('change', () => {
    settings[id] = control.type === 'checkbox' ? control.checked : control.value;
    persist('miniserial.settings', settings);
    applySettings();
    if (connected && (id === "rts" || id === "dtr" || id === "autoReconnect")) {
      api("/api/serial/controls", { [id]: control.checked }).catch(error => toast(error.message));
    }
  });
}
function toast(message) {
  $('toast').textContent = message;
  $('toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $('toast').hidden = true, 2500);
}
function applySettings() {
  $('terminalLog').style.fontSize = `${$('fontSize').value}px`;
  interactive.settings($('encoding').value, $('fontSize').value);
  if (displayEncoding !== $('encoding').value) {
    displayEncoding = $('encoding').value;
    textDecoders = {};
    ansiStates = {};
    for (const item of logs) item.text = decodeLog(item);
    renderLogs();
  }
  $('serialSummary').textContent = `${$('port').value} · ${$('baud').value} · ${$('bits').value}${$('parity').value}${$('stop').value}`;
  $('terminalDevice').textContent = $('port').value.split('/').pop();
  document.querySelector('.statusbar>div:last-child>span').textContent = $('encoding').value;
}
function timeString(date) {
  return date.toLocaleTimeString('en-GB', { hour12: false }) + '.' + String(date.getMilliseconds()).padStart(3, '0');
}
function formatBytes(count) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let unit = 0;
  while (count >= 1024 && unit < units.length - 1) { count /= 1024; unit++; }
  return `${unit ? count.toFixed(2) : count} ${units[unit]}`;
}
function hex(bytes) { return [...bytes].map(byte => byte.toString(16).padStart(2, '0').toUpperCase()).join(' '); }
function toBytes(body, format, ending) {
  let bytes;
  if (format === 'hex') {
    const clean = body.replace(/0x/gi, '').replace(/\s+/g, '');
    if (!clean || clean.length % 2 || /[^0-9a-f]/i.test(clean)) throw new Error('HEX 数据需要由完整的十六进制字节组成，例如 01 0A FF。');
    bytes = Uint8Array.from(clean.match(/.{2}/g), pair => parseInt(pair, 16));
  } else {
    if (!body.length) throw new Error('请输入要发送的数据。');
    bytes = encoder.encode(body);
  }
  return Uint8Array.from([...bytes, ...encoder.encode(endings[ending] ?? '')]);
}
function log(direction, data, tone = '', date = new Date(), historical = false) {
  const bytes = typeof data === 'string' ? encoder.encode(data) : data;
  const item = { direction, bytes, tone, date };
  item.text = decodeLog(item);
  if (!paused) interactive.append(item, historical);
  logs.push(item);
  retainedBytes += bytes.length;
  let removed = 0;
  while (logs.length > maxLogRecords || retainedBytes > maxLogBytes) {
    retainedBytes -= logs.shift().bytes.length;
    removed++;
  }
  if (removed) {
    renderedLength = Math.max(0, renderedLength - removed);
    if (!paused && !$('logSearch').value) {
      const terminal = $('terminalLog');
      for (let i = 0; i < removed && terminal.firstElementChild; i++) terminal.firstElementChild.remove();
    }
  }

}
function decodeLog(item) {
  if (item.direction === 'sys') return decoder.decode(item.bytes);
  if (!textDecoders[item.direction]) {
    textDecoders[item.direction] = new TextDecoder(displayEncoding === 'GBK' ? 'gbk' : displayEncoding === 'ASCII' ? 'ascii' : 'utf-8');
  }
  const text = textDecoders[item.direction].decode(item.bytes, { stream: true });
  return stripAnsi(text, item.direction);
}
// Text logs omit terminal control sequences, even when split between serial reads.
function stripAnsi(text, direction) {
  let state = ansiStates[direction] || 'text';
  let result = '';
  for (const char of text) {
    const code = char.charCodeAt(0);
    switch (state) {
      case 'text':
        if (char === '\x1b') state = 'escape';
        else if (char === '\x9b') state = 'csi';
        else if (['\x90', '\x98', '\x9d', '\x9e', '\x9f'].includes(char)) state = 'string';
        else if (code >= 32 || char === '\n' || char === '\r' || char === '\t') result += char;
        break;
      case 'escape':
        if (char === '[') state = 'csi';
        else if (']PX^_'.includes(char)) state = 'string';
        else if (code >= 32 && code <= 47) state = 'intermediate';
        else state = char === '\x1b' ? 'escape' : 'text';
        break;
      case 'intermediate':
        if (char === '\x1b') state = 'escape';
        else if (code >= 48) state = 'text';
        break;
      case 'csi':
        if (char === '\x1b') state = 'escape';
        else if (code >= 64 && code <= 126) state = 'text';
        break;
      case 'string':
        if (char === '\x07' || char === '\x9c') state = 'text';
        else if (char === '\x1b') state = 'stringEscape';
        break;
      case 'stringEscape':
        if (char === '\\') state = 'text';
        else if (char !== '\x1b') state = 'string';
        break;
    }
  }
  ansiStates[direction] = state;
  return result;
}
function logText(item) {
  if (viewMode === 'hex' && item.direction !== 'sys') return hex(item.bytes);
  return item.text.replace(/\r\n/g, '\n').replace(/\r/g, '').replace(/\n$/, '');
}
function createLogLine(item, text, search) {
  const row = document.createElement('div');
  row.className = `log-line ${item.direction} ${item.tone}`;
  if ($('timestamps').checked) {
    const time = document.createElement('span'); time.className = 'log-time'; time.textContent = timeString(item.date); row.append(time);
  }
  if ($('direction').checked) {
    const direction = document.createElement('span'); direction.className = `log-direction ${item.direction}`; direction.textContent = item.direction === 'sys' ? 'SYS' : item.direction.toUpperCase(); row.append(direction);
  }
  const content = document.createElement('span'); content.className = 'log-text';
  if (search) {
    const lower = text.toLowerCase(); let from = 0; let at = lower.indexOf(search);
    while (at >= 0) {
      content.append(document.createTextNode(text.slice(from, at)));
      const mark = document.createElement('mark'); mark.textContent = text.slice(at, at + search.length); content.append(mark);
      from = at + search.length; at = lower.indexOf(search, from);
    }
    content.append(document.createTextNode(text.slice(from)));
  } else content.textContent = text;
  row.append(content); return row;
}
function renderLogs(reset = true) {
  if (viewMode === 'terminal') {
    if (!paused) renderedLength = logs.length;
    return;
  }
  const el = $('terminalLog');
  const search = $('logSearch').value.toLowerCase();
  const visible = paused ? logs.slice(0, renderedLength) : logs;
  if (reset || search || el.querySelector('.log-empty')) { el.replaceChildren(); reset = true; }
  const fragment = document.createDocumentFragment();
  const entries = reset ? visible : visible.slice(renderedLength);
  let matched = 0;
  for (const item of entries) {
    const text = logText(item);
    if (search && !text.toLowerCase().includes(search)) continue;
    ++matched;
    fragment.append(createLogLine(item, text, search));
  }
  el.append(fragment);
  if (!el.children.length) {
    const empty = document.createElement('div'); empty.className = 'log-empty'; empty.innerHTML = icon('terminal');
    const text = document.createElement('span'); text.textContent = search ? '未找到匹配内容' : '等待串口数据…'; empty.append(text); el.append(empty);
  }
  if (!paused) renderedLength = logs.length;
  $('matchCount').textContent = search ? `${matched} 条匹配` : '';
  el.classList.toggle('wrapped', $('wrap').checked);
  if ($('autoScroll').checked && !search) el.scrollTop = el.scrollHeight;
}
function updateConnection() {
  $('connectionBadge').classList.toggle('offline', !connected);
  $('connectionBadge').lastElementChild.textContent = connected ? '已连接' : reconnecting ? '等待重连' : '未连接';
  $('connect').classList.toggle('offline', !connected);
  $('connect').lastElementChild.textContent = connected ? '断开连接' : reconnecting ? '取消重连' : '连接串口';
  $('bottomStatus').textContent = connected ? '已连接' : reconnecting ? '等待重连' : '未连接';
  $('statusDot').classList.toggle('offline', !connected);
  $('terminalStatus').firstChild.textContent = paused ? '已暂停 ' : connected ? '接收中 ' : '未连接 ';
  $('terminalStatus').lastElementChild.style.color = connected && !paused ? 'var(--green)' : 'var(--dim)';
  for (const id of configIds) $(id).disabled = connected || reconnecting;
  $('baudToggle').disabled = connected || reconnecting;
  if (connected || reconnecting) closeBaudList();
  $('connect').disabled = !serviceAvailable || connectionBusy;
  $('send').disabled = !connected || inputBusy || fileSending || !serviceAvailable;
  $('sendFile').disabled = !connected || fileSending || !serviceAvailable;
  $('sendBreak').disabled = !connected || !serviceAvailable;
  renderCommands();
}
async function api(path, data) {
  const response = await fetch(path, {
    method: data === undefined ? 'GET' : 'POST',
    headers: data === undefined ? {} : { 'Content-Type': 'application/json' },
    body: data === undefined ? undefined : JSON.stringify(data),
    signal: AbortSignal.timeout(data === undefined ? 5000 : 300000),
  });
  const result = await response.json();
  if (!response.ok) throw new Error(result.error || '串口服务请求失败');
  return result;
}
function bytesFromHex(value) {
  const bytes = new Uint8Array(value.length / 2);
  for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(value.slice(i * 2, i * 2 + 2), 16);
  return bytes;
}
async function sendData(body, format, ending, remember = true) {
  if (!connected || !serviceAvailable) { toast('请先连接串口'); return false; }
  if (fileSending) { toast('文件正在发送'); return false; }
  try {
    const bytes = toBytes(body, format, ending);
    const payload = format === 'hex' ? { hex: hex(bytes) } : { text: body + (endings[ending] ?? ''), encoding: $('encoding').value };
    await api('/api/serial/send', payload);
    if (remember) {
      history = [{ body, format, ending }, ...history.filter(item => item.body !== body || item.format !== format)].slice(0, 50);
      persist('miniserial.history', history);
    }
    return true;
  } catch (error) { toast(error.message); return false; }
}
function queueTerminalInput(data, binary = false) {
  if (!connected || !serviceAvailable || fileSending) return;
  const payload = binary ? { hex: hex(Uint8Array.from(data, char => char.charCodeAt(0))) } : { text: data, encoding: $('encoding').value };
  terminalSend = terminalSend.then(() => api('/api/serial/send', payload)).catch(error => toast(error.message));
}
function stopRepeat() {
  ++repeatGeneration;
  clearTimeout(repeatTimer); repeatTimer = null;
  $('send').querySelector('span').textContent = '发送';
}
async function sendInput(clear = false) {
  if (repeatTimer) { stopRepeat(); toast('已停止定时发送'); return; }
  if (inputBusy || fileSending) return;
  const body = $('message').value;
  const ending = $('ending').value;
  const mode = sendMode;
  inputBusy = true;
  $('send').disabled = true;
  const success = await sendData(body, mode, ending);
  inputBusy = false;
  $('send').disabled = !connected || !serviceAvailable;
  if (!success) return;
  if (clear && $('message').value === body) $('message').value = '';
  if ($('repeat').checked) {
    const interval = Math.max(100, Number($('interval').value) || 1000);
    const generation = ++repeatGeneration;
    const tick = async () => {
      if (!repeatTimer || generation !== repeatGeneration) return;
      const ok = await sendData(body, mode, ending, false);
      if (generation !== repeatGeneration) return;
      if (repeatTimer && ok) repeatTimer = setTimeout(tick, interval);
      else stopRepeat();
    };
    repeatTimer = setTimeout(tick, interval);
    $('send').querySelector('span').textContent = '停止';
  }
}
async function refreshPorts(showToast = false) {
  try {
    const result = await api('/api/serial/ports');
    $('portList').replaceChildren(...result.ports.map(port => {
      const option = document.createElement('option'); option.value = port.device; option.label = port.description; return option;
    }));
    if (!$('port').value && result.ports.length) $('port').value = result.ports[0].device;
    applySettings();
    if (showToast) toast(`发现 ${result.ports.length} 个串口`);
  } catch (error) { if (showToast) toast(error.message); }
}
function updateService(available) {
  if (available === serviceAvailable) return;
  serviceAvailable = available;
  $('serviceStatus').textContent = available ? '本地串口' : '服务离线';
  document.querySelector('.demo-label').classList.toggle('ready', available);
  document.querySelector('.demo-label').classList.toggle('error', !available);
  if (!available) stopRepeat();
  updateConnection();
}
function applyBackendState(state) {
  const changed = connected !== state.connected;
  const reconnectChanged = reconnecting !== state.reconnecting;
  reconnecting = Boolean(state.reconnecting);
  if (changed) { rxOffset = 0; txOffset = 0; }
  connected = state.connected;
  if (state.connectedAt) connectedAt = state.connectedAt;
  if (changed && connected && state.config) {
    for (const id of [...configIds, 'dtr', 'rts', 'autoReconnect']) {
      if ($(id).type === 'checkbox') $(id).checked = Boolean(state.config[id]);
      else $(id).value = state.config[id];
    }
    applySettings();
  }
  if (!connected && changed) stopRepeat();
  if (changed || reconnectChanged) updateConnection();
  received = state.rxBytes;
  transmitted = state.txBytes;
  $('rxCount').textContent = formatBytes(Math.max(0, received - rxOffset));
  $('txCount').textContent = formatBytes(Math.max(0, transmitted - txOffset));
  recorder.update(state.recording, true);
}
async function poll() {
  let delay = 100;
  try {
    let state = await api(`/api/serial/state?after=${cursor}`);
    if (backendInstance && backendInstance !== state.instance) {
      cursor = 0; logs = []; retainedBytes = 0; renderedLength = 0; textDecoders = {}; ansiStates = {};
      interactive.reset(); renderLogs();
      state = await api('/api/serial/state?after=0');
    }
    if (backendInstance !== state.instance) historyTarget = state.latest;
    backendInstance = state.instance;
    updateService(true);
    if (cursor && cursor < state.earliest - 1) log('sys', '部分历史内容已超过界面缓存范围，请查看磁盘日志。');
    for (const item of state.events) log(item.direction, bytesFromHex(item.hex), '', new Date(item.timestamp), item.sequence <= historyTarget);
    if (state.events.length && !paused) renderLogs(false);
    cursor = state.cursor;
    applyBackendState(state);
    if (state.cursor < state.latest) delay = 0;
    else if (!connected) delay = 500;
  } catch {
    updateService(false);
    recorder.update(null, false);
    delay = 1000;
  }
  setTimeout(poll, delay);
}
function renderCommands() {
  const container = $('commandGroups'); container.replaceChildren();
  $('commandCount').textContent = commands.length;
  const search = $('commandSearch').value.toLowerCase(); const groups = new Map();
  for (const command of commands) {
    if (search && !`${command.name} ${command.body} ${command.group}`.toLowerCase().includes(search)) continue;
    if (!groups.has(command.group)) groups.set(command.group, []);
    groups.get(command.group).push(command);
  }
  for (const [group, items] of groups) {
    const heading = document.createElement('div'); heading.className = 'group-heading';
    const title = document.createElement('span'); title.textContent = group; heading.append(title); container.append(heading);
    for (const command of items) {
      const card = document.createElement('div'); card.className = 'command-card';
      const info = document.createElement('div'); info.className = 'command-info';
      const name = document.createElement('div'); name.className = 'command-name'; name.textContent = command.name; name.title = command.name;
      const preview = document.createElement('div'); preview.className = 'command-preview'; preview.textContent = command.body; preview.title = command.body; info.append(name, preview);
      const edit = document.createElement('button'); edit.className = 'icon-button'; edit.innerHTML = icon('edit'); edit.title = `编辑 ${command.name}`; edit.setAttribute('aria-label', edit.title); edit.addEventListener('click', () => openCommand(command));
      const run = document.createElement('button'); run.className = 'run-command'; run.innerHTML = icon('play'); run.title = `发送 ${command.name}`; run.setAttribute('aria-label', run.title); run.disabled = !connected || fileSending || !serviceAvailable;
      run.addEventListener('click', async () => { run.disabled = true; if (await sendData(command.body, command.format, command.ending)) toast(`已发送：${command.name}`); run.disabled = !connected || fileSending || !serviceAvailable; });
      card.append(info, edit, run); container.append(card);
    }
  }
  if (!groups.size) { const empty = document.createElement('div'); empty.className = 'empty-commands'; empty.textContent = search ? '没有匹配的命令' : '暂无快捷命令'; container.append(empty); }
}
function openCommand(command = null, body = '') {
  editingId = command?.id ?? null;
  $('commandDialogTitle').textContent = editingId ? '编辑快捷命令' : '新建快捷命令';
  $('commandName').value = command?.name ?? '';
  $('commandGroup').value = command?.group ?? '自定义命令';
  $('commandBody').value = command?.body ?? body;
  $('commandFormat').value = command?.format ?? sendMode;
  $('commandEnding').value = command?.ending ?? $('ending').value;
  $('deleteCommand').hidden = !editingId; $('commandError').textContent = '';
  $('groups').replaceChildren(...[...new Set(commands.map(item => item.group))].map(group => { const option = document.createElement('option'); option.value = group; return option; }));
  $('commandDialog').showModal(); $('commandName').focus();
}
function saveCommands() { persist('miniserial.commands', commands); renderCommands(); }
function download(name, content, type) {
  const url = URL.createObjectURL(new Blob([content], { type })); const a = document.createElement('a'); a.href = url; a.download = name; a.click(); setTimeout(() => URL.revokeObjectURL(url), 1000);
}
function exportText() { return logs.map(item => `[${timeString(item.date)}] ${item.direction.toUpperCase()} ${logText(item)}`).join('\n'); }
const baudRates = [300, 600, 1200, 2400, 4800, 9600, 14400, 19200, 28800, 38400, 57600, 115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, 2500000, 3000000, 4000000];
function closeBaudList() {
  $('baudList').hidden = true;
  $('baud').setAttribute('aria-expanded', 'false');
  $('baudToggle').setAttribute('aria-expanded', 'false');
}
function openBaudList(focusOption = false) {
  if ($('baud').disabled) return;
  $('baudList').hidden = false;
  $('baud').setAttribute('aria-expanded', 'true');
  $('baudToggle').setAttribute('aria-expanded', 'true');
  const options = [...$('baudList').querySelectorAll('button')];
  for (const option of options) option.setAttribute('aria-selected', String(option.value === $('baud').value));
  $('baudList').scrollTop = 0;
  if (focusOption) (options.find(option => option.value === $('baud').value) || options[0]).focus();
}
for (const rate of baudRates) {
  const option = document.createElement('button');
  option.type = 'button';
  option.value = String(rate);
  option.textContent = String(rate);
  option.setAttribute('role', 'option');
  option.setAttribute('aria-selected', 'false');
  option.addEventListener('click', () => {
    $('baud').value = option.value;
    $('baud').dispatchEvent(new Event('change'));
    closeBaudList();
    $('baud').focus();
  });
  $('baudList').append(option);
}
$('baudToggle').addEventListener('click', () => $('baudList').hidden ? openBaudList() : closeBaudList());
$('baudField').addEventListener('keydown', event => {
  if (event.key === 'Escape') { closeBaudList(); $('baud').focus(); return; }
  if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
  event.preventDefault();
  if ($('baudList').hidden || !$('baudList').contains(document.activeElement)) {
    openBaudList(true);
    return;
  }
  const options = [...$('baudList').querySelectorAll('button')];
  const index = options.indexOf(document.activeElement);
  options[Math.max(0, Math.min(options.length - 1, index + (event.key === 'ArrowDown' ? 1 : -1)))].focus();
});
document.addEventListener('pointerdown', event => { if (!$('baudField').contains(event.target)) closeBaudList(); });
$('baudField').addEventListener('focusout', event => { if (event.relatedTarget && !$('baudField').contains(event.relatedTarget)) closeBaudList(); });
$('connect').addEventListener('click', async () => {
  if (connectionBusy) return;
  connectionBusy = true;
  updateConnection();
  try {
    if (connected || reconnecting) await api('/api/serial/disconnect', {});
    else {
      const config = Object.fromEntries(configIds.map(id => [id, $(id).value]));
      config.rts = $('rts').checked; config.dtr = $('dtr').checked; config.autoReconnect = $('autoReconnect').checked;
      await api('/api/serial/connect', { config, logging: recorder.settingsForConnection() });
    }
    const state = await api(`/api/serial/state?after=${cursor}`);
    applyBackendState(state);
    if (connected && viewMode === 'terminal') interactive.focus();
  } catch (error) { toast(error.message); }
  finally { connectionBusy = false; updateConnection(); }
});
$('refreshPorts').addEventListener('click', () => refreshPorts(true));
$('sendBreak').addEventListener('click', async () => {
  try { await api('/api/serial/controls', { break: true }); toast('已发送 BREAK 信号'); }
  catch (error) { toast(error.message); }
});
for (const id of ['timestamps', 'direction', 'wrap', 'autoScroll']) $(id).addEventListener('change', () => {
  interactive.options();
  renderLogs();
});
function setupMode(id, callback) {
  $(id).addEventListener('click', event => {
    const button = event.target.closest('button[data-mode]'); if (!button) return;
    for (const item of $(id).querySelectorAll('button')) { item.classList.toggle('active', item === button); item.setAttribute('aria-pressed', String(item === button)); }
    callback(button.dataset.mode);
  });
  for (const item of $(id).querySelectorAll('button')) item.setAttribute('aria-pressed', String(item.classList.contains('active')));
}
setupMode('viewMode', mode => {
  viewMode = mode;
  $('terminalLog').hidden = mode === 'terminal';
  if (mode === 'terminal') interactive.show(paused ? logs.slice(0, renderedLength) : logs);
  else { interactive.hide(); renderLogs(); }
});
setupMode('sendMode', mode => { sendMode = mode; stopRepeat(); $('message').placeholder = mode === 'hex' ? '输入 HEX 字节，例如 01 0A FF…' : '输入命令或数据…'; });
$('pause').addEventListener('click', () => {
  paused = !paused; $('pause').innerHTML = icon(paused ? 'play' : 'pause'); $('pause').title = paused ? '恢复显示' : '暂停显示'; $('pause').setAttribute('aria-label', $('pause').title); $('pause').setAttribute('aria-pressed', paused);
  if (!paused) { renderLogs(); interactive.reset(logs); } updateConnection();
});
$('clear').addEventListener('click', () => { logs = []; retainedBytes = 0; renderedLength = 0; rxOffset = received; txOffset = transmitted; $('rxCount').textContent = '0 B'; $('txCount').textContent = '0 B'; interactive.reset(); renderLogs(); toast('终端已清空，磁盘日志不受影响'); });
$('copy').addEventListener('click', async () => {
  try { await navigator.clipboard.writeText(exportText()); toast('日志已复制'); } catch { const input = document.createElement('textarea'); input.value = exportText(); document.body.append(input); input.select(); const ok = document.execCommand('copy'); input.remove(); toast(ok ? '日志已复制' : '复制失败，请导出日志'); }
});
$('export').addEventListener('click', () => { download('miniserial-log.txt', exportText(), 'text/plain;charset=utf-8'); toast('日志已导出'); });
$('searchToggle').addEventListener('click', () => { if (viewMode === 'terminal') $('viewMode').querySelector('[data-mode=text]').click(); $('logSearchBar').hidden = !$('logSearchBar').hidden; if (!$('logSearchBar').hidden) $('logSearch').focus(); else { $('logSearch').value = ''; renderLogs(); } });
$('closeSearch').addEventListener('click', () => { $('logSearchBar').hidden = true; $('logSearch').value = ''; renderLogs(); });
$('logSearch').addEventListener('input', () => renderLogs());
$('commandSearch').addEventListener('input', renderCommands);
$('addCommand').addEventListener('click', () => openCommand()); $('newCommand').addEventListener('click', () => openCommand());
$('saveFromInput').addEventListener('click', () => openCommand(null, $('message').value));
$('commandForm').addEventListener('submit', event => {
  event.preventDefault();
  const item = { id: editingId ?? (globalThis.crypto?.randomUUID?.() ?? String(Date.now())), name: $('commandName').value.trim(), group: $('commandGroup').value.trim() || '自定义命令', body: $('commandBody').value, format: $('commandFormat').value, ending: $('commandEnding').value };
  if (!item.name) { $('commandError').textContent = '请输入命令名称。'; return; }
  try { toBytes(item.body, item.format, item.ending); } catch (error) { $('commandError').textContent = error.message; return; }
  if (editingId) commands = commands.map(command => command.id === editingId ? item : command); else commands.push(item);
  saveCommands(); $('commandDialog').close(); toast('快捷命令已保存');
});
$('deleteCommand').addEventListener('click', () => { commands = commands.filter(command => command.id !== editingId); saveCommands(); $('commandDialog').close(); toast('快捷命令已删除'); });
$('repeat').addEventListener('change', () => { $('intervalField').hidden = !$('repeat').checked; if (!$('repeat').checked) stopRepeat(); });
$('send').addEventListener('click', () => { void sendInput(false); });
$('message').addEventListener('keydown', event => {
  if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
    event.preventDefault();
    void sendInput(true);
  }
});
$('sendHistory').addEventListener('click', () => {
  const list = $('historyList'); list.replaceChildren();
  if (!history.length) { const message = document.createElement('p'); message.className = 'dialog-description'; message.textContent = '暂无发送历史'; list.append(message); }
  for (const item of history) {
    const button = document.createElement('button'); button.className = 'history-item'; button.textContent = item.body;
    button.addEventListener('click', () => { $('message').value = item.body; $('ending').value = item.ending; $('sendMode').querySelector(`[data-mode="${item.format}"]`).click(); $('historyDialog').close(); $('message').focus(); }); list.append(button);
  }
  $('historyDialog').showModal();
});
$('sendFile').addEventListener('click', () => $('fileInput').click());
$('fileInput').addEventListener('change', async () => {
  const file = $('fileInput').files[0]; if (!file || fileSending) return;
  stopRepeat(); fileSending = true; updateConnection();
  $('sendFile').textContent = '发送中…';
  try {
    const response = await fetch('/api/serial/file', { method: 'POST', headers: { 'Content-Type': 'application/octet-stream' }, body: file });
    const result = await response.json();
    if (!response.ok) throw new Error(result.error);
    toast(`文件发送完成：${file.name} (${formatBytes(result.sent)})`);
  } catch (error) { toast(`文件发送中断：${error.message}`); }
  finally { fileSending = false; $('fileInput').value = ''; $('sendFile').innerHTML = `${icon('file')} 文件`; updateConnection(); }
});
$('settingsButton').addEventListener('click', () => $('settingsDialog').showModal());
$('commandTransfer').addEventListener('click', () => $('transferDialog').showModal());
$('exportCommands').addEventListener('click', () => { download('miniserial-commands.json', JSON.stringify(commands, null, 2), 'application/json'); toast('命令库已导出'); });
$('importCommands').addEventListener('click', () => $('importInput').click());
$('importInput').addEventListener('change', async () => {
  const file = $('importInput').files[0]; if (!file) return;
  try {
    const items = JSON.parse(await file.text());
    if (!Array.isArray(items) || items.some(item => !item || typeof item.name !== 'string' || !item.name.trim() || typeof item.body !== 'string' || typeof item.group !== 'string' || !['text', 'hex'].includes(item.format) || !Object.hasOwn(endings, item.ending))) throw new Error();
    for (const item of items) toBytes(item.body, item.format, item.ending);
    commands.push(...items.map((item, i) => ({ ...item, id: globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${i}` }))); saveCommands(); toast(`已导入 ${items.length} 条命令`); $('transferDialog').close();
  } catch { toast('命令库格式无效，请选择 Miniserial 导出的 JSON'); }
  $('importInput').value = '';
});
for (const button of document.querySelectorAll('[data-close]')) button.addEventListener('click', () => $(button.dataset.close).close());
setInterval(() => { const seconds = connected ? Math.floor((Date.now() - connectedAt) / 1000) : 0; $('elapsed').textContent = [Math.floor(seconds / 3600), Math.floor(seconds / 60) % 60, seconds % 60].map(value => String(value).padStart(2, '0')).join(':'); }, 1000);
applySettings(); updateConnection();
recorder.init();
$('viewMode').querySelector('[data-mode=terminal]').click();
void api('/api/log/config').then(config => recorder.setDefaultDirectory(config.directory)).catch(() => {});
void refreshPorts();
void poll();
