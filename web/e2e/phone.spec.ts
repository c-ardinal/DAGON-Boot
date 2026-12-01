import { expect, test, type Page } from '@playwright/test';
import { focusFaults, openSample, reachFaults } from './console.ts';

// The phone tier (767 px of window and under, web/README.md "Window sizes"): 準備 opens on the table with the graph one
// press away, the mode toggle, the view toggle and the mode's actions stand in a bar at the window's foot, and the
// header keeps one row. From 768 px up nothing of it shows.
const PHONES = [[375, 667], [320, 568], [414, 896], [767, 800]] as const;

/** The header's parts all on one row inside a bar of the phone's header height (56 px). */
async function oneRow(p: Page): Promise<string[]> {
  return p.evaluate(() => {
    const faults: string[] = [];
    const bar = document.querySelector('.frame > header')!.getBoundingClientRect();
    if (Math.round(bar.height) !== 56) faults.push(`header ${Math.round(bar.height)} px tall`);
    const parts = [...document.querySelectorAll('.frame > header .left > *, .frame > header .right > *, .frame > header > *')].filter((e) => e.getBoundingClientRect().width > 0);
    if (parts.length < 4) faults.push(`only ${parts.length} header parts found`);
    for (const e of parts) {
      const r = e.getBoundingClientRect();
      if (r.top < bar.top - 0.5 || r.bottom > bar.bottom + 0.5 || r.left < -0.5 || r.right > innerWidth + 0.5) faults.push(`${e.className} outside the one-row header`);
    }
    return faults;
  });
}

const bottomBar = (p: Page) => p.locator('.bottom-bar');
const nav = (p: Page) => p.getByRole('navigation', { name: 'モードと表示形式' });

for (const [w, h] of PHONES) {
  test(`phone ${w}x${h}: 準備 opens on the table, the graph is one press away, the bar stays at the foot and the header keeps one row`, async ({ page }) => {
    await page.setViewportSize({ width: w, height: h });
    await openSample(page, 'sim');
    // The table, and no graph behind it.
    await expect(page.locator('.edit-area.table')).toBeVisible();
    await expect(page.locator('.node')).toHaveCount(0);
    await expect(nav(page).getByRole('radio', { name: '表' })).toHaveAttribute('aria-checked', 'true');
    // The header holds no mode toggle and no actions: they stand in the bottom bar.
    await expect(page.locator('header .modes, header .actions')).toHaveCount(0);
    await expect(bottomBar(page).getByRole('button', { name: 'テンプレート生成' })).toBeVisible();
    expect(await oneRow(page)).toEqual([]);
    // The bar stays at the window's foot, across its width, while the page scrolls under it.
    const at = async () => (await bottomBar(page).boundingBox())!;
    const bar = await at();
    expect([Math.round(bar.x), Math.round(bar.width), Math.round(bar.y + bar.height)]).toEqual([0, w, h]);
    await page.evaluate(() => scrollTo(0, document.documentElement.scrollHeight));
    expect(Math.round((await at()).y + (await at()).height)).toBe(h);
    // The page's last part scrolls up above the bar, not under it.
    const last = await page.locator('.dock').boundingBox();
    expect(last!.y + last!.height).toBeLessThanOrEqual((await at()).y + 0.5);
    await page.evaluate(() => scrollTo(0, 0));
    expect(await reachFaults(page)).toEqual([]);
    expect(await focusFaults(page)).toEqual([]);

    // The graph: one press in the bar, every card inside the canvas.
    await nav(page).getByRole('radio', { name: 'グラフ' }).click();
    await expect(page.locator('.node').first()).toBeVisible();
    await expect(page.locator('.edit-area.table')).toHaveCount(0);
    await page.locator('#canvas').focus();
    await page.keyboard.press('f');
    await page.waitForTimeout(400);
    const outside = await page.evaluate(() => {
      const c = document.querySelector('main#canvas')!.getBoundingClientRect();
      return [...document.querySelectorAll('.node')].filter((n) => { const r = n.getBoundingClientRect(); return r.left < c.left - 0.5 || r.right > c.right + 0.5 || r.top < c.top - 0.5 || r.bottom > c.bottom + 0.5; }).length;
    });
    expect(outside).toBe(0);
    expect(await oneRow(page)).toEqual([]);

    // 書込: its actions in the bar, no view toggle (the graph alone), the header still one row.
    await nav(page).getByRole('radio', { name: '書込' }).click();
    await expect(bottomBar(page).getByRole('button', { name: '書込', exact: true })).toBeVisible();
    await expect(nav(page).getByRole('radiogroup', { name: '表示形式' })).toHaveCount(0);
    await expect(page.locator('.node').first()).toBeVisible();
    expect(await oneRow(page)).toEqual([]);
    expect(await reachFaults(page)).toEqual([]);
    // Back in 準備 the view chosen is kept.
    await nav(page).getByRole('radio', { name: '準備' }).click();
    await expect(nav(page).getByRole('radio', { name: 'グラフ' })).toHaveAttribute('aria-checked', 'true');
    await nav(page).getByRole('radio', { name: '表' }).click();
    await expect(page.locator('.edit-area.table')).toBeVisible();
  });
}

