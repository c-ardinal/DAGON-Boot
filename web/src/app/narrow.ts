// The narrow tier: windows under 1024 px wide (a 1280 window at 200 % zoom and more). The stage stacks in the page,
// which scrolls down, instead of floating its columns over the canvas (WCAG 1.4.10). The CSS writes the same width
// in its media queries; this is the script's side of it.
export const NARROW_QUERY = '(max-width: 1023px)';

export const isNarrow = (): boolean => globalThis.matchMedia?.(NARROW_QUERY).matches ?? false;

// The phone tier: windows 767 px wide and under, a part of the narrow tier. The header keeps one row (brand, project,
// connection, ☰); the mode toggle, the view toggle and the mode's actions stand in a bar at the window's foot
// (BottomNav.svelte); 準備 opens on the table, the graph one press away. The CSS writes the same width in its media
// queries; this is the script's side of it.
export const PHONE_QUERY = '(max-width: 767px)';

export const isPhone = (): boolean => globalThis.matchMedia?.(PHONE_QUERY).matches ?? false;

/** The view 準備 opens on: the table on a phone, where a graph's cards are too small to read, the graph elsewhere. */
export const defaultView = (): 'graph' | 'table' => (isPhone() ? 'table' : 'graph');
