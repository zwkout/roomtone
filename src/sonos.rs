//! Sonos (UPnP/SOAP) クライアント.
//!   * SSDP で LAN 上の ZonePlayer を見つける
//!   * ZoneGroupTopology から全ゾーン/グループ構成を取得する
//!   * AVTransport で再生状態・曲情報を読み、再生操作を送る
//!   * MusicServices から「サービス番号 → 名前」の一覧を取る (曲の出どころの表示用)

use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crate::util::{xml_escape, xml_unescape};

pub const PORT: u16 = 1400;

const ST_ZONE_PLAYER: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";
const TOPOLOGY: &str = "urn:schemas-upnp-org:service:ZoneGroupTopology:1";
const TOPOLOGY_PATH: &str = "/ZoneGroupTopology/Control";
const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const AV_TRANSPORT_PATH: &str = "/MediaRenderer/AVTransport/Control";
const MUSIC_SERVICES: &str = "urn:schemas-upnp-org:service:MusicServices:1";
const MUSIC_SERVICES_PATH: &str = "/MusicServices/Control";

/// 応答の大きさの上限. Sonos の応答は大きくても数百 KB.
const MAX_RESPONSE: u64 = 4 * 1024 * 1024;

static HTTP: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
});

#[derive(Debug, Clone)]
pub struct SonosError(pub String);

impl fmt::Display for SonosError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub type Result<T> = std::result::Result<T, SonosError>;

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(SonosError(msg.into()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub uuid: String,
    pub name: String,
    pub ip: String,
    pub coordinator: String,
}

impl Zone {
    pub fn is_coordinator(&self) -> bool {
        self.uuid == self.coordinator
    }
}

/// メタデータが変わったかの判定用 (再生位置は含めない).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct TrackKey {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub zone: String,
}

#[derive(Debug, Clone, Default)]
pub struct NowPlaying {
    /// PLAYING / PAUSED_PLAYBACK / STOPPED / TRANSITIONING / NO_MEDIA_PRESENT
    pub state: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub position: f64,
    pub duration: f64,
    pub actions: Vec<String>,
    pub zone_name: String,
    pub track_uri: String,
    /// AirPlay の送り元が付ける番号 (DIDL の r:tiid). 何の番号かは送り元のアプリで違う ([`crate::provider::apple_item`]).
    pub tiid: Option<String>,
    /// 曲の出どころ (Spotify、Apple Music、AirPlay など). 分からなければ None.
    pub provider: Option<String>,
}

impl NowPlaying {
    pub fn is_playing(&self) -> bool {
        self.state == "PLAYING"
    }

    pub fn key(&self) -> TrackKey {
        TrackKey {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            art_url: self.art_url.clone(),
            zone: self.zone_name.clone(),
        }
    }

    /// 曲として表示できる中身があるか. ライン入力や TV 入力は DIDL にタイトルを持たない.
    pub fn has_track(&self) -> bool {
        !self.title.is_empty()
    }

    pub fn can(&self, action: &str) -> bool {
        self.actions.iter().any(|a| a == action)
    }

    /// メタデータを持たないソースの種類 (ログ用).
    pub fn source_label(&self) -> &'static str {
        if self.track_uri.starts_with("x-sonos-htastream") {
            "TV 入力"
        } else if self.track_uri.starts_with("x-rincon-stream") {
            "ライン入力"
        } else {
            "メタデータなし"
        }
    }
}

// ----------------------------------------------------------------------------
// 検出
// ----------------------------------------------------------------------------

