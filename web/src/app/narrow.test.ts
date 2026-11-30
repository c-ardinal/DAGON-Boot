import { afterEach, describe, expect, test, vi } from 'vitest';
import { Define } from './define/define.svelte.ts';
import { defaultView, isNarrow, isPhone, NARROW_QUERY, PHONE_QUERY } from './narrow.ts';

/** A window of this width, as matchMedia answers for the two tiers' queries. */
function windowOf(width: number) {
  vi.stubGlobal('matchMedia', (q: string) => ({ matches: Number(/max-width: (\d+)px/.exec(q)?.[1]) >= width }));
}

afterEach(() => vi.unstubAllGlobals());

describe('the phone tier (767 px and under)', () => {
  test('is a part of the narrow tier, whose width the CSS writes too', () => {
    expect(PHONE_QUERY).toBe('(max-width: 767px)');
    expect(NARROW_QUERY).toBe('(max-width: 1023px)');
    for (const [w, phone, narrow] of [[375, true, true], [767, true, true], [768, false, true], [1023, false, true], [1024, false, false], [1920, false, false]] as const) {
      windowOf(w);
      expect([w, isPhone(), isNarrow()]).toEqual([w, phone, narrow]);
    }
  });

  test('準備 opens on the table on a phone, on the graph from 768 px up', () => {
    windowOf(375);
    expect(defaultView()).toBe('table');
    expect(new Define().view).toBe('table');
    windowOf(768);
    expect(defaultView()).toBe('graph');
    expect(new Define().view).toBe('graph');
  });

  test('a page with no window to ask (the server render, the tests) opens on the graph', () => {
    vi.stubGlobal('matchMedia', undefined);
    expect(defaultView()).toBe('graph');
  });

  test('リスタート goes back to the view the window opens on, and the graph stays one press away', () => {
    windowOf(375);
    const d = new Define();
    d.view = 'graph';
    d.reset();
    expect(d.view).toBe('table');
    windowOf(1440);
    d.reset();
    expect(d.view).toBe('graph');
  });
});
