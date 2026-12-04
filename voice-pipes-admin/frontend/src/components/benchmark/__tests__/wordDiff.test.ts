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
});
