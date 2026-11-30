// The mode toggle's rules, shared by the header's toggle and the phone's bottom bar (BottomNav.svelte).
import { MODE } from './copy.ts';

export type Mode = 'operate' | 'define';

/** 準備 → 書込: the order the user works in. */
export const MODES = [
  ['define', MODE.define],
  ['operate', MODE.operate],
] as const;

export interface ModeGate {
  mode: Mode;
  /** Switching is held while writing or recovery runs. */
  modeLocked: boolean;
  /** 書込 cannot be entered: no 構成 or problems. */
  operateLocked: boolean;
}

/** The mode cannot be chosen now (shown off, with the reason on hover). */
export const modeOff = (g: ModeGate, m: Mode): boolean => (g.modeLocked && g.mode !== m) || (m === 'operate' && g.operateLocked && g.mode !== m);

/** Why the mode is off, or undefined when it is not. */
export const modeOffWhy = (g: ModeGate, m: Mode): string | undefined => (modeOff(g, m) ? (g.modeLocked ? MODE.offWhy.locked : MODE.offWhy.operate) : undefined);

/** A press on a mode: switches to it, or says why 書込 is locked; a held switch does nothing. */
export function pickMode(g: ModeGate, m: Mode, onmode?: (m: Mode) => void, onlocked?: () => void): void {
  if (g.mode === m) return;
  if (m === 'operate' && g.operateLocked && !g.modeLocked) return onlocked?.();
  if (!modeOff(g, m)) onmode?.(m);
}
