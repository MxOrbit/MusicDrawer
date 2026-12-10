import type { Catalog } from '../../api/refinement';

export const DEFAULT_CATALOG: Catalog = 'musicbrainz';

/** Catalog names are brand names and are not translated. */
const CATALOG_NAMES: Readonly<Record<string, string>> = {
  musicbrainz: 'MusicBrainz',
  qqmusic: 'QQ Music',
  netease: 'NetEase Cloud Music',
  kugou: 'KuGou Music',
  migu: 'Migu Music',
  kuwo: 'Kuwo Music',
  discogs: 'Discogs',
};

export function catalogName(catalog: string): string {
  return CATALOG_NAMES[catalog] ?? catalog;
}

export function isKnownCatalog(value: unknown): value is Catalog {
  return typeof value === 'string' && value in CATALOG_NAMES;
}

/** Whether the catalog is the one the server uses when a request names none. */
export function isDefaultCatalog(catalog: string | null | undefined): boolean {
  return catalog === null || catalog === undefined || catalog === DEFAULT_CATALOG;
}