/// SSDP M-SEARCH で ZonePlayer の IP を返す. PC の全 IPv4 インターフェースから投げる
/// (Tailscale や仮想 NIC があると、既定の口からだけでは届かないことがある).
pub fn discover(timeout: Duration) -> Vec<String> {
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {ST_ZONE_PLAYER}\r\n\r\n"
    );
    let target: SocketAddr = (Ipv4Addr::new(239, 255, 255, 250), 1900).into();
    let deadline = Instant::now() + timeout;

    let mut found: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = local_ipv4()
            .into_iter()
            .filter_map(|ip| {
                let socket = UdpSocket::bind((ip, 0)).ok()?;
                set_multicast_interface(&socket, ip);
                let _ = socket.set_multicast_ttl_v4(4);
                for _ in 0..2 {
                    let _ = socket.send_to(msg.as_bytes(), target);
                }
                Some(scope.spawn(move || receive_until(&socket, deadline)))
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    found.sort();
    found.dedup();
    found
}

fn receive_until(socket: &UdpSocket, deadline: Instant) -> Vec<String> {
    let mut found = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
            return found;
        }
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                // 他の UPnP 機器の応答は無視する
                let text = String::from_utf8_lossy(&buf[..n]);
                if text.contains(ST_ZONE_PLAYER) || text.to_ascii_lowercase().contains("sonos") {
                    found.push(from.ip().to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                return found;
            }
            // ICMP の到達不能などで 1 回失敗しても待ち続ける
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn set_multicast_interface(socket: &UdpSocket, ip: Ipv4Addr) {
    use windows::Win32::Networking::WinSock::{IP_MULTICAST_IF, IPPROTO_IP, SOCKET, setsockopt};
    let addr = ip.octets();
    unsafe {
        setsockopt(SOCKET(socket.as_raw_socket() as usize), IPPROTO_IP.0, IP_MULTICAST_IF, Some(&addr));
    }
}

/// 動いている (Up で、マルチキャストが使える) IPv4 アドレスの一覧.
fn local_ipv4() -> Vec<Ipv4Addr> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
        IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_NO_MULTICAST,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        if rc == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if rc != ERROR_SUCCESS.0 {
            return Vec::new();
        }
        break;
    }

    let mut result = Vec::new();
    let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !adapter.is_null() {
        let a = unsafe { &*adapter };
        let flags = unsafe { a.Anonymous2.Flags };
        if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK && flags & IP_ADAPTER_NO_MULTICAST == 0 {
            let mut unicast = a.FirstUnicastAddress;
            while !unicast.is_null() {
                let u = unsafe { &*unicast };
                let sa = u.Address.lpSockaddr;
                if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                    let raw = unsafe { sin.sin_addr.S_un.S_addr };
                    result.push(Ipv4Addr::from(u32::from_be(raw)));
                }
                unicast = u.Next;
            }
        }
        adapter = a.Next;
    }
    result
}

// ----------------------------------------------------------------------------
// SOAP
// ----------------------------------------------------------------------------

pub fn soap(ip: &str, path: &str, service: &str, action: &str, args: &[(&str, &str)]) -> Result<String> {
    let mut inner = String::new();
    for (k, v) in args {
        inner.push_str(&format!("<{k}>{}</{k}>", xml_escape(v)));
    }
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{inner}</u:{action}></s:Body></s:Envelope>"
    );
    let url = format!("http://{ip}:{PORT}{path}");
    let mut resp = HTTP
        .post(&url)
        .header("SOAPACTION", format!("\"{service}#{action}\""))
        .content_type("text/xml; charset=\"utf-8\"")
        .send(body.as_bytes())
        .map_err(|e| SonosError(format!("{action} unreachable: {e}")))?;
    let status = resp.status();
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_string()
        .map_err(|e| SonosError(format!("{action} の応答を読めません: {e}")))?;
    if !status.is_success() {
        let code = tag(&text, "errorCode");
        let upnp = if code.is_empty() { String::new() } else { format!(", UPnP {code}") };
        return err(format!("{action} failed ({}{upnp})", status.as_u16()));
    }
    Ok(text)
}

/// SOAP 応答から 1 要素の中身を取り出す (中身はエスケープされた XML のことがある).
pub fn tag(xml: &str, name: &str) -> String {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let Some(start) = xml.find(&open).map(|i| i + open.len()) else {
        return String::new();
    };
    match xml[start..].find(&close) {
        Some(len) => xml_unescape(&xml[start..start + len]),
        None => String::new(),
    }
}

// ----------------------------------------------------------------------------
// トポロジ
// ----------------------------------------------------------------------------

