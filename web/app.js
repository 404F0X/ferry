// Ferry UI: the iOS-style prototype, now driven by real peers, files and transfers.
(() => {
  const F = window.Ferry;
  const W = 390, CX = 195, CY = 560, DY = 260;
  const ICON = {
    tablet: 'M6 3h12a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM11 18h2',
    laptop: 'M5.5 5.5h13a1 1 0 0 1 1 1V16h-15V6.5a1 1 0 0 1 1-1zM2.5 18.5h19',
    desktop: 'M4 4.5h16a1 1 0 0 1 1 1V15a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V5.5a1 1 0 0 1 1-1zM9 20h6M12 16v4',
    phone: 'M8 2.5h8a2 2 0 0 1 2 2v15a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2v-15a2 2 0 0 1 2-2zM11 18.5h2',
    more: 'M6.5 12h.01M12 12h.01M17.5 12h.01',
  };
  const iconFor = (k) => ICON[k] || ICON.desktop;
  const svgIcon = (d, size, sw) => `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="${sw || 1.6}" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="${d}"></path></svg>`;
  const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const fmt = (b) => b < 1e3 ? b + ' 字节' : b < 1e6 ? (b / 1e3).toFixed(0) + ' KB' : b < 1e9 ? (b / 1e6).toFixed(b < 1e7 ? 1 : 0) + ' MB' : (b / 1e9).toFixed(2) + ' GB';
  const kindOf = (name) => {
    const e = (name.split('.').pop() || '').toLowerCase();
    if (/^(jpe?g|png|heic|heif|gif|webp|bmp|tiff?|dng|raw|avif)$/.test(e)) return 'photo';
    if (/^(mp4|mov|m4v|avi|mkv|webm|3gp)$/.test(e)) return 'video';
    return 'doc';
  };

  // ---------- theme ----------
  const mq = matchMedia('(prefers-color-scheme: dark)');
  let th;
  const applyTheme = () => {
    const dark = mq.matches;
    th = dark ? { bg: '#000000', fg: '#FFFFFF', muted: '#8E8E93', fill: 'rgba(118,118,128,0.24)', sheetBg: '#1C1C1E', cell: '#2C2C2E', sep: 'rgba(84,84,88,0.65)', grabber: 'rgba(235,235,245,0.3)', shadow: '0 6px 18px rgba(0,0,0,0.5)', red: '#FF453A', photoBg: '#3A3A3C', docBg: '#F2F2F7', hair: 'rgba(255,255,255,0.08)', accent: '#0A84FF' }
      : { bg: '#FFFFFF', fg: '#000000', muted: '#6C6C70', fill: 'rgba(118,118,128,0.12)', sheetBg: '#F2F2F7', cell: '#FFFFFF', sep: 'rgba(60,60,67,0.29)', grabber: 'rgba(60,60,67,0.3)', shadow: '0 4px 14px rgba(0,0,0,0.14)', red: '#FF3B30', photoBg: '#E5E5EA', docBg: '#FFFFFF', hair: 'rgba(0,0,0,0.08)', accent: '#007AFF' };
    const r = document.documentElement.style;
    for (const k of ['bg', 'fg', 'muted', 'fill', 'sheetBg', 'cell', 'sep', 'accent']) r.setProperty('--' + k, th[k]);
    if (typeof S !== 'undefined' && S) { buildThumbs(); }
  };

  // ---------- DOM ----------
  const root = document.getElementById('root');
  const el = (html) => { const t = document.createElement('template'); t.innerHTML = html.trim(); return t.content.firstElementChild; };
  const add = (html, parent) => (parent || root).appendChild(el(html));

  const top = add(`<div class="abs" style="right:16px;top:54px;display:flex;height:44px;border-radius:22px;background:var(--fill);backdrop-filter:blur(20px);-webkit-backdrop-filter:blur(20px)"></div>`);
  const btnFolder = add(`<button class="icon-btn" aria-label="已收到的文件">${svgIcon('M3.5 7.5a2 2 0 0 1 2-2h4l2 2h7a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z', 22, 1.9)}</button>`, top);
  const btnGear = add(`<button class="icon-btn" aria-label="这台设备">${svgIcon('M12 15.2a3.2 3.2 0 1 0 0-6.4 3.2 3.2 0 0 0 0 6.4zM19.4 13.5l1.6 1.2-1.8 3.1-1.9-.7a7.4 7.4 0 0 1-1.9 1.1l-.3 2H11l-.3-2a7.4 7.4 0 0 1-1.9-1.1l-1.9.7-1.8-3.1 1.6-1.2a7.6 7.6 0 0 1 0-2.9L5.1 9.3l1.8-3.1 1.9.7a7.4 7.4 0 0 1 1.9-1.1L11 3.8h3.6l.3 2a7.4 7.4 0 0 1 1.9 1.1l1.9-.7 1.8 3.1-1.6 1.2a7.6 7.6 0 0 1 0 2.9z', 22, 1.7)}</button>`, top);
  if (!F.canOpenFolder) btnFolder.style.display = 'none';
  add(`<div class="abs" style="left:16px;right:16px;top:102px"><div style="font-size:34px;line-height:41px;font-weight:700;letter-spacing:0.01em">传输</div><div id="sub" class="ell" style="font-size:15px;line-height:20px;color:var(--muted);margin-top:2px;max-width:300px">&nbsp;</div></div>`);
  const sub = root.querySelector('#sub');
  add(`<div class="abs" style="left:20px;top:192px;font-size:13px;color:var(--muted)">附近</div>`);
  const devLayer = add(`<div class="abs" style="left:0;top:0;width:0;height:0"></div>`);
  const searching = add(`<div class="abs" style="left:24px;right:24px;top:248px;text-align:center;font-size:15px;line-height:21px;color:var(--muted);pointer-events:none">正在查找附近的设备…</div>`);
  // iPad: Local Network access denied -> say so, and offer the Settings page.
  const denied = add(`<button class="abs" style="left:24px;right:24px;top:236px;display:none;flex-direction:column;align-items:center;gap:4px;text-align:center">
    <span style="font-size:15px;font-weight:600;color:var(--fg)">Ferry 没有“本地网络”权限</span>
    <span style="font-size:13px;color:var(--muted)">所以找不到附近的设备</span>
    <span style="font-size:15px;color:var(--accent);margin-top:4px">前往设置开启</span></button>`);
  denied.addEventListener('click', () => F.openSettings && F.openSettings());
  const parts = [];
  for (let i = 0; i < 16; i++) parts.push(add(`<span class="abs" style="left:0;top:0;width:5px;height:5px;border-radius:50%;background:var(--accent);opacity:0;pointer-events:none"></span>`));
  const hintEl = add(`<div class="abs" style="left:24px;right:24px;top:376px;text-align:center;font-size:13px;line-height:18px;color:var(--muted);pointer-events:none"></div>`);
  const bigRing = add(`<svg width="212" height="212" viewBox="0 0 212 212" aria-hidden="true" class="abs" style="left:89px;top:454px;transform:rotate(-90deg);pointer-events:none"><circle cx="106" cy="106" r="101" fill="none" stroke="var(--fill)" stroke-width="5"></circle><circle cx="106" cy="106" r="101" fill="none" stroke="var(--accent)" stroke-width="5" stroke-linecap="round"></circle></svg>`);
  const bigArc = bigRing.querySelectorAll('circle')[1];
  const platter = add(`<button class="abs" aria-label="选择文件" style="left:107px;top:472px;width:176px;height:176px;border-radius:50%;background:var(--fill);touch-action:none"><svg width="176" height="176" viewBox="0 0 176 176" aria-hidden="true" class="abs" style="inset:0"><path d="M88 66v44M66 88h44" stroke="var(--accent)" stroke-width="5" stroke-linecap="round"></path></svg></button>`);
  const plus = platter.querySelector('svg');
  const stack = add(`<div class="abs" style="left:0;top:0;width:0;height:0;pointer-events:none"></div>`);
  const thumbs = [0, 1, 2].map(() => add(`<div class="abs" style="left:-32px;top:-42px;width:64px;height:84px;border-radius:12px;overflow:hidden;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:5px"></div>`, stack));
  const badge = add(`<div class="tn abs" style="left:30px;top:-60px;min-width:26px;height:26px;padding:0 7px;box-sizing:border-box;border-radius:13px;background:var(--accent);color:#fff;font-size:15px;font-weight:600;display:flex;align-items:center;justify-content:center"></div>`, stack);
  const cap = add(`<div class="abs" style="left:20px;right:20px;top:676px;display:flex;flex-direction:column;align-items:center;gap:2px;text-align:center"><div class="ell" style="font-size:17px;line-height:22px;font-weight:600;max-width:350px"></div><div class="tn ell" style="font-size:15px;line-height:20px;color:var(--muted);max-width:350px"></div></div>`);
  const [capT, capD] = cap.children;
  const mainBtn = add(`<button class="abs" style="left:20px;right:20px;bottom:34px;height:50px;border-radius:25px;font-size:17px;font-weight:600;display:flex;align-items:center;justify-content:center"><span></span></button>`);
  const mainLabel = mainBtn.firstElementChild;
  const backdrop = add(`<div class="abs" style="inset:0;background:#000;opacity:0;pointer-events:none"></div>`);
  // Wide screens (iPad, desktop window): dim the area around the column too.
  const stageDim = document.getElementById('stage').insertBefore(el(`<div style="position:fixed;inset:0;background:#000;opacity:0;pointer-events:none"></div>`), root);
  const sheet = add(`<section class="sheet" style="pointer-events:none"></section>`);

  // ---------- springs (same model as the prototype) ----------
  let S = null; const sp = {}; let queue = [];
  const rm = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const mk = (k, x, d, b) => { sp[k] = { x, v: 0, to: x, d, b, held: false }; };
  mk('sx', CX, 0.5, 0.1); mk('sy', CY, 0.5, 0.1); mk('ss', 1, 0.4, 0.1); mk('so', 1, 0.3, 0); mk('lift', 1, 0.3, 0.2);
  mk('plat', 1, 0.3, 0.3); mk('plus', 1, 0.35, 0); mk('ring', 0, 0.35, 0); mk('flowA', 0, 0.35, 0);
  mk('hint', 1, 0.3, 0); mk('cap', 0, 0.3, 0); mk('btn', 1, 0.35, 0.15); mk('btnL', 1, 0.25, 0); mk('btnP', 1, 0.25, 0.3);
  mk('sheet', 560, 0.5, 0.05); mk('badge', 0, 0.4, 0.3); mk('search', 1, 0.3, 0);
  for (let i = 0; i < 3; i++) mk('th' + i, 0, 0.5, 0.15);
  const BOUNCE = 0.12;
  const bnc = () => (rm ? 0 : BOUNCE);
  const to = (k, val, d, b, v) => { const s = sp[k]; if (!s) return; s.to = val; if (d) s.d = rm ? d * 0.7 : d; s.b = (b === undefined ? bnc() : (rm ? 0 : b)); if (v !== undefined) s.v = v; };
  const later = (sec, fn) => queue.push({ at: S.t + sec, fn });
  const buzz = (k) => { try { if (F.haptic) F.haptic(k || 'light'); else if (navigator.vibrate) navigator.vibrate(8); } catch (e) {} };

  S = { mode: 'idle', t: 0, prog: 0, dprog: 0, speed: 0, dspeed: 0, total: 0, src: -1, dir: 1, hover: -1, flow: 0, lastDrag: 0,
    files: [], count: 0, hint: '', capT: '', capD: '', capKind: 'none', capRed: false, btn: '选择文件', btnKind: 'primary',
    xfer: null, offer: null, offers: [], started: false, retract: false, me: { name: '' }, peers: [], lan: [], usb: [], dev: [], devDirty: true };

  // ---------- devices ----------
  let devEls = [];
  const devState = []; // per visible slot: status text, springs
  function layoutDevices() {
    const ps = S.peers, more = ps.length > 4;
    const vis = more ? ps.slice(0, 3) : ps.slice();
    const n = vis.length + (more ? 1 : 0), s = n >= 4 ? 92 : 117;
    S.dev = vis.map((p, i) => ({ x: CX + (i - (n - 1) / 2) * s, name: p.name, icon: iconFor(p.kind), peer: p }));
    if (more) S.dev.push({ x: CX + (n - 1 - (n - 1) / 2) * s, name: `其他 ${ps.length - 3} 台`, icon: ICON.more, more: true });
    devLayer.innerHTML = '';
    devEls = S.dev.map((d, i) => {
      for (const k of ['a', 'h', 'dp', 'st']) if (!sp[k + i]) mk(k + i, k === 'a' ? 0.45 : k === 'st' ? 0 : 1, 0.3, k === 'h' || k === 'dp' ? 0.25 : 0);
      if (!devState[i]) devState[i] = { status: '' };
      const b = add(`<button class="dev" aria-label="${esc(d.name)}">
        <span style="position:relative;width:76px;height:76px;display:flex;align-items:center;justify-content:center">
          <svg class="ring" width="76" height="76" viewBox="0 0 76 76" aria-hidden="true"><circle cx="38" cy="38" r="35.5" fill="none" stroke="var(--accent)" stroke-width="3" stroke-linecap="round"></circle></svg>
          <span class="avatar">${svgIcon(d.icon, 32, d.more ? 3 : 1.6)}</span>${d.peer && d.peer.usb ? '<span class="cable" title="数据线">USB</span>' : ''}</span>
        <span class="name ell">${esc(d.name)}</span><span class="status"></span></button>`, devLayer);
      b.addEventListener('click', () => { b.blur(); pickDevice(i); });
      b.addEventListener('pointerdown', () => to('dp' + i, 0.92, 0.2, 0));
      for (const ev of ['pointerup', 'pointerleave']) b.addEventListener(ev, () => to('dp' + i, 1, 0.3, 0.3));
      return { b, inner: b.firstElementChild, ring: b.querySelector('circle'), ringSvg: b.querySelector('svg'), avatar: b.querySelector('.avatar'), status: b.querySelector('.status') };
    });
    const ready = S.mode === 'ready';
    S.dev.forEach((d, i) => { sp['a' + i].x = sp['a' + i].to = ready ? 1 : 0.45; });
    S.devDirty = false;
    sub.textContent = `${S.me.name || '这台设备'} · ${S.denied ? '本地网络已关闭' : S.peers.length ? S.peers.length + ' 台设备可用' : '没有找到设备'}`;
    // Without local network access the cable still works, so cable peers stay visible.
    devLayer.style.display = S.denied && !S.usb.length ? 'none' : '';
  }
  const flowing = () => S.mode === 'sending' || S.mode === 'receiving';
  const canRelayout = () => !flowing() && S.mode !== 'done' && !drag;

  function setStatus(i, text, red) {
    if (i < 0 || !devState[i]) return;
    const k = 'st' + i; if (devState[i].status === text) return;
    to(k, 0, 0.12, 0);
    later(0.1, () => { if (!devState[i]) return; devState[i].status = text; devState[i].red = !!red; sp[k].x = 0; to(k, text ? 1 : 0, 0.3, 0); });
  }
  const devActive = (v, stagger) => S.dev.forEach((_, i) => later(i * (stagger || 0), () => to('a' + i, v, 0.4, 0)));

  // ---------- text / caption / button ----------
  function swap(key, field, value, apply) {
    if (S[field] === value) { to(key, 1, 0.3, 0); return; }
    to(key, 0, 0.15, 0);
    later(0.12, () => { S[field] = value; if (apply) apply(); sp[key].x = 0; to(key, 1, 0.35, 0); });
  }
  const setHint = (t) => { if (!t) { to('hint', 0, 0.2, 0); return; } swap('hint', 'hint', t); };
  function setCap(kind, title, detail, red) {
    if (kind === 'none') { to('cap', 0, 0.2, 0); later(0.2, () => { S.capKind = 'none'; }); return; }
    swap('cap', 'capKind', kind, () => { S.capT = title; S.capD = detail || ''; S.capRed = !!red; });
    if (S.capKind === kind) { S.capT = title; S.capD = detail || ''; S.capRed = !!red; }
  }
  function setBtn(label, kind) {
    if (!label) { to('btn', 0, 0.3, 0); return; }
    to('btn', 1, 0.4);
    if (S.btn !== label) swap('btnL', 'btn', label, () => { S.btnKind = kind; });
  }

  // ---------- thumbnails for the selected / incoming files ----------
  const SLOT = [{ x: 16, y: 6, r: 9 }, { x: -16, y: 6, r: -9 }, { x: 0, y: 0, r: 0 }];
  let slotKinds = [null, null, null];
  function thumbHTML(k) {
    if (k === 'photo') return `<svg width="30" height="30" viewBox="0 0 24 24" fill="none" stroke="#8E8E93" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="5" width="18" height="14" rx="2.5"></rect><circle cx="9" cy="10" r="1.6"></circle><path d="M20.5 16.5l-5-5L7 19"></path></svg>`;
    if (k === 'video') return `<svg width="22" height="22" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 5.5v13l10.5-6.5z" fill="#FFFFFF"></path></svg>`;
    return '<span style="width:40px;height:3px;border-radius:2px;background:#C7C7CC"></span>'.repeat(3) + '<span style="width:26px;height:3px;border-radius:2px;background:#C7C7CC;align-self:flex-start;margin-left:12px"></span>';
  }
  function setThumbKinds(names) {
    const k = names.slice(0, 3).map(kindOf);
    slotKinds = k.length >= 3 ? [k[1], k[2], k[0]] : k.length === 2 ? [k[0], k[1], null] : k.length === 1 ? [null, null, k[0]] : [null, null, null];
    buildThumbs();
  }
  function buildThumbs() {
    thumbs.forEach((t, i) => { const k = slotKinds[i]; t.innerHTML = k ? thumbHTML(k) : ''; t.style.background = k === 'video' ? '#2C2C2E' : k === 'photo' ? th.photoBg : th.docBg; });
  }
  function showThumbs(on, stagger) {
    const list = [2, 1, 0].filter((i) => on && slotKinds[i]);
    for (let i = 0; i < 3; i++) { const idx = list.indexOf(i); later(idx >= 0 ? idx * stagger : 0, () => to('th' + i, idx >= 0 ? 1 : 0, idx >= 0 ? 0.5 : 0.25, idx >= 0 ? undefined : 0)); }
  }

  // ---------- states ----------
  const IDLE_HINT = '选择文件后，可以发给同一 Wi‑Fi 下的设备';
  function goReady(files) {
    if (files) { S.files = files; S.count = files.length; S.total = files.reduce((a, f) => a + f.size, 0); setThumbKinds(files.map((f) => f.name)); }
    S.mode = 'ready'; S.prog = S.dprog = 0; S.src = -1; S.xfer = null;
    to('plus', 0, 0.25, 0); to('ring', 0, 0.3, 0); to('flowA', 0, 0.3, 0);
    to('sx', CX, 0.5); to('sy', CY, 0.5); to('ss', 1, 0.4); to('so', 1, 0.2, 0);
    showThumbs(true, 0.05); later(0.18, () => to('badge', 1, 0.4, 0.3));
    devActive(1, 0.04);
    S.dev.forEach((_, i) => { to('h' + i, 1, 0.3); });
    setHint(S.peers.length ? '轻点设备即可发送，也可以把文件拖过去' : '附近还没有设备。对方打开 Ferry 后会出现在上面');
    setCap('ready', `${S.count} 个项目`, fmt(S.total));
    setBtn('取消选择', 'plain');
    pumpOffers();
  }
  function goIdle(snap) {
    S.mode = 'idle'; S.prog = S.dprog = 0; S.src = -1; S.xfer = null; S.files = [];
    if (snap) { sp.sx.x = sp.sx.to = CX; sp.sy.x = sp.sy.to = CY; sp.ss.x = sp.ss.to = 1; for (let i = 0; i < 3; i++) { sp['th' + i].x = sp['th' + i].to = 0; } sp.badge.x = sp.badge.to = 0; sp.so.x = sp.so.to = 1; }
    else { showThumbs(false, 0); to('badge', 0, 0.2, 0); }
    to('plus', 1, 0.4); to('ring', 0, 0.3, 0); to('flowA', 0, 0.3, 0);
    devActive(0.45, 0.03);
    S.dev.forEach((_, i) => { to('h' + i, 1, 0.3); setStatus(i, ''); });
    setHint(IDLE_HINT); setCap('none'); setBtn('选择文件', 'primary');
    if (S.devDirty) later(0.3, () => { if (canRelayout()) layoutDevices(); });
    pumpOffers();
  }
  function startFlow(mode, i, total, title) {
    S.mode = mode; S.src = i; S.prog = S.dprog = 0; S.total = total; S.flow = 0; S.speed = S.dspeed = 0; S.started = false; S.retract = false;
    S.lastB = 0; S.lastBt = S.t;
    S.dir = mode === 'sending' ? 1 : -1;
    S.dev.forEach((_, j) => { to('h' + j, j === i ? 1.06 : 1, 0.35); to('a' + j, j === i ? 1 : 0.35, 0.4, 0); });
    to('ring', 1, 0.35, 0); to('flowA', 1, 0.4, 0);
    setHint(''); setStatus(i, mode === 'sending' ? '等待中…' : '正在接收…');
    setCap(mode, title, '');
    setBtn('取消', 'destructive');
  }
  function startSend(i, vx, vy) {
    const d = S.dev[i]; if (!d || d.more) return;
    to('sx', CX, 0.5, undefined, vx || 0); to('sy', CY, 0.5, undefined, vy || 0); to('lift', 1, 0.3);
    buzz('medium');
    startFlow('sending', i, S.total, `正在发送到“${d.name}”`);
    const files = S.files;
    F.send(d.peer, files).then((id) => { if (S.mode === 'sending' && S.src === i) S.xfer = { id, dir: 'send' }; else F.cancel(id, 'send'); })
      .catch((e) => fail('发送失败', String(e)));
  }
  function progress(bytes, total) {
    if (!S.started) { S.started = true; S.start = S.t; setStatus(S.src, S.mode === 'sending' ? '正在发送…' : '正在接收…'); }
    const dt = S.t - S.lastBt;
    if (dt > 0.05) { const inst = Math.max(0, bytes - S.lastB) / dt / 1e6; S.speed = inst; S.lastB = bytes; S.lastBt = S.t; }
    S.total = total || S.total; S.prog = S.total ? Math.min(1, bytes / S.total) : 1;
  }
  function finish(paths, stats) {
    const wasSend = S.mode === 'sending', i = S.src, d = S.dev[i] || { x: CX, name: '' };
    S.mode = 'done'; S.prog = 1; S.xfer = null;
    to('flowA', 0, 0.3, 0); buzz('success');
    setStatus(i, wasSend ? '已发送' : '已接收');
    setBtn('', '');
    if (wasSend) {
      to('sx', d.x, 0.55, 0); to('sy', DY, 0.55, 0); to('ss', 0.25, 0.55, 0); later(0.3, () => to('so', 0, 0.2, 0));
      to('badge', 0, 0.2, 0); later(0.25, () => to('ring', 0, 0.35, 0));
      const sec = stats && stats.elapsed_s ? stats.elapsed_s : (S.t - (S.start || S.t));
      setCap('done', '已发送', `${S.count} 个项目 · 平均 ${sec > 0 ? (S.total / 1e6 / sec).toFixed(1) : '—'} MB/秒 · 轻点看详情`);
      later(0.75, () => to('plus', 1, 0.45));
      later(1.8, () => goIdle(true));
    } else {
      later(0.2, () => to('ring', 0, 0.35, 0));
      showThumbs(true, 0.06); later(0.15, () => to('badge', 1, 0.4, 0.3));
      const sec = S.t - (S.start || S.t);
      setCap('done', `已存储到${F.saveLabel}`, `${S.count} 个项目 · ${fmt(S.total)} · 平均 ${sec > 0 ? (S.total / 1e6 / sec).toFixed(1) : '—'} MB/秒`);
      S.lastSaved = paths || [];
      later(2.6, () => goIdle());
    }
  }
  function fail(title, detail) {
    const wasSend = S.mode === 'sending' || S.mode === 'ready';
    const i = S.src;
    S.retract = true; to('flowA', 0, 0.3, 0); to('ring', 0, 0.3, 0);
    setStatus(i, title, true); buzz('error');
    setCap('fail', title, detail || '', true); setBtn('', '');
    S.mode = 'done'; S.xfer = null;
    later(4.5, () => { setStatus(i, ''); if (wasSend && S.files.length) goReady(); else goIdle(); });
  }
  function cancelFlow() {
    if (S.xfer) F.cancel(S.xfer.id, S.xfer.dir);
    S.retract = true; setStatus(S.src, '');
    S.dev.forEach((_, j) => to('h' + j, 1, 0.3));
    if (S.mode === 'sending') goReady(); else { showThumbs(false, 0); goIdle(); }
  }

  // ---------- incoming request sheet ----------
  function rowHTML(f) {
    const k = kindOf(f.name);
    const ic = k === 'video' ? `<span style="width:30px;height:38px;border-radius:6px;background:#1C1C1E;display:flex;align-items:center;justify-content:center;flex:none"><svg width="14" height="14" viewBox="0 0 24 24"><path d="M8 5.5v13l10.5-6.5z" fill="#FFFFFF"></path></svg></span>`
      : k === 'photo' ? `<span style="width:30px;height:38px;border-radius:6px;background:${th.photoBg};display:flex;align-items:center;justify-content:center;flex:none"><svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#8E8E93" stroke-width="1.8"><rect x="3" y="5" width="18" height="14" rx="2.5"></rect><circle cx="9" cy="10" r="1.6"></circle></svg></span>`
      : `<span style="width:30px;height:38px;border-radius:6px;background:#FFFFFF;box-shadow:inset 0 0 0 0.5px rgba(0,0,0,0.15);display:flex;flex-direction:column;align-items:center;justify-content:center;gap:3px;flex:none"><span style="width:18px;height:2px;background:#C7C7CC"></span><span style="width:18px;height:2px;background:#C7C7CC"></span><span style="width:18px;height:2px;background:#C7C7CC"></span></span>`;
    return `<div class="row tn">${ic}<span class="ell" style="flex:1;min-width:0">${esc(f.name)}</span><span style="font-size:15px;color:var(--muted);flex:none">${fmt(f.size)}</span></div>`;
  }
  let sheetKind = null, sdrag = null;
  function openSheet(kind, html) {
    sheetKind = kind;
    sheet.innerHTML = `<button aria-label="下拉关闭" style="cursor:grab;align-self:stretch;height:22px;display:flex;align-items:center;justify-content:center;touch-action:none"><span style="width:36px;height:5px;border-radius:3px;background:${th.grabber}"></span></button>` + html;
    const grab = sheet.firstElementChild;
    grab.addEventListener('pointerdown', sdown); grab.addEventListener('pointermove', smove);
    grab.addEventListener('pointerup', sup); grab.addEventListener('pointercancel', sup);
    sp.sheet.x = Math.max(sp.sheet.x, 560); to('sheet', 0, 0.5, 0.06);
  }
  function closeSheet(v) { sheetKind = null; to('sheet', 560, 0.4, 0, v); }
  function showOffer(o) {
    S.offer = o; S.mode = 'request';
    const n = o.files.length, rows = o.files.slice(0, 4).map(rowHTML).join('<div class="sep"></div>');
    const more = n > 4 ? `<div class="sep"></div><div class="row" style="color:var(--muted);font-size:15px">以及另外 ${n - 4} 个项目</div>` : '';
    openSheet('offer', `
      <span style="width:56px;height:56px;border-radius:50%;background:linear-gradient(180deg,#A5ABB8,#858994);display:flex;align-items:center;justify-content:center;color:#FFFFFF;margin-top:6px">${svgIcon(iconFor(o.from.kind), 28)}</span>
      <div style="font-size:17px;line-height:22px;font-weight:600;margin-top:10px;text-align:center;max-width:330px">“${esc(o.from.name)}”想共享 ${n} 个项目</div>
      <div class="tn" style="font-size:15px;line-height:20px;color:var(--muted);margin-top:2px">${fmt(o.total)}</div>
      <div class="cell">${rows}${more}</div>
      <div style="align-self:stretch;display:flex;gap:12px;margin-top:20px">
        <button data-a="no" class="pill" style="background:var(--fill);color:var(--fg)">拒绝</button>
        <button data-a="yes" class="pill" style="background:var(--accent);color:#FFFFFF">接受</button></div>`);
    sheet.querySelector('[data-a=no]').addEventListener('click', () => decline());
    sheet.querySelector('[data-a=yes]').addEventListener('click', accept);
    buzz('light');
  }
  function pumpOffers() {
    if (S.offers.length && (S.mode === 'idle' || S.mode === 'ready')) {
      const o = S.offers.shift();
      if (S.mode === 'ready') { S.files = []; showThumbs(false, 0); to('badge', 0, 0.2, 0); }
      later(0.05, () => showOffer(o));
    }
  }
  function decline(v) {
    const o = S.offer; S.offer = null;
    if (o) F.respond(o.id, false);
    closeSheet(v); goIdle();
  }
  function accept() {
    const o = S.offer; if (!o) return;
    closeSheet(); F.respond(o.id, true);
    S.count = o.files.length; setThumbKinds(o.files.map((f) => f.name));
    to('plus', 0, 0.25, 0); showThumbs(false, 0); sp.so.x = 1; sp.ss.x = 1; sp.sx.x = CX; sp.sy.x = CY;
    const i = S.dev.findIndex((d) => d.peer && d.peer.name === o.from.name);
    startFlow('receiving', i, o.total, `正在接收“${o.from.name}”的文件`);
    S.xfer = { id: o.id, dir: 'recv' };
    S.offer = null;
  }
  function showSettings() {
    if (flowing()) return;
    openSheet('settings', `
      <span style="width:56px;height:56px;border-radius:50%;background:linear-gradient(180deg,#A5ABB8,#858994);display:flex;align-items:center;justify-content:center;color:#FFFFFF;margin-top:6px">${svgIcon(iconFor(S.me.kind), 28)}</span>
      <div style="font-size:17px;font-weight:600;margin-top:10px">这台设备</div>
      <div style="font-size:15px;color:var(--muted);margin-top:2px;text-align:center">附近的人会看到这个名字</div>
      <input class="field" maxlength="40" value="${esc(S.me.name || '')}" aria-label="设备名称">
      <div class="cell" style="padding:12px 16px;font-size:13px;color:var(--muted)">
        <div style="margin-bottom:8px">传输方式（排查速度问题时可以手动切换）</div>
        <div class="seg" data-k="transport"><button data-v="auto">自动</button><button data-v="quic">QUIC</button><button data-v="tcp">TCP</button></div>
        <div style="margin:12px 0 8px">压缩</div>
        <div class="seg" data-k="compress"><button data-v="auto">自动</button><button data-v="off">关闭</button></div>
        <div style="margin:12px 0 8px">插着数据线时同时用 Wi‑Fi</div>
        <div class="seg" data-k="bond"><button data-v="auto">开</button><button data-v="off">关</button></div>
        <div style="margin:12px 0 8px">Wi‑Fi 上的 TCP 连接数</div>
        <div class="seg" data-k="lanes"><button data-v="auto">6</button><button data-v="8">8</button><button data-v="12">12</button><button data-v="16">16</button></div>
        <div style="margin:12px 0 8px">QUIC 拥塞控制</div>
        <div class="seg" data-k="cc"><button data-v="auto">Ferry v3</button><button data-v="ferry2">v2</button><button data-v="bbr">BBR</button><button data-v="cubic">Cubic</button></div>
        <div style="margin:12px 0 8px">QUIC 确认（ACK）</div>
        <div class="seg" data-k="ack"><button data-v="auto">正常</button><button data-v="sparse">稀疏</button></div></div>
      <button data-a="diag" class="cell row" style="justify-content:space-between;font-size:17px;padding:13px 16px"><span>诊断信息</span><span style="color:var(--muted)">›</span></button>
      <div style="align-self:stretch;display:flex;gap:12px;margin-top:20px"><button data-a="ok" class="pill" style="background:var(--accent);color:#FFFFFF">完成</button></div>`);
    const paint = (p) => sheet.querySelectorAll('.seg').forEach((g) => g.querySelectorAll('button').forEach((b) => b.classList.toggle('on', p[g.dataset.k] === b.dataset.v)));
    if (F.call) F.call({ cmd: 'get_prefs' }).then(paint).catch(() => {});
    sheet.querySelectorAll('.seg button').forEach((b) => b.addEventListener('click', () => {
      const req = { cmd: 'set_prefs' };
      sheet.querySelectorAll('.seg').forEach((g) => { const on = g.querySelector('.on'); req[g.dataset.k] = on ? on.dataset.v : 'auto'; });
      req[b.parentElement.dataset.k] = b.dataset.v;
      F.call(req).then(paint);
    }));
    sheet.querySelector('[data-a=diag]').addEventListener('click', showDiag);
    const input = sheet.querySelector('input');
    const done = () => { const v = input.value.trim(); if (v && v !== S.me.name) { S.me.name = v; F.setName(v); sub.textContent = `${v} · ${S.peers.length} 台设备可用`; } input.blur(); closeSheet(); };
    sheet.querySelector('[data-a=ok]').addEventListener('click', done);
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter') done(); });
  }
  async function showDiag() {
    let text = '（没有诊断信息）';
    try { const r = await F.call({ cmd: 'diag' }); text = r.text || text; } catch (e) {}
    const folder = S.lastSaved && S.lastSaved.length && F.canOpenFolder;
    openSheet('diag', `<div style="font-size:17px;font-weight:600;margin-top:6px">诊断信息</div>
      <div style="font-size:13px;color:var(--muted);margin-top:2px">发给开发者时，整段复制即可</div>
      <textarea class="diag" readonly>${esc(text)}</textarea>
      <div style="align-self:stretch;display:flex;gap:12px;margin-top:16px">
        <button data-a="copy" class="pill" style="background:var(--fill);color:var(--fg)">复制</button>
        ${F.openLog ? '<button data-a="log" class="pill" style="background:var(--fill);color:var(--fg)">打开日志文件</button>' : ''}
        ${folder ? '<button data-a="dir" class="pill" style="background:var(--fill);color:var(--fg)">打开文件夹</button>' : ''}</div>`);
    const ta = sheet.querySelector('textarea'); ta.scrollTop = ta.scrollHeight;
    sheet.querySelector('[data-a=copy]').addEventListener('click', (ev) => {
      ta.focus(); ta.select(); let ok = false;
      try { ok = document.execCommand('copy'); } catch (e) {}
      if (!ok && navigator.clipboard) navigator.clipboard.writeText(ta.value).then(() => {}, () => {});
      ev.currentTarget.textContent = '已复制';
    });
    const lg = sheet.querySelector('[data-a=log]'); if (lg) lg.addEventListener('click', () => F.openLog());
    const dr = sheet.querySelector('[data-a=dir]'); if (dr) dr.addEventListener('click', () => F.openFolder());
  }

  function showAllDevices() {
    const items = S.peers.map((p, k) => `<button data-k="${k}" class="list-item" style="align-self:stretch"><span style="width:36px;height:36px;border-radius:50%;background:linear-gradient(180deg,#A5ABB8,#858994);display:flex;align-items:center;justify-content:center;color:#fff;flex:none">${svgIcon(iconFor(p.kind), 20)}</span><span class="ell" style="flex:1">${esc(p.name)}</span></button>`).join('<div class="sep" style="margin-left:64px"></div>');
    openSheet('devices', `<div style="font-size:17px;font-weight:600;margin-top:6px">附近的设备</div>
      <input class="field" placeholder="搜索" aria-label="搜索设备" style="height:40px;font-size:16px">
      <div class="cell" style="max-height:420px;overflow:auto">${items}</div>`);
    const q = sheet.querySelector('input');
    q.addEventListener('input', () => sheet.querySelectorAll('[data-k]').forEach((b) => { b.style.display = S.peers[+b.dataset.k].name.toLowerCase().includes(q.value.toLowerCase()) ? '' : 'none'; }));
    sheet.querySelectorAll('[data-k]').forEach((b) => b.addEventListener('click', () => {
      const p = S.peers[+b.dataset.k]; closeSheet();
      // Bring the chosen device into the first slot so the animation has a target.
      S.peers = [p, ...S.peers.filter((x) => x !== p)]; layoutDevices();
      if (S.mode === 'ready') later(0.15, () => startSend(0, 0, 0));
    }));
  }

  // ---------- input ----------
  function pickDevice(i) {
    const d = S.dev[i]; if (!d) return;
    if (d.more) { showAllDevices(); return; }
    if (S.mode === 'ready') startSend(i, 0, 0);
    else if (S.mode === 'idle') { sp['h' + i].v = -1.5; setHint('先选择要发送的文件'); later(1.6, () => { if (S.mode === 'idle') setHint(IDLE_HINT); }); }
  }
  async function chooseFiles() {
    if (S.mode !== 'idle') return;
    buzz('light');
    try {
      const files = await F.pickFiles();
      if (files && files.length && S.mode === 'idle') goReady(files);
    } catch (e) { setHint('没能读取所选文件'); }
  }
  mainBtn.addEventListener('click', () => {
    sp.btnP.v = -1.2;
    if (S.mode === 'idle') chooseFiles();
    else if (S.mode === 'ready') goIdle();
    else if (flowing()) cancelFlow();
  });
  platter.addEventListener('click', () => { if (performance.now() - S.lastDrag < 350) return; if (S.mode === 'idle') chooseFiles(); });
  btnGear.addEventListener('click', showSettings);
  btnFolder.addEventListener('click', () => F.openFolder && F.openFolder());
  cap.addEventListener('click', () => { if (S.capKind === 'done' || S.capKind === 'fail') showDiag(); });

  let drag = null, scale = 1;
  const nearest = (x, y, limit) => { let best = -1, bd = limit; S.dev.forEach((d, i) => { if (d.more) return; const dd = Math.hypot(d.x - x, DY - y); if (dd < bd) { bd = dd; best = i; } }); return best; };
  platter.addEventListener('pointerdown', (e) => {
    to('plat', 0.96, 0.2, 0);
    if (S.mode !== 'ready') return;
    try { platter.setPointerCapture(e.pointerId); } catch (err) {}
    scale = root.getBoundingClientRect().width / W;
    drag = { sx: e.clientX, sy: e.clientY, bx: sp.sx.x, by: sp.sy.x, moved: false, smp: [[performance.now(), sp.sx.x, sp.sy.x]] };
    sp.sx.held = sp.sy.held = true; sp.sx.v = sp.sy.v = 0;
    to('lift', 1.1, 0.3, 0.2);
  });
  platter.addEventListener('pointermove', (e) => {
    const g = drag; if (!g) return;
    const dx = (e.clientX - g.sx) / scale, dy = (e.clientY - g.sy) / scale;
    if (Math.abs(dx) + Math.abs(dy) > 6) g.moved = true;
    const rx = g.bx + dx, ry = g.by + dy, best = nearest(rx, ry, 90);
    sp.sx.x = rx; sp.sy.x = ry;
    const now = performance.now(); g.smp.push([now, rx, ry]); g.smp = g.smp.filter((s) => now - s[0] < 90);
    if (best !== S.hover) { S.hover = best; if (best >= 0) buzz('selection'); S.dev.forEach((_, j) => to('h' + j, j === best ? 1.12 : 1, 0.3, 0.3)); }
  });
  const up = () => {
    to('plat', 1, 0.3, 0.3);
    const g = drag; if (!g) return; drag = null; sp.sx.held = sp.sy.held = false;
    const a = g.smp[0], b = g.smp[g.smp.length - 1], dtm = Math.max(16, b[0] - a[0]) / 1000;
    const vx = (b[1] - a[1]) / dtm, vy = (b[2] - a[2]) / dtm;
    if (g.moved) S.lastDrag = performance.now();
    let best = S.hover; S.hover = -1;
    if (best < 0) best = nearest(sp.sx.x + vx * 0.2, sp.sy.x + vy * 0.2, 110);
    if (g.moved && best >= 0) startSend(best, vx, vy);
    else { S.dev.forEach((_, j) => to('h' + j, 1, 0.3)); to('lift', 1, 0.3); to('sx', CX, 0.5, undefined, vx); to('sy', CY, 0.5, undefined, vy); }
  };
  platter.addEventListener('pointerup', up); platter.addEventListener('pointercancel', up);

  function sdown(e) {
    if (!sheetKind) return;
    try { e.currentTarget.setPointerCapture(e.pointerId); } catch (err) {}
    scale = root.getBoundingClientRect().width / W;
    sdrag = { sy: e.clientY, smp: [[performance.now(), 0]] }; sp.sheet.held = true; sp.sheet.v = 0;
  }
  function smove(e) {
    const g = sdrag; if (!g) return; const dy = (e.clientY - g.sy) / scale;
    sp.sheet.x = dy >= 0 ? dy : -30 * (1 - 1 / (1 - dy / 80));
    const now = performance.now(); g.smp.push([now, sp.sheet.x]); g.smp = g.smp.filter((s) => now - s[0] < 90);
  }
  function sup() {
    const g = sdrag; if (!g) return; sdrag = null; sp.sheet.held = false;
    const a = g.smp[0], b = g.smp[g.smp.length - 1], v = (b[1] - a[1]) / (Math.max(16, b[0] - a[0]) / 1000);
    if (sp.sheet.x > 140 || v > 900) { if (sheetKind === 'offer') decline(v); else closeSheet(v); }
    else to('sheet', 0, 0.45, 0.1, v);
  }

  // Files dropped onto the window (desktop) or handed in by the host.
  window.__ferryFiles = (files) => { if (files && files.length) { if (S.mode === 'ready') goIdle(true); if (S.mode === 'idle') goReady(files); } };

  // ---------- events from the core ----------
  F.onEvent((e) => {
    switch (e.ev) {
      case 'peers': case 'usb_peers': {
        if (e.ev === 'peers') S.lan = (e.peers || []).filter((p) => p.addr && p.port);
        else S.usb = (e.peers || []).filter((p) => p.usb && p.fp);
        // A device on the cable is shown once, as the cable (faster, and works with no Wi-Fi).
        // If it is on the Wi-Fi too, its addresses ride along: the core then uses both links.
        const fps = new Set(S.usb.map((p) => p.fp));
        const lanOf = (u) => S.lan.find((p) => p.fp === u.fp);
        const ps = [...S.usb.map((u) => { const l = lanOf(u); return l ? { ...u, lan: { addr: l.addr, addrs: l.addrs, port: l.port } } : u; }),
          ...S.lan.filter((p) => !fps.has(p.fp))];
        const where = (p) => (p.addrs || [p.addr]).join(',') + ':' + p.port;
        const key = (l) => l.map((p) => p.id + p.name + (p.usb ? 'usb' + (p.lan ? where(p.lan) : '') : where(p))).join('|');
        if (key(ps) !== key(S.peers)) { S.peers = ps; S.devDirty = true; if (canRelayout()) layoutDevices(); }
        break;
      }
      case 'localnet':
        S.denied = !e.ok; denied.style.display = S.denied ? 'flex' : 'none';
        layoutDevices();
        break;
      case 'offer':
        S.offers.push(e); pumpOffers(); break;
      case 'offer_closed':
        S.offers = S.offers.filter((o) => o.id !== e.id);
        if (S.offer && S.offer.id === e.id && S.mode === 'request') { S.offer = null; closeSheet(); goIdle(); setCap('fail', '对方已撤回', ''); later(1.8, () => { if (S.mode === 'idle') setCap('none'); }); }
        break;
      case 'send': case 'recv': {
        if (!S.xfer || S.xfer.id !== e.id || S.xfer.dir !== e.ev) break;
        if (e.state === 'sending' || e.state === 'receiving') { if (e.bytes > 0 || e.state === 'receiving') progress(e.bytes, e.total); }
        else if (e.state === 'done') { progress(e.total, e.total); finish(e.paths, e.stats); }
        else if (e.state === 'rejected') fail('已拒绝', `“${(S.dev[S.src] || {}).name || '对方'}”拒绝了这次共享`);
        else if (e.state === 'canceled_by_peer' || e.state === 'canceled') fail('已取消', e.ev === 'send' ? '对方取消了接收' : '对方取消了发送');
        else if (e.state === 'failed') fail(e.ev === 'send' ? '发送失败' : '接收失败', (e.error ? String(e.error).slice(0, 34) + '… · ' : '') + '轻点看详情');
        break;
      }
    }
  });

  // ---------- frame loop ----------
  const clamp = (v) => Math.max(0, Math.min(1, v));
  let last = performance.now();
  function tick(dt) {
    S.t += dt;
    const due = queue.filter((q) => q.at <= S.t); queue = queue.filter((q) => q.at > S.t); due.forEach((q) => q.fn());
    const n = 4, h = dt / n;
    for (const k in sp) { const s = sp[k]; if (s.held) continue;
      const K = Math.pow(2 * Math.PI / s.d, 2), C = 4 * Math.PI * (1 - s.b) / s.d;
      for (let i = 0; i < n; i++) { const a = -K * (s.x - s.to) - C * s.v; s.v += a * h; s.x += s.v * h; } }
    if (flowing()) {
      if (S.started && S.t - S.lastBt > 1.2) S.speed *= 0.9;
      S.dspeed += (S.speed - S.dspeed) * Math.min(1, dt * 3);
      S.dprog += (S.prog - S.dprog) * Math.min(1, dt * 8);
      if (S.started) S.flow += dt * (0.3 + 0.7 * Math.min(1, S.dspeed / 20)) * 0.85;
    }
    if (S.mode === 'done') S.dprog += (1 - S.dprog) * Math.min(1, dt * 8);
  }
  function render() {
    const fl = flowing(), waiting = fl && !S.started;
    // devices
    S.dev.forEach((d, i) => {
      const e = devEls[i]; if (!e) return;
      const a = sp['a' + i].x, isSrc = S.src === i && (fl || S.mode === 'done');
      const c = 2 * Math.PI * 35.5, prog = isSrc ? (S.mode === 'done' ? 1 : (waiting ? 0.22 : Math.max(0.01, S.dprog))) : 0;
      const hot = S.hover === i;
      e.b.style.transform = `translate(${(d.x - 48).toFixed(1)}px, 222px)`;
      e.b.style.opacity = (0.3 + 0.7 * clamp(a)).toFixed(3);
      e.inner.style.transform = `scale(${(sp['h' + i].x * sp['dp' + i].x).toFixed(4)})`;
      e.ring.setAttribute('stroke-dasharray', (c * prog).toFixed(1) + ' ' + c.toFixed(1));
      e.ring.style.opacity = (isSrc && prog > 0) || hot ? 1 : 0;
      e.ringSvg.style.transform = `rotate(${(waiting && isSrc ? (S.t * 360) % 360 : 0).toFixed(1)}deg)`;
      e.avatar.style.boxShadow = hot ? '0 0 0 3px ' + th.accent : 'none';
      const st = devState[i] || {};
      if (e.status.textContent !== st.status) e.status.textContent = st.status || '';
      e.status.style.opacity = clamp(sp['st' + i].x).toFixed(2);
      e.status.style.color = st.red ? th.red : (['已发送', '已接收', '正在发送…', '正在接收…'].includes(st.status) ? th.accent : th.muted);
    });
    to('search', S.peers.length || S.denied ? 0 : 1, 0.3, 0);
    searching.style.opacity = clamp(sp.search.x).toFixed(3);
    // particles along a curve between the stack and the device
    const fa = clamp(sp.flowA.x);
    const tgt = S.dev[S.src] || { x: CX };
    for (let i = 0; i < 16; i++) {
      let o = 0, x = 0, y = 0;
      if (fa > 0.01 && (fl || S.retract)) {
        const ax = CX, ay = CY - 106, cx = tgt.x, cy = DY + 40;
        const kx = (ax + cx) / 2 + (Math.abs(cx - ax) < 5 ? 0 : (cx - ax) * 0.18), ky = (ay + cy) / 2;
        let p = (S.flow + i / 16) % 1; if ((S.dir < 0) !== S.retract) p = 1 - p;
        const q = 1 - p; x = q * q * ax + 2 * q * p * kx + p * p * cx; y = q * q * ay + 2 * q * p * ky + p * p * cy;
        o = Math.sin(Math.PI * p) * 0.85 * fa * (waiting ? 0 : 1);
      }
      parts[i].style.opacity = o.toFixed(3);
      parts[i].style.transform = `translate(${(x - 2.5).toFixed(1)}px, ${(y - 2.5).toFixed(1)}px)`;
    }
    // hint
    if (hintEl.textContent !== S.hint) hintEl.textContent = S.hint;
    hintEl.style.opacity = clamp(sp.hint.x).toFixed(3); hintEl.style.transform = `translateY(${(4 * (1 - clamp(sp.hint.x))).toFixed(1)}px)`;
    // big ring + platter
    const c2 = 2 * Math.PI * 101, rp = S.mode === 'done' ? 1 : S.dprog;
    bigRing.style.opacity = clamp(sp.ring.x).toFixed(3);
    bigArc.setAttribute('stroke-dasharray', (c2 * rp).toFixed(1) + ' ' + c2.toFixed(1));
    platter.style.transform = `scale(${sp.plat.x.toFixed(4)})`;
    platter.setAttribute('aria-label', S.mode === 'idle' ? '选择文件' : '已选文件，可拖到设备上');
    plus.style.opacity = clamp(sp.plus.x).toFixed(3); plus.style.transform = `scale(${(0.6 + 0.4 * sp.plus.x).toFixed(3)})`;
    // stack
    const lift = sp.lift.x;
    stack.style.transform = `translate(${sp.sx.x.toFixed(1)}px, ${sp.sy.x.toFixed(1)}px) scale(${(sp.ss.x * lift).toFixed(4)})`;
    stack.style.opacity = clamp(sp.so.x).toFixed(3);
    const shadow = lift > 1.01 ? '0 14px 30px rgba(0,0,0,0.35)' : th.shadow;
    thumbs.forEach((t, k) => {
      const p = sp['th' + k].x, spread = 0.6 + 0.4 * lift, b = SLOT[k];
      t.style.opacity = slotKinds[k] ? clamp(p * 1.5).toFixed(3) : 0;
      t.style.boxShadow = `${shadow}, inset 0 0 0 0.5px ${th.hair}`;
      t.style.transform = `translate(${(b.x * spread).toFixed(1)}px, ${(b.y + (1 - p) * 30).toFixed(1)}px) rotate(${(b.r * clamp(p)).toFixed(1)}deg) scale(${(0.6 + 0.4 * p).toFixed(3)})`;
    });
    if (badge.textContent !== String(S.count)) badge.textContent = S.count;
    badge.style.opacity = clamp(sp.badge.x).toFixed(3); badge.style.transform = `scale(${(0.5 + 0.5 * sp.badge.x).toFixed(3)})`;
    // caption
    let d = S.capD;
    if (S.capKind === 'sending' || S.capKind === 'receiving') {
      if (!S.started) d = S.capKind === 'sending' ? '等待对方接受…' : '正在连接…';
      else {
        const eta = S.dspeed > 0.05 ? Math.ceil(S.total * (1 - S.prog) / 1e6 / S.dspeed) : 0;
        const etaT = S.t - S.start < 1.2 ? '正在估算剩余时间' : eta >= 90 ? `剩余约 ${Math.round(eta / 60)} 分钟` : `剩余约 ${eta} 秒`;
        d = `${Math.floor(S.prog * 100)}% · ${S.dspeed.toFixed(1)} MB/秒 · ${etaT}`;
      }
    }
    if (capT.textContent !== S.capT) capT.textContent = S.capT;
    if (capD.textContent !== d) capD.textContent = d;
    capT.style.color = S.capRed ? th.red : '';
    cap.style.opacity = clamp(sp.cap.x).toFixed(3); cap.style.transform = `translateY(${(6 * (1 - clamp(sp.cap.x))).toFixed(1)}px)`;
    cap.style.pointerEvents = S.capKind === 'done' || S.capKind === 'fail' ? 'auto' : 'none';
    // main button
    const k = S.btnKind;
    mainBtn.style.background = k === 'primary' ? th.accent : th.fill;
    mainBtn.style.color = k === 'primary' ? '#FFFFFF' : (k === 'destructive' ? th.red : th.fg);
    mainBtn.style.opacity = clamp(sp.btn.x).toFixed(3);
    mainBtn.style.transform = `scale(${((0.92 + 0.08 * sp.btn.x) * sp.btnP.x).toFixed(4)})`;
    mainBtn.style.pointerEvents = sp.btn.to > 0.5 ? 'auto' : 'none';
    if (mainLabel.textContent !== S.btn) mainLabel.textContent = S.btn;
    mainLabel.style.opacity = clamp(sp.btnL.x).toFixed(3);
    // sheet
    const shY = sp.sheet.x;
    sheet.style.transform = `translateY(${shY.toFixed(1)}px)`;
    sheet.style.pointerEvents = sheetKind ? 'auto' : 'none';
    backdrop.style.opacity = (0.4 * clamp(1 - shY / 560)).toFixed(3);
    stageDim.style.opacity = backdrop.style.opacity;
    backdrop.style.pointerEvents = sheetKind ? 'auto' : 'none';
  }
  backdrop.addEventListener('click', () => { if (sheetKind === 'offer') return; closeSheet(); });
  // Desktop: Esc or a click outside the phone-sized column also dismisses non-request sheets.
  addEventListener('keydown', (e) => { if (e.key === 'Escape' && sheetKind && sheetKind !== 'offer') closeSheet(); });
  document.getElementById('stage').addEventListener('click', (e) => { if (e.target.id === 'stage' && sheetKind && sheetKind !== 'offer') closeSheet(); });

  function fit() {
    const s = Math.min(innerWidth / W, innerHeight / 844, 1.35);
    root.style.transform = `scale(${s})`;
  }
  addEventListener('resize', fit); fit();
  mq.addEventListener ? mq.addEventListener('change', applyTheme) : mq.addListener(applyTheme);
  applyTheme();

  function loop(now) {
    const dt = Math.min(0.05, (now - last) / 1000); last = now;
    tick(dt); render(); requestAnimationFrame(loop);
  }
  layoutDevices(); goIdle(true);
  requestAnimationFrame(loop);
  F.init().then((info) => {
    S.me = info || {}; layoutDevices();
    F.call({ cmd: 'usb_peers' }).then((r) => { if (r && r.peers && r.peers.length) window.__ferryEvent({ ev: 'usb_peers', peers: r.peers }); }).catch(() => {});
  }).catch(() => {});
  window.__ferryDebug = { S, sp };
})();
