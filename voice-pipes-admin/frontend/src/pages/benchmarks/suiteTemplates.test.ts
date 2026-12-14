import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { SUITE_TEMPLATES } from './suiteTemplates';

describe('suite templates', () => {
  it('interruption reactions match the suite the benchmark ships', () => {
    const template = SUITE_TEMPLATES.find(t => t.id === 'interruption-reactions');
    const shipped = JSON.parse(readFileSync(
      '../../voice-pipes-bench/examples/benchmark/interruption-reactions.json',
      'utf8',
    ));
    const built = JSON.parse(template?.build() ?? '{}');
    expect(built.scenarios).toEqual(shipped.scenarios);
  });

  it('slow tasks match the suite the benchmark ships', () => {
    const template = SUITE_TEMPLATES.find(t => t.id === 'slow-tasks');
    const shipped = JSON.parse(readFileSync(
      '../../voice-pipes-bench/examples/benchmark/slow-tasks.json',
      'utf8',
    ));
    const built = JSON.parse(template?.build() ?? '{}');
    expect(built.scenarios).toEqual(shipped.scenarios);
    expect(built.description).toEqual(shipped.description);
  });
});
