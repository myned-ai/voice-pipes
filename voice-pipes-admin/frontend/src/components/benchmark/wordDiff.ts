/**
 * Lightweight LCS word-level diff for comparing a reference TTS prompt against
 * a round-trip ASR transcript.
 */

import englishSpellingRaw from './englishSpelling.json';

const ENGLISH_SPELLING = englishSpellingRaw as Record<string, string>;

export interface WordDiffToken {
  text: string;
  kind: 'same' | 'del' | 'ins';
}

const SPOKEN_DIGITS: Record<string, string> = {
  zero: '0',
  oh: '0',
  one: '1',
  two: '2',
  three: '3',
  four: '4',
  five: '5',
  six: '6',
  seven: '7',
  eight: '8',
  nine: '9',
  ten: '10',
  eleven: '11',
  twelve: '12',
  thirteen: '13',
  fourteen: '14',
  fifteen: '15',
  sixteen: '16',
  seventeen: '17',
  eighteen: '18',
  nineteen: '19',
  twenty: '20',
  thirty: '30',
  forty: '40',
  fifty: '50',
  sixty: '60',
  seventy: '70',
  eighty: '80',
  ninety: '90',
};

function normalizeToken(tok: string): string {
  const folded = tok
    .toLowerCase()
    .replace(/ß/g, 'ss')
    .replace(/œ/g, 'oe')
    .replace(/æ/g, 'ae')
    .replace(/[^a-z0-9']/g, '');
  const digitNorm = SPOKEN_DIGITS[folded] ?? folded;
  return ENGLISH_SPELLING[digitNorm] ?? digitNorm;
}

export function diffWords(reference: string, hypothesis: string): WordDiffToken[] {
  const refWords = reference.trim().split(/\s+/).filter(Boolean);
  const hypWords = hypothesis.trim().split(/\s+/).filter(Boolean);
  const n = refWords.length;
  const m = hypWords.length;

  // DP table for LCS length
  const dp: number[][] = Array.from({ length: n + 1 }, () => new Array<number>(m + 1).fill(0));
  for (let i = n - 1; i >= 0; i--) {
    const refNorm = normalizeToken(refWords[i]);
    for (let j = m - 1; j >= 0; j--) {
      if (refNorm && refNorm === normalizeToken(hypWords[j])) {
        dp[i][j] = dp[i + 1][j + 1] + 1;
      } else {
        dp[i][j] = Math.max(dp[i + 1][j], dp[i][j + 1]);
      }
    }
  }

  const tokens: WordDiffToken[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    const refNorm = normalizeToken(refWords[i]);
    if (refNorm && refNorm === normalizeToken(hypWords[j])) {
      tokens.push({ text: hypWords[j], kind: 'same' });
      i++;
      j++;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      tokens.push({ text: refWords[i], kind: 'del' });
      i++;
    } else {
      tokens.push({ text: hypWords[j], kind: 'ins' });
      j++;
    }
  }
  while (i < n) {
    tokens.push({ text: refWords[i++], kind: 'del' });
  }
  while (j < m) {
    tokens.push({ text: hypWords[j++], kind: 'ins' });
  }
  return tokens;
}
