// xterm.js renders the device stream; metadata lives in a separate line gutter.
const interactive = (() => {
  let terminal = null;
  let fit = null;
  let pendingReplay = 0;
  let pendingWrites = 0;
  let visible = false;
  let encoding = 'UTF-8';
  let decoder = null;
  let observer = null;
  let cursorMarker = null;
  let viewportMarker = null;
  let restoringScroll = false;
  let gutterFrame = 0;
  const metadata = new Map();

  function converter() {
    decoder = new TextDecoder(encoding === 'GBK' ? 'gbk' : 'utf-8');
  }

  function cursorLine() {
    const buffer = terminal.buffer.active;
    return buffer.baseY + buffer.cursorY;
  }

  function markCursor() {
    cursorMarker?.dispose();
    cursorMarker = terminal.buffer.active.type === 'normal' ? terminal.registerMarker(0) : null;
  }

  function annotate(item, displayed) {
    const buffer = terminal.buffer.active;
    if (buffer.type !== 'normal') { markCursor(); return; }
    const end = cursorLine();
    const start = cursorMarker && !cursorMarker.isDisposed ? cursorMarker.line : end;
    const first = Math.max(0, Math.min(start, end));
    const last = Math.max(first, displayed && end > start && buffer.cursorX === 0 ? end - 1 : Math.max(start, end));
    const byLine = new Map([...metadata].map(([marker, info]) => [marker.line, info]));
    for (let line = first; line <= last; line++) {
      let info = byLine.get(line);
      if (!info) {
        const marker = terminal.registerMarker(line - end);
        if (!marker) continue;
        info = { date: item.date, directions: new Set() };
        metadata.set(marker, info);
        marker.onDispose(() => metadata.delete(marker));
      }
      info.directions.add(item.direction);
    }
    markCursor();
  }

  function renderGutter() {
    gutterFrame = 0;
    if (!terminal || !visible || $('terminalGutter').hidden) return;
    const screen = $('terminalHost').querySelector('.xterm-screen');
    const lineHeight = screen?.getBoundingClientRect().height / terminal.rows;
    if (!(lineHeight > 0)) return;
    const buffer = terminal.buffer.active;
    const fragment = document.createDocumentFragment();
    if (buffer.type === 'normal') {
      for (const [marker, info] of metadata) {
        const row = marker.line - buffer.viewportY;
        if (row < 0 || row >= terminal.rows) continue;
        const element = document.createElement('div');
        element.className = 'terminal-gutter-row';
        element.style.top = `${row * lineHeight}px`;
        element.style.height = `${lineHeight}px`;
        if ($('timestamps').checked) {
          const time = document.createElement('span');
          time.className = 'gutter-time';
          time.textContent = timeString(info.date);
          element.append(time);
        }
        if ($('direction').checked) {
          const direction = document.createElement('span');
          direction.className = `gutter-direction ${info.directions.has('tx') ? 'tx' : 'rx'}`;
          direction.textContent = [...info.directions].map(value => value.toUpperCase()).join('/');
          element.append(direction);
        }
        fragment.append(element);
      }
    }
    $('terminalGutter').replaceChildren(fragment);
  }

  function scheduleGutter() {
    if (!gutterFrame && visible) gutterFrame = requestAnimationFrame(renderGutter);
  }

  function pinViewport() {
    viewportMarker?.dispose();
    viewportMarker = null;
    if (!$('autoScroll').checked && terminal.buffer.active.type === 'normal') {
      viewportMarker = terminal.registerMarker(terminal.buffer.active.viewportY - cursorLine());
    }
  }

  function syncScroll() {
    restoringScroll = true;
    if ($('autoScroll').checked) terminal.scrollToBottom();
    else if (viewportMarker && !viewportMarker.isDisposed) terminal.scrollToLine(viewportMarker.line);
    restoringScroll = false;
    scheduleGutter();
  }

  function write(item, historical = false) {
    if (!terminal || item.direction === 'sys') return;
    const displayed = item.direction !== 'tx' || $('localEcho').checked;
    const data = displayed ? (encoding === 'UTF-8' ? item.bytes : decoder.decode(item.bytes, { stream: true })) : '';
    pendingWrites++;
    if (historical) pendingReplay++;
    terminal.write(data, () => {
      annotate(item, displayed);
      syncScroll();
      pendingWrites--;
      if (historical) pendingReplay--;
    });
  }

  function resize() {
    if (!terminal || !visible) return;
    // FitAddon measures its immediate parent. terminalHost has no padding.
    fit.fit();
    scheduleGutter();
  }

  function options() {
    if (!terminal) return;
    const gutter = $('terminalGutter');
    gutter.hidden = !$('timestamps').checked && !$('direction').checked;
    gutter.classList.toggle('show-time', $('timestamps').checked);
    gutter.classList.toggle('show-direction', $('direction').checked);
    // Set the local VT wrap mode without injecting bytes into the serial device.
    terminal.write($('wrap').checked ? '\x1b[?7h' : '\x1b[?7l');
    pinViewport();
    syncScroll();
    resize();
  }

  function show(items) {
    visible = true;
    $('interactiveTerminal').hidden = false;
    if (!terminal) {
      if (!globalThis.Terminal || !globalThis.FitAddon) { toast('终端组件未安装，请运行 npm install'); return; }
      terminal = new Terminal({
        fontFamily: 'JetBrains Mono, DejaVu Sans Mono, monospace', fontSize: Number($('fontSize').value),
        scrollback: 10000, cursorBlink: true, convertEol: false,
        theme: { background: '#11151b', foreground: '#d4dbe6', cursor: '#60d5a0', selectionBackground: '#345849' },
      });
      fit = new FitAddon.FitAddon();
      terminal.loadAddon(fit);
      terminal.open($('terminalHost'));
      terminal.onData(data => { if (!pendingReplay && visible) queueTerminalInput(data); });
      terminal.onBinary(data => { if (!pendingReplay && visible) queueTerminalInput(data, true); });
      terminal.onScroll(() => {
        if (!pendingWrites && !restoringScroll) pinViewport();
        scheduleGutter();
      });
      terminal.onResize(scheduleGutter);
      terminal.buffer.onBufferChange(scheduleGutter);
      observer = new ResizeObserver(resize);
      observer.observe($('terminalHost'));
      document.fonts.ready.then(resize);
      converter();
      options();
      reset(items);
    } else options();
    resize();
    terminal.focus();
  }

  function reset(items = []) {
    if (!terminal) return;
    cursorMarker?.dispose();
    viewportMarker?.dispose();
    for (const marker of metadata.keys()) marker.dispose();
    metadata.clear();
    terminal.reset();
    converter();
    markCursor();
    pinViewport();
    terminal.write($('wrap').checked ? '\x1b[?7h' : '\x1b[?7l');
    for (const item of items) write(item, true);
    scheduleGutter();
  }

  function hide() { visible = false; $('interactiveTerminal').hidden = true; }
  function append(item, historical = false) { if (terminal) write(item, historical); }
  function focus() { if (terminal && visible) terminal.focus(); }
  function settings(value, fontSize) {
    if (encoding !== value || !decoder) {
      encoding = value;
      converter();
    }
    if (terminal) {
      terminal.options.fontSize = Number(fontSize);
      resize();
    }
  }

  return { show, hide, append, reset, settings, focus, options };
})();
