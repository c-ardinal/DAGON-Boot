// The node connected to the PC over BLE (Web Bluetooth): the GATT service of the ESP32-S3's
// ble uplink (targets/mcu/esp32s3/src/ble.rs). The page writes the bytes of its frames to
// RX and is notified the node's through TX; the frames are cut into pieces of one ATT packet,
// with no delimiter of their own.
import { newFrameStream, WIRE } from './frame.ts';
import { FrameQueue, type ReconnectKind, type Transport } from './transport.ts';

/** The service the page looks for, and its two characteristics (ble.rs SERVICE, RX, TX). */
export const BLE_SERVICE = '8b36d196-8771-47f6-91cc-7db14c7cb11f';
export const BLE_RX = '8b36d197-8771-47f6-91cc-7db14c7cb11f';
export const BLE_TX = '8b36d198-8771-47f6-91cc-7db14c7cb11f';

/** The most bytes of one write: an ATT MTU of 247 (ble.rs CHUNK_MAX). */
export const BLE_CHUNK_MAX = 244;
/** The fewest: the default ATT MTU of 23 (ble.rs CHUNK_MIN). */
export const BLE_CHUNK_MIN = 20;

/** The parts of a BluetoothDevice the transport uses (a stand-in in tests). */
export type BleDevice = Pick<BluetoothDevice, 'gatt'> & Partial<Pick<BluetoothDevice, 'addEventListener' | 'id'>>;

/**
 * The transport that holds each device's connection, by the device's id (its GATT server when it has
 * none). One device has one GATT connection in the browser: closing a transport a newer one replaced
 * must not disconnect the newer one.
 */
const owners = new Map<unknown, WebBluetoothTransport>();
const keyOf = (d: BleDevice): unknown => d.id ?? d.gatt;

export class WebBluetoothTransport implements Transport {
  /** The node holds one reply of a UART frame's size (ble.rs TX_BYTES). */
  maxPayload(): number {
    return WIRE.MAX_PAYLOAD_UART;
  }

  /** The connection goes away while the node reboots and is made again to the same device. */
  reconnectKind(): ReconnectKind {
    return 'reopen';
  }

  private readonly queue = new FrameQueue();
  private rx: BluetoothRemoteGATTCharacteristic | null = null;
  private tx: BluetoothRemoteGATTCharacteristic | null = null;
  private decoder: ReturnType<typeof newFrameStream> | null = null;
  /** Bytes per write: the largest until the browser refuses one (a smaller MTU). */
  private chunk = BLE_CHUNK_MAX;

  /** close() is dropping the connection: not a loss. */
  private closing = false;
  /** The connection dropped without close() (the node went away or rebooted). */
  onLost: (() => void) | null = null;

  constructor(readonly device: BleDevice) {
    device.addEventListener?.('gattserverdisconnected', () => {
      if (!this.closing) this.onLost?.();
    });
  }

  private readonly notified = (e: Event) => {
    const v = (e.target as BluetoothRemoteGATTCharacteristic).value;
    if (!v || !this.decoder) return;
    for (const f of this.decoder.push(new Uint8Array(v.buffer, v.byteOffset, v.byteLength))) this.queue.put(f);
  };

  /** Connects (again, after a reboot: the browser keeps the permission for the device) and subscribes to TX. */
  async open(): Promise<void> {
    const gatt = this.device.gatt;
    if (!gatt) throw new Error('no GATT server');
    this.closing = false;
    owners.set(keyOf(this.device), this);
    const server = await gatt.connect();
    const service = await server.getPrimaryService(BLE_SERVICE);
    const [rx, tx] = await Promise.all([service.getCharacteristic(BLE_RX), service.getCharacteristic(BLE_TX)]);
    this.tx?.removeEventListener('characteristicvaluechanged', this.notified);
    this.decoder?.free();
    this.decoder = newFrameStream(WIRE.MAX_PAYLOAD_UART);
    this.rx = rx;
    this.tx = tx;
    tx.addEventListener('characteristicvaluechanged', this.notified);
    await tx.startNotifications();
  }

  async close(): Promise<void> {
    this.closing = true;
    const tx = this.tx;
    this.tx = null;
    this.rx = null;
    tx?.removeEventListener('characteristicvaluechanged', this.notified);
    // A newer transport of the same device holds the connection (and the same characteristics):
    // only this one's listener goes.
    if (owners.get(keyOf(this.device)) === this) {
      owners.delete(keyOf(this.device));
      await tx?.stopNotifications().catch(() => undefined);
      this.device.gatt?.disconnect();
    }
    this.queue.clear();
    this.decoder?.free();
    this.decoder = null;
  }

  /** Sends one frame, a write per chunk; a write the browser refuses is tried again with the smallest chunk. */
  async write(frame: Uint8Array): Promise<void> {
    const rx = this.rx;
    if (!rx) throw new Error('not connected');
    for (let at = 0; at < frame.length; ) {
      const n = Math.min(this.chunk, frame.length - at);
      try {
        await rx.writeValueWithoutResponse(frame.slice(at, at + n));
      } catch (e) {
        if (this.chunk === BLE_CHUNK_MIN) throw e;
        this.chunk = BLE_CHUNK_MIN;
        continue;
      }
      at += n;
    }
  }

  read(timeoutMs: number): Promise<Uint8Array | null> {
    return this.queue.take(timeoutMs);
  }
}

/** Shows the browser's Bluetooth chooser (devices offering the DAGON service) and connects. */
export async function chooseBle(bluetooth: Pick<Bluetooth, 'requestDevice'>): Promise<WebBluetoothTransport> {
  const device = await bluetooth.requestDevice({ filters: [{ services: [BLE_SERVICE] }] });
  const t = new WebBluetoothTransport(device);
  await t.open();
  return t;
}
