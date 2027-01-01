// 同時視聴タイマー (WatchTimer)
// タイマー本体はこのアプリが持ち、OBS へは 127.0.0.1 の表示用ページ(ブラウザソース)で映す。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

const OVERLAY_HTML: &str = include_str!("overlay.html");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 鍵を取る。ほかのスレッドがエラーで止まって鍵が壊れていても、中身を使って続ける
/// (lock().unwrap() だと、1 か所のエラーでほかの所までつられて止まるため)
fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- ログ (data\eventlog\YYYY-MM-DD.log)
// 落ちたときに原因を追えるよう、起動・終了・操作・エラー・1 分ごとの生存を日ごとのファイルに書き残す。
// 形は「[時刻] [INFO|WARN|ERROR] 内容」。保持の日数を過ぎたファイルは起動のときに消す。

struct DayLog {
    dir: PathBuf,
    date: String,
    file: Option<std::fs::File>,
}

static LOG: std::sync::OnceLock<Mutex<DayLog>> = std::sync::OnceLock::new();

fn init_log(data_dir: &Path) {
    let dir = data_dir.join("eventlog");
    let _ = std::fs::create_dir_all(&dir);
    let _ = LOG.set(Mutex::new(DayLog { dir, date: String::new(), file: None }));
    // Rust のエラー(panic)で止まるときも、場所と内容を書く
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("名前なし");
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(内容不明)".to_string()
        };
        let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        log_at("ERROR", &format!("PANIC スレッド={name} 場所={loc} 内容={msg}"));
        log_at("ERROR", &format!("PANIC backtrace:\n{}", std::backtrace::Backtrace::force_capture()));
        default_hook(info);
    }));
}

fn log_at(level: &str, msg: &str) {
    let Some(m) = LOG.get() else { return };
    // panic の途中でも書けるよう、壊れた鍵でも中身を使う
    let mut l = lk(m);
    let now = chrono::Local::now();
    let date = now.format("%Y-%m-%d").to_string();
    if l.date != date || l.file.is_none() {
        // 日が変わったら、その日のファイルに書き始める
        let path = l.dir.join(format!("{date}.log"));
        l.file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
        l.date = date;
    }
    if let Some(f) = l.file.as_mut() {
        let _ = writeln!(f, "[{}] [{level}] {msg}", now.format("%Y-%m-%d %H:%M:%S%.3f"));
        let _ = f.flush();
    }
}

fn log(msg: &str) {
    log_at("INFO", msg);
}

fn warn(msg: &str) {
    log_at("WARN", msg);
}

/// 保持の日数より古い日ごとのログを消す。消すのは「YYYY-MM-DD.log」の名前のファイルだけ
fn purge_logs(dir: &Path, today: chrono::NaiveDate, keep_days: u32) -> Vec<String> {
    let oldest = today - chrono::Duration::days(keep_days.max(1) as i64 - 1);
    let mut removed = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return removed };
    for e in rd.flatten() {
        let Ok(name) = e.file_name().into_string() else { continue };
        let Some(stem) = name.strip_suffix(".log") else { continue };
        if stem.len() != 10 {
            continue;
        }
        let Ok(date) = chrono::NaiveDate::parse_from_str(stem, "%Y-%m-%d") else { continue };
        if date < oldest && e.file_type().map(|t| t.is_file()).unwrap_or(false) && std::fs::remove_file(e.path()).is_ok() {
            removed.push(name);
        }
    }
    removed.sort();
    removed
}
const MAX_COUNTDOWN_SEC: u32 = 30 * 60;
const HOLD_MS: u64 = 1000;
const MAX_GOAL_SEC: i64 = 1000 * 3600;

// ---------------------------------------------------------------- 音源 (data\sounds)
// 選んだ音源はここにコピーして使う。OBS の表示用ページは /sound/<名前> で取りにくる。

const SOUND_EXTS: [&str; 9] = ["mp3", "wav", "ogg", "oga", "opus", "m4a", "aac", "flac", "webm"];
const MAX_SOUND_BYTES: usize = 20 * 1024 * 1024;
const MAX_SLOTS: usize = 50;
const MAX_COUNT_FROM: u32 = 10;

fn sound_ctype(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "webm" => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// 保存に使う名前を作る。フォルダの区切りや Windows で使えない文字は除き、拡張子は決まったものだけ通す
fn clean_sound_name(name: &str) -> Option<String> {
    let name = name.rsplit(['/', '\\']).next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    if !SOUND_EXTS.contains(&ext.as_str()) {
        return None;
    }
    let stem: String = stem
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%' | '#'))
        .take(60)
        .collect();
    let mut stem = stem.trim().trim_matches('.').trim().to_string();
    if stem.is_empty() {
        stem = "sound".into();
    }
    // CON や NUL などは Windows でファイル名に使えない
    let upper = stem.to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&upper.as_str())
        || ((upper.starts_with("COM") || upper.starts_with("LPT")) && upper.len() == 4 && upper.as_bytes()[3].is_ascii_digit());
    if reserved {
        stem = format!("_{stem}");
    }
    Some(format!("{stem}.{ext}"))
}

fn is_valid_sound_name(name: &str) -> bool {
    !name.is_empty() && clean_sound_name(name).as_deref() == Some(name)
}

/// data\sounds にある音源の名前の一覧 (並べ替え済み)
fn list_sound_files(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("sounds"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| is_valid_sound_name(n))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|n| n.to_lowercase());
    v
}

/// URL の %XX を戻す (UTF-8 として読めなければ None)
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------- 設定

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase")]
struct Display {
    heading_enabled: bool, // 見出しを出す (文字は残したまま隠せる)
    heading: String,
    heading_size: u32,
    episode_size: u32,
    // 日付の行 (話数と時間の間)。日付は PC の今日の日付で、0 時を過ぎると変わる
    date_enabled: bool,
    date_year: bool,
    date_month: bool,
    date_day: bool,
    date_weekday: bool, // 「(金)」を後ろに付ける
    date_size: u32,
    font: String,
    bold: bool,
    size: u32,
    color: String,
    outline_color: String,
    outline_width: u32,
    background: String, // "none" | "band"
    band_color: String,
    band_opacity: u32, // 0..=100
    align: String,     // "left" | "center" | "right"
    goal_color: String,
}

impl Default for Display {
    fn default() -> Self {
        Display {
            heading_enabled: true,
            heading: String::new(),
            heading_size: 28,
            episode_size: 40,
            date_enabled: false,
            date_year: true,
            date_month: true,
            date_day: true,
            date_weekday: false,
            date_size: 28,
            font: "BIZ UDPGothic".into(),
            bold: true,
            size: 72,
            color: "#ffffff".into(),
            outline_color: "#000000".into(),
            outline_width: 6,
            background: "none".into(),
            band_color: "#000000".into(),
            band_opacity: 50,
            align: "center".into(),
            goal_color: "#ffd54a".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    countdown_sec: u32,   // 0 ならカウントダウンなし。最大 30 分
    goal_sec: u32,        // 0 なら目標なし
    button_style: String, // "toggle" | "split"
    reset_hold: bool,     // リセットは 1 秒の長押し
    always_on_top: bool,
    port: u16,
    hk_toggle: String,
    hk_start: String,
    hk_pause: String,
    hk_reset: String,
    hk_ep_up: String,
    hk_ep_down: String,
    episode_enabled: bool, // 話数を出す・リセットで増やす
    display: Display,
    theme: String,      // 画面の色 "system" | "light" | "dark"
    log_keep_days: u32, // 日ごとのログを残す日数
    sounds_enabled: bool, // 音をまとめて止めるスイッチ
    sound_output: String, // 音を鳴らす場所 "obs" (ブラウザソース) | "app" (タイマーの窓)
    // ここから下の 2 つは一覧なので settings.ini ではなく sounds.json に保存する
    sound_slots: Vec<SoundSlot>,
    count_sound: CountSound,
}

/// 決めた時刻に 1 回鳴らす音
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase")]
struct SoundSlot {
    enabled: bool,
    at_sec: i64, // マイナスは開始前 (-60 なら 1 分前)
    file: String, // data\sounds の中の名前
    volume: u32, // 0..=100
}

impl Default for SoundSlot {
    fn default() -> Self {
        SoundSlot { enabled: true, at_sec: -60, file: String::new(), volume: 80 }
    }
}

/// 開始の from 秒前から 0 秒まで、1 秒ごとに別の音を鳴らす
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase")]
struct CountSound {
    enabled: bool,
    from: u32,          // 1..=10
    files: Vec<String>, // files[n] は残り n 秒で鳴らす音 (0..=10 の 11 個)
    volume: u32,
}

impl Default for CountSound {
    fn default() -> Self {
        CountSound { enabled: false, from: 10, files: vec![String::new(); (MAX_COUNT_FROM + 1) as usize], volume: 80 }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            countdown_sec: 0,
            goal_sec: 0,
            button_style: "toggle".into(),
            reset_hold: true,
            always_on_top: false,
            port: 47652,
            hk_toggle: "Ctrl+Alt+F9".into(),
            hk_start: String::new(),
            hk_pause: String::new(),
            hk_reset: "Ctrl+Alt+F10".into(),
            hk_ep_up: String::new(),
            hk_ep_down: String::new(),
            episode_enabled: true,
            display: Display::default(),
            theme: "system".into(),
            log_keep_days: 7,
            sounds_enabled: true,
            sound_output: "obs".into(),
            sound_slots: Vec::new(),
            count_sound: CountSound::default(),
        }
    }
}

impl Settings {
    fn sanitize(&mut self) {
        self.countdown_sec = self.countdown_sec.min(MAX_COUNTDOWN_SEC);
        self.goal_sec = self.goal_sec.min(MAX_GOAL_SEC as u32);
        self.sound_slots.truncate(MAX_SLOTS);
        for slot in &mut self.sound_slots {
            slot.at_sec = slot.at_sec.clamp(-(MAX_COUNTDOWN_SEC as i64), MAX_GOAL_SEC);
            slot.volume = slot.volume.min(100);
            if !slot.file.is_empty() && !is_valid_sound_name(&slot.file) {
                slot.file.clear();
            }
        }
        let c = &mut self.count_sound;
        c.from = c.from.clamp(1, MAX_COUNT_FROM);
        c.volume = c.volume.min(100);
        c.files.resize((MAX_COUNT_FROM + 1) as usize, String::new());
        for f in &mut c.files {
            if !f.is_empty() && !is_valid_sound_name(f) {
                f.clear();
            }
        }
        if self.button_style != "split" {
            self.button_style = "toggle".into();
        }
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".into();
        }
        if self.sound_output != "app" {
            self.sound_output = "obs".into();
        }
        self.log_keep_days = self.log_keep_days.clamp(1, 365);
        if self.port < 1024 {
            self.port = 47652;
        }
        let d = &mut self.display;
        d.heading_size = d.heading_size.clamp(8, 300);
        d.episode_size = d.episode_size.clamp(8, 300);
        d.date_size = d.date_size.clamp(8, 300);
        d.size = d.size.clamp(8, 600);
        d.outline_width = d.outline_width.min(40);
        d.band_opacity = d.band_opacity.min(100);
        if d.background != "band" {
            d.background = "none".into();
        }
        if !matches!(d.align.as_str(), "left" | "center" | "right") {
            d.align = "center".into();
        }
        for c in [&mut d.color, &mut d.outline_color, &mut d.band_color, &mut d.goal_color] {
            if !is_hex_color(c) {
                *c = "#ffffff".into();
            }
        }
        d.heading = d.heading.chars().take(200).collect();
        d.font = d.font.chars().filter(|c| !matches!(c, ';' | '{' | '}' | '<' | '>' | '"')).take(100).collect();
    }
}

