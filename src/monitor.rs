//! Sonos を一定間隔で問い合わせ、変化を表示側に知らせる.
//! 表示側からの操作は [`Msg::Command`] で受け取り、ポーリングと同じスレッドで Sonos に送る.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::settings::SonosSettings;
use crate::sonos::{self, NowPlaying, Player, SonosError, Zone};
use crate::{info, provider, warn};

/// メタデータの無いソースを隠すまでの猶予 (曲の切り替わりで一瞬空になるため).
const BLANK_GRACE: u32 = 2;
const FAILURES_BEFORE_RESCAN: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Play,
    Pause,
    TogglePlayPause,
    Stop,
    Next,
    Previous,
    Seek(Duration),
}

pub enum Msg {
    Command(Command),
    /// 設定が変わったので、待たずに次の周回へ.
    Wake,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Searching,
    Connected,
    NotFound,
}

/// 表示側に渡す状態. `track` が None のときは「何も出さない」(未接続、ライン入力など).
#[derive(Debug, Clone)]
pub struct PlaybackView {
    pub status: Status,
    pub zone_name: String,
    pub track: Option<Arc<NowPlaying>>,
    pub message: Option<String>,
}

impl PlaybackView {
    fn new(status: Status, zone_name: &str, track: Option<Arc<NowPlaying>>, message: Option<String>) -> Self {
        Self { status, zone_name: zone_name.to_string(), track, message }
    }
}

/// 見張りと UI で共有する状態.
pub struct Shared {
    current: Mutex<PlaybackView>,
    zones: Mutex<Vec<Zone>>,
    settings: Mutex<SonosSettings>,
    player_ip: Mutex<Option<String>>,
    reconnect: AtomicBool,
}

impl Shared {
    pub fn new(settings: SonosSettings) -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(PlaybackView::new(Status::Searching, "", None, None)),
            zones: Mutex::new(Vec::new()),
            settings: Mutex::new(settings),
            player_ip: Mutex::new(None),
            reconnect: AtomicBool::new(false),
        })
    }

    pub fn current(&self) -> PlaybackView {
        lock(&self.current).clone()
    }

    pub fn zones(&self) -> Vec<Zone> {
        lock(&self.zones).clone()
    }

    /// 部屋や IP の設定が変わったら次の周回で接続し直す.
    pub fn apply_settings(&self, settings: SonosSettings) {
        let mut cur = lock(&self.settings);
        if cur.room() != settings.room() || cur.ip() != settings.ip() {
            self.reconnect.store(true, Ordering::SeqCst);
        }
        *cur = settings;
    }

    /// ゾーン一覧だけを裏で取り直す (トレイのメニューを開いたとき用).
    pub fn refresh_zones(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        std::thread::spawn(move || {
            let seed = lock(&shared.player_ip).clone().or_else(|| lock(&shared.settings).ip().map(str::to_string));
            if let Ok(z) = sonos::find_zones(seed.as_deref()) {
                *lock(&shared.zones) = z;
            }
        });
    }
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub type Sink = Box<dyn Fn(&PlaybackView) + Send>;

pub fn spawn(shared: Arc<Shared>, rx: Receiver<Msg>, sink: Sink) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("sonos-monitor".into())
        .spawn(move || {
            let mut m = Monitor {
                shared,
                rx,
                sink,
                pending: VecDeque::new(),
                quit: false,
                player: None,
                shown: None,
                blank_polls: 0,
                last_follow_check: None,
                services: HashMap::new(),
                provider_cache: None,
            };
            m.run();
        })
        .expect("failed to start monitor thread")
}

struct Monitor {
    shared: Arc<Shared>,
    rx: Receiver<Msg>,
    sink: Sink,
    pending: VecDeque<Command>,
    quit: bool,
    player: Option<Player>,
    shown: Option<Arc<NowPlaying>>,
    blank_polls: u32,
    last_follow_check: Option<Instant>,
    services: HashMap<u32, String>,
    provider_cache: Option<(String, Option<String>)>,
}

