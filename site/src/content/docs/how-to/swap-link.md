---
title: "リンクの交換"
description: "ノードの接続方法を変更します。"
---

## 構成への記述

<!-- generated from dagon_format::with_link_kinds!: python site/scripts/gen.py -->
構成のリンクには、それぞれ種類があります: `usb-cdc`、`uart`、`i2c`、`ble`、`wifi-tcp`、`ethernet`、`can`。
<!-- end of generated table -->

コーディネータには上りのリンク（そのノードを操作する側へのリンク）と、その接続先も記述可能です。

```yaml
  - id: hub
    ...
    uplink: { kind: uart, host: browser }   # pc-cli | browser | embedded
```

`uplink`の記述がない場合は、PCのdagonへの`usb-cdc`です。

上りのリンクはコンパイルした構成の対象外です。そのため既存の構成とそのパッケージは変化しません。

## PCのdagonからの接続

上りのリンクが`wifi-tcp`か`ethernet`のコーディネータには、TCPで接続します。`--port tcp://HOST:PORT`でアドレスを指定してください。

```sh
dagon status --port tcp://hub.local:4280
```

フレームの形式はUSB CDCと同一です。dagonは`--port`の種類を構成の上りのリンクと照合し、不一致の場合は何も送信せずに終了します。上りのリンクが`ble`か`can`の場合は、dagonに該当する接続手段がありません。

## Wi-Fiで接続するコーディネータ（ESP32-S3）

ESP32-S3は、上りのリンク`wifi-tcp`のコーディネータに指定可能です。下りのリンクはありません。構成の例:

```yaml
nodes:
  - id: watch
    mcu: esp32s3
    board: m5stopwatch
    role: coordinator
    port: vendor-stage2
    flash_map: esp32s3-16m
    uplink: { kind: wifi-tcp, host: pc-cli }
```

`dagon gen`は、このノードのパッケージの`default`機能に`wifi-tcp`を記載します。ノードはWi-Fiのステーションとしてネットワークに接続し（DHCP）、1個のTCPポートで待受します。接続先とポートはビルド時の環境変数で指定し、イメージに格納します:

- `DAGON_WIFI_SSID`: 接続するネットワーク（必須）。
- `DAGON_WIFI_PASSWORD`: WPA2のパスワード。オープンなネットワークでは未設定にします。
- `DAGON_TCP_PORT`: 待受ポート（既定値4280）。

同時に有効な接続は1個です。新規の接続は既存の接続を置換します。20秒間の無通信で接続を切断します。ノードの再起動後は、PCのdagonが再接続します。

## BLEで接続するコーディネータ（ESP32-S3）

ESP32-S3は、上りのリンク`ble`のコーディネータにも指定可能です。接続元はDAGON Console（ブラウザのWeb Bluetooth）です。構成の例:

```yaml
nodes:
  - id: watch
    mcu: esp32s3
    board: m5stopwatch
    role: coordinator
    port: vendor-stage2
    flash_map: esp32s3-16m
    uplink: { kind: ble, host: browser }
```

`dagon gen`は、このノードのパッケージの`default`機能に`ble`を記載します。`wifi-tcp`と`ble`は排他で、1個のビルドに無線の上りのリンクは1個だけです。ノードは`DAGON`の名称でアドバタイズし、以下のGATTサービスを提供します:

- サービス`8b36d196-8771-47f6-91cc-7db14c7cb11f`。
- RX`8b36d197-8771-47f6-91cc-7db14c7cb11f`（書込、応答なしの書込）: ページからノードへの方向。
- TX`8b36d198-8771-47f6-91cc-7db14c7cb11f`（通知）: ノードからページへの方向。

フレームは、ATTのパケット1個に収容可能なサイズ（接続のATT MTUに応じて20〜244バイト）に分割して送信します。区切りの追加はありません。最大のペイロードはUARTと同一の1,024バイトです。同時に有効な接続は1個です。切断後、ノードは再度アドバタイズします。

DAGON Consoleは、構成のコーディネータの上りのリンクが`ble`の場合、「接続」でBluetoothの機器の選択画面を表示します。ノードの再起動後は、同一の機器へ再接続します。dagon（CLI）はBLEで接続しません。

## DAGON Consoleでの選択

「準備」のインスペクタで、リンクごとの種類と、コーディネータの上りのリンク（そのマイコンの定義が上りに対応する種類）を選択可能です。

## 使用可能な種類

リンクの一端のファームウェアが未実装の種類には「（使用不可）」を表示します。

- 構成には記述可能です（問題「使用不可の接続」）。
`dagon gen`はその接続の名称を表示して拒否します（`uplink of hub over ble: the firmware of rp2040 does not run this link kind`）。

ファームウェアが対応する種類は、[ボードとマイコン](/reference/boards/)の「上りリンク」と「下りリンク」の列にあります。上りはPCやコーディネータへのリンク、下りは接続先のノードへのリンクです。元データは各マイコンの定義の`[links]`です。
