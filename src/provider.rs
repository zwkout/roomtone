//! 曲の出どころ (Spotify、Apple Music、AirPlay など) を URI から見分ける.
//!
//! Sonos の URI には `sid=<サービス番号>` が付くことが多い。番号から名前への対応は
//! 国や機種で変わるので、Sonos 本体の一覧 ([`crate::sonos::music_services`]) で引く。
//! Spotify Connect と AirPlay は `x-sonos-vli:` (仮想ライン入力) で来るので、末尾の種類で見る。

use std::collections::HashMap;

pub fn identify(uri: &str, services: &HashMap<u32, String>) -> Option<String> {
    if uri.is_empty() {
        return None;
    }
    if let Some(name) = sid(uri).and_then(|id| services.get(&id)) {
        return Some(name.clone());
    }
    let (scheme, rest) = uri.split_once(':')?;
    match scheme {
        "x-sonos-spotify" => Some("Spotify".into()),
        "x-sonos-vli" => vli_source(rest),
        "x-sonos-htastream" | "x-rincon-stream" | "x-rincon-queue" | "x-rincon" => None,
        _ => None,
    }
}

/// AirPlay の送り元が付ける番号 (r:tiid) が何を指すか.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppleItem {
    /// Apple Music のカタログの曲. 10 桁まで (例 1819419309)
    MusicSong,
    /// Apple Podcasts のエピソード. 13 桁で 1000 から始まる (例 1000802896465)
    PodcastEpisode,
}

/// 番号の形で見分ける. Spotify などは 19 桁の別の番号を付けてくるので、どちらでもない.
/// (2026-11 に iPhone から試した結果: ミュージック / Podcast / Spotify / YouTube Music)
pub fn apple_item(tiid: &str) -> Option<AppleItem> {
    if tiid.is_empty() || !tiid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match tiid.len() {
        1..=10 => Some(AppleItem::MusicSong),
        13 if tiid.starts_with("1000") => Some(AppleItem::PodcastEpisode),
        _ => None,
    }
}

/// Apple Music の曲番号なら返す (ジャケットをその曲そのもので引くため).
pub fn apple_music_id(tiid: Option<&str>) -> Option<&str> {
    tiid.filter(|t| apple_item(t) == Some(AppleItem::MusicSong))
}

/// AirPlay の中身を見分ける. iPhone の「ミュージック」や「Podcast」から流すと番号が付くので、
/// そのアプリの名前にする. それ以外 (Spotify、YouTube Music など) は「AirPlay」のまま.
pub fn refine(found: Option<String>, tiid: Option<&str>) -> Option<String> {
    if found.as_deref() != Some("AirPlay") {
        return found;
    }
    match tiid.and_then(apple_item) {
        Some(AppleItem::MusicSong) => Some("Apple Music".into()),
        Some(AppleItem::PodcastEpisode) => Some("Apple Podcasts".into()),
        None => found,
    }
}

/// `x-sonos-vli:RINCON_xxx:2,spotify:abcd` の `spotify` の部分.
fn vli_source(rest: &str) -> Option<String> {
    let (_, kind) = rest.split_once(',')?;
    let kind = kind.split(':').next()?.to_ascii_lowercase();
    match kind.as_str() {
        "spotify" => Some("Spotify".into()),
        "airplay" => Some("AirPlay".into()),
        _ => None,
    }
}

fn sid(uri: &str) -> Option<u32> {
    let query = uri.split_once('?')?.1;
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("sid="))
        .and_then(|v| v.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services() -> HashMap<u32, String> {
        HashMap::from([(12, "Spotify".into()), (204, "Apple Music".into()), (254, "TuneIn".into())])
    }

    #[test]
    fn by_sid() {
        let s = services();
        assert_eq!(identify("x-sonos-http:song%3a1.mp4?sid=204&flags=8224&sn=1", &s).as_deref(), Some("Apple Music"));
        assert_eq!(identify("x-sonosapi-stream:s1234?sid=254&flags=8224", &s).as_deref(), Some("TuneIn"));
        assert_eq!(identify("x-sonos-spotify:spotify%3atrack%3a1?sid=12&flags=8224", &s).as_deref(), Some("Spotify"));
    }

    #[test]
    fn by_scheme() {
        let s = HashMap::new();
        assert_eq!(identify("x-sonos-spotify:spotify%3atrack%3a1?sid=9999", &s).as_deref(), Some("Spotify"));
        assert_eq!(identify("x-sonos-vli:RINCON_AB:2,spotify:e93", &s).as_deref(), Some("Spotify"));
        assert_eq!(identify("x-sonos-vli:RINCON_AB:1,airplay:xyz", &s).as_deref(), Some("AirPlay"));
        assert_eq!(identify("x-rincon-stream:RINCON_AB", &s), None);
        assert_eq!(identify("", &s), None);
    }

    /// 番号は 2026-11 に iPhone から実際に AirPlay して Sonos が受け取ったもの.
    #[test]
    fn airplay_sources() {
        let airplay = identify("x-sonos-vli:RINCON_AB:1,airplay:dd45", &HashMap::new());
        let refine_with = |t: Option<&str>| refine(airplay.clone(), t);
        // ミュージック
        assert_eq!(refine_with(Some("1819419309")).as_deref(), Some("Apple Music"));
        // Podcast
        assert_eq!(refine_with(Some("1000802896465")).as_deref(), Some("Apple Podcasts"));
        // Spotify (AirPlay で流したとき)
        assert_eq!(refine_with(Some("9686878129949773273")).as_deref(), Some("AirPlay"));
        assert_eq!(refine_with(Some("2775002395293156548")).as_deref(), Some("AirPlay"));
        // YouTube Music (番号なし)
        assert_eq!(refine_with(None).as_deref(), Some("AirPlay"));
        // AirPlay 以外は変えない
        assert_eq!(refine(Some("Spotify".into()), Some("1819419309")).as_deref(), Some("Spotify"));

        assert_eq!(apple_music_id(Some("1819419309")), Some("1819419309"));
        assert_eq!(apple_music_id(Some("1000802896465")), None);
        assert_eq!(apple_music_id(Some("9686878129949773273")), None);
    }
}
