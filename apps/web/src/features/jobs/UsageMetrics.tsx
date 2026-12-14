import { useTranslation } from 'react-i18next';
import type { components } from '../../api/schema';
import { useFormatters } from '../../i18n/format';

const METRICS = {
  network_requests: 'jobControl.networkRequests',
  cache_hits: 'jobControl.cacheHits',
  shared_requests: 'jobControl.sharedRequests',
  associations: 'jobControl.associations',
} as const;

type Usage = components['schemas']['SourceUsage'];
const names = Object.keys(METRICS) as (keyof Usage)[];

/** Shared labels for the same four measurements at job, provider and lookup scope. */
export function UsageMetrics({ usage, complete = true, showZero = true }: {
  usage: Usage;
  complete?: boolean;
  showZero?: boolean;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  return names.map((metric) => {
    const count = usage[metric];
    if (count === 0 && !showZero) return null;
    // Network attempts were recorded independently of the newer reuse counters.
    const unavailable = count == null || (!complete && count === 0 && metric !== 'network_requests');
    return (
      <div key={metric}>
        <dt>{t(METRICS[metric])}</dt>
        <dd>{unavailable ? '—' : format.number(count)}</dd>
      </div>
    );
  });
}
