//! Discord に出すジャケット画像の「インターネットから見える URL」を用意する.
//!
//! Sonos が返す画像 URL は LAN 内 (http://192.168.x.x:1400/getaa?...) なので Discord からは取れない。
//! 上から順に試す:
//!   1. 画像 URL がもともと公開 https なら、そのまま使う (ラジオ局のロゴなど)
//!   2. Sonos の画像そのものをアップロードする (アップロード先の API キーがあるときだけ)。
//!      AirPlay では送り元が渡した画像しか無いので、本物のジャケットを確実に出せるのはこれだけ
//!   3. iTunes Search API でアルバムを探して、Apple の CDN の画像 URL を使う (キー不要)
//!
//! 見つけた URL は %LOCALAPPDATA%\Roomtone\artwork-cache.json に残し、起動し直しても使い回す。

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;
use windows::Win32::Globalization::{GetUserDefaultLocaleName, NormalizationKC, NormalizeString};
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};

use crate::settings::ArtworkSettings;
use crate::sonos::NowPlaying;
use crate::util::url_encode;
use crate::{info, warn};

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const CACHE_LIMIT: usize = 5000;

pub static WEB: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .user_agent(concat!("Roomtone/", env!("CARGO_PKG_VERSION")))
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .build()
        .into()
});

pub struct Artwork {
    cache: HashMap<String, String>,
    /// iTunes で見つからなかったもの. 起動中だけ覚えておく (後で iTunes に載るかもしれないので保存はしない)
    itunes_misses: HashSet<String>,
    country: String,
}

impl Artwork {
    pub fn new() -> Self {
        let cache = std::fs::read_to_string(cache_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self { cache, itunes_misses: HashSet::new(), country: user_country() }
    }

    pub fn resolve(&mut self, np: &NowPlaying, settings: &ArtworkSettings) -> Option<String> {
        if is_public_https(&np.art_url) {
            return Some(np.art_url.clone());
        }

        // Apple Music の曲番号が分かっていれば、その曲そのもののジャケットを引く (名前で探すより確実)
        if settings.use_itunes_search
            && let Some(id) = crate::provider::apple_music_id(np.tiid.as_deref())
        {
            let key = format!("itunes-id:{id}");
            if let Some(url) = self.cache.get(&key) {
                return Some(url.clone());
            }
            if !self.itunes_misses.contains(&key) {
                match self.lookup_itunes(id) {
                    Ok(Some(url)) => {
                        info!("アートワーク (Apple Music の曲番号): {url}");
                        self.remember(key, url.clone());
                        return Some(url);
                    }
                    Ok(None) => {
                        self.itunes_misses.insert(key);
                    }
                    Err(e) => {
                        // 失敗も起動中は覚えておく (一時停止のたびに問い合わせ直さない)
                        warn!("iTunes の曲番号での検索に失敗: {e}");
                        self.itunes_misses.insert(key);
                    }
                }
            }
        }

        if !np.art_url.is_empty()
            && let Some(key) = settings.free_image_api_key()
        {
            match self.upload(&np.art_url, &key) {
                Ok(Some(url)) => return Some(url),
                Ok(None) => {}
                Err(e) => warn!("アートワークのアップロードに失敗 (freeimage): {e}"),
            }
        }

        if settings.use_itunes_search && (!np.artist.is_empty() || !np.album.is_empty()) {
            // 同じアルバムの曲なら使い回す。アルバム名が無いものは曲単位。
            let key = if np.album.is_empty() {
                format!("itunes:{}\u{1}\u{1}{}", np.artist, np.title)
            } else {
                format!("itunes:{}\u{1}{}", np.artist, np.album)
            };
            if let Some(url) = self.cache.get(&key) {
                return Some(url.clone());
            }
            if self.itunes_misses.contains(&key) {
                return None;
            }
            match self.search_itunes(np) {
                Ok(Some(url)) => {
                    info!("アートワーク (iTunes): {url}");
                    self.remember(key, url.clone());
                    return Some(url);
                }
                Ok(None) => {
                    let what = if np.album.is_empty() { &np.title } else { &np.album };
                    info!("アートワークなし: iTunes に「{what}」が見つかりません");
                    self.itunes_misses.insert(key);
                }
                Err(e) => warn!("iTunes 検索に失敗: {e}"),
            }
        }
        None
    }

    fn remember(&mut self, key: String, url: String) {
        if self.cache.len() >= CACHE_LIMIT {
            self.cache.clear();
        }
        self.cache.insert(key, url);
        let path = cache_path();
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_string(&self.cache).map_err(std::io::Error::other)?)?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = result {
            warn!("アートワークのキャッシュを保存できませんでした: {e}");
        }
    }

    // -- アップロード ---------------------------------------------------------

    /// LAN 内の取得なので毎曲取っても軽い. 中身のハッシュで、上げたことのある画像か調べる.
    fn upload(&mut self, source: &str, api_key: &str) -> Result<Option<String>, String> {
        let image = get_bytes(source)?;
        let hash = sha256_hex(&image).chars().take(32).collect::<String>();
        let cache_key = format!("freeimage:{hash}");
        if let Some(url) = self.cache.get(&cache_key) {
            return Ok(Some(url.clone()));
        }

        let boundary = format!("----Roomtone{hash}");
        let mut body = Vec::with_capacity(image.len() + 1024);
        for (name, value) in [("key", api_key), ("action", "upload"), ("format", "json")] {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"source\"; filename=\"{hash}.jpg\"\r\n\
                 Content-Type: {}\r\n\r\n",
                image_type(&image)
            )
            .as_bytes(),
        );
        body.extend_from_slice(&image);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut resp = WEB
            .post("https://freeimage.host/api/1/upload")
            .content_type(format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            warn!("アップロードが拒否されました: HTTP {}", resp.status().as_u16());
            return Ok(None);
        }
        let json: Value = serde_json::from_str(&resp.body_mut().read_to_string().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let url = json["image"]["url"].as_str().filter(|u| u.starts_with("https://")).map(str::to_string);
        if let Some(url) = &url {
            info!("アートワーク (アップロード: freeimage): {url}");
            self.remember(cache_key, url.clone());
        }
        Ok(url)
    }

