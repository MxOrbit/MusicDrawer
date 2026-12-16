import { Text } from '@mantine/core';
import { IconAlertTriangle } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import type { TaskRule } from '../../api/types';
import type { CleanupForm } from '../cleanup/options';
import { archiveDecisionRisks } from '../musicArchive/options';
import { newRuleForm } from '../rules/form';
import { referencedRule, type StepDraft } from './form';
import classes from './SourcesPanel.module.css';

const archiveWarnings = {
  archiveDelete: 'musicArchive.selection.risk.delete',
  attachments: 'automaticDecision.attachments',
  archiveSelection: 'musicArchive.selection.risk.choose',
  archiveMerge: 'musicArchive.selection.risk.merge',
  archiveLink: 'musicArchive.selection.risk.link',
  archiveUnify: 'musicArchive.selection.risk.unify',
} as const satisfies Record<keyof ReturnType<typeof archiveDecisionRisks>, string>;

const archiveRiskKinds = Object.keys(archiveWarnings) as (keyof typeof archiveWarnings)[];

export function PlanWarnings({ steps, rules }: { steps: readonly StepDraft[]; rules?: readonly TaskRule[] }) {
  const { t, i18n } = useTranslation();
  const archiveRisks = new Set<keyof typeof archiveWarnings>();
  const cleanupCategories = new Set<CleanupForm['autoClean'][number]>();
  let overwritesTags = false;
  let forcesSymlinkCleanup = false;

  for (const { task } of steps) {
    const reference = referencedRule(task, rules);
    const form = task.kind === 'inline' ? task.form
      : reference ? newRuleForm(reference.config.kind, reference.config) : undefined;
    switch (form?.kind) {
      case 'tag':
        overwritesTags ||= Boolean(form.value?.overwrite);
        break;
      case 'archive_music': {
        const risks = archiveDecisionRisks(form.value);
        for (const kind of archiveRiskKinds) if (risks[kind]) archiveRisks.add(kind);
        break;
      }
      case 'cleanup_scan':
        for (const category of form.value.autoClean) cleanupCategories.add(category);
        forcesSymlinkCleanup ||= form.value.forceInvalidSymlinks;
        break;
    }
  }

  const hasDecisions = archiveRisks.size > 0 || overwritesTags;
  if (!hasDecisions && cleanupCategories.size === 0) return null;

  const heading = t(hasDecisions ? 'automaticDecision.warning' : 'cleanup.irreversible');
  const list = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);
  const removals = [...cleanupCategories].map((category) => t(`cleanup.category.${category}`));
  if (archiveRisks.has('attachments')) removals.unshift(t('plans.risks.attachments'));
  if (archiveRisks.has('archiveDelete')) removals.unshift(t('plans.risks.verifiedCopies'));
  const overwrites: string[] = [];
  if (overwritesTags) overwrites.push(t('detail.existingTags'));
  if (archiveRisks.has('archiveMerge')) overwrites.push(t('plans.risks.trackMetadata'));
  if (archiveRisks.has('archiveUnify')) overwrites.push(t('plans.risks.albumMetadata'));

  const warnings = archiveRiskKinds.filter((kind) => archiveRisks.has(kind)).map((kind) => t(archiveWarnings[kind]));
  if (overwritesTags) warnings.push(t('automaticDecision.tags'));
  if (cleanupCategories.size > 0) {
    const removed = [...cleanupCategories].filter((category) => category !== 'empty_embedded_lyrics');
    if (hasDecisions) warnings.push(t('cleanup.irreversible'));
    if (removed.length > 0) warnings.push(t('cleanup.autoRemove', {
      categories: list.format(removed.map((category) => t(`cleanup.category.${category}`))),
    }));
    if (cleanupCategories.has('invalid_symlink')) warnings.push(t('cleanup.removesLink'));
    if (cleanupCategories.has('empty_embedded_lyrics')) warnings.push(t('cleanup.editsEmbeddedLyrics'));
    if (forcesSymlinkCleanup) warnings.push(t('cleanup.forceInvalidSymlinksWarning'));
  }

  return (
    <div role="note" aria-label={heading} className={classes.planWarnings} data-destructive={removals.length > 0 || undefined}>
      <IconAlertTriangle size={15} aria-hidden />
      <div>
        <Text size="xs" fw={600}>{heading}</Text>
        {removals.length > 0 ? (
          <Text size="xs"><strong>{t('plans.risks.remove')}</strong>{' '}{list.format(removals)}</Text>
        ) : null}
        {overwrites.length > 0 ? (
          <Text size="xs"><strong>{t('plans.risks.overwrite')}</strong>{' '}{list.format(overwrites)}</Text>
        ) : null}
        <details className={classes.warningDisclosure}>
          <summary>{t('plans.risks.details')}</summary>
          <div className={classes.warningDetails} tabIndex={0}>
            {warnings.map((message) => <Text key={message} size="xs">{message}</Text>)}
          </div>
        </details>
      </div>
    </div>
  );
}
