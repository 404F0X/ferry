// One API for the UI; three hosts: Windows (Tauri), iPad (WKWebView), browser (mock).
(function () {
  const listeners = [];
  const emit = (e) => listeners.forEach((f) => { try { f(e); } catch (err) { console.error(err); } });
  // Native shells push events here.
  window.__ferryEvent = (e) => emit(typeof e === 'string' ? JSON.parse(e) : e);

  function tauri() {
    const T = window.__TAURI__;
    const call = (req) => T.core.invoke('ferry_call', { req });
    T.event.listen('ferry', (e) => emit(e.payload));
    return {
      platform: 'windows', saveLabel: '下载 › Ferry', canOpenFolder: true,
      init: () => T.core.invoke('ferry_init'),
      pickFiles: () => T.core.invoke('pick_files'),
      send: (peer, files) => call({ cmd: 'send', peer, files: files.map((f) => f.path) }).then((r) => r.id),
      respond: (id, accept) => call({ cmd: 'respond', id, accept }),
      cancel: (id, dir) => call({ cmd: 'cancel', id, dir }),
      setName: (name) => T.core.invoke('set_name', { name }),
      openFolder: () => T.core.invoke('open_downloads'),
      openFile: (path) => T.core.invoke('reveal', { path }),
      openLog: () => T.core.invoke('open_log'),
      call,
    };
  }

  function ios() {
    const H = window.webkit.messageHandlers.ferry;
    const post = (msg) => H.postMessage(msg).then((r) => (typeof r === 'string' ? JSON.parse(r) : r));
    return {
      platform: 'ipados', saveLabel: '“文件” › Ferry', canOpenFolder: true,
      init: () => post({ op: 'init' }),
      pickFiles: () => post({ op: 'pick' }),
      send: (peer, files) => post({ op: 'call', req: { cmd: 'send', peer, files: files.map((f) => f.path) } }).then((r) => r.id),
      respond: (id, accept) => post({ op: 'call', req: { cmd: 'respond', id, accept } }),
      cancel: (id, dir) => post({ op: 'call', req: { cmd: 'cancel', id, dir } }),
      setName: (name) => post({ op: 'set_name', name }),
      openFolder: () => post({ op: 'open_folder' }),
      openFile: () => post({ op: 'open_folder' }),
      haptic: (k) => post({ op: 'haptic', kind: k }),
      openSettings: () => post({ op: 'open_settings' }),
      call: (req) => post({ op: 'call', req }),
    };
  }

  // Browser preview: fake peers and transfers, so the UI can be exercised anywhere.
  function mock() {
    const peers = [
      { id: 'a', name: 'Ray 的 iPad', kind: 'tablet', addr: '10.0.0.2', port: 1, fp: '' },
      { id: 'b', name: '宿舍台式机', kind: 'desktop', addr: '10.0.0.3', port: 1, fp: '' },
      { id: 'c', name: '我的 MacBook', kind: 'laptop', addr: '10.0.0.4', port: 1, fp: '' },
    ];
    let n = 1;
    const run = (id, total, speed, kind, after) => {
      let b = 0;
      const t = setInterval(() => {
        b = Math.min(total, b + speed * 0.15 * (0.85 + Math.random() * 0.3));
        emit({ ev: kind, id, state: b >= total ? 'done' : (kind === 'send' ? 'sending' : 'receiving'), bytes: b, total, paths: b >= total ? ['~/x'] : undefined });
        if (b >= total) { clearInterval(t); after && after(); }
      }, 150);
      return t;
    };
    const timers = {};
    setTimeout(() => emit({ ev: 'peers', peers }), 600);
    const api = {
      platform: 'mock', saveLabel: '下载 › Ferry', canOpenFolder: false,
      init: () => Promise.resolve({ name: '这台电脑', kind: 'desktop', fp: '' }),
      pickFiles: () => Promise.resolve([
        { path: '/p/IMG_2041.HEIC', name: 'IMG_2041.HEIC', size: 3.2e6 },
        { path: '/p/lecture_09.mp4', name: 'lecture_09.mp4', size: 214e6 },
        { path: '/p/notes.pdf', name: 'notes.pdf', size: 31e6 },
      ]),
      send: (peer, files) => {
        const id = n++, total = files.reduce((a, f) => a + f.size, 0);
        emit({ ev: 'send', id, state: 'waiting', bytes: 0, total });
        timers[id] = setTimeout(() => { timers[id] = run(id, total, 23e6, 'send'); }, 1400);
        return Promise.resolve(id);
      },
      respond: (id, accept) => { if (accept) timers['r' + id] = run(id, 1.18e9, 96e6, 'recv'); return Promise.resolve({}); },
      cancel: (id) => { clearTimeout(timers[id]); clearInterval(timers[id]); clearInterval(timers['r' + id]); return Promise.resolve({}); },
      setName: () => Promise.resolve({}),
      call: (req) => Promise.resolve(req.cmd === 'diag' ? { text: '12:00:00.000 start: ferry 0.6.0 (mock)\n12:00:05.120 send #1: 3 file(s), 248.2 MB -> 10.0.0.3:1' }
        : req.cmd === 'get_prefs' || req.cmd === 'set_prefs' ? { transport: req.transport || 'auto', compress: req.compress || 'auto', cc: req.cc || 'auto', ack: req.ack || 'auto', bond: req.bond || 'auto', lanes: req.lanes || 'auto' } : {}),
      simulateIncoming: () => emit({ ev: 'offer', id: 99, from: { name: 'Ray 的 iPad', kind: 'tablet' }, total: 1.18e9,
        files: [{ name: 'lecture_09.mp4', size: 1.1e9 }, { name: 'notes.pdf', size: 84e6 }] }),
    };
    window.addEventListener('keydown', (e) => { if (e.key === 'i') api.simulateIncoming(); });
    return api;
  }

  const host = window.__TAURI__ ? tauri() : (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.ferry) ? ios() : mock();
  host.onEvent = (f) => listeners.push(f);
  window.Ferry = host;
})();