/// いつ・何を・どの音量で鳴らすか。OBS の表示用ページには、この項目名のまま渡す
#[derive(Serialize, Clone, PartialEq, Debug)]
struct Cue {
    key: String,
    at_ms: i64,
    file: String,
    volume: u32,
}

fn sound_cues(s: &Settings) -> Vec<Cue> {
    let mut cues = Vec::new();
    if !s.sounds_enabled {
        return cues;
    }
    for (i, slot) in s.sound_slots.iter().enumerate() {
        if slot.enabled && !slot.file.is_empty() {
            cues.push(Cue { key: format!("s{i}:{}", slot.at_sec), at_ms: slot.at_sec * 1000, file: slot.file.clone(), volume: slot.volume });
        }
    }
    let c = &s.count_sound;
    if c.enabled {
        for n in 0..=c.from {
            if let Some(f) = c.files.get(n as usize).filter(|f| !f.is_empty()) {
                cues.push(Cue { key: format!("c{n}"), at_ms: -(n as i64) * 1000, file: f.clone(), volume: c.volume });
            }
        }
    }
    cues
}

/// OBS の表示用ページに渡す合図。アプリから鳴らすときは空にする (二重に鳴らさないため)
fn obs_cues(s: &Settings) -> Vec<Cue> {
    if s.sound_output == "app" {
        Vec::new()
    } else {
        sound_cues(s)
    }
}

/// アプリから鳴らすときに、通り過ぎた合図を見つける。
/// 画面の側で時刻を見張ると、窓を最小化したときに間引かれて遅れるので、Rust の側で見張る
#[derive(Default)]
struct CueWatch {
    last: Option<i64>, // 前に見たときの経過時間。これより後の合図をまだ鳴らしていない
}

const CUE_LATE_MS: i64 = 1000; // これより遅れた合図は鳴らさない (止まっていた後にまとめて鳴らないように)

impl CueWatch {
    /// start_ms は、動かし始めた (または止めた) 時点の経過時間
    fn step<'a>(&mut self, ms: i64, start_ms: i64, running: bool, at_reset: bool, cues: &'a [Cue]) -> Vec<&'a Cue> {
        if at_reset && !running {
            // リセットしたところ。動かした瞬間の時刻の合図も鳴るように、1 ミリ秒前にしておく
            self.last = Some(ms - 1);
            return Vec::new();
        }
        let from = match self.last {
            None => ms, // 見張り始めた直後は、過ぎた合図を鳴らさない
            Some(l) if ms < l => {
                // 見ていない間にリセットして動かし直した
                if running { start_ms - 1 } else { ms }
            }
            Some(l) => l,
        };
        self.last = Some(ms);
        cues.iter().filter(|c| c.at_ms > from && c.at_ms <= ms && ms - c.at_ms <= CUE_LATE_MS).collect()
    }
}

fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

// ---------------------------------------------------------------- タイマー

struct Timer {
    base_ms: i64, // 止めた時点の経過時間。カウントダウン中はマイナス
    running_since: Option<Instant>,
    at_reset: bool, // リセットしてからまだ動かしていない
    episode: u32,   // 話数
}

const MAX_EPISODE: u32 = 9999;

impl Timer {
    fn elapsed(&self) -> i64 {
        self.base_ms + self.running_since.map(|s| s.elapsed().as_millis() as i64).unwrap_or(0)
    }
    fn start(&mut self) {
        if self.running_since.is_none() {
            self.running_since = Some(Instant::now());
            self.at_reset = false;
        }
    }
    fn pause(&mut self) {
        if self.running_since.is_some() {
            self.base_ms = self.elapsed();
            self.running_since = None;
        }
    }
    fn reset(&mut self, countdown_sec: u32) {
        self.base_ms = -(countdown_sec as i64) * 1000;
        self.running_since = None;
        self.at_reset = true;
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct SavedState {
    elapsed_ms: i64,
    at_reset: bool,
    episode: u32,
}

impl Default for SavedState {
    fn default() -> Self {
        SavedState { elapsed_ms: 0, at_reset: true, episode: 1 }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    elapsed_ms: i64,
    running: bool,
    at_reset: bool,
    episode: u32,
    rev: u64,
}

struct Shared {
    data_dir: PathBuf,
    timer: Mutex<Timer>,
    settings: Mutex<Settings>,
    rev: AtomicU64,
    server_error: Mutex<Option<String>>,
    server_port: Mutex<u16>,
    hotkey_errors: Mutex<Vec<String>>,
    hotkeys: Mutex<Vec<(Shortcut, &'static str)>>,
    hold_gen: AtomicU64, // ホットキーでのリセット長押しを見分ける番号
    holding: Mutex<bool>,
    test_sound: Mutex<(u64, String, u32)>, // 「OBS で鳴らす」の番号・音源・音量
    last_obs_poll: Mutex<Option<Instant>>, // OBS の表示用ページ (見本を除く) が最後に来た時刻
    obs_agent: Mutex<String>,              // そのページを開いているもの ("OBS 32.1.2" など)
    obs_link: Mutex<Option<bool>>,         // 表示用ページとつながっているか (起動した直後は None)
    save_gate: Mutex<()>,                  // 保存を 1 つずつにする
    pcm: Mutex<HashMap<String, Arc<Vec<i16>>>>, // このアプリから鳴らす音 (音源の名前 → 48kHz・2ch・16bit)
    hidden: bool,                          // 自動の確認用に窓を出さない (確認用のビルドだけ)
    notices: Mutex<Vec<String>>,           // 起動のときに知らせること (読めなかったファイルなど)
    write_ok: WriteOk,                     // 書いてよいファイル (読めなかったファイルを脇に置けなかったら書かない)
}

impl Shared {
    fn snapshot(&self) -> Snapshot {
        let t = lk(&self.timer);
        Snapshot {
            elapsed_ms: t.elapsed(),
            running: t.running_since.is_some(),
            at_reset: t.at_reset,
            episode: t.episode,
            rev: self.rev.load(Ordering::SeqCst),
        }
    }

    fn save_state(&self) {
        if !self.write_ok.state {
            return;
        }
        // 中身を取るのも鍵の中で行う (5 秒ごとの保存が、後から来たリセットを古い時間で上書きしないように)
        let _gate = lk(&self.save_gate);
        let t = lk(&self.timer);
        let s = SavedState { elapsed_ms: t.elapsed(), at_reset: t.at_reset, episode: t.episode };
        drop(t);
        if let Err(e) = write_json(&self.data_dir.join("state.json"), &s) {
            warn(&e);
        }
    }

    fn save_settings(&self) -> Result<(), String> {
        let _gate = lk(&self.save_gate);
        let s = lk(&self.settings).clone();
        save_settings_files(&self.data_dir, &s, &self.write_ok).inspect_err(|e| warn(e))
    }
}

// ---------------------------------------------------------------- 保存 (data\settings.ini・sounds.json・state.json)
// 設定は settings.ini、一覧 (音のスロットとカウント) は sounds.json、タイマーの状態は state.json。
// 読めないファイルは上書きしない: 名前を変えて脇に置き (.broken-日時)、既定の値で始めて、画面で知らせる。

#[derive(Clone, Copy)]
struct WriteOk {
    settings: bool,
    sounds: bool,
    state: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SoundsFile {
    sound_slots: Vec<SoundSlot>,
    count_sound: CountSound,
}

/// 一時ファイルに書き、ディスクに届いたのを待ってから置き換える (途中で止まっても壊れたファイルを残さない)
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let tmp = path.with_file_name(format!("{name}.{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{name} を書けませんでした: {e}"));
    }
    replace_file(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{name} を置き換えられませんでした: {e}")
    })
}

/// 置き換える。ウイルス対策ソフトなどが一瞬つかんでいることがあるので、間をあけて 4 回まで試す
fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    for wait in [20, 60, 120] {
        if std::fs::rename(tmp, path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(wait));
    }
    std::fs::rename(tmp, path)
}

// ---------------------------------------------------------------- 一時ファイル (data\tmp)

const TMP_KEEP: Duration = Duration::from_secs(3600);

/// このアプリと WebView2 の一時ファイルを data\tmp に向ける (Windows の一時フォルダに残さないため)。
/// ほかのスレッドが動き出す前に呼ぶ
fn use_own_tmp(data_dir: &Path) {
    let tmp = data_dir.join("tmp");
    match std::fs::create_dir_all(&tmp) {
        Ok(()) => {
            std::env::set_var("TEMP", &tmp);
            std::env::set_var("TMP", &tmp);
        }
        Err(e) => warn(&format!("data\\tmp を作れないので、Windows の一時フォルダを使う: {e}")),
    }
}

/// data\tmp の古い残りを消す。消した数を返す
fn purge_tmp(tmp: &Path, keep: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(tmp) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > keep);
        if !old {
            continue;
        }
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let done = if is_dir { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        if done.is_ok() {
            n += 1;
        }
    }
    n
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    write_atomic(path, text.as_bytes())
}

enum Loaded {
    Missing,
    Text(String),
    Broken(String),
}

/// ファイルを読む。「無い」と「あるのに読めない」を分ける。メモ帳などで付く BOM は外す
fn read_text(path: &Path) -> Loaded {
    match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(t) => Loaded::Text(t.trim_start_matches('\u{feff}').to_string()),
            Err(_) => Loaded::Broken("文字コードが UTF-8 ではありません".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Loaded::Missing,
        Err(e) => Loaded::Broken(e.to_string()),
    }
}

/// 読めなかったファイルを「名前.broken-日時」に変えて残す。変えられなければ false (そのファイルには書かない)
fn set_aside(path: &Path) -> Result<String, String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let new = format!("{name}.broken-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    std::fs::rename(path, path.with_file_name(&new)).map(|_| new).map_err(|e| e.to_string())
}

fn ini_escape(v: &str) -> String {
    // 前後の空白・先頭の " ・改行・\ を含むときだけ "…" で囲む
    if v == v.trim() && !v.starts_with('"') && !v.contains(['\n', '\r', '\\']) {
        return v.to_string();
    }
    let mut s = String::from('"');
    for c in v.chars() {
        match c {
            '\\' => s.push_str("\\\\"),
            '"' => s.push_str("\\\""),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            _ => s.push(c),
        }
    }
    s.push('"');
    s
}

fn ini_unescape(v: &str) -> Result<String, String> {
    let v = v.trim();
    if !(v.len() >= 2 && v.starts_with('"') && v.ends_with('"')) {
        return Ok(v.to_string());
    }
    let mut out = String::new();
    let mut it = v[1..v.len() - 1].chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            other => return Err(format!("読めない書き方 \\{}", other.map(String::from).unwrap_or_default())),
        }
    }
    Ok(out)
}

fn ini_scalar(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(ini_escape(s)),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 設定を settings.ini の文にする。[App] に全体の設定、[Display] に OBS での見た目
fn settings_to_ini(s: &Settings) -> String {
    let v = serde_json::to_value(s).unwrap_or_default();
    let mut app = String::new();
    let mut display = String::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if k == "display" {
                for (dk, dv) in val.as_object().into_iter().flatten() {
                    if let Some(x) = ini_scalar(dv) {
                        display.push_str(&format!("{dk}={x}\n"));
                    }
                }
            } else if let Some(x) = ini_scalar(val) {
                app.push_str(&format!("{k}={x}\n"));
            }
        }
    }
    format!("; 同時視聴タイマーの設定 (アプリが書き換えます)\n[App]\n{app}\n[Display]\n{display}")
}

