import { SimpleGrid, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { Catalog } from '../../api/refinement';
import type { RuleConfig } from '../../api/types';
import { AutomaticCleanupNotice } from '../cleanup/CleanupFields';
import { archiveDecisionRisks, effectiveConflict, folderTemplate, type Paths } from '../musicArchive/options';
import { conflictLabels, outputLabels } from '../musicArchive/OutputSummary';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { useFolderLabel } from '../shell/labels';
import { catalogName } from '../tagging/catalogs';
import { newRuleForm, taggingValues, type RuleForm } from './form';
import classes from './RulesPanel.module.css';

function ArchivePolicy({ label, rule }: { label: string; rule: Paths }) {
  const { t } = useTranslation();
  const folderLabel = useFolderLabel();
  const inPlace = rule.layout === 'keep';
  const { strategy, disposition, directory } = rule.unitSelection;
  const folderLayout = inPlace ? null : folderTemplate(rule);
  const filename = rule.filename === 'custom' ? rule.customName : rule.filename;

  return (
    <Stack gap={2}>
      <Text size="sm">
        <strong>{label}</strong> · {inPlace ? t('musicArchive.keepFolder') : (
          <>{t(outputLabels[rule.output])} · <bdi>{folderLabel(rule.destination)}</bdi></>
        )}
      </Text>
      <Text size="xs" c="var(--md-ink-muted)">
        {folderLayout ? <><bdi>{folderLayout}</bdi> · </> : null}
        {rule.filename === 'keep' ? t('musicArchive.keepName') : <bdi>{filename}</bdi>}
      </Text>
      {!inPlace ? (
        <Text size="xs">
          {t(conflictLabels[effectiveConflict(rule)])} · {t(`musicArchive.selection.strategy.${strategy}`)}
          {strategy !== 'independent' && rule.output === 'move' ? <> · {t(`musicArchive.selection.disposition.${disposition}`)}</> : null}
          {directory !== null ? <> · <bdi>{folderLabel(directory)}</bdi></> : null}
        </Text>
      ) : null}
    </Stack>
  );
}

export function RuleSummary({ config, showWarnings = true }: { config: RuleConfig; showWarnings?: boolean }) {
  return <RuleFormSummary form={newRuleForm(config.kind, config)} showWarnings={showWarnings} />;
}

export function RuleFormSummary({ form, catalogs, showWarnings = true }: {
  form: RuleForm;
  catalogs?: readonly Catalog[];
  showWarnings?: boolean;
}) {
  const { t, i18n } = useTranslation();
  const list = new Intl.ListFormat(i18n.resolvedLanguage ?? i18n.language);

  switch (form.kind) {
    case 'tag': {
      const tagging = taggingValues(form.value, catalogs);
      return (
        <Stack className={classes.summary} gap={4}>
          <Text size="sm">
            {t(`tagging.matchModes.${tagging.match_mode}`)} · {t(tagging.overwrite ? 'detail.overwritten' : 'detail.fillMissing')}
          </Text>
          <Text size="xs" c="var(--md-ink-muted)">{t('tagging.catalogs')} · {list.format(tagging.catalogs.map((catalog) => catalogName(t, catalog)))}</Text>
          {showWarnings ? <AutomaticDecisionNotice tags={tagging.overwrite} /> : null}
        </Stack>
      );
    }
    case 'archive_music': {
      const archive = form.value;
      return (
        <Stack className={classes.summary} gap="xs">
          <SimpleGrid minColWidth="min(100%, 13rem)" autoFlow="auto-fit" spacing="xs">
            {archive.albums.enabled ? <ArchivePolicy label={t('musicArchive.albums')} rule={archive.albums} /> : null}
            {archive.tracks.enabled ? (
              <ArchivePolicy label={t(!archive.albums.enabled && archive.tracks.includeAlbumTracks ? 'musicArchive.allScope' : 'musicArchive.tracks')}
                rule={archive.tracks} />
            ) : null}
          </SimpleGrid>
          {showWarnings ? <AutomaticDecisionNotice {...archiveDecisionRisks(archive)} /> : null}
        </Stack>
      );
    }
    case 'cleanup_scan': {
      const cleanup = form.value;
      const automatic = cleanup.autoClean.length > 0;
      return (
        <Stack className={classes.summary} gap={4}>
          <Text size="sm">{t(automatic ? 'cleanup.scanAndClean' : 'rules.scanOnly')}</Text>
          <Text size="xs" c="var(--md-ink-muted)">
            {t('cleanup.scanCategories')} · {list.format(cleanup.categories.map((category) => t(`cleanup.category.${category}`)))}
          </Text>
          {automatic ? <Text size="xs">{t('cleanup.graceHours')} · {cleanup.graceHours}</Text> : null}
          {showWarnings && automatic ? <AutomaticCleanupNotice categories={cleanup.autoClean} /> : null}
          {showWarnings && cleanup.forceInvalidSymlinks ? <Text size="xs">{t('cleanup.forceInvalidSymlinksWarning')}</Text> : null}
        </Stack>
      );
    }
  }
}
