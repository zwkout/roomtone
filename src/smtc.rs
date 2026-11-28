//! Windows の SMTC (System Media Transport Controls) に Sonos の再生状態を出す.
//!
//! SMTC = 音量キーを押したときのオーバーレイ、クイック設定のメディアパネル、ロック画面の枠。
//! デスクトップアプリには CoreWindow が無いので、MediaPlayer が持つ SMTC を借り、
//! CommandManager を切って表示だけ手動で制御する。
//! アプリ名とアイコンは、プロセスの AUMID とスタートメニューのショートカットから逆引きされる
//! ([`crate::identity`])。
//!
//! すべて専用のスレッドで扱う (WinRT のオブジェクトを 1 か所に閉じ込める)。

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
use windows::Media::Playback::MediaPlayer;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{HSTRING, Result};

use crate::monitor::{Command, Commands, PlaybackView};
use crate::sonos::{NowPlaying, TrackKey};
use crate::{identity, warn};

/// Windows の一覧に載っているかを確かめる間隔.
const WATCH_INTERVAL: Duration = Duration::from_secs(5);

pub enum Msg {
    Update(PlaybackView),
    Enable(bool),
    Quit,
}

pub fn spawn(rx: Receiver<Msg>, commands: Commands) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("smtc".into())
        .spawn(move || {
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            let mut out = Output {
                commands,
                live: None,
                enabled: false,
                visible: false,
                track: None,
                last_key: None,
                last_state: None,
                last_actions: None,
                sessions: None,
                missing_checks: 0,
            };
            out.run(rx);
            out.destroy();
        })
        .expect("failed to start SMTC thread")
}

struct Live {
    _player: MediaPlayer,
    smtc: SystemMediaTransportControls,
    button_token: i64,
    seek_token: i64,
}

struct Output {
    commands: Commands,
    live: Option<Live>,
    enabled: bool,
    visible: bool,
    track: Option<Arc<NowPlaying>>,
    last_key: Option<TrackKey>,
    last_state: Option<String>,
    last_actions: Option<Vec<String>>,
    sessions: Option<GlobalSystemMediaTransportControlsSessionManager>,
    missing_checks: u32,
}

impl Output {
    fn run(&mut self, rx: Receiver<Msg>) {
        loop {
            match rx.recv_timeout(WATCH_INTERVAL) {
                Ok(Msg::Update(view)) => {
                    self.track = view.track;
                    self.apply_logged();
                }
                Ok(Msg::Enable(on)) => self.set_enabled(on),
                Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => self.watch(),
            }
        }
    }

    fn set_enabled(&mut self, on: bool) {
        if on == self.enabled {
            return;
        }
        self.enabled = on;
        if on {
            self.create_logged();
            self.apply_logged();
        } else {
            self.destroy();
        }
    }

    fn create_logged(&mut self) {
        if let Err(e) = self.create() {
            warn!("Windows のメディア表示を作れませんでした: {e}");
            self.live = None;
        }
    }

