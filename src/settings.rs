//! 設定は %APPDATA%\Roomtone\settings.json に置く (リポジトリの外).
//!
//! 画像アップロード用の API キーだけは平文で持たない。`freeImageApiKey` に平文で書いて保存すると、
//! 次に読み込んだときに Windows の DPAPI (今の Windows ユーザーでしか戻せない) で暗号化して
//! `freeImageApiKeyProtected` に移し、平文の欄は空に戻す。

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

use crate::{info, warn};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub sonos: SonosSettings,
    pub windows: WindowsSettings,
    pub discord: DiscordSettings,
    pub artwork: ArtworkSettings,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SonosSettings {
    /// 部屋名 (部分一致). None なら再生中のゾーンを自動で選ぶ.
    pub room: Option<String>,
    /// SSDP が通らない環境向けに Sonos の IP を直接指定する.
    pub ip: Option<String>,
    pub poll_interval_seconds: f64,
    /// 今のゾーンが止まっていたら、再生中の別ゾーンへ自動で移る.
    pub follow: bool,
}

impl Default for SonosSettings {
    fn default() -> Self {
        Self { room: None, ip: None, poll_interval_seconds: 1.0, follow: false }
    }
}

impl SonosSettings {
    pub fn room(&self) -> Option<&str> {
        self.room.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn ip(&self) -> Option<&str> {
        self.ip.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WindowsSettings {
    pub enabled: bool,
}

impl Default for WindowsSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscordSettings {
    pub enabled: bool,
    /// Discord Developer Portal のアプリの Application ID. 秘密の値ではない.
    pub client_id: String,
    /// ジャケットが見つからないときに出す画像 (Art Assets のキー).
    pub fallback_image_key: String,
    /// 一時停止中もプレゼンスを残すか.
    pub show_when_paused: bool,
    /// 「Spotify を再生中」のように、カードの見出しを曲の出どころの名前にする.
    pub show_provider: bool,
    /// 送り元のアプリを見分けられない AirPlay のときの見出し (例 "Apple Music"). 空なら「AirPlay」.
    /// iPhone のミュージックでも、ライブラリの曲は Spotify と同じ形の番号しか来ないため.
    pub airplay_name: String,
}

impl Default for DiscordSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: String::new(),
            fallback_image_key: "no_cover".into(),
            show_when_paused: false,
            show_provider: true,
            airplay_name: String::new(),
        }
    }
}

