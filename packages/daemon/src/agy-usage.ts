import { stat } from 'node:fs/promises';
import path from 'node:path';
import type { TokenUsage } from '../../protocol/src/index.ts';

type ObjectValue = Record<string, unknown>;
type RateLimits = NonNullable<TokenUsage['rateLimits']>;
type QuotaWindow = RateLimits['windows'][number];

const object = (value: unknown): ObjectValue | undefined =>
  value !== null && typeof value === 'object' && !Array.isArray(value) ? value as ObjectValue : undefined;

// Resolves only the exact conversation transcript under ~/.gemini/antigravity-cli/brain.
// Never falls back to directory scans or modification time.
export async function agyTranscript(sessionId: string, home: string): Promise<string | undefined> {
  if (!sessionId || sessionId === '.' || sessionId === '..' || /[\\/\0]/.test(sessionId)) return;
  const file = path.join(home, '.gemini', 'antigravity-cli', 'brain', sessionId, '.system_generated', 'logs', 'transcript_full.jsonl');
  return (await stat(file).catch(() => undefined))?.isFile() ? file : undefined;
}

export function agyAccountOf(data: unknown): string {
  const email = object(data)?.email;
  return typeof email === 'string' && email.trim() ? email.trim().toLowerCase() : 'default';
}

function parseBucket(bucketId: string, raw: unknown, observedAtMs: number): { usedPercent: number; resetsAt: number } | undefined {
  const bucket = object(raw);
  if (!bucket || bucket.disabled === true) return;
  const remaining = bucket.remaining_fraction;
  if (typeof remaining !== 'number' || !Number.isFinite(remaining) || remaining < 0 || remaining > 1) return;
  let resetsAt = NaN;
  if (typeof bucket.reset_time === 'string' && bucket.reset_time) {
    const parsed = Date.parse(bucket.reset_time);
    if (Number.isFinite(parsed)) resetsAt = Math.floor(parsed / 1000);
  }
  if (!Number.isSafeInteger(resetsAt) || resetsAt <= 0) {
    const seconds = bucket.reset_in_seconds;
    if (typeof seconds === 'number' && Number.isFinite(seconds) && seconds > 0) {
      resetsAt = Math.floor((observedAtMs + seconds * 1000) / 1000);
    }
  }
  if (!Number.isSafeInteger(resetsAt) || resetsAt <= 0 || !Number.isFinite(new Date(resetsAt * 1000).getTime())) return;
  if (!bucketId) return;
  return { usedPercent: Math.round((1 - remaining) * 100), resetsAt };
}

function windowFor(bucketId: string, parsed: { usedPercent: number; resetsAt: number }, groupPrefix?: 'gemini-' | '3p-'): QuotaWindow {
  const low = bucketId.toLowerCase();
  const is5h = low === '5h' || low === 'five_hour' || low === 'five-hour' || /(?:^|[-_])(?:5h|five[-_]hour)$/.test(low);
  const is7d = low === '7d' || low === 'weekly' || low === 'seven_day' || low === 'seven-day'
    || /(?:^|[-_])(?:weekly|7d|seven[-_]day)$/.test(low);
  const windowMinutes = is5h ? 300 : is7d ? 10080 : 0;
  let period: string | undefined;
  if (groupPrefix === '3p-') period = is5h ? '3P 5h' : is7d ? '3P 7d' : bucketId;
  else if (groupPrefix === 'gemini-') period = windowMinutes === 0 ? bucketId : undefined;
  else if (windowMinutes === 0) period = bucketId;
  else if (low !== '5h' && low !== '7d' && low !== 'weekly' && low !== 'five_hour' && low !== 'seven_day') period = bucketId;
  return { windowMinutes, ...(period ? { period } : {}), usedPercent: parsed.usedPercent, resetsAt: parsed.resetsAt };
}

// Parses Antigravity CLI statusLine quota buckets (e.g. gemini-5h/gemini-weekly, 3p-5h/3p-weekly).
// Picks the pool matching the active model so the titlebar stays compact like Claude and Codex.
export function agySnapshotLimits(data: unknown, observedAt: string): RateLimits | undefined {
  const root = object(data);
  const quota = object(root?.quota);
  const at = Date.parse(observedAt);
  if (!quota || !Number.isFinite(at)) return;

  const valid = new Map<string, { usedPercent: number; resetsAt: number }>();
  for (const [id, raw] of Object.entries(quota)) {
    const parsed = parseBucket(id, raw, at);
    if (parsed) valid.set(id, parsed);
  }
  if (!valid.size) return;

  const model = object(root?.model);
  const modelName = `${typeof model?.id === 'string' ? model.id : ''} ${typeof model?.display_name === 'string' ? model.display_name : ''}`.trim().toLowerCase();
  const prefer: 'gemini-' | '3p-' = !modelName || modelName.includes('gemini') ? 'gemini-' : '3p-';
  const fallback: 'gemini-' | '3p-' = prefer === 'gemini-' ? '3p-' : 'gemini-';

  const pickGroup = (prefix: 'gemini-' | '3p-'): QuotaWindow[] => {
    const picked: QuotaWindow[] = [];
    const seen = new Set<string>();
    for (const suffix of ['5h', 'five-hour', 'weekly', '7d', 'seven-day']) {
      const key = `${prefix}${suffix}`;
      const entry = valid.get(key);
      if (entry) { picked.push(windowFor(key, entry, prefix)); seen.add(key); }
    }
    for (const [key, entry] of valid) {
      if (!seen.has(key) && key.toLowerCase().startsWith(prefix)) picked.push(windowFor(key, entry, prefix));
    }
    return picked;
  };

  let windows = pickGroup(prefer);
  if (!windows.length) windows = pickGroup(fallback);
  if (!windows.length) windows = [...valid].map(([key, entry]) => windowFor(key, entry));
  return windows.length ? { observedAt: new Date(at).toISOString(), windows } : undefined;
}
