import { describe, expect, test } from 'vitest';
import { MockTransport } from '../serial/mock.ts';
import { failureOf, wasmReady, webBluetooth, webSerial } from './connect.ts';

describe('mock transport', () => {
  test('writing before open fails', async () => {
    await expect(new MockTransport().write(new Uint8Array(12))).rejects.toThrow();
  });
});

describe('dagon-wasm loading', () => {
  test('a failed load reports false instead of throwing', async () => {
    expect(await wasmReady(() => Promise.reject(new Error('404')))).toBe(false);
    expect(await wasmReady()).toBe(true);
  });
});

describe('Web Serial rejections', () => {
  test.each([
    ['NotFoundError', 'choose', 'not-found'],
    ['SecurityError', 'choose', 'denied'],
    ['SecurityError', 'open', 'denied'],
    ['NetworkError', 'open', 'busy'],
    ['InvalidStateError', 'open', 'busy'],
  ] as const)('%s while %s → %s', (name, phase, want) => {
    expect(failureOf(new DOMException('x', name), phase)).toBe(want);
  });
});

describe('Web Serial', () => {
  function fakeSerial() {
    const listeners: Record<string, ((e: Event) => void)[]> = {};
    let chooser = 0;
    const serial = {
      addEventListener: (type: string, f: (e: Event) => void) => (listeners[type] ??= []).push(f),
      requestPort: () => {
        chooser++;
        return Promise.reject(new DOMException('x', 'NotFoundError'));
      },
    } as unknown as Serial;
    const fire = (type: string) => listeners[type]?.forEach((f) => f(new Event(type)));
    return { serial, fire, chooser: () => chooser };
  }

  test('with a real PC-connected node, Web Serial works as before', async () => {
    const f = fakeSerial();
    const ws = webSerial(f.serial);
    const seen: string[] = [];
    ws.on('connect', (e) => seen.push(e.type));
    f.fire('connect');
    expect(seen).toEqual(['connect']);
    await expect(ws.chooseAndOpen()).rejects.toThrow();
    expect(f.chooser()).toBe(1);
  });
});

describe('Web Bluetooth', () => {
  const failing = (name: string) => ({
    requestDevice: async (): Promise<BluetoothDevice> => {
      throw new DOMException('x', name);
    },
  });

  test('without Web Bluetooth there is nothing to choose', async () => {
    await expect(webBluetooth(undefined).chooseAndOpen()).rejects.toMatchObject({ failure: 'not-found' });
  });

  test('a chooser closed without a choice, a blocked one and a failed connection are told apart', async () => {
    await expect(webBluetooth(failing('NotFoundError') as unknown as Bluetooth).chooseAndOpen()).rejects.toMatchObject({ failure: 'not-found' });
    await expect(webBluetooth(failing('SecurityError') as unknown as Bluetooth).chooseAndOpen()).rejects.toMatchObject({ failure: 'denied' });
    await expect(webBluetooth(failing('NetworkError') as unknown as Bluetooth).chooseAndOpen()).rejects.toMatchObject({ failure: 'busy' });
  });
});