/// settings.ini を読む。知らない区分・項目は飛ばす (新しい版で書かれたものなど)。
/// 知っている項目の値が読めなければ、ファイル全体を「読めない」として扱う
fn settings_from_ini(text: &str) -> Result<Settings, String> {
    use serde_json::Value;
    let mut obj = serde_json::to_value(Settings::default()).map_err(|e| e.to_string())?;
    let mut section = String::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            section = rest.strip_suffix(']').ok_or(format!("{} 行目: 区分の ] がありません", i + 1))?.trim().to_string();
            continue;
        }
        let (k, v) = line.split_once('=').ok_or(format!("{} 行目: = がありません", i + 1))?;
        let k = k.trim();
        let target = match section.as_str() {
            "App" => obj.as_object_mut(),
            "Display" => obj.get_mut("display").and_then(|d| d.as_object_mut()),
            _ => None,
        };
        let Some(target) = target else { continue };
        let Some(def) = target.get(k) else { continue };
        let bad = || format!("{} 行目: {k} の値「{}」を読めません", i + 1, v.trim());
        let parsed = match def {
            Value::Bool(_) => match v.trim() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(bad()),
            },
            Value::Number(n) if n.is_u64() => Value::from(v.trim().parse::<u64>().map_err(|_| bad())?),
            Value::Number(_) => Value::from(v.trim().parse::<i64>().map_err(|_| bad())?),
            Value::String(_) => Value::String(ini_unescape(v).map_err(|e| format!("{} 行目: {e}", i + 1))?),
            _ => continue,
        };
        target.insert(k.to_string(), parsed);
    }
    serde_json::from_value(obj).map_err(|e| e.to_string())
}

fn to_camel(s: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in s.chars() {
        if c == '_' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn camel_keys(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (to_camel(&k), camel_keys(v))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().map(camel_keys).collect()),
        x => x,
    }
}

fn to_snake(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn snake_keys(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (to_snake(&k), snake_keys(v))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().map(snake_keys).collect()),
        x => x,
    }
}

/// 1.2.0 までの settings.json (項目名は snake_case) を読む
fn settings_from_old_json(text: &str) -> Result<Settings, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    serde_json::from_value(camel_keys(v)).map_err(|e| e.to_string())
}

fn save_settings_files(dir: &Path, s: &Settings, ok: &WriteOk) -> Result<(), String> {
    if ok.settings {
        write_atomic(&dir.join("settings.ini"), settings_to_ini(s).as_bytes())?;
    }
    if ok.sounds {
        write_json(&dir.join("sounds.json"), &SoundsFile { sound_slots: s.sound_slots.clone(), count_sound: s.count_sound.clone() })?;
    }
    if !ok.settings || !ok.sounds {
        return Err("読めなかった設定ファイルを脇に置けなかったので、そのファイルには保存していません".into());
    }
    Ok(())
}

struct Startup {
    settings: Settings,
    saved: Option<SavedState>,
    notices: Vec<String>,
    write_ok: WriteOk,
    need_write: bool, // 起動のときに設定を書く (初めて・移した・読めなかった)
    defaulted: bool,  // 設定を読めず、既定の値で始める (初めて・読めなかった)
}

/// 起動のときに設定と状態を読む
fn load_all(dir: &Path) -> Startup {
    let mut st = Startup {
        settings: Settings::default(),
        saved: None,
        notices: Vec::new(),
        write_ok: WriteOk { settings: true, sounds: true, state: true },
        need_write: true,
        defaulted: true,
    };
    // 読めなかったファイルを脇に置き、知らせる。置けなければ、そのファイルには書かない
    let broken = |path: &Path, why: &str, flag: &mut bool, notices: &mut Vec<String>| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        warn(&format!("{name} を読めない: {why}"));
        match set_aside(path) {
            Ok(new) => notices.push(format!("{name} を読めなかったので {new} に名前を変えて残し、既定の値で始めました({why})")),
            Err(e) => {
                *flag = false;
                notices.push(format!("{name} を読めず、名前も変えられませんでした({why} / {e})。上書きしないよう、このファイルには保存しません"));
            }
        }
    };
    let ini_path = dir.join("settings.ini");
    let mut migrated = false;
    match read_text(&ini_path) {
        Loaded::Text(t) => match settings_from_ini(&t) {
            Ok(s) => {
                st.settings = s;
                st.need_write = false;
                st.defaulted = false;
            }
            Err(e) => broken(&ini_path, &e, &mut st.write_ok.settings, &mut st.notices),
        },
        Loaded::Broken(e) => broken(&ini_path, &e, &mut st.write_ok.settings, &mut st.notices),
        Loaded::Missing => {
            // 1.2.0 までの settings.json から移す。settings.json は消さずに残す (前の版に戻せるように)
            match read_text(&dir.join("settings.json")) {
                Loaded::Text(t) => match settings_from_old_json(&t) {
                    Ok(s) => {
                        log("settings.json の設定を settings.ini と sounds.json に移す (settings.json は残す)");
                        st.settings = s;
                        migrated = true;
                        st.defaulted = false;
                    }
                    Err(e) => {
                        warn(&format!("settings.json を読めない: {e}"));
                        st.notices.push(format!("settings.json を読めなかったので、既定の値で始めました({e})。settings.json はそのまま残しています"));
                    }
                },
                Loaded::Broken(e) => {
                    warn(&format!("settings.json を読めない: {e}"));
                    st.notices.push(format!("settings.json を読めなかったので、既定の値で始めました({e})。settings.json はそのまま残しています"));
                }
                Loaded::Missing => {}
            }
        }
    }
    if !migrated {
        let path = dir.join("sounds.json");
        match read_text(&path) {
            Loaded::Text(t) => match serde_json::from_str::<SoundsFile>(&t) {
                Ok(f) => {
                    st.settings.sound_slots = f.sound_slots;
                    st.settings.count_sound = f.count_sound;
                }
                Err(e) => {
                    broken(&path, &e.to_string(), &mut st.write_ok.sounds, &mut st.notices);
                    st.need_write = true;
                }
            },
            Loaded::Broken(e) => {
                broken(&path, &e, &mut st.write_ok.sounds, &mut st.notices);
                st.need_write = true;
            }
            Loaded::Missing => {}
        }
    }
    st.settings.sanitize();
    let path = dir.join("state.json");
    match read_text(&path) {
        Loaded::Text(t) => match serde_json::from_str::<SavedState>(&t) {
            Ok(s) => st.saved = Some(s),
            Err(e) => broken(&path, &e.to_string(), &mut st.write_ok.state, &mut st.notices),
        },
        Loaded::Broken(e) => broken(&path, &e, &mut st.write_ok.state, &mut st.notices),
        Loaded::Missing => {}
    }
    st
}

fn do_action(app: &AppHandle, action: &str) {
    let shared = app.state::<Arc<Shared>>();
    {
        let (countdown, episode_on) = {
            let s = lk(&shared.settings);
            (s.countdown_sec, s.episode_enabled)
        };
        let mut t = lk(&shared.timer);
        match action {
            "reset" => {
                // 一度でも動かしてからのリセットなら、話数を 1 つ進める(続けてリセットしても進まない)
                if episode_on && !t.at_reset {
                    t.episode = (t.episode + 1).min(MAX_EPISODE);
                }
                t.reset(countdown)
            }
            "ep_up" => t.episode = (t.episode + 1).min(MAX_EPISODE),
            "ep_down" => t.episode = t.episode.saturating_sub(1),
            "toggle" => {
                if t.running_since.is_some() {
                    t.pause()
                } else {
                    t.start()
                }
            }
            "start" => t.start(),
            "pause" => t.pause(),
            _ => return,
        }
    }
    shared.rev.fetch_add(1, Ordering::SeqCst);
    let snap = shared.snapshot();
    // ディスクに書き終わるのを待たせないよう、先に画面に知らせる
    let _ = app.emit("timer", &snap);
    shared.save_state();
    log(&format!(
        "操作 {action} → 経過={}ms 動作中={} 話数={}",
        snap.elapsed_ms, snap.running, snap.episode
    ));
}

// ---------------------------------------------------------------- ホットキー

fn register_hotkeys(app: &AppHandle) {
    let shared = app.state::<Arc<Shared>>();
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let s = lk(&shared.settings).clone();
    let mut list = Vec::new();
    let mut errors = Vec::new();
    for (text, action, label) in [
        (&s.hk_toggle, "toggle", "開始/一時停止"),
        (&s.hk_start, "start", "開始"),
        (&s.hk_pause, "pause", "一時停止"),
        (&s.hk_reset, "reset", "リセット"),
        (&s.hk_ep_up, "ep_up", "話数 +1"),
        (&s.hk_ep_down, "ep_down", "話数 -1"),
    ] {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let sc: Shortcut = match text.parse() {
            Ok(sc) => sc,
            Err(_) => {
                errors.push(format!("{label}: 「{text}」はキーとして読めません"));
                continue;
            }
        };
        if list.iter().any(|(o, _): &(Shortcut, &str)| *o == sc) {
            errors.push(format!("{label}: 「{text}」はほかの操作と同じキーです"));
            continue;
        }
        match gs.register(sc) {
            Ok(_) => list.push((sc, action)),
            Err(e) => errors.push(format!("{label}: 「{text}」を登録できません(ほかのアプリが使っている可能性があります): {e}")),
        }
    }
    log(&format!("ホットキー登録 {}件 失敗={:?}", list.len(), errors));
    *lk(&shared.hotkeys) = list;
    *lk(&shared.hotkey_errors) = errors;
}

fn on_hotkey(app: &AppHandle, sc: &Shortcut, state: ShortcutState) {
    let shared = app.state::<Arc<Shared>>().inner().clone();
    let action = match lk(&shared.hotkeys).iter().find(|(s, _)| s == sc) {
        Some((_, a)) => *a,
        None => return,
    };
    let hold = lk(&shared.settings).reset_hold;
    log(&format!("ホットキー {action} {:?}", state));
    match (action, state) {
        ("reset", ShortcutState::Pressed) if hold => {
            let gen = shared.hold_gen.fetch_add(1, Ordering::SeqCst) + 1;
            *lk(&shared.holding) = true;
            let _ = app.emit("hotkey-hold", true);
            let app2 = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(HOLD_MS));
                let still = *lk(&shared.holding) && shared.hold_gen.load(Ordering::SeqCst) == gen;
                if still {
                    *lk(&shared.holding) = false;
                    let _ = app2.emit("hotkey-hold", false);
                    do_action(&app2, "reset");
                }
            });
        }
        ("reset", ShortcutState::Released) if hold => {
            *lk(&shared.holding) = false;
            let _ = app.emit("hotkey-hold", false);
        }
        (a, ShortcutState::Pressed) => do_action(app, a),
        _ => {}
    }
}

// ---------------------------------------------------------------- 表示用ページのサーバー (127.0.0.1 のみ)

fn start_server(shared: Arc<Shared>, port: u16) {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            *lk(&shared.server_port) = port;
            log(&format!("表示用ページ 127.0.0.1:{port} で待ち受け開始"));
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let sh = shared.clone();
                    std::thread::spawn(move || handle_conn(stream, sh));
                }
            });
        }
        Err(e) => {
            log(&format!("表示用ページ ポート {port} を開けない: {e}"));
            *lk(&shared.server_error) = Some(format!(
                "ポート {port} を開けませんでした({e})。設定でほかの番号にして、アプリを開き直してください。"
            ));
        }
    }
}

/// 要求の頭から、その名前の行の中身を取り出す
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
}

