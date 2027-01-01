// メイン窓と設定窓で共通に使うもの
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

// 画面で起きたエラーをアプリのログ(data\eventlog)に送る
// (ログに送れなかったときは、開発者ツールのコンソールに残す)
window.addEventListener('error', (e) => {
  invoke('log_js', { message: (e.message || '') + ' @ ' + (e.filename || '') + ':' + (e.lineno || '') })
    .catch((err) => console.warn('ログに送れませんでした', err));
});
window.addEventListener('unhandledrejection', (e) => {
  invoke('log_js', { message: 'Promise: ' + String(e.reason) })
    .catch((err) => console.warn('ログに送れませんでした', err));
});

// 画面の色: "system" は Windows の設定に合わせ、変わったらすぐ追いかける
const darkQuery = window.matchMedia('(prefers-color-scheme: dark)');
let currentTheme = 'system';
function applyTheme() {
  const dark = currentTheme === 'dark' || (currentTheme === 'system' && darkQuery.matches);
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
}
function setTheme(theme) { currentTheme = theme || 'system'; applyTheme(); }
darkQuery.addEventListener('change', applyTheme);

// 鳴らす設定になっている音源の名前 (スロットとカウント)。「音を鳴らす」がオフなら空
function soundFilesInUse(s) {
  if (!s.soundsEnabled) return [];
  const c = s.countSound;
  const files = s.soundSlots.filter((x) => x.enabled).map((x) => x.file)
    .concat(c.enabled ? c.files.slice(0, c.from + 1) : []);
  return [...new Set(files.filter(Boolean))];
}

function pad2(n) { return String(n).padStart(2, '0'); }
// 日付の行: PC の今日の日付。年・月・日は「/」でつなぎ、曜日は「(金)」の形で後ろに付ける
// (OBS の表示用ページ overlay.html にも同じ書き方のものがある)
function dateText(now, d) {
  if (!d || !d.dateEnabled) return '';
  const parts = [];
  if (d.dateYear) parts.push(String(now.getFullYear()));
  if (d.dateMonth) parts.push(pad2(now.getMonth() + 1));
  if (d.dateDay) parts.push(pad2(now.getDate()));
  let t = parts.join('/');
  if (d.dateWeekday) t += '(' + '日月火水木金土'[now.getDay()] + ')';
  return t;
}
function hms(total) {
  const h = Math.floor(total / 3600), m = Math.floor(total / 60) % 60, s = total % 60;
  return pad2(h) + ':' + pad2(m) + ':' + pad2(s);
}
// マイナスは切り上げ(-00:00:01 の次が 00:00:00)、プラスは切り捨て
function fmtMs(ms) {
  if (ms < 0) {
    const s = Math.ceil(-ms / 1000);
    return s === 0 ? hms(0) : '-' + hms(s);
  }
  return hms(Math.floor(ms / 1000));
}