impl DiscordSettings {
    /// カードの見出しに出す名前. 見分けられなかった AirPlay だけ設定の名前に置き換える.
    pub fn provider_name<'a>(&'a self, provider: &'a str) -> &'a str {
        let custom = self.airplay_name.trim();
        if provider == "AirPlay" && !custom.is_empty() { custom } else { provider }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ArtworkSettings {
    /// iTunes Search API でジャケット画像の公開 URL を探す (キー不要).
    pub use_itunes_search: bool,
    /// 平文で書くための欄. 読み込み時に暗号化して空にする.
    pub free_image_api_key: String,
    /// DPAPI で暗号化した API キー (base64). 手で編集しない.
    pub free_image_api_key_protected: String,
}

impl Default for ArtworkSettings {
    fn default() -> Self {
        Self { use_itunes_search: true, free_image_api_key: String::new(), free_image_api_key_protected: String::new() }
    }
}

/// 旧名 (SonosMod) のまま. 変えると、引っ越してきた設定の API キーが戻せなくなる.
const ENTROPY: &[u8] = b"SonosMod.freeimage";

impl ArtworkSettings {
    /// 平文のキーがあれば暗号化して移す. 移したら true.
    fn protect_plaintext_key(&mut self) -> bool {
        let plain = self.free_image_api_key.trim();
        if plain.is_empty() {
            return false;
        }
        match dpapi(plain.as_bytes(), true) {
            Some(cipher) => {
                self.free_image_api_key_protected = crate::util::base64_encode(&cipher);
                self.free_image_api_key.clear();
                true
            }
            None => false,
        }
    }

    /// 復号した API キー. 未設定や復号できない (別ユーザー/別 PC) ときは None.
    pub fn free_image_api_key(&self) -> Option<String> {
        let plain = self.free_image_api_key.trim();
        if !plain.is_empty() {
            return Some(plain.to_string());
        }
        if self.free_image_api_key_protected.is_empty() {
            return None;
        }
        let key = crate::util::base64_decode(&self.free_image_api_key_protected)
            .and_then(|c| dpapi(&c, false))
            .and_then(|p| String::from_utf8(p).ok());
        if key.is_none() {
            warn!("API キーを復号できませんでした。settings.json の freeImageApiKey に入れ直してください");
        }
        key
    }
}

fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let entropy = CRYPT_INTEGER_BLOB { cbData: ENTROPY.len() as u32, pbData: ENTROPY.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let result = if protect {
            CryptProtectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        result.ok()?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        Some(bytes)
    }
}

pub fn file_path() -> PathBuf {
    crate::util::roaming_dir().join("settings.json")
}

impl Settings {
    /// 読み込む. ファイルが無ければ既定値で作る. 壊れていたら既定値で動く.
    pub fn load() -> Settings {
        let path = file_path();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let s = Settings::default();
                match s.save() {
                    Ok(()) => info!("設定ファイルを作成しました: {}", path.display()),
                    Err(e) => warn!("設定ファイルを作れませんでした: {e}"),
                }
                return s;
            }
            Err(e) => {
                crate::error!("設定ファイルを読めませんでした。既定値で動きます: {e}");
                return Settings::default();
            }
        };
        let mut settings: Settings = match serde_json::from_str(&strip_json_comments(&text)) {
            Ok(s) => s,
            Err(e) => {
                crate::error!("設定ファイルの書き方に誤りがあります。既定値で動きます: {e}");
                return Settings::default();
            }
        };
        if settings.artwork.protect_plaintext_key() {
            match settings.save() {
                Ok(()) => info!("API キーを暗号化して保存し直しました"),
                Err(e) => warn!("暗号化した API キーを保存できませんでした: {e}"),
            }
        }
        settings
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = file_path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &path)
    }
}

/// JSONC (// と /* */ のコメント、末尾のカンマ) を素の JSON にする.
fn strip_json_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                }
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            _ => out.push(c),
        }
    }
    remove_trailing_commas(&out)
}

fn remove_trailing_commas(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = src.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
        }
        if c == ',' {
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_jsonc_and_fills_defaults() {
        let text = r#"{
            // コメント
            "sonos": { "room": "Living", /* 途中 */ "follow": true, },
            "discord": { "clientId": "123", "fallbackImageKey": "a//b" },
        }"#;
        let s: Settings = serde_json::from_str(&strip_json_comments(text)).unwrap();
        assert_eq!(s.sonos.room(), Some("Living"));
        assert!(s.sonos.follow);
        assert_eq!(s.sonos.poll_interval_seconds, 1.0);
        assert_eq!(s.discord.client_id, "123");
        assert_eq!(s.discord.fallback_image_key, "a//b");
        assert!(s.windows.enabled);
        assert!(s.discord.show_provider);
    }

    #[test]
    fn airplay_name_replaces_only_plain_airplay() {
        let mut d = DiscordSettings::default();
        assert_eq!(d.provider_name("AirPlay"), "AirPlay");
        d.airplay_name = " Apple Music ".into();
        assert_eq!(d.provider_name("AirPlay"), "Apple Music");
        assert_eq!(d.provider_name("Spotify"), "Spotify");
        assert_eq!(d.provider_name("Apple Podcasts"), "Apple Podcasts");
    }

    #[test]
    fn dpapi_roundtrip() {
        let mut a = ArtworkSettings { free_image_api_key: "secret".into(), ..Default::default() };
        assert!(a.protect_plaintext_key());
        assert!(a.free_image_api_key.is_empty());
        assert_eq!(a.free_image_api_key().as_deref(), Some("secret"));
    }
}
