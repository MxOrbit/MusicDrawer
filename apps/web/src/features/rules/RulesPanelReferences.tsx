import { Alert, Anchor, Button, Loader, Stack, Text } from '@mantine/core';
import type { UseQueryResult } from '@tanstack/react-query';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import type { RuleReference } from '../../api/types';
import { useFormatters } from '../../i18n/format';
import { useFolderLabel } from '../shell/labels';
import { useSources } from '../sources/queries';
import { findPlan, planHref } from '../sources/reference';
import classes from './RulesPanel.module.css';

export function RuleReferences({ query, onNavigate }: { query: UseQueryResult<RuleReference[]>; onNavigate: () => void }) {
  const { t } = useTranslation();
  const folderLabel = useFolderLabel();
  const format = useFormatters();
  const heading = useId();
  const sources = useSources(Boolean(query.data?.length));

  return (
    <Stack component="section" gap="xs" aria-labelledby={heading}>
      <Text id={heading} component="h3" size="sm" fw={600}>{t('rules.references')}</Text>
      {query.isPending ? <Loader size="xs" role="status" aria-labelledby={heading} /> : null}
      {query.isError ? (
        <Alert color="red" role="alert">
          <Stack gap="xs" align="flex-start">
            <Text size="sm">{t('rules.referencesLoadFailed')}</Text>
            <Button size="compact-sm" variant="default" loading={query.isFetching} onClick={() => void query.refetch()}>
              {t('sources.retry')}
            </Button>
          </Stack>
        </Alert>
      ) : null}
      {query.isSuccess && query.data.length === 0 ? <Text size="sm" c="var(--md-ink-muted)">{t('rules.noReferences')}</Text> : null}
      {query.data && query.data.length > 0 ? (
        <ul className={classes.references} role="list">
          {query.data.map((reference) => {
            const { directory, plan_id, step_id } = reference;
            const { plan, stepIndex } = findPlan(sources.data ?? [], reference);
            const step = plan?.steps[stepIndex];
            const taskKind = step?.task.kind === 'rule' ? step.task.task_kind
              : step?.task.kind === 'inline' ? step.task.config.kind : step?.task.kind;
            const position = stepIndex < 0 ? step_id : format.number(stepIndex + 1);
            const location = taskKind ? t('rules.referenceLink', {
              plan: plan?.name,
              step: t('plans.stepPosition', { position: stepIndex + 1, task: t(`jobKind.${taskKind}`) }),
            }) : t('rules.referenceLocation', { plan: plan?.name ?? plan_id, step: position });
            return (
              <li key={JSON.stringify([directory, plan_id, step_id])}>
                <Text size="sm"><bdi>{folderLabel(directory)}</bdi></Text>
                <Anchor component={Link} to={planHref(reference)} preventScrollReset size="sm" onClick={(event) => {
                  if (!(event.altKey || event.ctrlKey || event.metaKey || event.shiftKey)) onNavigate();
                }}>{location}</Anchor>
              </li>
            );
          })}
        </ul>
      ) : null}
    </Stack>
  );
}
