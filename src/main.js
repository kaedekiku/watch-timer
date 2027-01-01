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
    prepareSounds();
    renderSoundNotice();
  }

  // ---- 音 (鳴らす場所が「このアプリ」のとき) ----
  // ここでは音源を読み解いて Rust に渡すだけ。時刻を見張るのも鳴らすのも Rust の側
  // (ここで鳴らすと WebView2 のプロセスから音が出て、OBS で WatchTimer.exe を選んでも取れない)
  const debug = window.__wtSound = { fired: [], errors: [] };   // 動作の確認用の記録
  let soundError = '';
  let obsLink = null;            // OBS の表示用ページとつながっているか。起動した直後は null

  // 48kHz・2ch・16bit にして渡す
  async function loadSound(file) {
    const data = await invoke('read_sound', { file });
    const src = await new OfflineAudioContext(2, 1, 48000).decodeAudioData(data);
    const ctx = new OfflineAudioContext(2, Math.max(1, src.length), 48000);
    const node = ctx.createBufferSource();
    node.buffer = src;
    node.connect(ctx.destination);
    node.start();
    const out = await ctx.startRendering();
    const left = out.getChannelData(0), right = out.getChannelData(1);
    const pcm = new DataView(new ArrayBuffer(out.length * 4));
    const to16 = (v) => Math.round(Math.max(-1, Math.min(1, v)) * 32767);
    for (let i = 0; i < out.length; i++) {
      pcm.setInt16(i * 4, to16(left[i]), true);
      pcm.setInt16(i * 4 + 2, to16(right[i]), true);
    }
    await invoke('put_sound', new Uint8Array(pcm.buffer), { headers: { 'x-file-name': encodeURIComponent(file) } });
  }
  function soundFailed(file, e) {
    const text = '音源「' + file + '」を鳴らせません: ' + (e && e.message ? e.message : e);
    debug.errors.push(text);
    invoke('log_js', { message: text }).catch((err) => console.warn(err));
    if (settings.soundOutput !== 'app') return;   // 読み込んでいる間に、鳴らす場所が OBS に戻った
    soundError = text;
    renderSoundNotice();
  }
  // 鳴らすときに遅れないよう、使う音源を前もって渡しておく
  let preparing = Promise.resolve();
  function prepareSounds() {
    soundError = '';   // 今の設定で読めない音源があれば、下で読み直したときにまた出る
    preparing = preparing.then(async () => {
      const files = settings.soundOutput === 'app' ? soundFilesInUse(settings) : [];
      const have = await invoke('keep_sounds', { files });
      for (const f of files) {
        if (have.includes(f)) continue;
        try { await loadSound(f); } catch (e) { soundFailed(f, e); }
      }
    }).catch((e) => console.warn(e));
  }
  // まだ渡していない音源を鳴らすとき (設定の窓の試し鳴らしなど)
  async function loadAndPlay({ key, file, volume }) {
    try {
      await loadSound(file);
      await invoke('play_loaded', { key, file, volume });
    } catch (e) { soundFailed(file, e); }
  }
  function soundResult({ key, file, volume, error }) {
    if (error) return soundFailed(file, error);
    debug.fired.push({ key, file, volume, at: Math.round(currentMs()) });
    if (debug.fired.length > 200) debug.fired.shift();
    if (soundError) { soundError = ''; renderSoundNotice(); }
  }
  // OBS から鳴らす設定で音源も選んであるのに、表示用ページがつながっていないときだけ知らせる
  function renderSoundNotice() {
    const noObs = settings && settings.soundOutput !== 'app' && obsLink === false && soundFilesInUse(settings).length > 0;
    $('soundNotice').textContent = soundError || (noObs
      ? 'OBS とつながっていないので、音が鳴りません。ブラウザソースなら、そのプロパティで「現在のページのキャッシュを更新」を押してください。ウィンドウキャプチャなら、設定の「鳴らす場所」を「このアプリ」にしてください。' : '');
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
  listen('play-sound', (e) => loadAndPlay(e.payload));
  listen('sound-result', (e) => soundResult(e.payload));
  listen('obs-link', (e) => { obsLink = e.payload; renderSoundNotice(); });
  listen('hotkey-hold', (e) => resetBtn.classList.toggle('holding', !!e.payload));

  invoke('get_all').then((all) => {
    port = all.port;
    $('url').textContent = 'OBS 用: http://127.0.0.1:' + port + '/';
    if (obsLink === null) obsLink = all.obsLink;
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
