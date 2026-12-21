import { Button, Loader, Text } from '@mantine/core';
import { IconDisc } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ErrorNote } from './ErrorNote';
import { coverMime, MAX_COVER_BYTES } from './fileDraft';
import { useEditorApi } from './queries';
import type { ReleaseSummary } from './types';
import classes from './Cover.module.css';

// The catalog serves full-size images even for thumbnails. Share two slots across open searches.
let freeSlots = 2;
const waiting: Array<() => void> = [];

async function fetchCover(signal: AbortSignal, fetchImage: () => Promise<Blob | null>) {
  if (freeSlots > 0) freeSlots--;
  else await new Promise<void>((resolve) => waiting.push(resolve));
  try {
    signal.throwIfAborted();
    const blob = await fetchImage();
    if (!blob) return null;
    if (blob.size > MAX_COVER_BYTES) return { error: 'onlineMatch.tooLarge' };
    signal.throwIfAborted();
    const base64 = await new Promise<string>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result).split(',')[1] ?? '');
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(blob);
    });
    const mime = coverMime(base64);
    if (!mime) return { error: 'onlineMatch.invalidCover' };
    return { base64, src: `data:${mime};base64,${base64}` };
  } finally {
    const next = waiting.shift();
    if (next) next();
    else freeSlots++;
  }
}

function useReleaseCover({ source, id }: ReleaseSummary) {
  const api = useEditorApi();
  return useQuery({
    queryKey: ['refinement', 'cover', source, id],
    queryFn: ({ signal }) => fetchCover(signal, () => api.getReleaseCover(source, id, signal)),
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

export function CoverThumbnail({ release }: { release: ReleaseSummary }) {
  const ref = useRef<HTMLDivElement>(null);
  const [seen, setSeen] = useState(false);
  // Start lazily, then keep the query mounted until the result leaves the list.
  useEffect(() => {
    if (typeof IntersectionObserver === 'undefined') return;
    const observer = new IntersectionObserver(entries => {
      if (entries.some(entry => entry.isIntersecting)) {
        observer.disconnect();
        setSeen(true);
      }
    });
    if (ref.current) observer.observe(ref.current);
    return () => observer.disconnect();
  }, []);
  return (
    <div className={classes.thumbnail} ref={ref} aria-hidden>
      {seen ? <ThumbnailImage release={release} /> : <IconDisc />}
    </div>
  );
}

function ThumbnailImage({ release }: { release: ReleaseSummary }) {
  const { data, isFetching } = useReleaseCover(release);
  const [failed, setFailed] = useState(false);
  if (isFetching) return <Loader size="xs" />;
  if (!data?.src || failed) return <IconDisc />;
  return <img alt="" src={data.src} decoding="async" onError={() => setFailed(true)} />;
}

interface CoverPreviewProps {
  release: ReleaseSummary;
  current?: string;
  disabled: boolean;
  onReplace: (base64: string) => void;
  large?: boolean;
}

export function CoverPreview({ release, current, disabled, onReplace, large }: CoverPreviewProps) {
  const { t } = useTranslation();
  const query = useReleaseCover(release);
  const [imageState, setImageState] = useState<'loading' | 'ready' | 'failed'>('loading');
  if (query.isFetching) return <Loader size="xs" />;
  if (query.isError) return <ErrorNote error={query.error} onRetry={() => void query.refetch()} />;
  const cover = query.data;
  if (!cover) return large ? <Text size="sm" c="dimmed" role="status">{t('onlineMatch.noCover')}</Text> : null;
  if (imageState === 'failed' || !cover.base64) return <Text size="xs" c="red" role="alert">{t(cover.error ?? 'onlineMatch.invalidCover')}</Text>;
  return (
    <div className={classes.preview} data-large={large || undefined}>
      <img
        src={cover.src}
        alt={t('tagging.artwork')}
        onLoad={event => {
          setImageState('ready');
          if (large) event.currentTarget.parentElement?.scrollIntoView?.({ block: 'nearest' });
        }}
        onError={() => setImageState('failed')}
      />
      <Button
        size="compact-sm"
        variant="light"
        disabled={disabled || imageState !== 'ready' || current === cover.base64}
        onClick={() => onReplace(cover.base64)}
      >
        {t(current === cover.base64 ? 'releaseMatch.chosen' : 'onlineMatch.useCover')}
      </Button>
    </div>
  );
}