    // -- iTunes Search API ---------------------------------------------------

    fn lookup_itunes(&self, id: &str) -> Result<Option<String>, String> {
        let url = format!("https://itunes.apple.com/lookup?id={}&country={}", url_encode(id), self.country);
        let json = get_json(&url)?;
        Ok(json["results"]
            .as_array()
            .and_then(|r| r.first())
            .and_then(|r| r["artworkUrl100"].as_str())
            .filter(|a| a.starts_with("https://"))
            .map(|a| a.replace("100x100bb", "512x512bb")))
    }

    fn search_itunes(&self, np: &NowPlaying) -> Result<Option<String>, String> {
        // アルバム名があればアルバムで、無ければ曲名で探す
        let by_album = !np.album.is_empty();
        let term = if by_album { format!("{} {}", np.artist, np.album) } else { format!("{} {}", np.artist, np.title) };
        let entity = if by_album { "album" } else { "song" };
        let url = format!(
            "https://itunes.apple.com/search?media=music&entity={entity}&limit=10&country={}&term={}",
            self.country,
            url_encode(term.trim())
        );
        let json = get_json(&url)?;
        let results = json["results"].as_array().cloned().unwrap_or_default();

        // アルバム名 (曲名) が一致するものだけを使う。アーティスト名だけ合う別のアルバムは使わない
        // (iTunes に無い個人の曲で、同じアーティストの別のジャケットが出てしまうため)
        let wanted = normalize(if by_album { &np.album } else { &np.title });
        if wanted.is_empty() {
            return Ok(None);
        }
        let field = if by_album { "collectionName" } else { "trackName" };
        let artist = normalize(&np.artist);
        let prop = |r: &Value, name: &str| r[name].as_str().unwrap_or_default().to_string();
        let same_name = |r: &&Value| normalize(&prop(r, field)) == wanted;
        let best = results
            .iter()
            .filter(same_name)
            .find(|r| normalize(&prop(r, "artistName")).contains(&artist))
            .or_else(|| results.iter().find(same_name));
        Ok(best
            .map(|r| prop(r, "artworkUrl100"))
            .filter(|a| a.starts_with("https://"))
            .map(|a| a.replace("100x100bb", "512x512bb")))
    }
}

fn cache_path() -> PathBuf {
    crate::util::local_dir().join("artwork-cache.json")
}

fn get_json(url: &str) -> Result<Value, String> {
    let mut resp = WEB.get(url).call().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let text = resp.body_mut().with_config().limit(MAX_IMAGE_BYTES).read_to_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut resp = WEB.get(url).call().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    resp.body_mut().with_config().limit(MAX_IMAGE_BYTES).read_to_vec().map_err(|e| e.to_string())
}

fn image_type(data: &[u8]) -> &'static str {
    match data {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'G', b'I', b'F', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => "image/jpeg",
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    if status.is_err() {
        // ハッシュが取れないことはまず無いが、念のため長さで代用する (キャッシュが効かないだけ)
        return format!("{:064x}", data.len());
    }
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// iTunes の国コード. Windows の地域設定 (ja-JP → JP) から決める.
fn user_country() -> String {
    let mut buf = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
    let name = String::from_utf16_lossy(&buf[..(len.max(1) as usize - 1).min(buf.len())]);
    name.rsplit('-')
        .next()
        .filter(|c| c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic()))
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or_else(|| "US".into())
}

/// 大文字小文字、全角半角、括弧の注記 (Remastered など) の違いを吸収して比べる.
fn normalize(s: &str) -> String {
    let mut s = nfkc(s).to_lowercase();
    if let Some(cut) = s.find(['(', '[']).filter(|&i| i > 0) {
        s.truncate(cut);
    }
    s.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn nfkc(s: &str) -> String {
    let src: Vec<u16> = s.encode_utf16().collect();
    if src.is_empty() {
        return String::new();
    }
    let mut dst = vec![0u16; src.len() * 4 + 16];
    let n = unsafe { NormalizeString(NormalizationKC, &src, Some(&mut dst)) };
    if n <= 0 {
        return s.to_string();
    }
    String::from_utf16_lossy(&dst[..n as usize])
}

/// LAN の外から見える https か (Discord がそのまま取りに行ける URL か).
fn is_public_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.split(':').next().unwrap_or_default();
    if host.is_empty() || host.starts_with('[') {
        return false;
    }
    match host.parse::<Ipv4Addr>() {
        Ok(ip) => !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()),
        Err(_) => !host.to_ascii_lowercase().ends_with(".local") && host.contains('.'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_https() {
        assert!(is_public_https("https://cdn-profiles.tunein.com/s1/images/logo.png"));
        assert!(!is_public_https("http://example.com/a.png"));
        assert!(!is_public_https("https://192.168.1.9:1400/getaa?u=1"));
        assert!(!is_public_https("https://sonos.local/a"));
    }

    #[test]
    fn normalizes_for_comparison() {
        assert_eq!(normalize("ＡＢＣ (Remastered 2020)"), "abc");
        assert_eq!(normalize("『バッハの旋律を夜に聴いたせいです。』"), "バッハの旋律を夜に聴いたせいです");
    }

    #[test]
    fn sha256_known() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