/// 1 台に問い合わせて全ゾーンを返す (見えない bonded サテライトは除外).
pub fn zone_groups(ip: &str) -> Result<Vec<Zone>> {
    let raw = tag(&soap(ip, TOPOLOGY_PATH, TOPOLOGY, "GetZoneGroupState", &[])?, "ZoneGroupState");
    if raw.is_empty() {
        return err("ZoneGroupState が空です");
    }
    let doc = roxmltree::Document::parse(&raw).map_err(|e| SonosError(format!("ZoneGroupState を読めません: {e}")))?;
    let mut zones = Vec::new();
    for group in doc.descendants().filter(|n| n.has_tag_name("ZoneGroup")) {
        let coordinator = group.attribute("Coordinator").unwrap_or_default();
        for member in group.children().filter(|n| n.has_tag_name("ZoneGroupMember")) {
            if member.attribute("Invisible") == Some("1") {
                continue;
            }
            let Some(ip) = member.attribute("Location").and_then(host_of) else {
                continue;
            };
            zones.push(Zone {
                uuid: member.attribute("UUID").unwrap_or_default().to_string(),
                name: member.attribute("ZoneName").unwrap_or("?").to_string(),
                ip,
                coordinator: coordinator.to_string(),
            });
        }
    }
    Ok(zones)
}

/// "http://192.168.1.9:1400/xml/..." → "192.168.1.9"
fn host_of(location: &str) -> Option<String> {
    let rest = location.strip_prefix("http://")?;
    let host = rest.split([':', '/']).next()?;
    host.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string())
}

pub fn find_zones(seed_ip: Option<&str>) -> Result<Vec<Zone>> {
    let seeds = match seed_ip {
        Some(ip) => vec![ip.to_string()],
        None => discover(Duration::from_secs(3)),
    };
    if seeds.is_empty() {
        return err("Sonos が見つかりません (同じ LAN に居るか、ファイアウォールを確認)");
    }
    let mut last = None;
    for ip in &seeds {
        match zone_groups(ip) {
            Ok(z) => return Ok(z),
            Err(e) => last = Some(e),
        }
    }
    err(format!("トポロジ取得に失敗: {}", last.map(|e| e.0).unwrap_or_default()))
}

/// 部屋名 (部分一致) から、そのグループのコーディネーターを選ぶ. 指定なしなら再生中を優先.
pub fn pick_player(zones: &[Zone], room: Option<&str>) -> Result<Player> {
    let coordinator_of = |z: &Zone| zones.iter().find(|c| c.uuid == z.coordinator).unwrap_or(z).clone();

    if let Some(room) = room {
        let wanted = room.to_lowercase();
        let Some(m) = zones.iter().find(|z| z.name.to_lowercase().contains(&wanted)) else {
            let mut names: Vec<_> = zones.iter().map(|z| z.name.as_str()).collect();
            names.sort();
            names.dedup();
            return err(format!("部屋 \"{room}\" が見つかりません。候補: {}", names.join(", ")));
        };
        return Ok(Player::new(coordinator_of(m)));
    }

    let coordinators: Vec<&Zone> = zones.iter().filter(|z| z.is_coordinator()).collect();
    for z in &coordinators {
        let p = Player::new((*z).clone());
        if p.transport_state().is_ok_and(|s| s == "PLAYING") {
            return Ok(p);
        }
    }
    match coordinators.first() {
        Some(z) => Ok(Player::new((*z).clone())),
        None => err("コーディネーターが見つかりません"),
    }
}

/// 「サービス番号 → 名前」. 番号は国や機種で変わるので、決め打ちにせず本体から取る.
pub fn music_services(ip: &str) -> Result<HashMap<u32, String>> {
    let r = soap(ip, MUSIC_SERVICES_PATH, MUSIC_SERVICES, "ListAvailableServices", &[])?;
    let list = tag(&r, "AvailableServiceDescriptorList");
    let doc = roxmltree::Document::parse(&list).map_err(|e| SonosError(format!("サービス一覧を読めません: {e}")))?;
    let mut map = HashMap::new();
    for s in doc.descendants().filter(|n| n.has_tag_name("Service")) {
        if let (Some(id), Some(name)) = (s.attribute("Id").and_then(|v| v.parse().ok()), s.attribute("Name")) {
            map.insert(id, name.trim().trim_end_matches("(New)").trim().to_string());
        }
    }
    Ok(map)
}

