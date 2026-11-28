//! タスクトレイに常駐し、Sonos の見張り ([`monitor`]) を各表示先
//! (Windows の SMTC、Discord) とトレイのメニューに配る.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, ShellExecuteW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCSTR, PCWSTR, w};

use crate::monitor::{self, Command, Commands, PlaybackView, Shared, Status};
use crate::settings::{self, Settings};
use crate::util::{WideString, copy_to_wide_buf, shorten};
use crate::{discord, identity, info, smtc, warn};

const WM_TRAY: u32 = WM_APP + 1;
const WM_VIEW: u32 = WM_APP + 2;
const TIMER_SETTINGS: usize = 1;
const TRAY_ID: u32 = 1;

struct App {
    hwnd: HWND,
    icon: HICON,
    taskbar_created: u32,
    settings: Settings,
    settings_stamp: Option<SystemTime>,
    reload_pending: bool,
    shared: Arc<Shared>,
    monitor_tx: Sender<monitor::Msg>,
    smtc_tx: Sender<smtc::Msg>,
    discord_tx: Sender<discord::Msg>,
    last_tip: String,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

pub fn run() {
    let hwnd = match create_window() {
        Ok(h) => h,
        Err(e) => {
            crate::error!("ウィンドウを作れませんでした: {e}");
            return;
        }
    };

    identity::migrate_from_old_name();
    let settings = Settings::load();
    identity::ensure_shortcut();

    let (monitor_tx, monitor_rx) = mpsc::channel();
    let (smtc_tx, smtc_rx) = mpsc::channel();
    let (discord_tx, discord_rx) = mpsc::channel();
    let commands = Commands(monitor_tx.clone());
    let shared = Shared::new(settings.sonos.clone());

    let smtc_thread = smtc::spawn(smtc_rx, commands);
    let discord_thread = discord::spawn(discord_rx);
    let sink = {
        let smtc_tx = smtc_tx.clone();
        let discord_tx = discord_tx.clone();
        let hwnd_raw = hwnd.0 as isize;
        Box::new(move |view: &PlaybackView| {
            let _ = smtc_tx.send(smtc::Msg::Update(view.clone()));
            let _ = discord_tx.send(discord::Msg::Update(view.track.clone()));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd_raw as _)), WM_VIEW, WPARAM(0), LPARAM(0));
            }
        })
    };
    let _monitor_thread = monitor::spawn(Arc::clone(&shared), monitor_rx, sink);

    let icon = load_icon();
    let app = App {
        hwnd,
        icon,
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        settings_stamp: stamp(&settings::file_path()),
        settings,
        reload_pending: false,
        shared,
        monitor_tx,
        smtc_tx,
        discord_tx,
        last_tip: String::new(),
    };
    app.add_icon();
    app.apply_settings();
    APP.with(|a| *a.borrow_mut() = Some(app));

    unsafe {
        SetTimer(Some(hwnd), TIMER_SETTINGS, 2000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // 後片付け: Discord の表示を消し、SMTC を閉じてから終わる
    if let Some(app) = APP.with(|a| a.borrow_mut().take()) {
        app.remove_icon();
        let _ = app.monitor_tx.send(monitor::Msg::Quit);
        let _ = app.smtc_tx.send(smtc::Msg::Quit);
        let _ = app.discord_tx.send(discord::Msg::Quit);
    }
    join_with_timeout(discord_thread, Duration::from_secs(3));
    join_with_timeout(smtc_thread, Duration::from_secs(2));
}

fn join_with_timeout(handle: std::thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("Roomtone.Tray"),
            ..Default::default()
        };
        RegisterClassW(&class);
        // タスクバーの再起動 (TaskbarCreated) を受け取るため、メッセージ専用ではない隠しウィンドウにする
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("Roomtone.Tray"),
            w!("Roomtone"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn load_icon() -> HICON {
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let size = GetSystemMetrics(SM_CXSMICON);
        LoadImageW(Some(instance.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default())
    }
}

fn stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_LBUTTONUP || event == WM_RBUTTONUP {
                show_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_VIEW => {
            with_app(|app| app.render_tooltip());
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SETTINGS => {
            with_app(|app| app.watch_settings());
            LRESULT(0)
        }
        WM_ENDSESSION if wparam.0 != 0 => {
            // Windows の終了: メッセージループの外の後片付けまで待ってくれないので、ここで閉じる
            if let Some(app) = APP.with(|a| a.borrow_mut().take()) {
                app.remove_icon();
                let _ = app.discord_tx.send(discord::Msg::Quit);
                let _ = app.smtc_tx.send(smtc::Msg::Quit);
                std::thread::sleep(Duration::from_millis(500));
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // エクスプローラーが落ちて作り直されたら、トレイのアイコンを出し直す
            if with_app(|app| msg == app.taskbar_created && app.taskbar_created != 0) == Some(true) {
                with_app(|app| app.add_icon());
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

// ----------------------------------------------------------------------------
// トレイのアイコン
// ----------------------------------------------------------------------------

impl App {
    fn icon_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn add_icon(&self) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = self.icon;
        let tip = if self.last_tip.is_empty() { crate::util::APP_NAME } else { &self.last_tip };
        copy_to_wide_buf(&mut nid.szTip, tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn remove_icon(&self) {
        let nid = self.icon_data();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn render_tooltip(&mut self) {
        let view = self.shared.current();
        let tip = match &view.track {
            Some(np) => format!("{} {}\n{}", if np.is_playing() { "▶" } else { "⏸" }, np.title, np.artist),
            None => format!("Sonos\n{}", describe(&view).0),
        };
        // ツールチップは 127 文字まで
        let tip = shorten(&tip, 127);
        if tip == self.last_tip {
            return;
        }
        let mut nid = self.icon_data();
        nid.uFlags = NIF_TIP;
        copy_to_wide_buf(&mut nid.szTip, &tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        self.last_tip = tip;
    }

    // -- 設定 ------------------------------------------------------------------

    fn apply_settings(&self) {
        let view = self.shared.current();
        self.shared.apply_settings(self.settings.sonos.clone());
        let _ = self.monitor_tx.send(monitor::Msg::Wake);
        let _ = self.smtc_tx.send(smtc::Msg::Enable(self.settings.windows.enabled));
        let _ = self.smtc_tx.send(smtc::Msg::Update(view.clone()));
        let _ = self.discord_tx.send(discord::Msg::Apply(self.settings.discord.clone(), self.settings.artwork.clone()));
        let _ = self.discord_tx.send(discord::Msg::Update(view.track));
    }

    fn save_and_apply(&mut self) {
        if let Err(e) = self.settings.save() {
            crate::error!("設定を保存できませんでした: {e}");
        }
        // 自分で書いた分は読み直さない
        self.settings_stamp = stamp(&settings::file_path());
        self.apply_settings();
    }

    /// 設定ファイルが書き換わったら読み直す. エディタは 1 回の保存で何度も書くので、落ち着いてから読む.
    fn watch_settings(&mut self) {
        let now = stamp(&settings::file_path());
        if now != self.settings_stamp {
            self.settings_stamp = now;
            self.reload_pending = true;
            return;
        }
        if self.reload_pending {
            self.reload_pending = false;
            info!("設定ファイルを読み直します");
            self.settings = Settings::load();
            self.settings_stamp = stamp(&settings::file_path()); // 読み込みで暗号化して書き戻すことがある
            self.apply_settings();
        }
    }
}

/// メニューの 1 行目 (曲名) と 2 行目 (アーティストと部屋).
fn describe(view: &PlaybackView) -> (String, String) {
    if let Some(np) = &view.track {
        let detail: Vec<&str> =
            [np.artist.as_str(), np.zone_name.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
        return (np.title.clone(), detail.join(" — "));
    }
    let title = match view.status {
        Status::Searching => "Sonos を探しています…".to_string(),
        Status::NotFound => "Sonos が見つかりません".to_string(),
        Status::Connected => match &view.message {
            Some(m) if !m.is_empty() => format!("表示なし ({m})"),
            _ => "再生していません".to_string(),
        },
    };
    let detail = if !view.zone_name.is_empty() { view.zone_name.clone() } else { view.message.clone().unwrap_or_default() };
    (title, detail)
}

// ----------------------------------------------------------------------------
// メニュー
// ----------------------------------------------------------------------------

#[derive(Clone)]
enum Action {
    OpenOfficialApp,
    Command(Command),
    Room(Option<String>),
    ToggleWindows,
    ToggleDiscord,
    ToggleStartup,
    OpenSettings,
    OpenLog,
    Exit,
}

/// 本家 Sonos アプリのショートカット. メニューの曲名をクリックすると開く.
fn official_app_link() -> PathBuf {
    let program_data = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_default();
    program_data.join(r"Microsoft\Windows\Start Menu\Programs\Sonos\Sonos.lnk")
}

struct MenuBuilder {
    actions: Vec<Action>,
}

impl MenuBuilder {
    fn item(&mut self, menu: HMENU, text: &str, action: Option<Action>, checked: bool, enabled: bool) -> u32 {
        let mut flags = MF_STRING;
        if checked {
            flags |= MF_CHECKED;
        }
        let id = match action {
            Some(a) if enabled => {
                self.actions.push(a);
                self.actions.len() as u32
            }
            _ => {
                flags |= MF_GRAYED;
                0
            }
        };
        unsafe {
            let _ = AppendMenuW(menu, flags, id as usize, WideString::new(text).pcwstr());
        }
        id
    }

    fn separator(&self, menu: HMENU) {
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
    }
}

/// 曲名などの「&」がアクセスキーとして解釈されないようにする.
fn escape(s: &str) -> String {
    s.replace('&', "&&")
}

fn build_menu(app: &App, b: &mut MenuBuilder) -> HMENU {
    let view = app.shared.current();
    let np = view.track.clone();
    let connected = view.status == Status::Connected;
    let (title, detail) = describe(&view);
    let official = official_app_link();
    let menu = unsafe { CreatePopupMenu().unwrap_or_default() };

    // 曲名を太字で。クリックで本家の Sonos アプリを開く
    let open = official.exists().then_some(Action::OpenOfficialApp);
    let enabled = open.is_some();
    let id = b.item(menu, &escape(&shorten(&title, 60)), open, false, enabled);
    if id != 0 {
        unsafe {
            let _ = SetMenuDefaultItem(menu, id, 0);
        }
    }
    if !detail.is_empty() {
        b.item(menu, &escape(&shorten(&detail, 60)), None, false, false);
    }
    b.separator(menu);

    let playing = np.as_ref().is_some_and(|t| t.is_playing());
    b.item(
        menu,
        if playing { "一時停止(&P)" } else { "再生(&P)" },
        Some(Action::Command(Command::TogglePlayPause)),
        false,
        connected,
    );
    b.item(menu, "次の曲(&N)", Some(Action::Command(Command::Next)), false, np.is_some());
    b.item(menu, "前の曲(&B)", Some(Action::Command(Command::Previous)), false, np.is_some());
    b.separator(menu);

    let zones = unsafe { CreatePopupMenu().unwrap_or_default() };
    b.item(zones, "自動 (再生中のゾーン)(&A)", Some(Action::Room(None)), app.settings.sonos.room().is_none(), true);
    b.separator(zones);
    let mut names: Vec<String> =
        app.shared.zones().into_iter().filter(|z| z.is_coordinator()).map(|z| z.name).collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        b.item(zones, "(見つかっていません)", None, false, false);
    }
    for name in names {
        let checked = app.settings.sonos.room().is_some_and(|r| r.eq_ignore_ascii_case(&name));
        b.item(zones, &escape(&name), Some(Action::Room(Some(name.clone()))), checked, true);
    }
    unsafe {
        let _ = AppendMenuW(menu, MF_POPUP, zones.0 as usize, w!("ゾーン(&Z)"));
    }

    b.item(menu, "Windows に表示(&W)", Some(Action::ToggleWindows), app.settings.windows.enabled, true);
    b.item(menu, "Discord に表示(&D)", Some(Action::ToggleDiscord), app.settings.discord.enabled, true);
    b.item(menu, "ログオン時に起動(&L)", Some(Action::ToggleStartup), identity::startup_enabled(), true);
    b.separator(menu);
    b.item(menu, "設定ファイルを開く(&S)...", Some(Action::OpenSettings), false, true);
    b.item(menu, "ログを開く(&G)...", Some(Action::OpenLog), false, true);
    b.separator(menu);
    b.item(menu, "終了(&X)", Some(Action::Exit), false, true);
    menu
}

fn show_menu(hwnd: HWND) {
    // メニューを出している間もメッセージは届く (ツールチップの更新など) ので、
    // App を借りるのは作るときと実行するときだけにする
    let mut b = MenuBuilder { actions: Vec::new() };
    let Some(menu) = with_app(|app| {
        app.shared.refresh_zones(); // 次に開いたときのために、ゾーン一覧を裏で取り直しておく
        build_menu(app, &mut b)
    }) else {
        return;
    };
    apply_menu_theme();

    let id = unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // 前面に出しておかないと、メニューの外をクリックしても閉じない (トレイメニューの定番の手当て)
        let _ = SetForegroundWindow(hwnd);
        let mut flags = TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY;
        if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 {
            flags |= TPM_RIGHTALIGN;
        }
        let id = TrackPopupMenuEx(menu, flags.0, pt.x, pt.y, hwnd, None).0;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu); // サブメニューもまとめて消える
        id
    };
    if id <= 0 {
        return;
    }
    if let Some(action) = b.actions.get(id as usize - 1).cloned() {
        run_action(hwnd, action);
    }
}

fn run_action(hwnd: HWND, action: Action) {
    match action {
        Action::OpenOfficialApp => open(&official_app_link()),
        Action::Command(c) => {
            with_app(|app| {
                let _ = app.monitor_tx.send(monitor::Msg::Command(c));
            });
        }
        Action::Room(room) => {
            with_app(|app| {
                app.settings.sonos.room = room;
                app.save_and_apply();
            });
        }
        Action::ToggleWindows => {
            with_app(|app| {
                app.settings.windows.enabled = !app.settings.windows.enabled;
                app.save_and_apply();
            });
        }
        Action::ToggleDiscord => {
            with_app(|app| {
                app.settings.discord.enabled = !app.settings.discord.enabled;
                app.save_and_apply();
            });
        }
        Action::ToggleStartup => {
            if let Err(e) = identity::set_startup_enabled(!identity::startup_enabled()) {
                crate::error!("自動起動の設定を変えられませんでした: {e:?}");
            }
        }
        Action::OpenSettings => {
            let path = settings::file_path();
            if !path.exists() {
                let _ = Settings::default().save();
            }
            open(&path);
        }
        Action::OpenLog => open(&crate::log::file_path()),
        Action::Exit => unsafe {
            let _ = DestroyWindow(hwnd);
        },
    }
}

fn open(path: &Path) {
    let p = WideString::new(&path.to_string_lossy());
    let r = unsafe { ShellExecuteW(None, w!("open"), p.pcwstr(), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if r.0 as isize <= 32 {
        // .json / .log に関連付けが無いときはメモ帳で開く
        let quoted = WideString::new(&format!("\"{}\"", path.display()));
        let r = unsafe {
            ShellExecuteW(None, w!("open"), w!("notepad.exe"), quoted.pcwstr(), PCWSTR::null(), SW_SHOWNORMAL)
        };
        if r.0 as isize <= 32 {
            warn!("開けませんでした: {}", path.display());
        }
    }
}

// ----------------------------------------------------------------------------
// メニューのダークモード
// ----------------------------------------------------------------------------

/// Windows の「アプリのモード」(ライト/ダーク) に合わせる. 開くたびに見るので、途中で切り替えても追従する.
/// 非公開 API (uxtheme の序数 135/136) を使う。Explorer や Everything と同じやり方。
fn apply_menu_theme() {
    type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemes = unsafe extern "system" fn();
    thread_local! {
        static APPLIED: std::cell::Cell<i32> = const { std::cell::Cell::new(-1) };
    }
    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;

    let mode = if apps_use_light_theme() { FORCE_LIGHT } else { FORCE_DARK };
    if APPLIED.with(|a| a.get()) == mode {
        return;
    }
    unsafe {
        let Ok(lib) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
        let Some(set) = GetProcAddress(lib, PCSTR(135 as _)) else { return };
        let set: SetPreferredAppMode = std::mem::transmute(set);
        set(mode);
        if let Some(flush) = GetProcAddress(lib, PCSTR(136 as _)) {
            let flush: FlushMenuThemes = std::mem::transmute(flush);
            flush();
        }
    }
    APPLIED.with(|a| a.set(mode));
}

fn apps_use_light_theme() -> bool {
    let mut value = 1u32;
    let mut size = 4u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    rc.is_err() || value != 0
}
