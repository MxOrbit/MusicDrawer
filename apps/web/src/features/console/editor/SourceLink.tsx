import { Anchor } from '@mantine/core';
import { IconExternalLink } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { catalogName } from '../../tagging/catalogs';
import type { ReleaseSummary } from './types';

export function releaseUrl(release: ReleaseSummary) {
  const id = encodeURIComponent(release.id);
  switch (release.source) {
    case 'musicbrainz': return `https://musicbrainz.org/release/${id}`;
    case 'discogs': return `https://www.discogs.com/release/${id}`;
    case 'qqmusic': return `https://y.qq.com/n/ryqq/albumDetail/${id}`;
    case 'netease': return `https://music.163.com/album?id=${id}`;
    case 'kugou': return `https://www.kugou.com/album/${id}.html`;
    case 'kuwo': return `https://www.kuwo.cn/album_detail/${id}`;
    case 'migu': return `https://music.migu.cn/v5/#/albumDetail?albumId=${id}&playlistType=2003`;
  }
}

interface Props {
  source: string;
  title: string;
  href?: string | null;
  compact?: boolean;
}

export function SourceLink({ source, title, href, compact }: Props) {
  const { t } = useTranslation();
  const name = source === 'lrclib' ? 'LRCLIB' : catalogName(t, source);
  if (!href?.startsWith('https://')) return compact ? null : <>{name}</>;
  const label = t('viewer.open', { name: name + ' · ' + title });
  return (
    <Anchor href={href} target="_blank" rel="noopener noreferrer" size="xs" fw={500}
      aria-label={label} title={label} style={{ display: 'inline-flex', alignItems: 'center', gap: 3, verticalAlign: 'middle' }}>
      {!compact && name}
      <IconExternalLink size={compact ? 17 : 13} aria-hidden />
    </Anchor>
  );
}
