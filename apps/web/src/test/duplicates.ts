import type { DuplicateEvidence, DuplicateGroup } from '../api/types';

export function makeGroup(paths: string[], pairs: [string, string, DuplicateEvidence][], overrides: Partial<DuplicateGroup> = {}): DuplicateGroup {
  return {
    id: 'group-1',
    files: paths.map((path, index) => ({
      path,
      media: { has_cover: false },
      scan_lyrics_bytes: 0,
      codec: 'flac',
      lossless: true,
      duration_ms: 180_000,
      size: 1_000_000 + index,
      modified_ms: Date.UTC(2026, 0, 1 + index),
    })),
    pairs: pairs.map(([left, right, evidence]) => ({ left, right, evidence })),
    recommended: paths[0] ?? '',
    recommendation_reason: 'stable_order',
    state: 'open',
    deleted: [],
    ...overrides,
  };
}
