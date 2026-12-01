import { describe, expect, test } from 'vitest';
import { MODE } from './copy.ts';
import { MODES, modeOff, modeOffWhy, pickMode, type Mode, type ModeGate } from './modeSwitch.ts';

const run = (g: ModeGate, m: Mode) => {
  const seen: string[] = [];
  pickMode(g, m, (to) => seen.push(`mode ${to}`), () => seen.push('locked'));
  return seen;
};

describe('the mode toggle (header and bottom bar alike)', () => {
  test('runs 準備 then 書込', () => {
    expect(MODES.map(([, l]) => l)).toEqual([MODE.define, MODE.operate]);
  });

  test('switches, and does nothing for the mode it is in', () => {
    expect(run({ mode: 'define', modeLocked: false, operateLocked: false }, 'operate')).toEqual(['mode operate']);
    expect(run({ mode: 'define', modeLocked: false, operateLocked: false }, 'define')).toEqual([]);
  });

  test('書込 with no 構成 or with problems says why instead of switching', () => {
    const g = { mode: 'define', modeLocked: false, operateLocked: true } as const;
    expect(run(g, 'operate')).toEqual(['locked']);
    expect(modeOff(g, 'operate')).toBe(true);
    expect(modeOffWhy(g, 'operate')).toBe(MODE.offWhy.operate);
    expect(modeOffWhy(g, 'define')).toBeUndefined();
  });

  test('a write in progress holds the switch, with its reason', () => {
    const g = { mode: 'operate', modeLocked: true, operateLocked: false } as const;
    expect(run(g, 'define')).toEqual([]);
    expect(modeOffWhy(g, 'define')).toBe(MODE.offWhy.locked);
  });
});
