import { describe, expect, it } from 'vitest';
import { diffWords } from '../wordDiff';

describe('diffWords', () => {
  it('marks identical words as same (ignoring punctuation and case)', () => {
    const tokens = diffWords('Hello, world!', 'hello world');
    expect(tokens).toEqual([
      { text: 'hello', kind: 'same' },
      { text: 'world', kind: 'same' },
    ]);
  });

  it('marks dropped reference words as del and extra hypothesis words as ins', () => {
    const tokens = diffWords('Done well, the user forgets.', 'the user really forgets');
    expect(tokens.filter((t) => t.kind === 'del').map((t) => t.text)).toEqual(['Done', 'well,']);
    expect(tokens.filter((t) => t.kind === 'ins').map((t) => t.text)).toEqual(['really']);
    expect(tokens.filter((t) => t.kind === 'same').map((t) => t.text)).toEqual([
      'the',
      'user',
      'forgets',
    ]);
  });

  it('treats spoken number words as equal to digits', () => {
    const tokens = diffWords(
      'Your order number is 4 8 2 1 9 7.',
      'Your order number is four eight two one nine seven.',
    );
    expect(tokens.every((t) => t.kind === 'same')).toBe(true);
  });

  it('treats UK/US English spelling variants and European ligatures as equal', () => {
    const tokens = diffWords(
      'recognise the colour in Straße and cœur',
      'recognize the color in Strasse and coeur',
    );
    expect(tokens.every((t) => t.kind === 'same')).toBe(true);
  });
});
