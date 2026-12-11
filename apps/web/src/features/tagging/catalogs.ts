import type { TFunction } from 'i18next';
import type { Catalog } from '../../api/refinement';

export const DEFAULT_CATALOG: Catalog = 'musicbrainz';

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
