import { Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { FileTrigger } from './fileEventForm';

export function FileTriggerSummary({ files, invalid = false }: { files: FileTrigger; invalid?: boolean }) {
  const { t, i18n } = useTranslation();
  const scope = files.scope ?? 'unit';
  const first = files.groups[0];
  const more = files.groups.length - 1;
  const list = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language, { type: 'disjunction' });
  const types = first && [...(first.categories ?? []).map((type) => t(`fileEvents.category.${type}`)), ...(first.include ?? [])];
  const match = first && types && first.events.length > 0 && types.length > 0
    ? t('fileEvents.summary.match', {
      events: list.format(first.events.map((kind) => t(`fileEvents.kind.${kind}`))),
      types: list.format(types),
      location: list.format(first.paths ?? []) || t('fileEvents.summary.anyLocation'),
    }) : null;

  return (
    <>
      {match ? <Text size="xs" c="var(--md-ink-muted)" lineClamp={2}>
        <bdi>{match}</bdi>
      </Text> : null}
      {invalid || !match ? <Text size="xs" c={invalid ? 'red' : 'var(--md-ink-muted)'} role={invalid ? 'alert' : undefined}>
        {t('fileEvents.conditions.incomplete')}
      </Text> : null}
      {more > 0 ? <Text size="xs" c="var(--md-ink-muted)">{t('fileEvents.summary.moreGroups', { count: more })}</Text> : null}
      {files.exclude?.length ? <Text size="xs" c="var(--md-ink-muted)" lineClamp={1}>
        {t('fileEvents.conditions.exclude')} · <bdi>{list.format(files.exclude)}</bdi>
      </Text> : null}
      <Text size="xs">{t('fileEvents.summary.scope', { scope: t(`fileEvents.scope.${scope}`) })}</Text>
      {scope !== 'unit' ? <Text size="xs" c="var(--mantine-color-yellow-light-color)">{t('fileEvents.scopeRisk')}</Text> : null}
    </>
  );
}