/// 宛先の名前がこの PC を指すときだけ受け付ける
/// (よそのサイトが、自分の名前を 127.0.0.1 に向けて中身を読むのを防ぐ)
fn host_allowed(head: &str) -> bool {
    let Some(h) = header(head, "host") else { return false };
    let name = match h.rsplit_once(':') {
        Some((n, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => n,
        Some(_) => return false,
        None => h,
    };
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

/// 表示用ページを開いているもの。OBS なら版まで (ログ用なので、数字と点だけを通す)
fn client_name(head: &str) -> String {
    match header(head, "user-agent").and_then(|u| u.split_once("OBS/")) {
        Some((_, rest)) => format!("OBS {}", rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').take(20).collect::<String>()),
        None => "OBS ではないブラウザ".into(),
    }
}

fn handle_conn(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let not_found = || ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec());

    let (status, ctype, body): (&str, &str, Vec<u8>) = if !host_allowed(&head) {
        ("403 Forbidden", "text/plain; charset=utf-8", b"forbidden".to_vec())
    } else if method != "GET" {
        ("405 Method Not Allowed", "text/plain; charset=utf-8", b"GET only".to_vec())
    } else if let Some(enc) = path.strip_prefix("/sound/") {
        // data\sounds に実際にある名前と完全に一致したものだけ返す (要求の文字をそのままパスにつながない)
        match percent_decode(enc) {
            Some(name) if list_sound_files(&shared.data_dir).contains(&name) => {
                match std::fs::read(shared.data_dir.join("sounds").join(&name)) {
                    Ok(bytes) => ("200 OK", sound_ctype(&name), bytes),
                    Err(e) => {
                        log(&format!("音源を読めない {name}: {e}"));
                        not_found()
                    }
                }
            }
            _ => not_found(),
        }
    } else {
        match path {
            "/" | "/overlay" => ("200 OK", "text/html; charset=utf-8", OVERLAY_HTML.as_bytes().to_vec()),
            "/state" => {
                // 設定の窓の見本 (?preview=1) は、OBS がつながっているかの判定に数えない
                if !query.split('&').any(|q| q == "preview=1") {
                    *lk(&shared.last_obs_poll) = Some(Instant::now());
                    *lk(&shared.obs_agent) = client_name(&head);
                }
                let snap = shared.snapshot();
                let s = lk(&shared.settings).clone();
                let test = lk(&shared.test_sound).clone();
                // /state は画面から呼ぶ命令ではなく、OBS が読み込み済みの前の版のページも読むので、
                // 項目名は 1.2.0 と同じ snake_case のままにする (足すだけで、名前は変えない)
                let body = json!({
                    "version": VERSION,
                    "elapsed_ms": snap.elapsed_ms,
                    "running": snap.running,
                    "goal_ms": s.goal_sec as i64 * 1000,
                    "episode": snap.episode,
                    "episode_enabled": s.episode_enabled,
                    "display": snake_keys(serde_json::to_value(&s.display).unwrap_or_default()),
                    "sounds": obs_cues(&s),
                    "test": { "seq": test.0, "file": test.1, "volume": test.2 },
                })
                .to_string();
                ("200 OK", "application/json; charset=utf-8", body.into_bytes())
            }
            _ => not_found(),
        }
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

// ---------------------------------------------------------------- 画面から呼ぶ命令

// 命令は、その働きに要る窓からだけ呼べるようにする (新しい命令は、既定ではメインの窓だけ)
const MAIN: &[&str] = &["main"];
const SETTINGS: &[&str] = &["settings"];
const BOTH: &[&str] = &["main", "settings"];

fn allow(label: &str, allowed: &[&str]) -> Result<(), String> {
    if allowed.contains(&label) {
        Ok(())
    } else {
        warn(&format!("窓 [{label}] から使えない命令が呼ばれた"));
        Err(format!("この窓 ({label}) からは使えない命令です"))
    }
}

#[tauri::command]
fn get_all(window: tauri::Window, shared: State<'_, Arc<Shared>>) -> Result<serde_json::Value, String> {
    allow(window.label(), BOTH)?;
    Ok(json!({
        "settings": lk(&shared.settings).clone(),
        "snapshot": shared.snapshot(),
        "port": *lk(&shared.server_port),
        "serverError": lk(&shared.server_error).clone(),
        "hotkeyErrors": lk(&shared.hotkey_errors).clone(),
        "notices": lk(&shared.notices).clone(),
        "obsLink": *lk(&shared.obs_link),
        "version": VERSION,
    }))
}

#[tauri::command]
fn timer_action(window: tauri::Window, app: AppHandle, action: String) -> Result<(), String> {
    allow(window.label(), MAIN)?;
    log(&format!("ボタン {action}"));
    do_action(&app, &action);
    Ok(())
}

/// 画面(JavaScript)で起きたエラーをログに残す
#[tauri::command]
fn log_js(window: tauri::Window, message: String) -> Result<(), String> {
    allow(window.label(), BOTH)?;
    let message: String = message.chars().take(2000).collect();
    log_at("ERROR", &format!("画面のエラー [{}] {message}", window.label()));
    Ok(())
}

/// 設定の窓から話数を直接決める
#[tauri::command]
fn set_episode(window: tauri::Window, app: AppHandle, episode: u32) -> Result<(), String> {
    allow(window.label(), SETTINGS)?;
    log(&format!("話数を {episode} に設定"));
    let shared = app.state::<Arc<Shared>>().inner().clone();
    lk(&shared.timer).episode = episode.min(MAX_EPISODE);
    shared.rev.fetch_add(1, Ordering::SeqCst);
    shared.save_state();
    let _ = app.emit("timer", shared.snapshot());
    Ok(())
}

#[tauri::command]
fn save_settings(window: tauri::Window, app: AppHandle, mut settings: Settings) -> Result<serde_json::Value, String> {
    allow(window.label(), SETTINGS)?;
    settings.sanitize();
    let shared = app.state::<Arc<Shared>>().inner().clone();
    let old = lk(&shared.settings).clone();
    *lk(&shared.settings) = settings.clone();
    let save_error = shared.save_settings().err();
    log("設定を保存");
    if old.theme != settings.theme {
        for w in app.webview_windows().values() {
            let _ = w.set_theme(window_theme(&settings.theme));
        }
    }

    // リセットしたまま動かしていなければ、新しいカウントダウンの長さに合わせる
    if old.countdown_sec != settings.countdown_sec {
        let mut t = lk(&shared.timer);
        if t.at_reset && t.running_since.is_none() {
            t.reset(settings.countdown_sec);
        }
    }
    let keys = |s: &Settings| [s.hk_toggle.clone(), s.hk_start.clone(), s.hk_pause.clone(), s.hk_reset.clone(), s.hk_ep_up.clone(), s.hk_ep_down.clone()];
    let hotkeys_changed = keys(&old) != keys(&settings);
    if hotkeys_changed {
        register_hotkeys(&app);
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_always_on_top(settings.always_on_top);
    }
    shared.rev.fetch_add(1, Ordering::SeqCst);
    shared.save_state();
    let _ = app.emit("settings", &settings);
    let _ = app.emit("timer", shared.snapshot());
    Ok(json!({
        "settings": settings,
        "hotkeyErrors": lk(&shared.hotkey_errors).clone(),
        "port": *lk(&shared.server_port),
        "saveError": save_error,
    }))
}

/// data\sounds にある音源の一覧
#[tauri::command]
fn list_sounds(window: tauri::Window, shared: State<'_, Arc<Shared>>) -> Result<Vec<String>, String> {
    allow(window.label(), SETTINGS)?;
    Ok(list_sound_files(&shared.data_dir))
}

/// 選んだ音源を data\sounds にコピーして、その名前を返す。
/// 中身は画面から生のバイト列で受け取り、元の名前は x-file-name (URL エンコード) で受け取る
#[tauri::command]
fn import_sound(window: tauri::Window, shared: State<'_, Arc<Shared>>, request: tauri::ipc::Request<'_>) -> Result<String, String> {
    allow(window.label(), SETTINGS)?;
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("音源の中身を受け取れませんでした".into());
    };
    let original = request
        .headers()
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .and_then(percent_decode)
        .ok_or("音源の名前を受け取れませんでした")?;
    store_sound(&shared.data_dir, &original, bytes)
}

/// 音源を data\sounds に置く。同じ名前で中身の違うものがあれば「名前 (2)」のように別の名前にする
fn store_sound(data_dir: &std::path::Path, original: &str, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("空のファイルです".into());
    }
    if bytes.len() > MAX_SOUND_BYTES {
        return Err(format!("{} MB より大きい音源は使えません", MAX_SOUND_BYTES / 1024 / 1024));
    }
    let name = clean_sound_name(original)
        .ok_or_else(|| format!("使える音源の形は {} です", SOUND_EXTS.join("・")))?;
    let dir = data_dir.join("sounds");
    std::fs::create_dir_all(&dir).map_err(|e| format!("data\\sounds を作れませんでした: {e}"))?;
    let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
    for n in 1..1000 {
        let cand = if n == 1 { name.clone() } else { format!("{stem} ({n}).{ext}") };
        let path = dir.join(&cand);
        match std::fs::read(&path) {
            // 同じ中身がもうあれば、それを使う
            Ok(existing) if existing == bytes => {
                log(&format!("音源の追加 {original} → 既にある {cand}"));
                return Ok(cand);
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(&path, bytes)?;
                log(&format!("音源の追加 {original} → {cand} ({} バイト)", bytes.len()));
                return Ok(cand);
            }
            // 「ある」のに読めないものは上書きしない
            Err(_) => continue,
        }
    }
    Err("同じ名前の音源が多すぎます".into())
}

/// 取り込んだ音源を data\sounds から消す。
/// 使っていたスロットとカウントは「音源なし」にして保存してから、ファイルを消す
#[tauri::command]
fn delete_sound(window: tauri::Window, app: AppHandle, file: String) -> Result<serde_json::Value, String> {
    allow(window.label(), SETTINGS)?;
    let shared = app.state::<Arc<Shared>>().inner().clone();
    if !is_valid_sound_name(&file) || !list_sound_files(&shared.data_dir).contains(&file) {
        return Err("音源が data\\sounds に見つかりません".into());
    }
    let (settings, cleared) = {
        let mut s = lk(&shared.settings);
        let n = forget_sound(&mut s, &file);
        (s.clone(), n)
    };
    if cleared > 0 {
        shared.save_settings().map_err(|e| format!("設定を保存できなかったので、消すのをやめました: {e}"))?;
        shared.rev.fetch_add(1, Ordering::SeqCst);
        let _ = app.emit("settings", &settings);
    }
    remove_sound_file(&shared.data_dir, &file)?;
    lk(&shared.pcm).remove(&file); // 同じ名前で別の音源を入れたときに、前の音が鳴らないように
    log(&format!("音源の削除 {file} (使っていた {cleared} か所を音源なしにした)"));
    Ok(json!({
        "settings": settings,
        "sounds": list_sound_files(&shared.data_dir),
        "cleared": cleared,
    }))
}

/// スロットとカウントから、その音源を外す。外した数を返す
fn forget_sound(s: &mut Settings, file: &str) -> usize {
    let mut n = 0;
    for f in s.sound_slots.iter_mut().map(|x| &mut x.file).chain(s.count_sound.files.iter_mut()) {
        if f == file {
            f.clear();
            n += 1;
        }
    }
    n
}

fn remove_sound_file(data_dir: &std::path::Path, file: &str) -> Result<(), String> {
    if !is_valid_sound_name(file) {
        return Err("音源の名前が正しくありません".into());
    }
    std::fs::remove_file(data_dir.join("sounds").join(file)).map_err(|e| format!("音源を消せませんでした: {e}"))
}

/// PC に入っているフォントの一覧 (設定の窓のフォントのプルダウン)。
/// name は CSS に書く英語の名前、label は日本語の名前があればそれ (無ければ name)
#[derive(Serialize, Clone, PartialEq, Debug)]
struct FontName {
    name: String,
    label: String,
}

#[tauri::command]
fn list_fonts(window: tauri::Window) -> Result<Vec<FontName>, String> {
    allow(window.label(), SETTINGS)?;
    let fonts = system_fonts()?;
    log(&format!("フォントの一覧 {} 件", fonts.len()));
    Ok(fonts)
}

#[cfg(windows)]
fn system_fonts() -> Result<Vec<FontName>, String> {
    use windows::core::{BOOL, HSTRING};
    use windows::Win32::Graphics::DirectWrite::{DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteLocalizedStrings, DWRITE_FACTORY_TYPE_SHARED};

    // 決めた言語の名前を取る。その言語が無ければ None
    fn name_in(names: &IDWriteLocalizedStrings, locale: &str) -> Option<String> {
        let (mut index, mut exists) = (0u32, BOOL(0));
        // SAFETY: names は有効な COM の参照で、index と exists は書き込める場所を指す
        unsafe { names.FindLocaleName(&HSTRING::from(locale), &mut index, &mut exists) }.ok()?;
        if !exists.as_bool() {
            return None;
        }
        // SAFETY: index は FindLocaleName が返した有効な番号。buf は長さ + 終端の分ある
        let len = unsafe { names.GetStringLength(index) }.ok()? as usize;
        let mut buf = vec![0u16; len + 1];
        unsafe { names.GetString(index, &mut buf) }.ok()?;
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    let err = |e: windows::core::Error| format!("フォントの一覧を読めませんでした: {e}");
    // SAFETY: DirectWrite の公開の API を、決められた引数で呼ぶだけ
    let collection = unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(err)?;
        let mut c: Option<IDWriteFontCollection> = None;
        factory.GetSystemFontCollection(&mut c, false).map_err(err)?;
        c.ok_or("フォントの一覧を読めませんでした")?
    };
    let mut out = Vec::new();
    // SAFETY: 数と番号は collection 自身が返したもの
    for i in 0..unsafe { collection.GetFontFamilyCount() } {
        let Ok(names) = (unsafe { collection.GetFontFamily(i).and_then(|f| f.GetFamilyNames()) }) else { continue };
        let first = || {
            let len = unsafe { names.GetStringLength(0) }.ok()? as usize;
            let mut buf = vec![0u16; len + 1];
            unsafe { names.GetString(0, &mut buf) }.ok()?;
            Some(String::from_utf16_lossy(&buf[..len]))
        };
        let Some(name) = name_in(&names, "en-us").or_else(first) else { continue };
        let label = name_in(&names, "ja-jp").unwrap_or_else(|| name.clone());
        out.push(FontName { name, label });
    }
    Ok(clean_font_list(out))
}

#[cfg(not(windows))]
fn system_fonts() -> Result<Vec<FontName>, String> {
    Err("フォントの一覧は Windows でだけ読めます".into())
}

/// 縦書き用 (@ で始まる) と、CSS に書けない名前を外し、日本語の名前の順に並べて重なりを消す
fn clean_font_list(mut v: Vec<FontName>) -> Vec<FontName> {
    v.retain(|f| !f.name.is_empty() && !f.name.starts_with('@') && !f.name.chars().any(|c| matches!(c, ';' | '{' | '}' | '<' | '>' | '"')));
    v.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()).then(a.name.cmp(&b.name)));
    v.dedup_by(|a, b| a.name == b.name);
    v
}

/// 試し鳴らし。output が "app" ならタイマーの窓から鳴らす。
/// "obs" なら OBS の表示用ページに、次の問い合わせで鳴らしてもらう。
/// 鳴らす相手がいれば true (OBS は、表示用ページが 2 秒以内に来ていれば)
#[tauri::command]
fn test_sound(window: tauri::Window, shared: State<'_, Arc<Shared>>, output: String, file: String, volume: u32) -> Result<bool, String> {
    allow(window.label(), SETTINGS)?;
    if !list_sound_files(&shared.data_dir).contains(&file) {
        return Err("音源が data\\sounds に見つかりません".into());
    }
    let volume = volume.min(100);
    if output == "app" {
        log(&format!("このアプリで試しに鳴らす {file} 音量={volume}"));
        play_in_app(window.app_handle(), "test", &file, volume);
        return Ok(true);
    }
    {
        let mut t = lk(&shared.test_sound);
        *t = (t.0 + 1, file.clone(), volume);
    }
    let connected = lk(&shared.last_obs_poll).map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false);
    log(&format!("OBS で試しに鳴らす {file} 音量={volume} つながっている={connected}"));
    Ok(connected)
}

