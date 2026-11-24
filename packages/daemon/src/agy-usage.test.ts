import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { agyAccountOf, agySnapshotLimits, agyTranscript } from './agy-usage.ts';

const base = path.resolve(import.meta.dirname, '../../../.tmp/app-m0-validation');

test('agySnapshotLimits picks the pool matching the active model and computes usedPercent', () => {
  const observedAt = '2026-11-24T13:37:00.000Z';
  const quota = {
    '3p-5h': { remaining_fraction: 1, reset_time: '2026-11-24T18:37:03Z', reset_in_seconds: 17998 },
    '3p-weekly': { remaining_fraction: 0.75, reset_time: '2026-12-01T13:37:03Z', reset_in_seconds: 604798 },
    'gemini-5h': { remaining_fraction: 0.8416325, reset_time: '2026-11-24T16:59:44Z', reset_in_seconds: 12159 },
    'gemini-weekly': { remaining_fraction: 0.95540816, reset_time: '2026-12-01T11:59:44Z', reset_in_seconds: 598959 },
  };
  const gemini = agySnapshotLimits({ model: { id: 'Gemini 4 Neon (High)' }, quota }, observedAt);
  assert.deepEqual(gemini, {
    observedAt,
    windows: [
      { windowMinutes: 300, usedPercent: 16, resetsAt: Math.floor(Date.parse('2026-11-24T16:59:44Z') / 1000) },
      { windowMinutes: 10080, usedPercent: 4, resetsAt: Math.floor(Date.parse('2026-12-01T11:59:44Z') / 1000) },
    ],
  });

  const thirdParty = agySnapshotLimits({ model: { display_name: 'Claude Sonnet' }, quota }, observedAt);
  assert.deepEqual(thirdParty, {
    observedAt,
    windows: [
      { windowMinutes: 300, period: '3P 5h', usedPercent: 0, resetsAt: Math.floor(Date.parse('2026-11-24T18:37:03Z') / 1000) },
      { windowMinutes: 10080, period: '3P 7d', usedPercent: 25, resetsAt: Math.floor(Date.parse('2026-12-01T13:37:03Z') / 1000) },
    ],
  });
});

test('agySnapshotLimits falls back to reset_in_seconds and ignores disabled or invalid buckets', () => {
  const observedAt = '2026-11-24T13:00:00.000Z';
  const limits = agySnapshotLimits({
    quota: {
      'gemini-5h': { remaining_fraction: 0.5, reset_in_seconds: 3600 },
      'gemini-weekly': { remaining_fraction: 0.2, reset_time: '2026-12-01T00:00:00Z', disabled: true },
      'bad-fraction': { remaining_fraction: 1.5, reset_in_seconds: 60 },
      'no-reset': { remaining_fraction: 0.5 },
    },
  }, observedAt);
  assert.deepEqual(limits, {
    observedAt,
    windows: [
      { windowMinutes: 300, usedPercent: 50, resetsAt: Math.floor(Date.parse('2026-11-24T14:00:00.000Z') / 1000) },
    ],
  });
  assert.equal(agySnapshotLimits({ quota: {} }, observedAt), undefined);
  assert.equal(agySnapshotLimits({ quota: { 'gemini-5h': { remaining_fraction: 0.5, reset_in_seconds: 60 } } }, 'invalid'), undefined);
});

test('agyAccountOf normalizes email and agyTranscript requires an exact brain transcript file', async () => {
  assert.equal(agyAccountOf({ email: ' Dev@Example.com ' }), 'dev@example.com');
  assert.equal(agyAccountOf({}), 'default');
  await mkdir(base, { recursive: true });
  const home = await mkdtemp(path.join(base, 'agy-home-'));
  try {
    const file = path.join(home, '.gemini', 'antigravity-cli', 'brain', 'conv-1', '.system_generated', 'logs', 'transcript_full.jsonl');
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, '');
    assert.equal(await agyTranscript('conv-1', home), file);
    assert.equal(await agyTranscript('conv-2', home), undefined);
    for (const bad of ['', '.', '..', '../conv-1', 'a/b']) {
      assert.equal(await agyTranscript(bad, home), undefined);
    }
  } finally { await rm(home, { recursive: true, force: true }); }
});