    fn create(&mut self) -> Result<()> {
        let player = MediaPlayer::new()?;
        // これを切らないと MediaPlayer 自身の再生状態で SMTC が上書きされる
        player.CommandManager()?.SetIsEnabled(false)?;
        let smtc = player.SystemMediaTransportControls()?;
        // 最初の曲情報が揃うまでは出さない (空の枠が一瞬映るのを防ぐ)
        smtc.SetIsEnabled(false)?;
        smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        let updater = smtc.DisplayUpdater()?;
        updater.SetType(MediaPlaybackType::Music)?;
        updater.SetAppMediaId(&HSTRING::from(crate::util::APP_NAME))?;

        let commands = self.commands.clone();
        let button_token = smtc.ButtonPressed(&TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let cmd = match args.Button()? {
                    SystemMediaTransportControlsButton::Play => Some(Command::Play),
                    SystemMediaTransportControlsButton::Pause => Some(Command::Pause),
                    SystemMediaTransportControlsButton::Stop => Some(Command::Stop),
                    SystemMediaTransportControlsButton::Next => Some(Command::Next),
                    SystemMediaTransportControlsButton::Previous => Some(Command::Previous),
                    _ => None,
                };
                if let Some(cmd) = cmd {
                    commands.send(cmd);
                }
            }
            Ok(())
        }))?;

        let commands = self.commands.clone();
        let seek_token = smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        >::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let ticks = args.RequestedPlaybackPosition()?.Duration.max(0) as u64;
                commands.send(Command::Seek(Duration::from_nanos(ticks * 100)));
            }
            Ok(())
        }))?;

        self.live = Some(Live { _player: player, smtc, button_token, seek_token });
        self.visible = false;
        self.reset_cache();
        Ok(())
    }

    fn destroy(&mut self) {
        if let Some(live) = self.live.take() {
            let s = &live.smtc;
            let _ = s.RemoveButtonPressed(live.button_token);
            let _ = s.RemovePlaybackPositionChangeRequested(live.seek_token);
            let cleanup = || -> Result<()> {
                let u = s.DisplayUpdater()?;
                u.ClearAll()?;
                u.Update()?;
                s.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                s.SetIsEnabled(false)
            };
            if let Err(e) = cleanup() {
                warn!("SMTC の後片付けに失敗: {e}");
            }
        }
        self.visible = false;
    }

    fn reset_cache(&mut self) {
        self.last_key = None;
        self.last_state = None;
        self.last_actions = None;
    }

    fn apply_logged(&mut self) {
        if let Err(e) = self.apply() {
            crate::error!("SMTC の更新に失敗: {e}");
            self.reset_cache();
        }
    }

    fn apply(&mut self) -> Result<()> {
        let Some(live) = &self.live else { return Ok(()) };
        let smtc = live.smtc.clone();
        let Some(np) = self.track.clone() else {
            if self.visible {
                // IsEnabled = false で Windows 側の一覧から消える (空の枠が残らない)
                let u = smtc.DisplayUpdater()?;
                u.ClearAll()?;
                u.Update()?;
                smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                smtc.SetIsEnabled(false)?;
                self.visible = false;
                self.reset_cache();
            }
            return Ok(());
        };

        if !self.visible {
            smtc.SetIsEnabled(true)?;
            self.visible = true;
        }

        if self.last_state.as_deref() != Some(np.state.as_str()) {
            smtc.SetPlaybackStatus(match np.state.as_str() {
                "PLAYING" => MediaPlaybackStatus::Playing,
                "PAUSED_PLAYBACK" => MediaPlaybackStatus::Paused,
                "TRANSITIONING" => MediaPlaybackStatus::Changing,
                "NO_MEDIA_PRESENT" => MediaPlaybackStatus::Closed,
                _ => MediaPlaybackStatus::Stopped,
            })?;
            self.last_state = Some(np.state.clone());
        }

        if self.last_actions.as_ref() != Some(&np.actions) {
            smtc.SetIsPlayEnabled(np.can("Play"))?;
            smtc.SetIsPauseEnabled(np.can("Pause"))?;
            smtc.SetIsNextEnabled(np.can("Next"))?;
            smtc.SetIsPreviousEnabled(np.can("Previous"))?;
            smtc.SetIsStopEnabled(np.can("Stop"))?;
            self.last_actions = Some(np.actions.clone());
        }

        let key = np.key();
        if self.last_key.as_ref() != Some(&key) {
            let u = smtc.DisplayUpdater()?;
            u.SetType(MediaPlaybackType::Music)?;
            let m = u.MusicProperties()?;
            m.SetTitle(&HSTRING::from(&np.title))?;
            m.SetArtist(&HSTRING::from(&np.artist))?;
            m.SetAlbumArtist(&HSTRING::from(&np.artist))?;
            m.SetAlbumTitle(&HSTRING::from(&np.album))?;
            // Sonos の getaa URL をそのまま渡して Windows に取りに行かせる
            let thumb = if np.art_url.starts_with("http://") || np.art_url.starts_with("https://") {
                Uri::CreateUri(&HSTRING::from(&np.art_url))
                    .and_then(|uri| RandomAccessStreamReference::CreateFromUri(&uri))
                    .ok()
            } else {
                None
            };
            u.SetThumbnail(thumb.as_ref())?;
            u.Update()?;
            self.last_key = Some(key);
        }

        if np.duration > 0.0 {
            let end = ticks(np.position.max(np.duration));
            let can_seek = np.can("Seek") || np.can("X_DLNA_SeekTime");
            let t = SystemMediaTransportControlsTimelineProperties::new()?;
            t.SetStartTime(ticks(0.0))?;
            t.SetMinSeekTime(ticks(0.0))?;
            t.SetPosition(ticks(np.position.max(0.0)))?;
            t.SetEndTime(end)?;
            t.SetMaxSeekTime(if can_seek { end } else { ticks(0.0) })?;
            smtc.UpdateTimelineProperties(&t)?;
        }
        Ok(())
    }

    /// 表示しているつもりなのに Windows の一覧 (フライアウトや FluentFlyout が見ているもの) から
    /// 消えていたら、MediaPlayer ごと作り直して出し直す.
    fn watch(&mut self) {
        if self.enabled && self.live.is_none() {
            // 前回の作り直しが途中で失敗していたらやり直す
            self.recreate();
            return;
        }
        if !self.visible {
            self.missing_checks = 0;
            return;
        }
        match self.registered() {
            Ok(true) => self.missing_checks = 0,
            Ok(false) => {
                // 出した直後は載るまで少しかかるので、2 回続けて居なかったら作り直す
                self.missing_checks += 1;
                if self.missing_checks >= 2 {
                    self.missing_checks = 0;
                    let title = self.track.as_ref().map(|t| t.title.as_str()).unwrap_or("曲なし");
                    warn!("Windows のメディア一覧から消えていたので作り直します ({title})");
                    self.recreate();
                }
            }
            Err(e) => {
                // 一覧の取得に失敗したら次の回に取り直す
                self.sessions = None;
                warn!("Windows のメディア一覧を確かめられませんでした: {e}");
            }
        }
    }

    fn registered(&mut self) -> Result<bool> {
        if self.sessions.is_none() {
            self.sessions = Some(GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.join()?);
        }
        let Some(manager) = &self.sessions else { return Ok(false) };
        for session in manager.GetSessions()? {
            if session.SourceAppUserModelId()?.to_string().eq_ignore_ascii_case(identity::AUMID) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn recreate(&mut self) {
        self.destroy();
        self.create_logged();
        self.apply_logged();
    }
}

fn ticks(seconds: f64) -> TimeSpan {
    TimeSpan { Duration: (seconds * 10_000_000.0) as i64 }
}