// ---- このアプリから鳴らす音
// 音源を読み解くのは画面 (WebView) に任せ、48kHz・2ch・16bit にしたものを受け取って、このプロセスから鳴らす。
// 画面の中で鳴らすと音は msedgewebview2.exe の側から出るので、
// OBS の「アプリケーション音声キャプチャ」で WatchTimer.exe を選んでも取れない (2027-01-02 に測って確かめた)

const PCM_RATE: u32 = 48000;
const MAX_PCM_SAMPLES: usize = PCM_RATE as usize * 2 * 600; // 10 分
const MAX_PLAYING: usize = 16; // 同時に鳴らす数

/// 鳴らす。まだ受け取っていない音源なら、画面に読み解いてもらってから鳴らす (play_loaded で戻ってくる)
fn play_in_app(app: &AppHandle, key: &str, file: &str, volume: u32) {
    let pcm = lk(&app.state::<Arc<Shared>>().pcm).get(file).cloned();
    let Some(pcm) = pcm else {
        let _ = app.emit_to("main", "play-sound", json!({ "key": key, "file": file, "volume": volume }));
        return;
    };
    let (app, key, file) = (app.clone(), key.to_string(), file.to_string());
    std::thread::spawn(move || {
        static PLAYING: AtomicU64 = AtomicU64::new(0);
        let started = |error: Option<&str>| {
            let _ = app.emit_to("main", "sound-result", json!({ "key": key, "file": file, "volume": volume, "error": error }));
        };
        let r = if PLAYING.fetch_add(1, Ordering::SeqCst) >= MAX_PLAYING as u64 {
            Err("一度に鳴らす音が多すぎます".to_string())
        } else {
            play_pcm(&scale_pcm(&pcm, volume), || started(None))
        };
        PLAYING.fetch_sub(1, Ordering::SeqCst);
        if let Err(e) = r {
            warn(&format!("音源 {file} を鳴らせない: {e}"));
            started(Some(&e));
        }
    });
}

fn scale_pcm(pcm: &[i16], volume: u32) -> Vec<i16> {
    let v = volume.min(100) as i32;
    pcm.iter().map(|x| (*x as i32 * v / 100) as i16).collect()
}

/// いつもの再生先で鳴らし、鳴り終わるまで待つ。鳴り始めたら started を呼ぶ
#[cfg(windows)]
fn play_pcm(pcm: &[i16], started: impl FnOnce()) -> Result<(), String> {
    use windows::core::PSTR;
    use windows::Win32::Media::Audio::{
        waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite, CALLBACK_NULL, HWAVEOUT, WAVEFORMATEX, WAVEHDR,
        WAVE_MAPPER, WHDR_DONE,
    };
    let fmt = WAVEFORMATEX {
        wFormatTag: 1, // PCM
        nChannels: 2,
        nSamplesPerSec: PCM_RATE,
        nAvgBytesPerSec: PCM_RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let check = |what: &str, code: u32| if code == 0 { Ok(()) } else { Err(format!("PC の再生先を使えません ({what} {code})")) };
    let size = std::mem::size_of::<WAVEHDR>() as u32;
    let mut out = HWAVEOUT::default();
    // SAFETY: 渡す先はこの関数の中だけで使い、pcm と hdr は waveOutReset・waveOutUnprepareHeader が終わるまで残る。
    // lpData は鳴らすだけなので書き換えられない
    unsafe {
        check("open", waveOutOpen(Some(&mut out), WAVE_MAPPER, &fmt, None, None, CALLBACK_NULL))?;
        let mut hdr = WAVEHDR { lpData: PSTR(pcm.as_ptr() as *mut u8), dwBufferLength: std::mem::size_of_val(pcm) as u32, ..Default::default() };
        let hdr_ptr = &raw mut hdr;
        let mut r = check("prepare", waveOutPrepareHeader(out, hdr_ptr, size));
        if r.is_ok() {
            r = check("write", waveOutWrite(out, hdr_ptr, size));
            if r.is_ok() {
                started();
                // 再生先が抜かれて終わりの印が来ないこともあるので、長さ + 2 秒で切り上げる
                let limit = Instant::now() + Duration::from_millis(pcm.len() as u64 / 2 * 1000 / PCM_RATE as u64 + 2000);
                while std::ptr::read_volatile(&raw const (*hdr_ptr).dwFlags) & WHDR_DONE == 0 && Instant::now() < limit {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            waveOutReset(out);
            waveOutUnprepareHeader(out, hdr_ptr, size);
        }
        waveOutClose(out);
        r
    }
}

#[cfg(not(windows))]
fn play_pcm(_pcm: &[i16], _started: impl FnOnce()) -> Result<(), String> {
    Err("Windows でだけ鳴らせます".into())
}

/// 画面が読み解いた音 (48kHz・2ch・16bit、リトルエンディアン) を受け取る
#[tauri::command]
fn put_sound(window: tauri::Window, shared: State<'_, Arc<Shared>>, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    allow(window.label(), MAIN)?;
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("音の中身を受け取れませんでした".into());
    };
    let file = request
        .headers()
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .and_then(percent_decode)
        .ok_or("音源の名前を受け取れませんでした")?;
    if !list_sound_files(&shared.data_dir).contains(&file) {
        return Err("音源が data\\sounds に見つかりません".into());
    }
    let pcm = pcm_from_bytes(bytes)?;
    lk(&shared.pcm).insert(file, Arc::new(pcm));
    Ok(())
}

fn pcm_from_bytes(bytes: &[u8]) -> Result<Vec<i16>, String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err("音の中身が正しくありません".into());
    }
    if bytes.len() / 2 > MAX_PCM_SAMPLES {
        return Err("10 分より長い音源は、このアプリからは鳴らせません".into());
    }
    Ok(bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect())
}

/// 受け取った音のうち、もう使わないものを捨てる。残っている名前を返す
#[tauri::command]
fn keep_sounds(window: tauri::Window, shared: State<'_, Arc<Shared>>, files: Vec<String>) -> Result<Vec<String>, String> {
    allow(window.label(), MAIN)?;
    let mut pcm = lk(&shared.pcm);
    pcm.retain(|name, _| files.contains(name));
    Ok(pcm.keys().cloned().collect())
}

/// play-sound を受けて読み解いた後に、画面から呼ぶ
#[tauri::command]
fn play_loaded(window: tauri::Window, shared: State<'_, Arc<Shared>>, key: String, file: String, volume: u32) -> Result<(), String> {
    allow(window.label(), MAIN)?;
    if !lk(&shared.pcm).contains_key(&file) {
        return Err("音の中身がありません".into());
    }
    play_in_app(window.app_handle(), &key, &file, volume);
    Ok(())
}

/// タイマーの窓が読み解く音源の中身
#[tauri::command]
fn read_sound(window: tauri::Window, shared: State<'_, Arc<Shared>>, file: String) -> Result<tauri::ipc::Response, String> {
    allow(window.label(), MAIN)?;
    // data\sounds に実際にある名前と完全に一致したものだけ返す
    if !list_sound_files(&shared.data_dir).contains(&file) {
        return Err(format!("音源 {file} が data\\sounds に見つかりません"));
    }
    std::fs::read(shared.data_dir.join("sounds").join(&file))
        .map(tauri::ipc::Response::new)
        .map_err(|e| format!("音源 {file} を読めません: {e}"))
}

