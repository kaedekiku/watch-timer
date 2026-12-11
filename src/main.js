(() => {
  const $ = (id) => document.getElementById(id);
  const timeEl = $('time'), statusEl = $('status'), dateEl = $('date');
  const toggleBtn = $('toggle'), startBtn = $('start'), pauseBtn = $('pause'), resetBtn = $('reset');
  let snap = null, snapAt = 0, settings = null, port = 0;

  function currentMs() {
    if (!snap) return 0;
    return snap.running ? snap.elapsedMs + (performance.now() - snapAt) : snap.elapsedMs;
  }
  function setSnap(s) { snap = s; snapAt = performance.now(); renderButtons(); }

  function applySettings(s) {
    settings = s;
    setTheme(s.theme);
    const split = s.buttonStyle === 'split';
    toggleBtn.hidden = split;
    startBtn.hidden = !split;
    pauseBtn.hidden = !split;
    $('hint').textContent = (s.resetHold ? 'リセットは 1 秒長押し' : '')
      + (s.episodeEnabled ? '(動かした後のリセットで話数 +1)' : '');
    $('episodeRow').hidden = !s.episodeEnabled;
    renderButtons();
  }

  function renderButtons() {
    if (!snap) return;
    $('episode').textContent = '第' + snap.episode + '話';
    $('epDown').disabled = snap.episode <= 0;
    toggleBtn.textContent = snap.running ? '一時停止' : '開始';
    toggleBtn.classList.toggle('running', snap.running);
    startBtn.disabled = snap.running;
    pauseBtn.disabled = !snap.running;
  }

  function frame() {
    if (snap) {
      const ms = currentMs();
      const text = fmtMs(ms);
      if (timeEl.textContent !== text) timeEl.textContent = text;
      // 日付は OBS と同じものを出す (0 時を過ぎたら次の日になる)
      const dt = settings ? dateText(new Date(), settings.display) : '';
      if (dateEl.textContent !== dt) { dateEl.textContent = dt; dateEl.hidden = !dt; }
      const goal = settings && settings.goalSec > 0 && ms >= settings.goalSec * 1000;
      timeEl.classList.toggle('goal', !!goal);
      timeEl.classList.toggle('negative', ms < 0 && text.startsWith('-'));
      let st;
      if (snap.running) st = ms < 0 ? 'カウントダウン中' : '計測中';
      else if (snap.atReset) st = 'リセット済み(開始を押すと動きます)';
      else st = '一時停止中';
      if (goal) st += ' ・ 目標の時間を過ぎました';
      if (statusEl.textContent !== st) statusEl.textContent = st;
    }
    requestAnimationFrame(frame);
  }

  const act = (a) => invoke('timer_action', { action: a }).catch((e) => showError(String(e)));
  toggleBtn.addEventListener('click', () => act('toggle'));
  startBtn.addEventListener('click', () => act('start'));
  pauseBtn.addEventListener('click', () => act('pause'));
  $('epUp').addEventListener('click', () => act('ep_up'));
  $('epDown').addEventListener('click', () => act('ep_down'));

  // リセット: 設定で長押しがオンなら 1 秒押し続けたときだけ
  let holdTimer = null;
  function cancelHold() {
    if (holdTimer) { clearTimeout(holdTimer); holdTimer = null; }
    resetBtn.classList.remove('holding');
  }
  resetBtn.addEventListener('pointerdown', (e) => {
    if (e.button !== 0 || !settings || !settings.resetHold) return;
    resetBtn.setPointerCapture(e.pointerId);
    resetBtn.classList.add('holding');
    holdTimer = setTimeout(() => { holdTimer = null; resetBtn.classList.remove('holding'); act('reset'); }, 1000);
  });
  for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture']) resetBtn.addEventListener(ev, cancelHold);
  // 長押しがオフなら、普通のクリック(キーボードの Enter も)でリセット
  resetBtn.addEventListener('click', () => { if (settings && !settings.resetHold) act('reset'); });

  function showError(msg) { $('error').textContent = msg || ''; }

  $('copy').addEventListener('click', async () => {
    const url = 'http://127.0.0.1:' + port + '/';
    try { await navigator.clipboard.writeText(url); }
    catch (_) {
      const ta = document.createElement('textarea'); ta.value = url; document.body.appendChild(ta);
      ta.select(); document.execCommand('copy'); ta.remove();
    }
    $('copy').textContent = 'コピーしました';
    setTimeout(() => { $('copy').textContent = 'URL をコピー'; }, 1500);
  });
  $('openSettings').addEventListener('click', () => invoke('open_settings').catch((e) => showError(String(e))));

  listen('timer', (e) => setSnap(e.payload));
  listen('settings', (e) => applySettings(e.payload));
  listen('hotkey-hold', (e) => resetBtn.classList.toggle('holding', !!e.payload));

  invoke('get_all').then((all) => {
    port = all.port;
    $('url').textContent = 'OBS 用: http://127.0.0.1:' + port + '/';
    applySettings(all.settings);
    setSnap(all.snapshot);
    const errs = [];
    // 読めなかった設定ファイルなど、起動のときに知らせること
    for (const n of all.notices || []) errs.push(n);
    if (all.serverError) errs.push(all.serverError);
    for (const h of all.hotkeyErrors) errs.push('ホットキー ' + h);
    showError(errs.join('\n'));
  });
  requestAnimationFrame(frame);
})();