// ----------------------------------------------------------------------------
// 1 ゾーン
// ----------------------------------------------------------------------------

const ALL_ACTIONS: [&str; 6] = ["Play", "Pause", "Next", "Previous", "Stop", "Seek"];

/// 1 ゾーン (グループのコーディネーター) を見張るクライアント.
#[derive(Debug, Clone)]
pub struct Player {
    pub zone: Zone,
    actions: Option<(Vec<String>, Instant)>,
}

impl Player {
    pub fn new(zone: Zone) -> Self {
        Self { zone, actions: None }
    }

    pub fn ip(&self) -> &str {
        &self.zone.ip
    }

    pub fn name(&self) -> &str {
        &self.zone.name
    }

    fn av(&self, action: &str, args: &[(&str, &str)]) -> Result<String> {
        let args = if args.is_empty() { &[("InstanceID", "0")][..] } else { args };
        soap(self.ip(), AV_TRANSPORT_PATH, AV_TRANSPORT, action, args)
    }

    pub fn transport_state(&self) -> Result<String> {
        let s = tag(&self.av("GetTransportInfo", &[])?, "CurrentTransportState");
        Ok(if s.is_empty() { "STOPPED".into() } else { s })
    }

    /// 再生中のコンテナ (プレイリストやラジオ局) の URI. 出どころの判定の補助に使う.
    pub fn media_uri(&self) -> Result<String> {
        Ok(tag(&self.av("GetMediaInfo", &[])?, "CurrentURI"))
    }

    /// 毎秒問い合わせるほどのものではないので 10 秒キャッシュする.
    fn transport_actions(&mut self) -> Vec<String> {
        if let Some((a, at)) = &self.actions
            && at.elapsed() < Duration::from_secs(10)
        {
            return a.clone();
        }
        match self.av("GetCurrentTransportActions", &[]) {
            Ok(r) => {
                let list: Vec<String> =
                    tag(&r, "Actions").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                self.actions = Some((list.clone(), Instant::now()));
                list
            }
            Err(_) => match &self.actions {
                Some((a, _)) => a.clone(),
                None => ALL_ACTIONS.iter().map(|s| s.to_string()).collect(),
            },
        }
    }

    pub fn now_playing(&mut self) -> Result<NowPlaying> {
        let state = self.transport_state()?;
        let r = self.av("GetPositionInfo", &[])?;
        let didl = parse_didl(&tag(&r, "TrackMetaData"), self.ip());
        Ok(NowPlaying {
            state,
            title: didl.title,
            artist: didl.artist,
            album: didl.album,
            art_url: didl.art_url,
            position: parse_hms(&tag(&r, "RelTime")).unwrap_or(0.0),
            duration: parse_hms(&tag(&r, "TrackDuration")).unwrap_or(0.0),
            actions: self.transport_actions(),
            zone_name: self.zone.name.clone(),
            track_uri: tag(&r, "TrackURI"),
            tiid: didl.tiid,
            provider: None,
        })
    }

    pub fn play(&self) -> Result<()> {
        self.av("Play", &[("InstanceID", "0"), ("Speed", "1")]).map(drop)
    }

    pub fn pause(&self) -> Result<()> {
        self.av("Pause", &[]).map(drop)
    }

    pub fn stop(&self) -> Result<()> {
        self.av("Stop", &[]).map(drop)
    }

    pub fn next(&self) -> Result<()> {
        self.av("Next", &[]).map(drop)
    }

    pub fn previous(&self) -> Result<()> {
        self.av("Previous", &[]).map(drop)
    }

    pub fn seek(&self, position: Duration) -> Result<()> {
        let s = position.as_secs();
        let target = format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        self.av("Seek", &[("InstanceID", "0"), ("Unit", "REL_TIME"), ("Target", &target)]).map(drop)
    }
}