/// アプリから鳴らす設定のとき、時刻を見張って合図を出す
fn watch_cues(app: AppHandle, shared: Arc<Shared>) {
    let mut watch = CueWatch::default();
    let mut rev = 0;
    let mut cues: Option<Vec<Cue>> = None; // アプリから鳴らさないときは None
    loop {
        let now = shared.rev.load(Ordering::SeqCst);
        if now != rev {
            rev = now;
            let s = lk(&shared.settings);
            cues = (s.sound_output == "app").then(|| sound_cues(&s));
        }
        let Some(list) = &cues else {
            watch = CueWatch::default();
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let (ms, start, running, at_reset) = {
            let t = lk(&shared.timer);
            (t.elapsed(), t.base_ms, t.running_since.is_some(), t.at_reset)
        };
        for c in watch.step(ms, start, running, at_reset, list) {
            play_in_app(&app, &c.key, &c.file, c.volume);
            log(&format!("音を鳴らす (このアプリ) {} {} 音量={} 遅れ={}ms", c.key, c.file, c.volume, ms - c.at_ms));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// OBS の表示用ページとつながっているかを見張り、変わったら画面とログに知らせる
fn watch_obs_link(app: AppHandle, shared: Arc<Shared>) {
    const LOST: Duration = Duration::from_secs(5);
    const MAX_LOG: u32 = 40; // ソースが隠れて間引かれると行き来することがあるので、ログを埋めないように
    let begin = Instant::now();
    let mut logged = 0;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let on = lk(&shared.last_obs_poll).is_some_and(|t| t.elapsed() < LOST);
        let before = *lk(&shared.obs_link);
        if before == Some(on) || (before.is_none() && !on && begin.elapsed() < LOST) {
            continue;
        }
        *lk(&shared.obs_link) = Some(on);
        let _ = app.emit("obs-link", on);
        if logged < MAX_LOG {
            logged += 1;
            let what = match (on, before) {
                (true, _) => format!("つながった ({})", lk(&shared.obs_agent)),
                (false, None) => "まだつながっていない".into(),
                (false, _) => "切れた".into(),
            };
            log(&format!("OBS の表示用ページ: {what}"));
        }
    }
}

/// ホットキーを録る間は、登録中のキーが横取りされないように一時的に外す
#[tauri::command]
fn suspend_hotkeys(window: tauri::Window, app: AppHandle) -> Result<(), String> {
    allow(window.label(), SETTINGS)?;
    let _ = app.global_shortcut().unregister_all();
    Ok(())
}

#[tauri::command]
fn resume_hotkeys(window: tauri::Window, app: AppHandle) -> Result<Vec<String>, String> {
    allow(window.label(), SETTINGS)?;
    register_hotkeys(&app);
    Ok(lk(&app.state::<Arc<Shared>>().hotkey_errors).clone())
}

// 窓を作る命令は async にする(同期の命令の中で窓を作ると Windows で固まる)
#[tauri::command]
async fn open_settings(window: tauri::Window, app: AppHandle) -> Result<(), String> {
    allow(window.label(), MAIN)?;
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(());
    }
    let shared = app.state::<Arc<Shared>>();
    let mut b = WebviewWindowBuilder::new(&app, "settings", WebviewUrl::App("settings.html".into()))
        .title(window_title(&app, "同時視聴タイマー - 設定"))
        .inner_size(560.0, 780.0)
        .min_inner_size(420.0, 400.0)
        .theme(window_theme(&lk(&shared.settings).theme))
        .visible(!shared.hidden)
        .data_directory(shared.data_dir.join("webview"));
    if lk(&shared.settings).always_on_top {
        b = b.always_on_top(true);
    }
    log("設定の窓を開く");
    b.build().map(|_| ()).map_err(|e| {
        log(&format!("設定の窓を開けない: {e}"));
        e.to_string()
    })
}

// ---------------------------------------------------------------- 起動

/// 画面の色の設定を窓の題名の帯の色にする (None はシステムに合わせる)
fn window_theme(theme: &str) -> Option<tauri::Theme> {
    match theme {
        "light" => Some(tauri::Theme::Light),
        "dark" => Some(tauri::Theme::Dark),
        _ => None,
    }
}

/// 確認用のビルドが既定の値で始まるときのポート (ふだん使う 47652 と分ける)
const TEST_PORT: u16 = 47653;

/// 確認用のビルド (識別子が .test で終わる) は、窓の題名に「(テスト用)」を付ける
fn window_title(app: &AppHandle, base: &str) -> String {
    if app.config().identifier.ends_with(".test") {
        format!("{base} (テスト用)")
    } else {
        base.to_string()
    }
}

fn data_dir() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("data")
}

fn main() {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    init_log(&dir);
    log(&format!(
        "==== 起動 版={} PID={} 場所={}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
    ));
    use_own_tmp(&dir);
    let context = tauri::generate_context!();
    let is_test = context.config().identifier.ends_with(".test");
    let Startup { mut settings, saved, notices, write_ok, need_write, defaulted } = load_all(&dir);
    if is_test && defaulted {
        // 確認用のビルドが既定の値で始まるときは、ふだん使うタイマーのポートとホットキーを取らない
        // (OBS が確認用のタイマーを映したり、ホットキーを横取りしたりしないように)
        settings.port = TEST_PORT;
        for hk in [&mut settings.hk_toggle, &mut settings.hk_start, &mut settings.hk_pause, &mut settings.hk_reset, &mut settings.hk_ep_up, &mut settings.hk_ep_down] {
            hk.clear();
        }
        log(&format!("確認用のビルドなので、ポートを {TEST_PORT} にし、ホットキーを空にした"));
    }
    for n in &notices {
        warn(n);
    }
    let removed = purge_logs(&dir.join("eventlog"), chrono::Local::now().date_naive(), settings.log_keep_days);
    if !removed.is_empty() {
        log(&format!("{} 日より古いログを消した: {}", settings.log_keep_days, removed.join(", ")));
    }
    let saved = saved.unwrap_or(SavedState { elapsed_ms: -(settings.countdown_sec as i64) * 1000, at_reset: true, episode: 1 });
    log(&format!(
        "前回の状態 経過={}ms リセット直後={} 話数={}",
        saved.elapsed_ms, saved.at_reset, saved.episode
    ));
    // 前回閉じたときの時間から、一時停止の状態で始める
    let timer = Timer {
        base_ms: saved.elapsed_ms,
        running_since: None,
        at_reset: saved.at_reset,
        episode: saved.episode.min(MAX_EPISODE),
    };
    let port = settings.port;
    let on_top = settings.always_on_top;
    let theme = window_theme(&settings.theme);
    let shared = Arc::new(Shared {
        data_dir: dir.clone(),
        timer: Mutex::new(timer),
        settings: Mutex::new(settings),
        rev: AtomicU64::new(1),
        server_error: Mutex::new(None),
        server_port: Mutex::new(port),
        hotkey_errors: Mutex::new(Vec::new()),
        hotkeys: Mutex::new(Vec::new()),
        hold_gen: AtomicU64::new(0),
        holding: Mutex::new(false),
        test_sound: Mutex::new((0, String::new(), 0)),
        last_obs_poll: Mutex::new(None),
        obs_agent: Mutex::new(String::new()),
        obs_link: Mutex::new(None),
        save_gate: Mutex::new(()),
        pcm: Mutex::new(HashMap::new()),
        // 自動の確認では窓を出さない (配信や画面のキャプチャに映り込まないように)
        hidden: is_test && std::env::var_os("WATCHTIMER_TEST_HIDDEN").is_some(),
        notices: Mutex::new(notices),
        write_ok,
    });
    // 初めて起動したとき・前の版の settings.json から移したとき・読めなかったときだけ書く
    if need_write && shared.save_settings().is_ok() {
        log("設定を settings.ini と sounds.json に書いた");
    }

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, sc, ev| on_hotkey(app, sc, ev.state()))
                .build(),
        )
        .manage(shared.clone())
        .invoke_handler(tauri::generate_handler![
            get_all,
            timer_action,
            log_js,
            set_episode,
            save_settings,
            suspend_hotkeys,
            resume_hotkeys,
            open_settings,
            list_sounds,
            import_sound,
            delete_sound,
            list_fonts,
            test_sound,
            read_sound,
            put_sound,
            keep_sounds,
            play_loaded
        ])
        .setup(move |app| {
            let shared = app.state::<Arc<Shared>>().inner().clone();
            // 二重起動のときはここまで来ないので、動いている方の一時ファイルは消さない
            let purged = purge_tmp(&shared.data_dir.join("tmp"), TMP_KEEP);
            if purged > 0 {
                log(&format!("data\\tmp の古い残りを {purged} 件消した"));
            }
            start_server(shared.clone(), port);
            register_hotkeys(app.handle());

            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title(window_title(app.handle(), "同時視聴タイマー"))
                .inner_size(400.0, 312.0)
                .min_inner_size(300.0, 250.0)
                .always_on_top(on_top)
                .theme(theme)
                .visible(!shared.hidden)
                .data_directory(shared.data_dir.join("webview"))
                .build()?;

            // 動いている間は 5 秒ごとに時間を書き残す(落ちたときに大きくずれないように)
            // ログには 1 分ごとに「生きている」印を書く(落ちた時刻を 1 分以内に絞れるように)
            let sh = shared.clone();
            std::thread::spawn(move || {
                let mut ticks: u32 = 0;
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    ticks += 1;
                    let running = lk(&sh.timer).running_since.is_some();
                    if running {
                        sh.save_state();
                    }
                    if ticks.is_multiple_of(12) {
                        let s = sh.snapshot();
                        log(&format!("生存 経過={}ms 動作中={} 話数={}", s.elapsed_ms, s.running, s.episode));
                    }
                }
            });
            let (h, sh) = (app.handle().clone(), shared.clone());
            std::thread::spawn(move || watch_cues(h, sh));
            let (h, sh) = (app.handle().clone(), shared.clone());
            std::thread::spawn(move || watch_obs_link(h, sh));
            log("起動完了");
            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                WindowEvent::CloseRequested { .. } => log(&format!("窓 [{}] を閉じる操作", window.label())),
                WindowEvent::Destroyed => log(&format!("窓 [{}] が閉じた", window.label())),
                _ => {}
            }
            // ホットキーの欄を選んだまま設定の窓を閉じても、ホットキーが外れたままにならないようにする
            if window.label() == "settings" {
                if let WindowEvent::Destroyed = event {
                    register_hotkeys(window.app_handle());
                }
            }
            if window.label() == "main" {
                if let WindowEvent::Destroyed = event {
                    if let Some(w) = window.app_handle().get_webview_window("settings") {
                        let _ = w.close();
                    }
                }
            }
        })
        .build(context)
        .expect("アプリを起動できませんでした");

    app.run(move |app, event| match event {
        RunEvent::ExitRequested { code, .. } => log(&format!("終了の要求 code={code:?}")),
        RunEvent::Exit => {
            // 閉じたら止まる: 今の時間を一時停止として残す
            let shared = app.state::<Arc<Shared>>();
            lk(&shared.timer).pause();
            shared.save_state();
            let s = shared.snapshot();
            log(&format!("==== 終了 経過={}ms 話数={}", s.elapsed_ms, s.episode));
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_names_are_cleaned() {
        assert_eq!(clean_sound_name("ピッ.MP3").as_deref(), Some("ピッ.mp3"));
        assert_eq!(clean_sound_name(r"C:\x\..\カウント 10.wav").as_deref(), Some("カウント 10.wav"));
        assert_eq!(clean_sound_name("../../evil.wav").as_deref(), Some("evil.wav"));
        assert_eq!(clean_sound_name("a<b>:c?.ogg").as_deref(), Some("abc.ogg"));
        assert_eq!(clean_sound_name("CON.mp3").as_deref(), Some("_CON.mp3"));
        assert_eq!(clean_sound_name("com1.wav").as_deref(), Some("_com1.wav"));
        assert_eq!(clean_sound_name("...mp3").as_deref(), Some("sound.mp3"));
        assert_eq!(clean_sound_name("virus.exe"), None);
        assert_eq!(clean_sound_name("noext"), None);
        assert!(is_valid_sound_name("ピッ.mp3"));
        assert!(!is_valid_sound_name("..\\settings.json"));
        assert!(!is_valid_sound_name("sub/a.mp3"));
        assert!(!is_valid_sound_name(""));
    }

    #[test]
    fn store_sound_copies_and_dedupes() {
        // 試験の置き場所は target の下 (AppData の一時フォルダは使わない)
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("wt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(store_sound(&dir, "テスト 音.WAV", b"aaa").as_deref(), Ok("テスト 音.wav"));
        // 同じ名前・同じ中身なら同じものを使う
        assert_eq!(store_sound(&dir, "テスト 音.wav", b"aaa").as_deref(), Ok("テスト 音.wav"));
        // 同じ名前・違う中身なら別の名前で置き、前のものは上書きしない
        assert_eq!(store_sound(&dir, "テスト 音.wav", b"bbb").as_deref(), Ok("テスト 音 (2).wav"));
        assert_eq!(std::fs::read(dir.join("sounds").join("テスト 音.wav")).ok(), Some(b"aaa".to_vec()));
        assert!(store_sound(&dir, "x.exe", b"a").is_err());
        assert!(store_sound(&dir, "x.wav", b"").is_err());
        assert!(store_sound(&dir, "x.wav", &vec![0u8; MAX_SOUND_BYTES + 1]).is_err());
        assert_eq!(list_sound_files(&dir), vec!["テスト 音 (2).wav".to_string(), "テスト 音.wav".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("%E3%83%94%E3%83%83.mp3").as_deref(), Some("ピッ.mp3"));
        assert_eq!(percent_decode("a%20b.wav").as_deref(), Some("a b.wav"));
        assert_eq!(percent_decode("%2"), None);
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%FF"), None);
    }

    #[test]
    fn sanitize_limits_sounds() {
        let mut s = Settings {
            sound_slots: (0..60).map(|_| SoundSlot { at_sec: -99999, volume: 500, file: "..\\x.json".into(), ..Default::default() }).collect(),
            count_sound: CountSound { from: 99, files: vec!["a.mp3".into()], volume: 300, enabled: true },
            theme: "purple".into(),
            log_keep_days: 0,
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.sound_slots.len(), MAX_SLOTS);
        assert_eq!(s.sound_slots[0].at_sec, -1800);
        assert_eq!(s.sound_slots[0].volume, 100);
        assert_eq!(s.sound_slots[0].file, "");
        assert_eq!(s.count_sound.from, 10);
        assert_eq!(s.count_sound.files.len(), 11);
        assert_eq!(s.count_sound.files[0], "a.mp3");
        assert_eq!(s.theme, "system");
        assert_eq!(s.log_keep_days, 1);
    }

    #[test]
    fn cues_follow_settings() {
        let mut s = Settings {
            sound_slots: vec![
                SoundSlot { at_sec: -60, file: "a.mp3".into(), ..Default::default() },
                SoundSlot { enabled: false, at_sec: 30, file: "b.mp3".into(), ..Default::default() },
                SoundSlot { at_sec: 30, file: String::new(), ..Default::default() },
            ],
            count_sound: CountSound { enabled: true, from: 3, files: vec!["0.wav".into(), String::new(), "2.wav".into(), "3.wav".into(), "9.wav".into()], volume: 50 },
            ..Default::default()
        };
        s.sanitize();
        let at: Vec<i64> = sound_cues(&s).iter().map(|c| c.at_ms).collect();
        // スロットは使うもの・音源のあるものだけ。カウントは 3 秒前から 0 まで、音源のある秒だけ (9 は範囲外)
        assert_eq!(at, vec![-60000, 0, -2000, -3000]);
        s.sounds_enabled = false;
        assert!(sound_cues(&s).is_empty());
    }

    fn test_dir(name: &str) -> PathBuf {
        // 試験の置き場所は target の下 (AppData の一時フォルダは使わない)
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("wt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn tricky_settings() -> Settings {
        let mut s = Settings { countdown_sec: 300, goal_sec: 1440, button_style: "split".into(), reset_hold: false, port: 50000, theme: "light".into(), log_keep_days: 30, ..Default::default() };
        s.hk_toggle = "Ctrl+Alt+KeyA".into();
        s.display.heading = "  同時視聴 = [第1期] ; #1 \"字幕\" \\ 前後に空白  ".into();
        s.display.font = "Yu Gothic UI".into();
        s.display.color = "#12abef".into();
        s.display.size = 120;
        s.display.heading_enabled = false;
        s.display.date_enabled = true;
        s.display.date_year = false;
        s.display.date_weekday = true;
        s.display.date_size = 36;
        s
    }

    #[test]
    fn ini_round_trip() {
        let s = tricky_settings();
        let text = settings_to_ini(&s);
        let back = settings_from_ini(&text).expect("読めるはず");
        // 一覧 (音) は sounds.json に入るので、ini には入らない
        assert_eq!(back, Settings { sound_slots: Settings::default().sound_slots, count_sound: Settings::default().count_sound, ..s.clone() });
        // メモ帳で BOM 付き・CRLF で保存されても読める
        let crlf = format!("\u{feff}{}", text.replace('\n', "\r\n"));
        let t = match read_text_from(crlf.into_bytes()) { Loaded::Text(t) => t, _ => panic!("読めるはず") };
        assert_eq!(settings_from_ini(&t).expect("読めるはず").display.heading, s.display.heading);
    }

    fn read_text_from(bytes: Vec<u8>) -> Loaded {
        let dir = test_dir("bom");
        let p = dir.join("x.ini");
        std::fs::write(&p, bytes).expect("書けるはず");
        let r = read_text(&p);
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    #[test]
    fn ini_rejects_bad_values_and_skips_unknown() {
        assert!(settings_from_ini("[App]\nresetHold=maybe\n").is_err());
        assert!(settings_from_ini("[App]\ncountdownSec=-5\n").is_err());
        assert!(settings_from_ini("[App]\nport=99999999\n").is_err());
        assert!(settings_from_ini("[App\nport=1\n").is_err());
        assert!(settings_from_ini("[Display]\nheading=\"abc\\q\"\n").is_err());
        let s = settings_from_ini("[App]\nfutureKey=1\nport=50001\n[Future]\nx=y\n").expect("知らない項目は飛ばす");
        assert_eq!(s.port, 50001);
    }

    #[test]
    fn older_ini_keeps_heading_and_hides_date() {
        // 1.4.0 までの settings.ini には見出しと日付の切り替えが無い。見出しは出したまま、日付は出さない
        let s = settings_from_ini("[Display]\nheading=見出し\nheadingSize=30\n").expect("読めるはず");
        let d = &s.display;
        assert!(d.heading_enabled && !d.date_enabled);
        assert!(d.date_year && d.date_month && d.date_day && !d.date_weekday);
        assert_eq!((d.heading.as_str(), d.heading_size, d.date_size), ("見出し", 30, 28));
        let mut s = Settings::default();
        s.display.date_size = 9999;
        s.sanitize();
        assert_eq!(s.display.date_size, 300);
    }

    // 1.2.0 の settings.json と同じ形 (値は作り物)
    const OLD_JSON: &str = r##"{
  "countdown_sec": 120, "goal_sec": 1500, "button_style": "split", "reset_hold": false, "always_on_top": true,
  "port": 47700, "hk_toggle": "Ctrl+Alt+F1", "hk_start": "", "hk_pause": "", "hk_reset": "Ctrl+Alt+F2",
  "hk_ep_up": "Ctrl+Alt+F3", "hk_ep_down": "", "episode_enabled": false,
  "display": { "heading": "見出しの例", "heading_size": 30, "episode_size": 44, "font": "Meiryo", "bold": false,
    "size": 80, "color": "#ff0000", "outline_color": "#00ff00", "outline_width": 3, "background": "band",
    "band_color": "#0000ff", "band_opacity": 40, "align": "left", "goal_color": "#ffff00" }
}"##;

    #[test]
    fn old_settings_json_is_migrated() {
        let s = settings_from_old_json(OLD_JSON).expect("読めるはず");
        assert_eq!((s.countdown_sec, s.goal_sec, s.port), (120, 1500, 47700));
        assert_eq!((s.button_style.as_str(), s.reset_hold, s.always_on_top, s.episode_enabled), ("split", false, true, false));
        assert_eq!((s.hk_toggle.as_str(), s.hk_reset.as_str(), s.hk_ep_up.as_str()), ("Ctrl+Alt+F1", "Ctrl+Alt+F2", "Ctrl+Alt+F3"));
        assert_eq!((s.display.heading.as_str(), s.display.heading_size, s.display.episode_size), ("見出しの例", 30, 44));
        assert_eq!((s.display.outline_color.as_str(), s.display.band_opacity, s.display.goal_color.as_str()), ("#00ff00", 40, "#ffff00"));
        // 1.2.0 に無かった項目は既定の値
        assert_eq!((s.theme.as_str(), s.log_keep_days, s.sounds_enabled), ("system", 7, true));

        let dir = test_dir("migrate");
        std::fs::write(dir.join("settings.json"), OLD_JSON).expect("書けるはず");
        let st = load_all(&dir);
        assert!(st.need_write && st.notices.is_empty() && !st.defaulted);
        assert_eq!(st.settings.port, 47700);
        save_settings_files(&dir, &st.settings, &st.write_ok).expect("書けるはず");
        // settings.json は消さない (前の版に戻せるように)。次の起動は settings.ini から読む
        assert!(dir.join("settings.json").exists());
        let again = load_all(&dir);
        assert!(!again.need_write);
        assert_eq!(again.settings, st.settings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_files_are_set_aside_not_overwritten() {
        let dir = test_dir("broken");
        std::fs::write(dir.join("settings.ini"), "[App]\nport=abc\n").expect("書けるはず");
        std::fs::write(dir.join("sounds.json"), "{ 壊れている").expect("書けるはず");
        std::fs::write(dir.join("state.json"), [0xff, 0xfe, 0x00]).expect("書けるはず");
        let st = load_all(&dir);
        assert_eq!(st.notices.len(), 3);
        assert!(st.write_ok.settings && st.write_ok.sounds && st.write_ok.state);
        assert!(st.saved.is_none());
        assert_eq!(st.settings, Settings::default());
        let names: Vec<String> = std::fs::read_dir(&dir).expect("読めるはず").flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        for base in ["settings.ini", "sounds.json", "state.json"] {
            assert!(!names.contains(&base.to_string()), "{base} は脇に置かれているはず");
            let aside = names.iter().find(|n| n.starts_with(&format!("{base}.broken-"))).expect("脇に置いたファイルがあるはず");
            assert!(std::fs::metadata(dir.join(aside)).map(|m| m.len() > 0).unwrap_or(false));
        }
        // 正しく読めるファイルなら、知らせは出ない (対照)
        let ok = test_dir("ok");
        std::fs::write(ok.join("settings.ini"), settings_to_ini(&Settings::default())).expect("書けるはず");
        let st = load_all(&ok);
        assert!(st.notices.is_empty() && !st.need_write && !st.defaulted);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&ok);
    }

    #[test]
    fn purge_removes_only_old_dated_logs() {
        let dir = test_dir("purge");
        for name in ["2026-12-01.log", "2026-12-04.log", "2026-12-05.log", "2026-12-11.log", "log.txt", "2026-12-01.txt", "memo.log", "2026-1-1.log"] {
            std::fs::write(dir.join(name), "x").expect("書けるはず");
        }
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 11).expect("日付");
        // 7 日残す: 12/05〜12/11 は残り、12/04 より前の日付のログだけ消える
        assert_eq!(purge_logs(&dir, today, 7), vec!["2026-12-01.log".to_string(), "2026-12-04.log".to_string()]);
        let mut left: Vec<String> = std::fs::read_dir(&dir).expect("読めるはず").flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        left.sort();
        assert_eq!(left, vec!["2026-1-1.log", "2026-12-01.txt", "2026-12-05.log", "2026-12-11.log", "log.txt", "memo.log"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_a_sound_clears_its_uses() {
        let dir = test_dir("delete");
        assert_eq!(store_sound(&dir, "a.wav", b"a").as_deref(), Ok("a.wav"));
        assert_eq!(store_sound(&dir, "b.wav", b"b").as_deref(), Ok("b.wav"));
        let mut s = Settings {
            sound_slots: vec![
                SoundSlot { file: "a.wav".into(), ..Default::default() },
                SoundSlot { file: "b.wav".into(), ..Default::default() },
                SoundSlot { file: "a.wav".into(), enabled: false, ..Default::default() },
            ],
            count_sound: CountSound { files: vec!["a.wav".into(), "b.wav".into(), String::new()], ..Default::default() },
            ..Default::default()
        };
        assert_eq!(forget_sound(&mut s, "a.wav"), 3);
        let slots: Vec<&str> = s.sound_slots.iter().map(|x| x.file.as_str()).collect();
        assert_eq!(slots, ["", "b.wav", ""]);
        assert_eq!(s.count_sound.files, ["", "b.wav", ""]);
        assert_eq!(forget_sound(&mut s, "a.wav"), 0);
        assert!(remove_sound_file(&dir, "a.wav").is_ok());
        assert_eq!(list_sound_files(&dir), vec!["b.wav".to_string()]);
        // data\sounds の外は消させない
        std::fs::write(dir.join("settings.ini"), "x").expect("書けるはず");
        assert!(remove_sound_file(&dir, "..\\settings.ini").is_err());
        assert!(remove_sound_file(&dir, "../settings.ini").is_err());
        assert!(dir.join("settings.ini").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn font_list_is_cleaned() {
        let f = |n: &str, l: &str| FontName { name: n.into(), label: l.into() };
        let v = clean_font_list(vec![f("Yu Gothic", "游ゴシック"), f("@Yu Gothic", "@游ゴシック"), f("Arial", "Arial"), f("Bad\"Font", "Bad"), f("Arial", "Arial"), f("", "x")]);
        assert_eq!(v, vec![f("Arial", "Arial"), f("Yu Gothic", "游ゴシック")]);
    }

    #[cfg(windows)]
    #[test]
    fn system_fonts_can_be_read() {
        // Windows には必ず入っているフォントがある
        let v = system_fonts().expect("読めるはず");
        assert!(v.iter().any(|f| f.name == "Arial" || f.name == "Segoe UI"), "{} 件", v.len());
        assert!(v.iter().all(|f| !f.name.starts_with('@')));
    }

    fn cue(at_ms: i64) -> Cue {
        Cue { key: at_ms.to_string(), at_ms, file: "a.wav".into(), volume: 80 }
    }

    /// (経過, 動かし始め, 動作中, リセット直後) を順に見せて、鳴った合図の時刻を並べる
    fn run_watch(w: &mut CueWatch, cues: &[Cue], steps: &[(i64, i64, bool, bool)]) -> Vec<i64> {
        steps.iter().flat_map(|&(ms, st, run, rst)| w.step(ms, st, run, rst, cues).into_iter().map(|c| c.at_ms).collect::<Vec<_>>()).collect()
    }

    #[test]
    fn app_cues_fire_once_when_passed() {
        let cues = [cue(-60000), cue(-3000), cue(0)];
        let mut w = CueWatch::default();
        // 動かした瞬間の時刻 (-60 秒) の合図も鳴る。同じ合図は 2 度鳴らない
        let r = run_watch(&mut w, &cues, &[(-60000, -60000, false, true), (-59990, -60000, true, false), (-59980, -60000, true, false), (-3001, -60000, true, false), (-3000, -60000, true, false), (-2990, -60000, true, false), (5, -60000, true, false)]);
        assert_eq!(r, [-60000, -3000, 0]);
        // リセットすると、また鳴る
        let r = run_watch(&mut w, &cues, &[(-60000, -60000, false, true), (-59990, -60000, true, false)]);
        assert_eq!(r, [-60000]);
        // 見ていない間にリセットして動かし直しても鳴る
        let r = run_watch(&mut w, &cues, &[(-2995, -60000, true, false), (-59995, -60000, true, false)]);
        assert_eq!(r.last(), Some(&-60000));
    }

    #[test]
    fn app_cues_do_not_repeat_after_pause() {
        let cues = [cue(-3000)];
        let mut w = CueWatch::default();
        // 合図ちょうどで止めて、また動かしても 1 回だけ
        let r = run_watch(&mut w, &cues, &[(-5000, -5000, false, true), (-3001, -5000, true, false), (-3000, -5000, true, false), (-3000, -3000, false, false), (-2990, -3000, true, false)]);
        assert_eq!(r, [-3000]);
        // 見る前に止めた合図も落とさない
        let mut w = CueWatch::default();
        let r = run_watch(&mut w, &cues, &[(-5000, -5000, false, true), (-3005, -5000, true, false), (-2995, -2995, false, false), (-2980, -2995, true, false)]);
        assert_eq!(r, [-3000]);
    }

    #[test]
    fn app_cues_skip_late_and_past() {
        let cues = [cue(1000), cue(5000)];
        // 途中から見張り始めたら、過ぎた合図は鳴らさない
        let mut w = CueWatch::default();
        assert!(run_watch(&mut w, &cues, &[(1500, 0, true, false), (1510, 0, true, false)]).is_empty());
        // 1 秒より遅れた合図は鳴らさない。1 秒までなら鳴らす
        assert!(run_watch(&mut w, &cues, &[(6001, 0, true, false)]).is_empty());
        let mut w = CueWatch::default();
        assert_eq!(run_watch(&mut w, &cues, &[(4000, 0, true, false), (6000, 0, true, false)]), [5000]);
    }

    #[test]
    fn app_output_gives_nothing_to_obs() {
        let mut s = Settings { sound_slots: vec![SoundSlot { file: "a.mp3".into(), ..Default::default() }], ..Default::default() };
        // 1.5.1 までの settings.ini には項目が無い。そのときは今までどおり OBS から鳴らす
        let old: String = settings_to_ini(&s).lines().filter(|l| !l.starts_with("soundOutput")).map(|l| format!("{l}\n")).collect();
        assert!(!old.contains("soundOutput"));
        assert_eq!(settings_from_ini(&old).expect("読めるはず").sound_output, "obs");
        assert_eq!(obs_cues(&s).len(), 1);
        s.sound_output = "app".into();
        assert!(obs_cues(&s).is_empty());
        assert_eq!(sound_cues(&s).len(), 1);
        assert_eq!(settings_from_ini(&settings_to_ini(&s)).expect("読めるはず").sound_output, "app");
        s.sound_output = "x".into();
        s.sanitize();
        assert_eq!(s.sound_output, "obs");
        // OBS が読み込み済みの前の版のページが読む項目名
        let v = serde_json::to_value(cue(0)).expect("値");
        for k in ["key", "at_ms", "file", "volume"] {
            assert!(v.get(k).is_some(), "{k} が無い");
        }
    }

    #[test]
    fn pcm_is_checked_and_scaled() {
        assert_eq!(pcm_from_bytes(&[1, 0, 255, 255, 0, 128, 255, 127]), Ok(vec![1, -1, i16::MIN, i16::MAX]));
        assert!(pcm_from_bytes(&[]).is_err() && pcm_from_bytes(&[0, 0]).is_err() && pcm_from_bytes(&[0; 5]).is_err());
        assert!(pcm_from_bytes(&vec![0; (MAX_PCM_SAMPLES + 2) * 2]).is_err());
        assert_eq!(scale_pcm(&[i16::MIN, i16::MAX, 100], 100), [i16::MIN, i16::MAX, 100]);
        assert_eq!(scale_pcm(&[1000, -1000], 50), [500, -500]);
        assert_eq!(scale_pcm(&[1000, -1000], 0), [0, 0]);
    }

    #[test]
    fn only_local_hosts_are_allowed() {
        let ok = |h: &str| host_allowed(&format!("GET /state HTTP/1.1\r\nAccept: */*\r\nhost: {h}\r\n\r\n"));
        assert!(ok("127.0.0.1:47652") && ok("localhost:47652") && ok("LOCALHOST") && ok("127.0.0.1"));
        assert!(!ok("evil.example") && !ok("evil.example:47652") && !ok("127.0.0.1.evil.example:47652") && !ok("127.0.0.1:evil") && !ok(""));
        assert!(!host_allowed("GET / HTTP/1.1\r\n\r\n"));
        assert_eq!(client_name("GET / HTTP/1.1\r\nUser-Agent: Mozilla/5.0 Chrome/127.0 Safari/537.36 OBS/32.1.2\r\n"), "OBS 32.1.2");
        assert_eq!(client_name("GET / HTTP/1.1\r\nUser-Agent: Mozilla/5.0\r\n"), "OBS ではないブラウザ");
    }

    #[test]
    fn write_atomic_retries_and_leaves_no_tmp() {
        let dir = test_dir("write");
        let path = dir.join("state.json");
        write_atomic(&path, b"1").expect("書けるはず");
        // ほかのソフトが一瞬つかんでいても、離せば置き換わる (Windows では、共有なしで開いている間は置き換えられない)
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let hold = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).expect("開けるはず");
            let t = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                drop(hold);
            });
            write_atomic(&path, b"2").expect("待てば書けるはず");
            t.join().expect("終わるはず");
            assert_eq!(std::fs::read(&path).ok(), Some(b"2".to_vec()));
            // ずっとつかまれていたら、あきらめて元のファイルを残す
            let hold = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).expect("開けるはず");
            assert!(write_atomic(&path, b"3").is_err());
            drop(hold);
            assert_eq!(std::fs::read(&path).ok(), Some(b"2".to_vec()));
        }
        assert_eq!(std::fs::read_dir(&dir).expect("読めるはず").count(), 1, "一時ファイルが残っている");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_tmp_removes_only_old_entries() {
        let dir = test_dir("tmp");
        std::fs::write(dir.join("new.tmp"), "x").expect("書けるはず");
        std::fs::write(dir.join("old.tmp"), "x").expect("書けるはず");
        let f = std::fs::OpenOptions::new().write(true).open(dir.join("old.tmp")).expect("開けるはず");
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(7200)).expect("変えられるはず");
        drop(f);
        assert_eq!(purge_tmp(&dir, TMP_KEEP), 1);
        assert!(dir.join("new.tmp").exists() && !dir.join("old.tmp").exists());
        assert_eq!(purge_tmp(&dir.join("無い"), TMP_KEEP), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_are_limited_by_window() {
        assert!(allow("main", MAIN).is_ok());
        assert!(allow("settings", MAIN).is_err());
        assert!(allow("settings", SETTINGS).is_ok());
        assert!(allow("main", SETTINGS).is_err());
        assert!(allow("other", BOTH).is_err());
        assert!(allow("main", BOTH).is_ok() && allow("settings", BOTH).is_ok());
    }

    #[test]
    fn state_display_keeps_old_names() {
        // OBS が読み込み済みの 1.2.0 のページは、display の項目を snake_case で読む
        let v = snake_keys(serde_json::to_value(Display::default()).expect("値"));
        for k in ["heading_enabled", "date_enabled", "date_year", "date_month", "date_day", "date_weekday", "date_size", "heading", "heading_size", "episode_size", "font", "bold", "size", "color", "outline_color", "outline_width", "background", "band_color", "band_opacity", "align", "goal_color"] {
            assert!(v.get(k).is_some(), "{k} が無い");
        }
        assert_eq!(v.as_object().map(|o| o.len()), Some(21));
    }
}