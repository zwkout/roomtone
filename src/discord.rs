//! Discord のリッチプレゼンスに「Spotify を再生中 / 曲名 / アーティスト」を出す.
//!
//! Discord の公式アプリとは名前付きパイプ (\\.\pipe\discord-ipc-N) で話す。
//! 1 通 = [op: u32 LE][長さ: u32 LE][JSON]。手順は「握手 (op 0) → READY を受け取る →
//! SET_ACTIVITY (op 1) を送るたびに同じ nonce の返事を受け取る」だけなので、ライブラリは使わない。
//!
//! 返事は PeekNamedPipe で届いているのを確かめてから読む (同期パイプの ReadFile は
//! 途中で止められないので、Discord が黙ると道連れになる)。
//!
//! 送り直すのは次のときだけ (Discord の更新制限は 20 秒に 5 回程度):
//!   * 曲が変わった / 再生・停止が切り替わった
//!   * 再生位置が予想から 3 秒以上ずれた (シークした)
//!   * Discord に繋がり直した / 設定が変わった

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Pipes::PeekNamedPipe;

use crate::artwork::Artwork;
use crate::settings::{ArtworkSettings, DiscordSettings};
use crate::sonos::{NowPlaying, TrackKey};
use crate::{info, warn};

/// Roomtone の Discord アプリ (Developer Portal で作ったもの). 設定の clientId が空ならこれを使う.
/// Application ID は秘密の値ではない (プレゼンスを見た人には分かる).
/// アートアセットに `roomtone` (家のアイコン) と `no_cover` (ジャケットが無いときの音符) を登録してある.
const DEFAULT_CLIENT_ID: &str = "1576300737590202399";

const DRIFT_TOLERANCE: f64 = 3.0;
/// 続けて送るときの最小の間隔 (Discord 側の制限に当たらないように).
const MIN_SEND_GAP: Duration = Duration::from_secs(2);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_AFTER: Duration = Duration::from_secs(15);

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

pub enum Msg {
    Update(Option<Arc<NowPlaying>>),
    Apply(DiscordSettings, ArtworkSettings),
    Quit,
}

pub fn spawn(rx: Receiver<Msg>) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("discord".into())
        .spawn(move || {
            let mut w = Worker::new();
            w.run(rx);
        })
        .expect("failed to start Discord thread")
}

// ----------------------------------------------------------------------------
// パイプ
// ----------------------------------------------------------------------------

struct Connection {
    pipe: File,
    nonce: u64,
}

#[derive(Debug)]
enum IpcError {
    /// 繋がっていない / 切れた.
    Disconnected(String),
    /// Discord に断られた (clientId が違うなど). しばらく繋ぎ直さない.
    Rejected(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IpcError::Disconnected(m) | IpcError::Rejected(m) => f.write_str(m),
        }
    }
}

type IpcResult<T> = Result<T, IpcError>;

fn io_err(e: std::io::Error) -> IpcError {
    IpcError::Disconnected(e.to_string())
}

