# Roomtone

<img src="assets/roomtone.png" width="96" alt="Roomtone のアイコン">

Sonos スピーカーで再生中の曲を、Windows のメディア表示と Discord に出すアプリです。タスクトレイに常駐し、Sonos の曲名・アーティスト・ジャケットを読み取って、次の場所に表示します。Rust 製で、exe は 1.5 MB ほどです。

| 表示先 | 出るもの |
| --- | --- |
| Windows のメディア表示 (SMTC) | 音量を変えたときに出る表示、クイック設定 (Win+A)、ロック画面、FluentFlyout などのアプリ。メディアキーとシークバーで Sonos を操作できる |
| Discord のアクティビティ (リッチプレゼンス) | 「Spotify を再生中」のような見出しと、曲名、アーティスト、ジャケット、残り時間 |
| タスクトレイ | 今の曲、再生/一時停止・次の曲・前の曲、ゾーンの切り替え、各表示のオン/オフ |

## 必要なもの

- Windows 10 (2004) 以降
- Sonos と同じネットワーク (家の Wi-Fi など) につながった PC
- Discord に出すときは、同じ PC で動いている Discord のデスクトップアプリ

## インストール

1. [Releases](../../releases/latest) から `Roomtone.exe` をダウンロードします。
2. 好きなフォルダ (例 `%LOCALAPPDATA%\Programs\Roomtone`) に置いて起動します。タスクトレイにアイコンが出ます。

署名のない exe なので、初めて開くと「Windows によって PC が保護されました」と出ます。「詳細情報」を押してから「実行」を押すと開けます。

ログオン時に自動で起動するには、トレイのメニューで「ログオン時に起動」にチェックを入れます (`HKCU\...\Run` に登録されます)。exe を別の場所へ動かしたら、チェックを入れ直してください。

## 使い方

起動すると、Sonos を自動で探し、再生中のゾーン (Sonos アプリの部屋やグループ) の曲を表示します。トレイのアイコンを右クリックすると、次のメニューが出ます。

| メニュー | できること |
| --- | --- |
| 再生 / 一時停止、次の曲、前の曲 | Sonos を操作します |
| ゾーン | 表示するゾーンを選びます。「自動」なら再生中のゾーンを選びます |
| Windows に表示、Discord に表示 | それぞれの表示をオン/オフします |
| ログオン時に起動 | Windows にサインインしたときに自動で起動します |
| 設定ファイルを開く、ログを開く | 設定ファイルやログを、関連付けたアプリ (無ければメモ帳) で開きます |

## 設定

設定は `%APPDATA%\Roomtone\settings.json` にあり、トレイのメニューの「設定ファイルを開く」で開けます。保存すると数秒で反映され、Roomtone を起動し直す必要はありません。コメント (`//`) を書いても読めますが、メニューから設定を変えると消えます。

```jsonc
{
  "sonos": {
    "room": null,              // 部屋名 (部分一致)。null なら再生中のゾーンを自動で選ぶ
    "ip": null,                // SSDP が通らないときに Sonos の IP を直接指定
    "pollIntervalSeconds": 1,
    "follow": false            // 止まったら再生中の別ゾーンへ自動で移る
  },
  "windows": { "enabled": true },
  "discord": {
    "enabled": true,
    "clientId": "",            // 空なら Roomtone の Discord アプリを使う。自分のアプリを使うときだけ入れる
    "fallbackImageKey": "no_cover",    // ジャケットが無いときの画像 (Art Assets のキー)
    "showWhenPaused": false,
    "showProvider": true,      // 見出しを「Spotify を再生中」のように出どころの名前にする
    "airplayName": ""          // 見分けられない AirPlay の見出し (例 "Apple Music")。空なら「AirPlay」
  },
  "artwork": {
    "useItunesSearch": true,   // ジャケットを iTunes で探す (キー不要)
    "freeImageApiKey": "",     // ここに書いて保存すると暗号化されて下の欄に移る
    "freeImageApiKeyProtected": ""
  }
}
```

## Discord の表示

### 見出しのサービス名

Discord のカードの見出し (「○○を再生中」) は、曲がどこから来ているかで変わります。

| 流し方 | 見出し | 見分け方 |
| --- | --- | --- |
| Sonos アプリから各サービス | サービス名 (Spotify、Apple Music、TuneIn など) | URI の `sid=` を、Sonos 本体のサービス一覧で引く (番号は国や機種で変わるので決め打ちにしない) |
| Spotify Connect | Spotify | URI が `x-sonos-vli:…,spotify:…` |
| iPhone の「ミュージック」から AirPlay | Apple Music | AirPlay に付く番号 (`r:tiid`) が 10 桁まで |
| iPhone の「Podcast」から AirPlay | Apple Podcasts | 番号が 13 桁で `1000` から始まる |
| ほかのアプリから AirPlay、ミュージックのライブラリの曲 | AirPlay (`discord.airplayName` で変えられる) | Spotify やライブラリの曲は 19 桁の通し番号しか付かず、見分けられない。YouTube Music は曲名も送らない |

見分けられないときは、Discord アプリに登録した名前がそのまま出ます。何も設定していなければ「Roomtone」です。`discord.showProvider` を `false` にすると、いつも登録した名前になります。

### ジャケット