test('phone: ノードの追加 in the table opens the parts window, closed at first so the table comes first', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 667 });
  await openSample(page, 'sim');
  await expect(page.locator('.float.parts')).toHaveCount(0);
  await page.getByRole('button', { name: 'ノードの追加' }).click();
  await expect(page.locator('.float.parts')).toBeVisible();
  await expect(page.locator('#list-h')).toBeFocused();
});

test('phone: the start screen has one header row and no bottom bar', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 667 });
  await page.goto('/?sim');
  await page.waitForTimeout(700);
  await expect(bottomBar(page)).toHaveCount(0);
  const bar = (await page.locator('.frame > header').boundingBox())!;
  expect(Math.round(bar.height)).toBe(56);
});

for (const [w, h] of [[1440, 900], [1024, 768], [768, 800]] as const) {
  test(`${w}x${h} is not a phone: no bottom bar, the graph first, the mode toggle and the actions in the header`, async ({ page }) => {
    await page.setViewportSize({ width: w, height: h });
    await openSample(page, 'sim');
    await expect(bottomBar(page)).toHaveCount(0);
    await expect(nav(page)).toHaveCount(0);
    await expect(page.locator('.node').first()).toBeVisible();
    await expect(page.locator('.edit-area.table')).toHaveCount(0);
    await expect(page.locator('.float.parts')).toBeVisible();
    await expect(page.locator('header .modes').getByRole('radio', { name: '準備' })).toHaveAttribute('aria-checked', 'true');
    await expect(page.locator('header .actions').getByRole('button', { name: 'テンプレート生成' })).toBeVisible();
    // The wide tier's bar is one 44 px row; the narrow tier's (768 to 1023) wraps as it did.
    const bar = (await page.locator('.frame > header').boundingBox())!;
    if (w >= 1024) expect(Math.round(bar.height)).toBe(44);
    else expect(bar.height).toBeGreaterThan(44);
    // A phone-sized window opened later keeps the view the user had.
    await page.setViewportSize({ width: 375, height: 667 });
    await expect(bottomBar(page)).toBeVisible();
    await expect(nav(page).getByRole('radio', { name: 'グラフ' })).toHaveAttribute('aria-checked', 'true');
    await page.setViewportSize({ width: w, height: h });
    await expect(bottomBar(page)).toHaveCount(0);
    await expect(page.locator('header .modes')).toBeVisible();
  });
}

for (const [w, h] of [[375, 667], [320, 568]] as const) {
  test(`phone ${w}x${h}: the version list of 書込 opens above the bottom bar, every row inside the window`, async ({ page }) => {
    await page.setViewportSize({ width: w, height: h });
    await openSample(page, 'sim');
    await nav(page).getByRole('radio', { name: '書込' }).click();
    await page.locator('header').getByRole('button', { name: '接続' }).click();
    await page.locator('.st-alive').first().waitFor({ timeout: 60_000 });
    const caret = bottomBar(page).locator('.split .caret');
    await expect(caret).toHaveAttribute('aria-disabled', 'false', { timeout: 30_000 });
    await caret.click();
    const list = bottomBar(page).locator('.split .list');
    await expect(list).toBeVisible();
    await page.waitForTimeout(400);
    const [l, c] = [(await list.boundingBox())!, (await caret.boundingBox())!];
    // Above the button, below the window's top edge: no row out of reach under the fixed bar.
    expect(l.y + l.height).toBeLessThanOrEqual(c.y + 0.5);
    expect(l.y).toBeGreaterThanOrEqual(-0.5);
    // The last row scrolls into the list's own view and is pressed there.
    const last = list.locator('.row').last();
    await last.scrollIntoViewIfNeeded();
    const r = (await last.boundingBox())!;
    expect(r.y).toBeGreaterThanOrEqual(-0.5);
    expect(r.y + r.height).toBeLessThanOrEqual(c.y + 0.5);
  });
}
