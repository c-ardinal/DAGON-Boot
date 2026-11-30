import { createRawSnippet } from 'svelte';
import { render } from 'svelte/server';
import { describe, expect, test } from 'vitest';
import { DEFINE, MODE, PHONE_NAV, WRITE } from '../app/copy.ts';
import BottomNav from './BottomNav.svelte';

type Props = Parameters<typeof BottomNav>[1];
const bar = (p: Partial<Props> = {}) => render(BottomNav, { props: { mode: 'define', onmode: () => undefined, view: 'table', onview: () => undefined, ...p } }).body;
/** The radios in rendered order: [name, checked]. */
const radios = (body: string) => [...body.matchAll(/role="radio" aria-checked="(true|false)"[^>]*>([\s\S]*?)<\/button>/g)].map(([, c, inner]) => [inner.replace(/<svg[\s\S]*?<\/svg>|<[^>]*>/g, ''), c]);

describe('the phone bottom bar', () => {
  test('is a named navigation landmark: the mode toggle, then 準備 its view toggle, 表 first', () => {
    const b = bar();
    expect(b).toContain(`<nav aria-label="${PHONE_NAV.label}"`);
    expect(b).toContain(`role="radiogroup" aria-label="${MODE.label}"`);
    expect(b).toContain(`role="radiogroup" aria-label="${PHONE_NAV.view}"`);
    expect(radios(b)).toEqual([
      [MODE.define, 'true'],
      [MODE.operate, 'false'],
      [DEFINE.table, 'true'],
      [DEFINE.graph, 'false'],
    ]);
    expect(radios(bar({ view: 'graph' })).slice(2)).toEqual([
      [DEFINE.table, 'false'],
      [DEFINE.graph, 'true'],
    ]);
  });

  test('書込 shows the graph alone: no view toggle', () => {
    const b = bar({ mode: 'operate' });
    expect(b).not.toContain(`aria-label="${PHONE_NAV.view}"`);
    expect(radios(b)).toEqual([
      [MODE.define, 'false'],
      [MODE.operate, 'true'],
    ]);
  });

  test("the mode's actions stand above the toggles", () => {
    const actions = createRawSnippet((m: () => string) => ({ render: () => `<button class="button-primary-header"><span>${m() === 'operate' ? WRITE.run : 'gen'}</span></button>` }));
    const b = bar({ mode: 'operate', actions });
    expect(b.indexOf('button-primary-header')).toBeGreaterThan(-1);
    expect(b.indexOf('button-primary-header')).toBeLessThan(b.indexOf('<nav'));
    expect(b).toContain(`<span>${WRITE.run}</span>`);
  });

  test('a locked 書込 stays focusable and says why on hover', () => {
    expect(bar({ operateLocked: true })).toMatch(new RegExp(`aria-checked="false" aria-disabled="true" title="${MODE.offWhy.operate}"[^>]*>${MODE.operate}<`));
  });
});
