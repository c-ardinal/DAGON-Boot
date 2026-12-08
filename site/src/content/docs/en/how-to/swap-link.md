---
title: "Swapping a link"
description: "Change how a node is linked."
---

## In the 構成

<!-- generated from dagon_format::with_link_kinds!: python site/scripts/gen.py -->
Every link in a 構成 has a kind: `usb-cdc`, `uart`, `i2c`, `ble`, `wifi-tcp`, `ethernet` or `can`.
<!-- end of generated table -->

A coordinator can also declare its uplink, the link towards whatever drives it, and what is at the other end:

```yaml
  - id: hub
    ...
    uplink: { kind: uart, host: browser }   # pc-cli | browser | embedded
```

Without `uplink` it is `usb-cdc` to dagon on a PC.

The uplink is not part of the compiled topology, so existing 構成 and their packages stay the same.

## From dagon on a PC

A coordinator whose uplink is `wifi-tcp` or `ethernet` is reached over TCP. Give its address with `--port tcp://HOST:PORT`:

```sh
dagon status --port tcp://hub.local:4280
```

The frames are the same as on USB CDC. dagon checks the kind of `--port` against the uplink in the 構成 and, if they differ, stops without sending anything. dagon has no link for an uplink of `ble` or `can`.

## A coordinator on Wi-Fi (ESP32-S3)

The ESP32-S3 may be the coordinator with a `wifi-tcp` uplink. It has no downlinks. A 構成 with it:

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

`dagon gen` lists `wifi-tcp` in the `default` features of the node's crate. The node joins a Wi-Fi network as a station (DHCP) and listens on one TCP port. The network and the port are environment variables of the build, which the image carries:

- `DAGON_WIFI_SSID`: the network to join (required).
- `DAGON_WIFI_PASSWORD`: its WPA2 password; unset or empty for an open network.
- `DAGON_TCP_PORT`: the port to listen on (default 4280).

One connection is open at a time: a new connection replaces the open one. A connection silent for 20 s is dropped. After the node restarts, dagon on the PC connects again.

## A coordinator on BLE (ESP32-S3)

The ESP32-S3 may also be the coordinator with a `ble` uplink. DAGON Console (the browser's Web Bluetooth) connects to it. A 構成 with it:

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

`dagon gen` lists `ble` in the `default` features of the node's crate. `wifi-tcp` and `ble` are exclusive: one radio uplink per build. The node advertises as `DAGON` with this GATT service:

- Service `8b36d196-8771-47f6-91cc-7db14c7cb11f`.
- RX `8b36d197-8771-47f6-91cc-7db14c7cb11f` (write, write without response): page to node.
- TX `8b36d198-8771-47f6-91cc-7db14c7cb11f` (notify): node to page.

Frames are cut into pieces that fit one ATT packet (20 to 244 bytes, by the connection's ATT MTU), with no delimiter of their own. The largest payload is the UART one, 1,024 bytes. One connection is open at a time; after a disconnect the node advertises again.

When the 構成's coordinator has a `ble` uplink, 接続 in DAGON Console shows the browser's Bluetooth device chooser. After the node restarts, the page connects to the same device again. dagon (the CLI) does not connect over BLE.

## In DAGON Console

In 準備 (define), the inspector offers each kind for a link and, on the coordinator, the kinds its MCU definition offers up for its uplink.

## Which kinds work

A kind the firmware of either end does not implement is marked （使用不可）.

- The 構成 may still name it (problem 使用不可の接続).
- `dagon gen` refuses it and names the link (`uplink of hub over ble: the firmware of rp2040 does not run this link kind`).

The kinds the firmware offers are in the Up links and Down links columns of [Boards and MCUs](/en/reference/boards/). Up is towards the PC or the coordinator, and down is to the nodes at the other end of the link. The data comes from each MCU definition's `[links]`.
