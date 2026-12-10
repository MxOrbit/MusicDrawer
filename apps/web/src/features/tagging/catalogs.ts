import type { TFunction } from 'i18next';
import type { Catalog } from '../../api/refinement';

export const DEFAULT_CATALOG: Catalog = 'musicbrainz';

const CATALOG_IDS = ['musicbrainz', 'discogs', 'qqmusic', 'netease', 'kugou', 'migu', 'kuwo'] as const satisfies readonly Catalog[];
const PRIORITY_CATALOGS: readonly Catalog[] = [DEFAULT_CATALOG, 'discogs'];

export function orderCatalogs(catalogs: Catalog[]): Catalog[] {
  return [
    ...PRIORITY_CATALOGS.filter((id) => catalogs.includes(id)),
    ...catalogs.filter((id) => !PRIORITY_CATALOGS.includes(id)),
  ];
}

export function catalogName(t: TFunction, catalog: string): string {
  return t(`catalogNames.${catalog}`, { defaultValue: catalog });
}

export function isKnownCatalog(value: unknown): value is Catalog {
  return CATALOG_IDS.some((catalog) => catalog === value);
}

/** Whether the catalog is the one the server uses when a request names none. */
export function isDefaultCatalog(catalog: string | null | undefined): boolean {
  return catalog === null || catalog === undefined || catalog === DEFAULT_CATALOG;
}
