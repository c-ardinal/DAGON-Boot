import { describe, expect, test } from 'vitest';
import { NODE } from '../copy.ts';
import { cardChipOf } from './states.ts';

describe('a node written through a link that closes a ring', () => {
  test('its card names the node the write went through', () => {
    const chip = cardChipOf({ stage: 'done', percent: 100, via: 'a' }, undefined);
    expect(chip?.chip).toBe(NODE.viaSpare('a'));
    expect(chip?.silent).toBe(false);
  });

  test('a failed node written through it shows both', () => {
    const chip = cardChipOf({ stage: 'previous', percent: 100, via: 'a' }, undefined);
    expect(chip?.chip).toContain(NODE.viaSpare('a'));
    expect(chip?.spoken).toContain(NODE.viaSpare('a'));
  });

  test('a node written over its own link shows nothing once confirmed', () => {
    expect(cardChipOf({ stage: 'done', percent: 100 }, undefined)).toBeNull();
  });
});
