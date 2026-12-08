import { describe, expect, test } from 'vitest';
import bleRs from '../../../targets/mcu/esp32s3/src/ble.rs?raw';
import { BLE_CHUNK_MAX, BLE_CHUNK_MIN, BLE_RX, BLE_SERVICE, BLE_TX, chooseBle, WebBluetoothTransport } from './bluetooth.ts';
import { CMD, encodeFrame, parseFrame, WIRE } from './frame.ts';

/** A characteristic of the node's GATT service: records writes, notifies on demand. */
class FakeChar extends EventTarget {
  value: DataView | null = null;
  writes: Uint8Array[] = [];
  notifying = false;
  /** Writes longer than this are refused (the MTU the browser agreed less 3). */
  limit = BLE_CHUNK_MAX;
  async startNotifications() {
    this.notifying = true;
    return this as unknown as BluetoothRemoteGATTCharacteristic;
  }
  async stopNotifications() {
    this.notifying = false;
    return this as unknown as BluetoothRemoteGATTCharacteristic;
  }
  async writeValueWithoutResponse(v: BufferSource) {
    const b = new Uint8Array(v as ArrayBuffer);
    if (b.length > this.limit) throw new DOMException('too long', 'NotSupportedError');
    this.writes.push(b);
  }
  notify(bytes: Uint8Array) {
    this.value = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    this.dispatchEvent(new Event('characteristicvaluechanged'));
  }
}

function fakeDevice() {
  const rx = new FakeChar();
  const tx = new FakeChar();
  const asked: string[] = [];
  let connects = 0;
  let connected = false;
  const server = {
    get connected() {
      return connected;
    },
    async connect() {
      connects++;
      connected = true;
      return server;
    },
    disconnect() {
      connected = false;
      drop();
    },
    async getPrimaryService(uuid: string) {
      asked.push(uuid);
      return {
        async getCharacteristic(c: string) {
          asked.push(c);
          return (c === BLE_RX ? rx : tx) as unknown as BluetoothRemoteGATTCharacteristic;
        },
      };
    },
  };
  const events = new EventTarget();
  const device = {
    gatt: server as unknown as BluetoothRemoteGATTServer,
    addEventListener: events.addEventListener.bind(events) as BluetoothDevice['addEventListener'],
  };
  const drop = () => events.dispatchEvent(new Event('gattserverdisconnected'));
  return { device, rx, tx, asked, drop, connects: () => connects, connected: () => connected };
}

const hello = () => encodeFrame({ flags: 0, seq: 1, cmd: CMD.HELLO, payload: new Uint8Array(600).fill(7) });

describe('WebBluetoothTransport', () => {
  test('the UUIDs and chunk sizes are the firmware’s', () => {
    const rust = (name: string) => bleRs.match(new RegExp(`pub const ${name}: [^=]+= "?([^";]+)"?;`))?.[1];
    expect(rust('SERVICE')).toBe(BLE_SERVICE);
    expect(rust('RX')).toBe(BLE_RX);
    expect(rust('TX')).toBe(BLE_TX);
    expect(Number(rust('CHUNK_MAX'))).toBe(BLE_CHUNK_MAX);
    expect(Number(rust('CHUNK_MIN'))).toBe(BLE_CHUNK_MIN);
  });

  test('opens the service, writes a frame in chunks and reads notified frames', async () => {
    const f = fakeDevice();
    const t = new WebBluetoothTransport(f.device);
    await t.open();
    expect(f.asked).toEqual([BLE_SERVICE, BLE_RX, BLE_TX]);
    expect(f.tx.notifying).toBe(true);
    expect(t.maxPayload()).toBe(WIRE.MAX_PAYLOAD_UART);
    expect(t.reconnectKind()).toBe('reopen');

    const frame = hello();
    await t.write(frame);
    expect(f.rx.writes.map((w) => w.length)).toEqual([244, 244, frame.length - 488]);
    expect(Uint8Array.from(f.rx.writes.flatMap((w) => [...w]))).toEqual(frame);

    // The node's reply, notified in pieces of its own size.
    f.tx.notify(frame.slice(0, 100));
    expect(await t.read(0)).toBeNull();
    f.tx.notify(frame.slice(100));
    const got = await t.read(10);
    expect(got && parseFrame(got).cmd).toBe(CMD.HELLO);
  });

  test('a write the browser refuses is sent again in the smallest chunks', async () => {
    const f = fakeDevice();
    f.rx.limit = BLE_CHUNK_MIN;
    const t = new WebBluetoothTransport(f.device);
    await t.open();
    const frame = encodeFrame({ flags: 0, seq: 2, cmd: CMD.HELLO, payload: new Uint8Array(30) });
    await t.write(frame);
    expect(f.rx.writes.every((w) => w.length <= BLE_CHUNK_MIN)).toBe(true);
    expect(Uint8Array.from(f.rx.writes.flatMap((w) => [...w]))).toEqual(frame);
  });

  test('a write that fails at the smallest chunk fails the frame', async () => {
    const f = fakeDevice();
    f.rx.limit = 0;
    const t = new WebBluetoothTransport(f.device);
    await t.open();
    await expect(t.write(hello())).rejects.toThrow();
  });

  test('closing disconnects, and opening again connects to the same device', async () => {
    const f = fakeDevice();
    const t = new WebBluetoothTransport(f.device);
    await t.open();
    await t.close();
    expect(f.connected()).toBe(false);
    expect(f.tx.notifying).toBe(false);
    await expect(t.write(hello())).rejects.toThrow();
    // A notification after close is not taken.
    f.tx.notify(hello());
    await t.open();
    expect(f.connects()).toBe(2);
    expect(await t.read(0)).toBeNull();
    f.tx.notify(hello());
    expect(await t.read(10)).not.toBeNull();
  });

  test('a connection that drops by itself is reported, one closed by the page is not', async () => {
    const f = fakeDevice();
    const t = new WebBluetoothTransport(f.device);
    let lost = 0;
    t.onLost = () => lost++;
    await t.open();
    f.drop();
    expect(lost).toBe(1);
    await t.open();
    await t.close();
    expect(lost).toBe(1);
  });

  test('closing a transport the same device’s newer one replaced keeps the newer connection', async () => {
    const f = fakeDevice();
    const old = new WebBluetoothTransport(f.device);
    let lost = 0;
    old.onLost = () => lost++;
    await old.open();
    const t = new WebBluetoothTransport(f.device);
    await t.open();
    await old.close();
    expect(f.connected()).toBe(true);
    expect(f.tx.notifying).toBe(true);
    expect(lost).toBe(0);
    await t.write(hello());
    f.tx.notify(hello());
    expect(await t.read(10)).not.toBeNull();
    await t.close();
    expect(f.connected()).toBe(false);
  });

  test('chooseBle asks for devices with the DAGON service', async () => {
    const f = fakeDevice();
    let asked: unknown = null;
    const t = await chooseBle({
      requestDevice: async (o) => {
        asked = o;
        return f.device as unknown as BluetoothDevice;
      },
    });
    expect(asked).toEqual({ filters: [{ services: [BLE_SERVICE] }] });
    expect(f.connected()).toBe(true);
    await t.close();
  });
});
