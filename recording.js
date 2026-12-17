// The serial backend owns all recording state and persists bytes without a browser.
const recorder = (() => {
  let current = null;
  let busy = false;
  let available = false;

  function settingsForConnection() {
    const saved = readStorage('miniserial.recordingSettings', {});
    return { directory: saved.directory || $('recordingDirectory').value,
      sizeMB: Math.min(300, Number(saved.sizeMB || $('recordingSize').value || 100)) };
  }

  function formatSize(bytes) {
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let unit = 0;
    while (bytes >= 1024 && unit < units.length - 1) { bytes /= 1024; ++unit; }
    return `${unit ? bytes.toFixed(2) : bytes} ${units[unit]}`;
  }

  function update(state, serviceAvailable = true) {
    if (state) current = state;
    available = serviceAvailable;
    const active = current?.active;
    const error = current?.error;
    $('recordingButton').classList.toggle('active', Boolean(active && !error));
    $('recordingButton').classList.toggle('error', Boolean(error));
    $('recordingLabel').textContent = error ? '日志写入异常' : busy ? '正在处理' : active ? '正在记录' : '日志未记录';
    $('recordingInfo').hidden = !current?.file;
    $('recordingInfo').textContent = formatSize(current?.retainedBytes ?? current?.bytes ?? 0);
    $('recordingInfo').title = current?.retainedBytes === undefined ? '累计写入' : '当前保留容量';
    $('recordingDetails').hidden = !current?.file && !error;
    $('recordingFile').textContent = current?.file || '—';
    $('recordingBytes').textContent = formatSize(current?.bytes || 0);
    $('recordingRetained').textContent = `${current?.retainedBytes === undefined ? '—' : formatSize(current.retainedBytes)} / 300 MB`;
    $('recordingError').textContent = error ? `${error}（${current.pending} 条待写入，自动重试）` : '';
    $('recordingDirectory').disabled = Boolean(active || busy);
    $('recordingSize').disabled = Boolean(active || busy);
    $('recordingAction').disabled = !available || busy;
    $('recordingAction').textContent = active ? '停止记录' : '开始记录';
    $('recordingDescription').textContent = available ? '完整记录 RX、TX 和系统事件。关闭页面、暂停显示或清空终端时，后台持续写入磁盘。' : '请运行 python3 server.py，并通过本地服务打开 Miniserial。';
  }

  function init() {
    const saved = readStorage('miniserial.recordingSettings', {});
    $('recordingDirectory').value = saved.directory || '';
    $('recordingSize').value = Math.min(300, Number(saved.sizeMB || 100));
    $('recordingButton').addEventListener('click', () => {
      if (current?.active) $('recordingDirectory').value = current.directory;
      update(current, available);
      $('recordingDialog').showModal();
    });
    $('recordingForm').addEventListener('submit', async event => {
      event.preventDefault();
      if (busy) return;
      busy = true;
      update(current, available);
      try {
        const result = current?.active ? await api('/api/log/stop', {}) : await api('/api/log/start', {
          directory: $('recordingDirectory').value,
          sizeMB: Number($('recordingSize').value),
        });
        if (result.active) persist('miniserial.recordingSettings', { directory: result.directory, sizeMB: Number($('recordingSize').value) });
        current = result;
      } catch (error) { toast(error.message); }
      finally { busy = false; update(current, available); }
    });
    update(null, false);
  }

  function setDefaultDirectory(directory) {
    if (!$('recordingDirectory').value) $('recordingDirectory').value = directory;
  }

  return { init, update, setDefaultDirectory, settingsForConnection };
})();