impl Monitor {
    fn run(&mut self) {
        let mut failures = 0;
        while !self.quit {
            // ここで落ちると常駐ごと止まるので、パニックしても記録して続ける
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.step(&mut failures)));
            if step.is_err() {
                crate::error!("見張りのループで想定外のエラー");
                self.wait(Duration::from_secs(3));
            }
        }
    }

    fn step(&mut self, failures: &mut u32) {
        let settings = lock(&self.shared.settings).clone();
        if self.shared.reconnect.swap(false, Ordering::SeqCst) {
            self.player = None;
        }

        if self.player.is_none() {
            if !self.connect(&settings) {
                self.wait(Duration::from_secs(5));
                return;
            }
            *failures = 0;
        }

        if self.run_commands() {
            std::thread::sleep(Duration::from_millis(400)); // Sonos が反映するまで少し待つ
        }

        let Some(player) = self.player.as_mut() else { return };
        match player.now_playing() {
            Ok(np) => {
                *failures = 0;
                let playing = np.is_playing();
                self.process(np);
                if !playing {
                    self.maybe_follow(&settings);
                }
                let interval = settings.poll_interval_seconds.clamp(0.25, 30.0);
                self.wait(Duration::from_secs_f64(interval));
            }
            Err(e) => {
                *failures += 1;
                if *failures >= FAILURES_BEFORE_RESCAN {
                    warn!("応答なし: {e} — 探し直します");
                    self.player = None;
                    self.shown = None;
                    self.publish(PlaybackView::new(Status::Searching, "", None, Some("Sonos を探しています".into())));
                }
                self.wait(Duration::from_secs(1));
            }
        }
    }

    /// 指定の時間だけ待つ. ボタンが押されたり設定が変わったりしたらすぐ起きる.
    fn wait(&mut self, timeout: Duration) {
        match self.rx.recv_timeout(timeout) {
            Ok(Msg::Command(c)) => self.pending.push_back(c),
            Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => self.quit = true,
        }
        // 溜まっている分も受け取っておく
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Command(c) => self.pending.push_back(c),
                Msg::Wake => {}
                Msg::Quit => self.quit = true,
            }
        }
    }

    fn connect(&mut self, settings: &SonosSettings) -> bool {
        if self.shared.current().status != Status::Searching {
            self.publish(PlaybackView::new(Status::Searching, "", None, Some("Sonos を探しています".into())));
        }
        let result = sonos::find_zones(settings.ip()).and_then(|zones| {
            *lock(&self.shared.zones) = zones.clone();
            sonos::pick_player(&zones, settings.room())
        });
        match result {
            Ok(player) => {
                info!("接続: {} ({})", player.name(), player.ip());
                self.services = match sonos::music_services(player.ip()) {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("サービスの一覧を取れませんでした (出どころの名前は一部しか出ません): {e}");
                        HashMap::new()
                    }
                };
                *lock(&self.shared.player_ip) = Some(player.ip().to_string());
                let name = player.name().to_string();
                self.player = Some(player);
                self.shown = None;
                self.blank_polls = 0;
                self.provider_cache = None;
                self.publish(PlaybackView::new(Status::Connected, &name, None, None));
                true
            }
            Err(SonosError(msg)) => {
                let cur = self.shared.current();
                if cur.status != Status::NotFound || cur.message.as_deref() != Some(msg.as_str()) {
                    warn!("{msg}");
                }
                self.publish(PlaybackView::new(Status::NotFound, "", None, Some(msg)));
                false
            }
        }
    }

    /// Follow 時、今のゾーンが止まっていたら再生中のゾーンへ移る (10 秒に 1 回まで).
    fn maybe_follow(&mut self, settings: &SonosSettings) {
        if !settings.follow || settings.room().is_some() {
            return;
        }
        if self.last_follow_check.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return;
        }
        self.last_follow_check = Some(Instant::now());
        let Some(current) = &self.player else { return };
        let Ok(zones) = sonos::find_zones(Some(current.ip())) else { return };
        *lock(&self.shared.zones) = zones.clone();
        if let Ok(candidate) = sonos::pick_player(&zones, None)
            && candidate.zone.uuid != current.zone.uuid
        {
            info!("ゾーン切替: {} → {}", current.name(), candidate.name());
            *lock(&self.shared.player_ip) = Some(candidate.ip().to_string());
            self.player = Some(candidate);
            self.shown = None;
            self.provider_cache = None;
        }
    }

    /// 溜まった操作を Sonos に送る. 何か送ったら true.
    fn run_commands(&mut self) -> bool {
        let mut acted = false;
        while let Some(cmd) = self.pending.pop_front() {
            let Some(player) = &self.player else { continue };
            let result = match cmd {
                Command::Play => player.play(),
                Command::Pause => player.pause(),
                Command::TogglePlayPause => {
                    if self.shared.current().track.is_some_and(|t| t.is_playing()) {
                        player.pause()
                    } else {
                        player.play()
                    }
                }
                Command::Stop => player.stop(),
                Command::Next => player.next(),
                Command::Previous => player.previous(),
                Command::Seek(pos) => player.seek(pos),
            };
            match result {
                Ok(()) => {
                    info!("操作 → {cmd:?}");
                    acted = true;
                }
                Err(e) => warn!("操作できませんでした ({cmd:?}): {e}"),
            }
        }
        acted
    }

    /// 曲の出どころを調べる. 同じ URI の間は覚えておく.
    fn provider_for(&mut self, np: &NowPlaying) -> Option<String> {
        if let Some((uri, p)) = &self.provider_cache
            && *uri == np.track_uri
        {
            return provider::refine(p.clone(), np.tiid.as_deref());
        }
        let mut found = provider::identify(&np.track_uri, &self.services);
        if found.is_none()
            && let Some(player) = &self.player
            && let Ok(container) = player.media_uri()
        {
            // 曲の URI に手がかりが無くても、プレイリストやラジオ局の URI にはあることが多い
            found = provider::identify(&container, &self.services);
        }
        if found.is_none() && np.has_track() {
            info!("出どころ不明: {}", crate::util::shorten(&np.track_uri, 120));
        }
        self.provider_cache = Some((np.track_uri.clone(), found.clone()));
        provider::refine(found, np.tiid.as_deref())
    }

    fn process(&mut self, mut np: NowPlaying) {
        // ライン入力 / TV 入力のようにメタデータを持たないソースは表示そのものを消す。
        // 曲の切り替わりで一瞬だけ空になることがあるので、少し様子を見てから隠す。
        if !np.has_track() {
            self.blank_polls += 1;
            if self.blank_polls == BLANK_GRACE && self.shown.is_some() {
                info!("非表示: {} ({})", np.source_label(), crate::util::shorten(&np.track_uri, 60));
                self.shown = None;
                let label = np.source_label().to_string();
                self.publish(PlaybackView::new(Status::Connected, &np.zone_name, None, Some(label)));
            }
            // 猶予中は直前の曲をそのまま出しておく。空のメタデータは決して流さない。
            return;
        }

        self.blank_polls = 0;
        np.provider = self.provider_for(&np);
        let changed = self.shown.as_ref().is_none_or(|s| s.key() != np.key());
        if changed {
            let artist = if np.artist.is_empty() { "不明" } else { &np.artist };
            let source = np.provider.as_deref().map(|p| format!(" ({p})")).unwrap_or_default();
            info!("♪ {} — {artist} [{}]{source}", np.title, np.zone_name);
        }
        if self.shown.as_ref().is_none_or(|s| s.state != np.state) {
            info!("状態: {}", np.state);
        }
        let np = Arc::new(np);
        self.shown = Some(Arc::clone(&np));
        let zone = np.zone_name.clone();
        self.publish(PlaybackView::new(Status::Connected, &zone, Some(np), None));
    }

    fn publish(&self, view: PlaybackView) {
        *lock(&self.shared.current) = view.clone();
        (self.sink)(&view);
    }
}

/// 操作を送る口.
#[derive(Clone)]
pub struct Commands(pub Sender<Msg>);

impl Commands {
    pub fn send(&self, cmd: Command) {
        let _ = self.0.send(Msg::Command(cmd));
    }
}