impl Connection {
    /// Discord に繋いで READY を待つ. 戻り値はユーザー名.
    fn open(client_id: &str) -> IpcResult<(Connection, String)> {
        let mut last = String::from("Discord が起動していません");
        for i in 0..10 {
            let Ok(pipe) = OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{i}")) else {
                continue;
            };
            let mut conn = Connection { pipe, nonce: 0 };
            conn.write_frame(OP_HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))?;
            match conn.read_frame()? {
                (OP_FRAME, v) if v["evt"] == "READY" => {
                    let user = v["data"]["user"]["username"].as_str().unwrap_or("?").to_string();
                    return Ok((conn, user));
                }
                (OP_CLOSE, v) => {
                    return Err(IpcError::Rejected(format!(
                        "Discord に断られました: {} {}",
                        v["code"],
                        v["message"].as_str().unwrap_or_default()
                    )));
                }
                (op, _) => last = format!("Discord から想定外の返事 (op {op})"),
            }
        }
        Err(IpcError::Disconnected(last))
    }

    fn write_frame(&mut self, op: u32, body: &Value) -> IpcResult<()> {
        let data = serde_json::to_vec(body).map_err(|e| IpcError::Disconnected(e.to_string()))?;
        let mut frame = Vec::with_capacity(8 + data.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
        frame.extend_from_slice(&data);
        self.pipe.write_all(&frame).map_err(io_err)?;
        self.pipe.flush().map_err(io_err)
    }

    /// パイプに読めるバイトが何バイトあるか. 切れていたらエラー.
    fn available(&self) -> IpcResult<u32> {
        let mut avail = 0u32;
        unsafe { PeekNamedPipe(HANDLE(self.pipe.as_raw_handle()), None, 0, None, Some(&mut avail), None) }
            .map_err(|e| IpcError::Disconnected(format!("Discord との接続が切れました: {e}")))?;
        Ok(avail)
    }

    /// 1 通読む. REPLY_TIMEOUT のあいだに届かなければエラー.
    fn read_frame(&mut self) -> IpcResult<(u32, Value)> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        while self.available()? < 8 {
            if Instant::now() >= deadline {
                return Err(IpcError::Disconnected("Discord が応答しません".into()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut head = [0u8; 8];
        self.pipe.read_exact(&mut head).map_err(io_err)?;
        let op = u32::from_le_bytes(head[..4].try_into().unwrap_or_default());
        let len = u32::from_le_bytes(head[4..].try_into().unwrap_or_default()) as usize;
        if len > 1024 * 1024 {
            return Err(IpcError::Disconnected(format!("Discord から大きすぎる返事 ({len} バイト)")));
        }
        let mut data = vec![0u8; len];
        self.pipe.read_exact(&mut data).map_err(io_err)?;
        let value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        Ok((op, value))
    }

    /// 届いている分を読んで片付ける (PING への返事、切断の知らせ).
    fn poll(&mut self) -> IpcResult<()> {
        while self.available()? >= 8 {
            let (op, v) = self.read_frame()?;
            self.handle_unsolicited(op, v)?;
        }
        Ok(())
    }

    fn handle_unsolicited(&mut self, op: u32, v: Value) -> IpcResult<()> {
        match op {
            OP_PING => self.write_frame(OP_PONG, &v),
            OP_CLOSE => Err(IpcError::Disconnected(format!(
                "Discord から切断されました: {}",
                v["message"].as_str().unwrap_or_default()
            ))),
            _ => Ok(()),
        }
    }

    /// プレゼンスを出す / 消す (None). 返事を待って、断られたら記録する.
    fn set_activity(&mut self, activity: Option<Value>) -> IpcResult<()> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let mut args = json!({ "pid": std::process::id() });
        if let Some(a) = activity {
            args["activity"] = a;
        }
        self.write_frame(OP_FRAME, &json!({ "cmd": "SET_ACTIVITY", "args": args, "nonce": nonce }))?;
        loop {
            let (op, v) = self.read_frame()?;
            if op == OP_FRAME && v["nonce"] == nonce.as_str() {
                if v["evt"] == "ERROR" {
                    warn!("Discord に表示を断られました: {}", v["data"]["message"].as_str().unwrap_or("?"));
                }
                return Ok(());
            }
            self.handle_unsolicited(op, v)?;
        }
    }
}

// ----------------------------------------------------------------------------
// 表示の判断
// ----------------------------------------------------------------------------

struct Worker {
    discord: DiscordSettings,
    artwork_settings: ArtworkSettings,
    artwork: Artwork,
    latest: Option<Arc<NowPlaying>>,
    conn: Option<Connection>,
    next_connect: Instant,
    logged_failure: bool,
    dirty: bool,
    resend: bool,
    last_send: Option<Instant>,
    // 今 Discord に出しているもの
    shown_key: Option<TrackKey>,
    shown_playing: bool,
    shown_start: f64,
    shown_image: Option<String>,
}

impl Worker {
    fn new() -> Self {
        Self {
            discord: DiscordSettings { enabled: false, ..Default::default() },
            artwork_settings: ArtworkSettings::default(),
            artwork: Artwork::new(),
            latest: None,
            conn: None,
            next_connect: Instant::now(),
            logged_failure: false,
            dirty: false,
            resend: false,
            last_send: None,
            shown_key: None,
            shown_playing: false,
            shown_start: 0.0,
            shown_image: None,
        }
    }

    fn client_id(&self) -> Option<String> {
        let id = self.discord.client_id.trim();
        let id = if id.is_empty() { DEFAULT_CLIENT_ID } else { id };
        (self.discord.enabled && !id.is_empty()).then(|| id.to_string())
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        loop {
            let timeout = self.next_timeout();
            let first = match rx.recv_timeout(timeout) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Msg::Quit),
            };
            // 溜まった知らせはまとめて 1 回で処理する
            for msg in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                if !self.handle(msg) {
                    self.shutdown();
                    return;
                }
            }

            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.step(&rx)));
            if step.is_err() {
                crate::error!("Discord の更新で想定外のエラー");
                self.disconnect(Duration::from_secs(5));
            }
        }
    }

    fn next_timeout(&self) -> Duration {
        if self.conn.is_some() && self.dirty {
            let wait = self.last_send.map_or(Duration::ZERO, |t| MIN_SEND_GAP.saturating_sub(t.elapsed()));
            return wait.max(Duration::from_millis(10));
        }
        if self.conn.is_none() && self.client_id().is_some() {
            return self.next_connect.saturating_duration_since(Instant::now()).max(Duration::from_millis(10));
        }
        // 切断に気づくために、何も無くても時々様子を見る
        Duration::from_secs(15)
    }

    /// false を返したら終わる.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Update(track) => {
                self.latest = track;
                self.dirty = true;
            }
            Msg::Apply(discord, artwork) => {
                let old_id = self.client_id();
                self.discord = discord;
                self.artwork_settings = artwork;
                let new_id = self.client_id();
                if old_id != new_id {
                    if self.conn.is_some() {
                        self.clear_and_disconnect();
                    }
                    self.next_connect = Instant::now();
                    self.logged_failure = false;
                }
                if self.discord.enabled && new_id.is_none() {
                    warn!("Discord の clientId が未設定です (settings.json の discord.clientId)");
                }
                self.resend = true;
                self.dirty = true;
            }
            Msg::Quit => return false,
        }
        true
    }

    fn step(&mut self, rx: &Receiver<Msg>) {
        if self.conn.is_none() {
            self.try_connect();
        }
        if let Some(conn) = self.conn.as_mut()
            && let Err(e) = conn.poll()
        {
            info!("{e}");
            self.disconnect(Duration::from_secs(5));
        }
        let gap_ok = self.last_send.is_none_or(|t| t.elapsed() >= MIN_SEND_GAP);
        if self.conn.is_some() && self.dirty && gap_ok {
            self.dirty = false;
            if let Err(e) = self.process(rx) {
                info!("{e}");
                self.disconnect(Duration::from_secs(5));
            }
        }
    }

    fn try_connect(&mut self) {
        let Some(id) = self.client_id() else { return };
        if Instant::now() < self.next_connect {
            return;
        }
        match Connection::open(&id) {
            Ok((conn, user)) => {
                info!("Discord に接続しました ({user})");
                self.conn = Some(conn);
                self.logged_failure = false;
                self.shown_key = None;
                self.shown_image = None;
                self.resend = true;
                self.dirty = true;
            }
            Err(IpcError::Rejected(m)) => {
                warn!("{m}");
                self.next_connect = Instant::now() + Duration::from_secs(300);
            }
            Err(IpcError::Disconnected(m)) => {
                // Discord を起動していない間は何度も来るので 1 回だけ記録する
                if !self.logged_failure {
                    info!("Discord に接続できません ({m})。裏で再試行します");
                    self.logged_failure = true;
                }
                self.next_connect = Instant::now() + RECONNECT_AFTER;
            }
        }
    }

    fn disconnect(&mut self, retry_after: Duration) {
        self.conn = None;
        self.shown_key = None;
        self.next_connect = Instant::now() + retry_after;
        self.dirty = true;
    }

    fn clear_and_disconnect(&mut self) {
        if let Some(conn) = self.conn.as_mut() {
            let _ = conn.set_activity(None);
        }
        self.conn = None;
        self.shown_key = None;
    }

    fn shutdown(&mut self) {
        self.clear_and_disconnect();
    }

    fn process(&mut self, rx: &Receiver<Msg>) -> IpcResult<()> {
        let resend = std::mem::take(&mut self.resend);
        let np = self.latest.clone();
        let show = np.as_ref().is_some_and(|np| {
            np.is_playing()
                || (np.state == "TRANSITIONING" && self.shown_key.is_some())
                || (self.discord.show_when_paused && np.state == "PAUSED_PLAYBACK")
        });
        let Some(np) = np.filter(|_| show) else {
            if self.shown_key.is_some() || resend {
                self.send(None)?;
                self.shown_key = None;
            }
            return Ok(());
        };

        // 曲の切り替わり中 (TRANSITIONING) は前の曲のまま待つ
        if np.state == "TRANSITIONING" {
            return Ok(());
        }

        let start = now_secs() - np.position;
        let key = np.key();
        let track_changed = self.shown_key.as_ref() != Some(&key);
        let playing_changed = np.is_playing() != self.shown_playing;
        let drifted = np.is_playing() && (start - self.shown_start).abs() > DRIFT_TOLERANCE;
        if !track_changed && !playing_changed && !drifted && !resend {
            return Ok(());
        }

        if track_changed || self.shown_image.is_none() {
            self.shown_image = self.artwork.resolve(&np, &self.artwork_settings);
            // 画像を探している間に曲が変わっていたら、次の周回に任せる
            for msg in std::iter::from_fn(|| rx.try_recv().ok()) {
                if !self.handle(msg) {
                    self.resend = true;
                    return Ok(());
                }
            }
            if self.latest.as_ref().map(|t| t.key()) != Some(key.clone()) {
                self.shown_image = None;
                self.resend |= resend;
                return Ok(());
            }
        }

        let mut activity = json!({
            "type": 2, // Listening
            // メンバー一覧に「Listening to <曲名>」と出す (既定だとアプリ名になる)
            "status_display_type": 2,
            "details": fit(&np.title),
            "state": fit(if np.artist.is_empty() { &np.zone_name } else { &np.artist }),
        });
        // カードの見出しを「Spotify を再生中」のように、曲の出どころの名前にする
        if self.discord.show_provider
            && let Some(p) = &np.provider
        {
            activity["name"] = json!(fit(self.discord.provider_name(p)));
        }
        let image = self.shown_image.clone().or_else(|| {
            let k = self.discord.fallback_image_key.trim();
            (!k.is_empty()).then(|| k.to_string())
        });
        if let Some(image) = image {
            activity["assets"] = json!({ "large_image": image });
            if !np.album.is_empty() {
                activity["assets"]["large_text"] = json!(fit(&np.album));
            }
        }
        if np.is_playing() {
            let start_ms = (start * 1000.0) as i64;
            activity["timestamps"] = if np.duration > 0.0 {
                json!({ "start": start_ms, "end": start_ms + (np.duration * 1000.0) as i64 })
            } else {
                json!({ "start": start_ms })
            };
        }

        self.send(Some(activity))?;
        self.shown_key = Some(key);
        self.shown_playing = np.is_playing();
        self.shown_start = start;
        Ok(())
    }

    fn send(&mut self, activity: Option<Value>) -> IpcResult<()> {
        let Some(conn) = self.conn.as_mut() else { return Ok(()) };
        self.last_send = Some(Instant::now());
        conn.set_activity(activity)
    }
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// Discord の文字列は 2〜128 バイト. 1 文字のタイトルは見えない文字で埋める.
fn fit(s: &str) -> String {
    let mut s = s.trim().to_string();
    while s.chars().count() < 2 {
        s.push('\u{2800}');
    }
    if s.len() <= 128 {
        return s;
    }
    // 末尾の「…」(3 バイト) の分を空けて、文字の途中で切らないように縮める
    let mut end = 125;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_limits() {
        assert_eq!(fit("a").chars().count(), 2);
        let long = "あ".repeat(100);
        let f = fit(&long);
        assert!(f.len() <= 128);
        assert!(f.ends_with('…'));
        assert_eq!(fit("  Song  "), "Song");
    }
}