fn parse_hms(text: &str) -> Option<f64> {
    if text.is_empty() || text == "NOT_IMPLEMENTED" {
        return None;
    }
    let mut sec = 0.0;
    for part in text.split(':') {
        sec = sec * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(sec)
}

#[derive(Default)]
struct Didl {
    title: String,
    artist: String,
    album: String,
    art_url: String,
    tiid: Option<String>,
}

/// DIDL-Lite から曲名・アーティスト・アルバム・画像を取り出す.
fn parse_didl(didl: &str, ip: &str) -> Didl {
    if didl.is_empty() || didl == "NOT_IMPLEMENTED" {
        return Didl::default();
    }
    let Ok(doc) = roxmltree::Document::parse(didl) else {
        return Didl::default();
    };
    let Some(item) = doc.root_element().children().find(|n| n.has_tag_name("item")) else {
        return Didl::default();
    };
    let text = |ns: &str, name: &str| -> String {
        item.children()
            .find(|n| n.tag_name().name() == name && n.tag_name().namespace() == Some(ns))
            .and_then(|n| n.text())
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    };
    const DC: &str = "http://purl.org/dc/elements/1.1/";
    const UPNP: &str = "urn:schemas-upnp-org:metadata-1-0/upnp/";
    const R: &str = "urn:schemas-rinconnetworks-com:metadata-1-0/";

    let mut title = text(DC, "title");
    let mut artist = match text(DC, "creator") {
        c if !c.is_empty() => c,
        _ => text(UPNP, "artist"),
    };
    let album = text(UPNP, "album");
    let mut art_url = text(UPNP, "albumArtURI");
    if art_url.starts_with('/') {
        art_url = format!("http://{ip}:{PORT}{art_url}");
    }

    // ラジオ等は r:streamContent に "アーティスト - 曲名" が入ることがある
    let stream = text(R, "streamContent");
    if !stream.is_empty() && artist.is_empty() {
        match stream.split_once(" - ") {
            Some((a, t)) => {
                artist = a.trim().to_string();
                if !t.trim().is_empty() {
                    title = t.trim().to_string();
                }
            }
            None => artist = stream,
        }
    }

    // 数字だけで 0 でないものを曲番号として使う
    let tiid = text(R, "tiid");
    let tiid =
        (!tiid.is_empty() && tiid.len() <= 20 && tiid.bytes().all(|b| b.is_ascii_digit()) && !tiid.trim_start_matches('0').is_empty())
            .then_some(tiid);
    Didl { title, artist, album, art_url, tiid }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hms() {
        assert_eq!(parse_hms("0:03:25"), Some(205.0));
        assert_eq!(parse_hms("NOT_IMPLEMENTED"), None);
    }

    #[test]
    fn didl() {
        let x = r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"><item id="-1" parentID="-1"><upnp:albumArtURI>/getaa?s=1&amp;u=x</upnp:albumArtURI><dc:title>Song</dc:title><dc:creator>Artist</dc:creator><upnp:album>Album</upnp:album></item></DIDL-Lite>"#;
        let d = parse_didl(x, "10.0.0.2");
        assert_eq!(d.title, "Song");
        assert_eq!(d.artist, "Artist");
        assert_eq!(d.album, "Album");
        assert_eq!(d.art_url, "http://10.0.0.2:1400/getaa?s=1&u=x");
    }

    #[test]
    fn didl_airplay_tiid() {
        let x = r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"><item id="-1" parentID="-1"><res duration="0:04:59"></res><dc:title>It Ain&apos;t Over</dc:title><dc:creator>A</dc:creator><upnp:album>Prema</upnp:album><r:tiid>1819419309</r:tiid></item></DIDL-Lite>"#;
        let d = parse_didl(x, "10.0.0.2");
        assert_eq!(d.title, "It Ain't Over");
        assert_eq!(d.tiid.as_deref(), Some("1819419309"));

        let none = x.replace("1819419309", "0");
        assert_eq!(parse_didl(&none, "10.0.0.2").tiid, None);
    }

    #[test]
    fn didl_stream_content() {
        let x = r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"><item><dc:title>x-sonosapi-stream</dc:title><r:streamContent>Band - Tune</r:streamContent></item></DIDL-Lite>"#;
        let d = parse_didl(x, "10.0.0.2");
        assert_eq!((d.artist.as_str(), d.title.as_str()), ("Band", "Tune"));
    }

    #[test]
    fn location_host() {
        assert_eq!(host_of("http://192.168.1.9:1400/xml/device_description.xml").as_deref(), Some("192.168.1.9"));
        assert_eq!(host_of("https://evil/"), None);
    }
}
