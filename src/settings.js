(() => {
  const $ = (id) => document.getElementById(id);
  let settings = null;
  let runningPort = 0;

  // "5" → 5 分、"5:30" → 5 分 30 秒、"1:02:03" → 1 時間 2 分 3 秒
  function parseTime(text) {
    const t = text.trim().replace(/：/g, ':');
    if (t === '') return 0;
    if (!/^\d+(:\d{1,2}){0,2}$/.test(t)) return null;
    const p = t.split(':').map(Number);
    if (p.length === 1) return p[0] * 60;
    if (p.length === 2) return p[1] < 60 ? p[0] * 60 + p[1] : null;
    return p[1] < 60 && p[2] < 60 ? p[0] * 3600 + p[1] * 60 + p[2] : null;
  }
  function mmss(sec) { return sec ? Math.floor(sec / 60) + ':' + pad2(sec % 60) : ''; }
  function hmmss(sec) { return sec ? Math.floor(sec / 3600) + ':' + pad2(Math.floor(sec / 60) % 60) + ':' + pad2(sec % 60) : ''; }

  const textIds = ['heading', 'font', 'color', 'outlineColor', 'goalColor', 'bandColor', 'background', 'align'];
  const HK_IDS = ['hkToggle', 'hkStart', 'hkPause', 'hkReset', 'hkEpUp', 'hkEpDown'];
  const numIds = ['headingSize', 'episodeSize', 'dateSize', 'size', 'outlineWidth', 'bandOpacity'];
  // 「出すもの」のチェック (見た目の設定に入る)。話数だけは「話数を出す」と同じ設定なので別に扱う
  const showIds = ['headingEnabled', 'dateEnabled', 'dateYear', 'dateMonth', 'dateDay', 'dateWeekday'];
  const DATE_PARTS = ['dateYear', 'dateMonth', 'dateDay', 'dateWeekday'];
  function updateDateParts() {
    const on = $('dateEnabled').checked;
    for (const k of DATE_PARTS) $(k).disabled = !on;
    document.querySelector('.date-parts').classList.toggle('off', !on);
    const d = {};
    for (const k of showIds) d[k] = $(k).checked;
    const t = dateText(new Date(), d);
    $('dateSample').textContent = on ? (t ? '今日なら「' + t + '」と出ます。' : '年・月・日・曜日をどれか選んでください。') : '';
  }
  // 「出すもの」の話数と、話数の節の「話数を出す」は同じ設定。どちらを変えてももう一方を合わせる
  $('episodeShow').addEventListener('change', () => { $('episodeEnabled').checked = $('episodeShow').checked; });
  $('episodeEnabled').addEventListener('change', () => { $('episodeShow').checked = $('episodeEnabled').checked; });

  // フォントのプルダウン: PC に入っているフォント (list_fonts) を並べる。
  // 読めなかったときは、よく使うフォントだけを並べる
  const FALLBACK_FONTS = ['BIZ UDPGothic', 'BIZ UDGothic', 'Yu Gothic UI', 'Yu Gothic', 'Meiryo', 'Segoe UI', 'Consolas', 'Impact']
    .map((n) => ({ name: n, label: n }));
  let fontList = [];
  async function loadFonts() {
    try {
      fontList = await invoke('list_fonts');
    } catch (e) {
      console.warn(e);
      fontList = FALLBACK_FONTS;
      $('fontNote').textContent = 'フォントの一覧を読めなかったので、よく使うものだけを出しています: ' + e;
    }
  }
  function fillFonts(current) {
    const sel = $('font');
    sel.textContent = '';
    for (const f of fontList) sel.add(new Option(f.label === f.name ? f.name : f.label + '(' + f.name + ')', f.name));
    // 設定のフォントが一覧に無いとき(別の PC で入れた設定など)も、消さずに選べるようにしておく
    if (current && !fontList.some((f) => f.name === current)) sel.add(new Option(current + '(この PC に見つかりません)', current), 0);
    sel.value = current;
  }

  function fill(s) {
    settings = s;
    fillFonts(s.display.font);
    setTheme(s.theme);
    $('theme').value = s.theme;
    $('logKeepDays').value = s.logKeepDays;
    $('countdown').value = mmss(s.countdownSec);
    $('goal').value = hmmss(s.goalSec);
    $('buttonStyle').value = s.buttonStyle;
    $('resetHold').checked = s.resetHold;
    $('alwaysOnTop').checked = s.alwaysOnTop;
    $('episodeEnabled').checked = s.episodeEnabled;
    $('episodeShow').checked = s.episodeEnabled;
    for (const k of HK_IDS) $(k).value = s[k];
    for (const k of textIds) $(k).value = s.display[k];
    for (const k of numIds) $(k).value = s.display[k];
    $('bold').checked = s.display.bold;
    for (const k of showIds) $(k).checked = s.display[k];
    updateDateParts();
    $('port').value = s.port;
    updateBandVisibility();
    $('soundsEnabled').checked = s.soundsEnabled;
    $('soundOutput').value = s.soundOutput;
    showOutputNote();
    $('countEnabled').checked = s.countSound.enabled;
    $('countFrom').value = s.countSound.from;
    $('countVolume').value = s.countSound.volume;
    $('countVolumeOut').textContent = s.countSound.volume;
    renderSlots();
    renderCount();
  }

  // ---------------------------------------------------------------- 音
  const OBS_RELOAD = 'OBS のブラウザソースのプロパティで「現在のページのキャッシュを更新」を押してください(OBS をこのアプリより先に開くと、これが要ります)。';
  const OUTPUT_NOTES = {
    obs: 'OBS でこのアプリの URL をブラウザソースに入れているときに選びます。音量や配信に乗せるかは、OBS の音声ミキサーで決めます。',
    app: 'OBS でタイマーの窓をウィンドウキャプチャしているときに選びます。音は「アプリケーション音声キャプチャ」で、設定の窓ではなくタイマーの窓を選んで取ります。',
  };
  function showOutputNote() { $('soundOutputNote').textContent = OUTPUT_NOTES[$('soundOutput').value]; }
  $('soundOutput').addEventListener('change', () => {
    settings.soundOutput = $('soundOutput').value;
    showOutputNote();
    msg('');
    renderSlots();
    renderCount();
  });
  function showObsLink(on) {
    const el = $('obsLink');
    el.textContent = on === null ? '' : on ? 'OBS とつながっています。' : 'OBS とつながっていません。ブラウザソースで映しているときは、' + OBS_RELOAD;
    el.classList.toggle('linked', !!on);
  }

  let soundList = [];   // data\sounds にある音源の名前
  let previewAudio = null;
  const msg = (text, bad) => { $('soundMsg').textContent = text; $('soundMsg').classList.toggle('danger', !!bad); };

  // "-1:00" → -60、"0:30:00" → 1800、"0" → 0。「分:秒」か「時:分:秒」で入れる
  function parseSigned(text) {
    const t = text.trim().replace(/：/g, ':').replace(/^[−－ー]/, '-').replace(/\s/g, '');
    if (t === '0' || t === '-0') return 0;
    const m = /^(-?)(\d+(?::\d{1,2}){1,2})$/.exec(t);
    if (!m) return null;
    const p = m[2].split(':').map(Number);
    let sec;
    if (p.length === 2) { if (p[1] >= 60) return null; sec = p[0] * 60 + p[1]; }
    else { if (p[1] >= 60 || p[2] >= 60) return null; sec = p[0] * 3600 + p[1] * 60 + p[2]; }
    sec = m[1] ? -sec : sec;
    return sec < -1800 || sec > 3600000 ? null : sec;
  }
  function fmtSigned(sec) {
    if (sec < 0) return '-' + Math.floor(-sec / 60) + ':' + pad2(-sec % 60);
    return Math.floor(sec / 3600) + ':' + pad2(Math.floor(sec / 60) % 60) + ':' + pad2(sec % 60);
  }
  function words(sec) {
    const h = Math.floor(sec / 3600), m = Math.floor(sec / 60) % 60, s = sec % 60;
    const parts = [];
    if (h) parts.push(h + ' 時間');
    if (m) parts.push(m + ' 分');
    if (s || !parts.length) parts.push(s + ' 秒');
    return parts.join(' ');
  }
  function describe(sec) {
    if (sec === 0) return { text: '開始の瞬間に鳴ります' };
    if (sec > 0) return { text: '開始から ' + words(sec) + 'で鳴ります' };
    const cd = settings.countdownSec;
    if (-sec > cd) return { text: 'カウントダウン(' + (cd ? mmss(cd) : 'なし') + ')より前なので鳴りません', bad: true };
    return { text: '開始の ' + words(-sec) + '前に鳴ります' };
  }

  function soundUrl(name) { return 'http://127.0.0.1:' + runningPort + '/sound/' + encodeURIComponent(name); }

  // 音源を選ぶ欄・追加・試し鳴らしのひとまとまり
  function soundPick(current, onPick, getVolume) {
    const box = document.createElement('div');
    box.className = 'sound-pick';
    const sel = document.createElement('select');
    const none = new Option('(音源なし)', '');
    sel.add(none);
    for (const n of soundList) sel.add(new Option(n, n));
    if (current && !soundList.includes(current)) sel.add(new Option(current + '(見つかりません)', current));
    sel.value = current;
    sel.addEventListener('change', () => onPick(sel.value));
    const add = button('追加…', () => pickFile((name) => onPick(name, true)));
    const here = button('▶ ここで聴く', () => {
      if (!sel.value) return msg('音源を選んでください', true);
      if (previewAudio) previewAudio.pause();
      previewAudio = new Audio(soundUrl(sel.value));
      previewAudio.volume = getVolume() / 100;
      previewAudio.play().then(() => msg('')).catch((e) => msg('鳴らせませんでした: ' + e.message, true));
    });
    const inApp = settings.soundOutput === 'app';
    const real = button(inApp ? '▶ アプリで鳴らす' : '▶ OBS で鳴らす', async () => {
      if (!sel.value) return msg('音源を選んでください', true);
      try {
        const ok = await invoke('test_sound', { output: settings.soundOutput, file: sel.value, volume: getVolume() });
        if (inApp) msg('タイマーの窓から鳴らしました。');
        else msg(ok ? 'OBS に送りました。聞こえないときは README の「音が鳴らない」を見てください。' : 'OBS とつながっていないので鳴りません。' + OBS_RELOAD, !ok);
      } catch (e) { msg(String(e), true); }
    });
    box.append(sel, add, here, real);
    return box;
  }
  function button(label, onClick) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'small';
    b.textContent = label;
    b.addEventListener('click', onClick);
    return b;
  }
  function volumeBox(value, onInput) {
    const box = document.createElement('label');
    box.className = 'vol';
    const span = document.createElement('span'); span.textContent = '音量';
    const r = document.createElement('input'); r.type = 'range'; r.min = 0; r.max = 100; r.value = value;
    const out = document.createElement('output'); out.textContent = value;
    r.addEventListener('input', () => { out.textContent = r.value; onInput(parseInt(r.value, 10)); });
    box.append(span, r, out);
    return box;
  }

  let pendingPick = null;
  function pickFile(cb) {
    pendingPick = cb;
    $('soundFile').value = '';
    $('soundFile').click();
  }
  $('soundFile').addEventListener('change', async () => {
    const f = $('soundFile').files[0];
    const cb = pendingPick;
    pendingPick = null;
    if (!f || !cb) return;
    msg('「' + f.name + '」を取り込んでいます…');
    try {
      const buf = new Uint8Array(await f.arrayBuffer());
      const name = await invoke('import_sound', buf, { headers: { 'x-file-name': encodeURIComponent(f.name) } });
      soundList = await invoke('list_sounds');
      msg('「' + name + '」を data\\sounds に入れました。');
      cb(name);
    } catch (e) {
      msg('取り込めませんでした: ' + e, true);
    }
  });

  function renderSlots() {
    const box = $('slots');
    box.textContent = '';
    settings.soundSlots.forEach((slot, i) => {
      const el = document.createElement('div');
      el.className = 'slot' + (slot.enabled ? '' : ' off');
      const top = document.createElement('div');
      top.className = 'slot-top';
      const on = document.createElement('input'); on.type = 'checkbox'; on.checked = slot.enabled; on.title = 'このスロットを使う';
      on.addEventListener('change', () => { settings.soundSlots[i].enabled = on.checked; el.classList.toggle('off', !on.checked); });
      const at = document.createElement('input'); at.type = 'text'; at.value = fmtSigned(slot.atSec); at.placeholder = '例: -1:00';
      const when = document.createElement('span'); when.className = 'when';
      const showWhen = (sec) => { const d = describe(sec); when.textContent = d.text; when.classList.toggle('danger', !!d.bad); };
      showWhen(slot.atSec);
      at.addEventListener('input', () => {
        const v = parseSigned(at.value);
        at.classList.toggle('bad', v === null);
        if (v === null) { when.textContent = '「-1:00」「0:30:00」の形で入れてください'; when.classList.add('danger'); return; }
        settings.soundSlots[i].atSec = v;
        showWhen(v);
      });
      const del = button('削除', () => { settings.soundSlots.splice(i, 1); renderSlots(); renderFiles(); scheduleSave(); });
      top.append(on, at, when, del);
      const pick = soundPick(slot.file, (name, added) => {
        settings.soundSlots[i].file = name;
        if (added) { renderSlots(); renderCount(); } else renderFiles();
        scheduleSave();
      }, () => settings.soundSlots[i].volume);
      pick.append(volumeBox(slot.volume, (v) => { settings.soundSlots[i].volume = v; }));
      el.append(top, pick);
      box.append(el);
    });
    // アプリの側で 50 個までしか残さないので、それ以上は足せないようにする
    $('addSlot').disabled = settings.soundSlots.length >= 50;
  }

  function renderCount() {
    const c = settings.countSound;
    const box = $('countRows');
    box.textContent = '';
    for (let n = c.from; n >= 0; n--) {
      const row = document.createElement('div');
      row.className = 'count-row';
      const num = document.createElement('span'); num.className = 'num'; num.textContent = n;
      row.append(num, soundPick(c.files[n] || '', (name, added) => {
        settings.countSound.files[n] = name;
        if (added) { renderSlots(); renderCount(); } else renderFiles();
        scheduleSave();
      }, () => settings.countSound.volume));
      box.append(row);
    }
    renderFiles();
  }

  // 取り込んだ音源の一覧と削除。削除は 2 回押す(「削除」→「消す」)
  let confirming = '';
  function usesText(name) {
    const slots = settings.soundSlots.filter((s) => s.file === name).length;
    const c = settings.countSound;
    const count = c.files.slice(0, c.from + 1).filter((f) => f === name).length;
    const parts = [];
    if (slots) parts.push('スロット ' + slots + ' か所');
    if (count) parts.push('カウント ' + count + ' か所');
    return parts.length ? parts.join('・') + 'で使っています' : '使っていません';
  }
  function renderFiles() {
    const box = $('soundFiles');
    box.textContent = '';
    if (!soundList.length) {
      const p = document.createElement('p'); p.className = 'note'; p.textContent = 'まだありません。';
      box.append(p);
      return;
    }
    for (const name of soundList) {
      const row = document.createElement('div');
      row.className = 'sound-file';
      const label = document.createElement('span'); label.className = 'name'; label.textContent = name;
      const uses = document.createElement('span'); uses.className = 'uses'; uses.textContent = usesText(name);
      row.append(label, uses);
      if (confirming === name) {
        row.classList.add('confirm');
        uses.textContent = '消しますか? ' + usesText(name) + '。';
        uses.classList.add('danger');
        const yes = button('消す', () => deleteSound(name));
        yes.classList.add('danger-button');
        row.append(yes, button('やめる', () => { confirming = ''; renderFiles(); }));
      } else {
        row.append(button('削除', () => { confirming = name; renderFiles(); }));
      }
      box.append(row);
    }
  }
  async function deleteSound(name) {
    confirming = '';
    if (previewAudio) { previewAudio.pause(); previewAudio = null; }
    try {
      // 手元の変更を先に保存してから消す(古いスロットの中身で、消した音源を選び直さないように)
      clearTimeout(saveTimer);
      await save();
      const res = await invoke('delete_sound', { file: name });
      settings.soundSlots = res.settings.soundSlots;
      settings.countSound = res.settings.countSound;
      soundList = res.sounds;
      msg('「' + name + '」を消しました。' + (res.cleared ? '使っていた ' + res.cleared + ' か所は「(音源なし)」にしました。' : ''));
    } catch (e) {
      msg('消せませんでした: ' + e, true);
      try { soundList = await invoke('list_sounds'); } catch (e2) { console.warn(e2); }
    }
    renderSlots();
    renderCount();
  }

  for (let n = 1; n <= 10; n++) $('countFrom').add(new Option(n + ' 秒前から(' + (n + 1) + ' 個)', n));
  $('countFrom').addEventListener('change', () => { settings.countSound.from = parseInt($('countFrom').value, 10); renderCount(); });
  $('countVolume').addEventListener('input', () => {
    settings.countSound.volume = parseInt($('countVolume').value, 10);
    $('countVolumeOut').textContent = $('countVolume').value;
  });
  $('addSlot').addEventListener('click', () => {
    settings.soundSlots.push({ enabled: true, atSec: -60, file: '', volume: 80 });
    renderSlots();
    scheduleSave();
  });

  function updateBandVisibility() {
    document.querySelector('.band-only').hidden = $('background').value !== 'band';
  }

  function collect() {
    const s = JSON.parse(JSON.stringify(settings));
    const cd = parseTime($('countdown').value);
    $('countdown').classList.toggle('bad', cd === null || cd > 1800);
    if (cd !== null && cd <= 1800) s.countdownSec = cd;
    const goal = parseTime($('goal').value);
    $('goal').classList.toggle('bad', goal === null);
    if (goal !== null) s.goalSec = goal;
    s.buttonStyle = $('buttonStyle').value;
    s.resetHold = $('resetHold').checked;
    s.alwaysOnTop = $('alwaysOnTop').checked;
    s.episodeEnabled = $('episodeEnabled').checked;
    for (const k of HK_IDS) s[k] = $(k).value;
    for (const k of textIds) s.display[k] = $(k).value;
    for (const k of numIds) { const v = parseInt($(k).value, 10); if (!isNaN(v)) s.display[k] = v; }
    s.display.bold = $('bold').checked;
    for (const k of showIds) s.display[k] = $(k).checked;
    const port = parseInt($('port').value, 10);
    if (!isNaN(port) && port >= 1024 && port <= 65535) s.port = port;
    s.theme = $('theme').value;
    const keep = parseInt($('logKeepDays').value, 10);
    $('logKeepDays').classList.toggle('bad', isNaN(keep) || keep < 1 || keep > 365);
    if (!isNaN(keep) && keep >= 1 && keep <= 365) s.logKeepDays = keep;
    // スロットとカウントの中身は、欄を変えたときに settings に直接書いている
    s.soundsEnabled = $('soundsEnabled').checked;
    s.soundOutput = $('soundOutput').value;
    s.countSound.enabled = $('countEnabled').checked;
    return s;
  }

  let saveTimer = null;
  function scheduleSave() {
    clearTimeout(saveTimer);
    saveTimer = setTimeout(save, 250);
  }
  async function save() {
    const res = await invoke('save_settings', { settings: collect() });
    const cdChanged = settings.countdownSec !== res.settings.countdownSec;
    // 保存を待つ間にスロットを変えていても消えないよう、音の中身は手元のものを残す
    const slots = settings.soundSlots, count = settings.countSound;
    settings = res.settings;
    settings.soundSlots = slots;
    settings.countSound = count;
    if (cdChanged) renderSlots();   // 「カウントダウンより前なので鳴りません」の表示を合わせる
    showHotkeyErrors(res.hotkeyErrors);
    setTheme(settings.theme);
    if (res.saveError) {
      $('saved').textContent = '保存できませんでした: ' + res.saveError;
      $('saved').classList.add('danger');
      return;
    }
    $('saved').classList.remove('danger');
    $('saved').textContent = settings.port !== runningPort
      ? '保存しました。ポート番号の変更は、アプリを開き直すと反映されます。'
      : '保存しました。';
  }
  function showHotkeyErrors(errs) { $('hkErrors').textContent = (errs || []).join('\n'); }

  // 話数は設定ではなくタイマーの状態なので、別の命令で送る
  let epTimer = null;
  function sendEpisode() {
    const v = parseInt($('episodeNow').value, 10);
    const ok = !isNaN(v) && v >= 0 && v <= 9999;
    $('episodeNow').classList.toggle('bad', !ok);
    if (ok) invoke('set_episode', { episode: v });
  }
  const isOwnSave = (el) => !el.classList.contains('hkin') && el.id !== 'episodeNow';

  const form = $('form');
  form.addEventListener('submit', (e) => e.preventDefault());   // 欄で Enter を押しても読み込み直さない
  form.addEventListener('input', (e) => {
    if (e.target.id === 'episodeNow') { clearTimeout(epTimer); epTimer = setTimeout(sendEpisode, 400); }
    if (isOwnSave(e.target)) scheduleSave();
  });
  form.addEventListener('change', (e) => {
    if (e.target.id === 'background') updateBandVisibility();
    if (showIds.includes(e.target.id)) updateDateParts();
    if (e.target.id === 'episodeNow') { clearTimeout(epTimer); sendEpisode(); }
    if (isOwnSave(e.target)) scheduleSave();
  });
  let linkSeen = false;
  listen('obs-link', (e) => { linkSeen = true; showObsLink(e.payload); });
  listen('timer', (e) => {
    if (document.activeElement !== $('episodeNow')) $('episodeNow').value = e.payload.episode;
  });

  // ホットキーの登録欄
  const MOD_CODES = new Set(['ControlLeft', 'ControlRight', 'AltLeft', 'AltRight', 'ShiftLeft', 'ShiftRight', 'MetaLeft', 'MetaRight']);
  for (const input of document.querySelectorAll('.hkin')) {
    let before = '';
    input.addEventListener('focus', () => {
      before = input.value;
      input.classList.add('recording');
      input.placeholder = 'キーを押してください';
      invoke('suspend_hotkeys');
    });
    input.addEventListener('blur', async () => {
      input.classList.remove('recording');
      input.placeholder = '';
      if (input.value !== before) await save();
      showHotkeyErrors(await invoke('resume_hotkeys'));
    });
    input.addEventListener('keydown', (e) => {
      e.preventDefault();
      const noMods = !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey;
      if (noMods && e.code === 'Escape') { input.value = before; input.blur(); return; }
      if (noMods && (e.code === 'Backspace' || e.code === 'Delete')) { input.value = ''; input.blur(); return; }
      if (MOD_CODES.has(e.code)) return;
      const parts = [];
      if (e.ctrlKey) parts.push('Ctrl');
      if (e.altKey) parts.push('Alt');
      if (e.shiftKey) parts.push('Shift');
      if (e.metaKey) parts.push('Super');
      parts.push(e.code);
      input.value = parts.join('+');
      input.blur();
    });
  }
  for (const b of document.querySelectorAll('.clear')) {
    b.addEventListener('click', async () => { $(b.dataset.for).value = ''; await save(); });
  }

  listen('settings', (e) => { setTheme(e.payload.theme); if (document.activeElement === document.body || !form.contains(document.activeElement)) fill(e.payload); });

  invoke('get_all').then(async (all) => {
    runningPort = all.port;
    $('version').textContent = '版 ' + all.version;
    if (!linkSeen) showObsLink(all.obsLink);
    soundList = await invoke('list_sounds');
    await loadFonts();
    fill(all.settings);
    $('episodeNow').value = all.snapshot.episode;
    showHotkeyErrors(all.hotkeyErrors);
    const url = 'http://127.0.0.1:' + all.port + '/';
    // 見本では音を鳴らさない(OBS と二重に鳴るため)
    $('preview').src = url + '?preview=1';
    $('urlNote').textContent = 'OBS のブラウザソースに入れる URL: ' + url + '(格子模様は透明の部分です)';
  });

  // 情報: サードパーティライセンスの一覧 (アプリに入れてある THIRD_PARTY_LICENSES.txt) を見る
  $('showLicenses').addEventListener('click', async () => {
    const pre = $('licenses');
    if (!pre.hidden) { pre.hidden = true; return; }
    if (!pre.textContent) {
      try {
        const r = await fetch('THIRD_PARTY_LICENSES.txt');
        if (!r.ok) throw new Error('HTTP ' + r.status);
        pre.textContent = await r.text();
      } catch (e) {
        pre.textContent = '読み込めませんでした: ' + e.message;
      }
    }
    pre.hidden = false;
  });
})();