Sonos が返す画像は家のネットワークの中の URL なので、Discord からは見えません。Roomtone は次の順に、外から見える画像の URL を探します。

1. 画像の URL がもともと公開の https なら、そのまま使う (Spotify Connect やラジオ局のロゴなど)
2. Apple Music の曲番号が分かれば、iTunes でその曲のジャケットを引く
3. Sonos の画像そのものを freeimage.host にアップロードする (API キーを設定したときだけ)。AirPlay で本物のジャケットを確実に出せるのはこの方法
4. iTunes で、アルバム名 (無ければ曲名) が一致するものを探す (国は Windows の地域設定から決める)

見つからないときは、音符の画像 (`assets/discord-no-cover.png`) を出します。見つけた URL は `%LOCALAPPDATA%\Roomtone\artwork-cache.json` に残します。アップロードした画像は中身のハッシュで引くので、起動し直しても同じ画像を二度アップロードしません。

### 自分の Discord アプリで出す

何も設定しなくても、Roomtone の Discord アプリで表示します。自分の Discord アプリで出したいときだけ、次のように設定します。

1. [Discord Developer Portal](https://discord.com/developers/applications) でアプリを作ります。再生元が見分けられないときは、このアプリの名前が見出しに出ます。
2. Application ID を `discord.clientId` に入れます。
3. (任意) 「Rich Presence → Art Assets」に、ジャケットが無いときの画像を `no_cover` という名前で登録します。

### API キーと ID の扱い

- Discord の Application ID は秘密ではありません。表示を見た人には分かる、公開の識別子です。
- 画像アップロードの API キー (freeimage.host) は秘密です。`artwork.freeImageApiKey` に平文で書いて保存すると、Roomtone が Windows の DPAPI で暗号化して `freeImageApiKeyProtected` に移し、平文の欄を空に戻します。暗号文は暗号化した Windows ユーザーでしか元に戻せません。

## ログ

`%LOCALAPPDATA%\Roomtone\logs\Roomtone.log` に書きます (1 MB で次のファイルに切り替え、3 世代まで残します)。トレイの「ログを開く」で開けます。

## 制限

- Sonos に 1 秒ごとに問い合わせているので、Sonos 側の変化が反映されるまで最大 1 秒遅れます。
- ライン入力 / TV 入力と、曲の情報を送らない AirPlay (YouTube Music など) は何も表示しません。
- 表示するのは 1 ゾーン (グループ) だけです。
- Windows のメディア表示に出るアプリ名は、スタートメニューの `Roomtone.lnk` から取られます。このショートカットを消すと「不明なアプリケーション」に戻ります (次の起動で作り直されます)。
- 旧名 (SonosMod) の設定・ショートカット・ログオン時の起動は、初めて起動したときに引き継ぎます。

## 開発者向け

### ソースからビルドする

必要なもの: [Rust](https://rustup.rs/) (`winget install Rustlang.Rustup`) と、Visual Studio Build Tools の C++ ビルドツール

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

`%LOCALAPPDATA%\Programs\Roomtone\Roomtone.exe` にビルドして起動します。作り直すときも同じコマンドで、動いている Roomtone を止めてから入れ替えます。

テストと静的解析は次のコマンドで実行します。

```powershell
cargo test
cargo clippy --all-targets
```

### しくみ

```
Sonos (UPnP/SOAP over HTTP :1400)
   │ SSDP で発見 → ZoneGroupTopology でグループ構成 → AVTransport を 1 秒ごとに問い合わせ
   ▼
monitor ──▶ smtc ──▶ Windows のメディア表示 (一覧から消えたら作り直す)
   │    ◀── ボタン/シーク ──┘
   ├──────▶ discord ──▶ Discord (名前付きパイプで直接話す。ジャケットは artwork が公開 URL を用意)
   └──────▶ app (トレイのアイコンとメニュー)
```

それぞれのモジュールが自分のスレッドで動き、チャンネルで状態を受け取ります。どれかが詰まっても、ほかは止まりません。問い合わせを GENA のイベント購読に変えれば、Sonos 側の変化をすぐに反映できます。

| ファイル | 役割 |
| --- | --- |
| `src/sonos.rs` | Sonos との通信。検出、グループ構成、再生情報、操作、サービス名の一覧 |
| `src/monitor.rs` | 問い合わせのループ。再接続、ゾーン追従、メタデータの無いソースの非表示 |
| `src/provider.rs` | 曲の出どころ (Spotify、Apple Music、AirPlay など) の見分け |
| `src/smtc.rs` | Windows のメディア表示と、ボタン/シークの受付 |
| `src/discord.rs` | Discord のアクティビティ表示 |
| `src/artwork.rs` | Discord 用のジャケット画像 URL 探し |
| `src/identity.rs` | アプリ名「Roomtone」のためのショートカット、ログオン時の自動起動、旧名 (SonosMod) からの引っ越し |
| `src/settings.rs` | 設定ファイルの読み書きと API キーの暗号化 |
| `src/app.rs` | トレイのアイコンとメニュー |

`.gitignore` で `settings.json`、`*.local.json`、`.env` をリポジトリに入れないようにしています。

## 商標

「Sonos」は Sonos 社の商標です。Roomtone は Sonos 社とは関係のない、個人のアプリです。アイコンの色は Sonos アプリの色に合わせていますが、マークは独自のものです。
