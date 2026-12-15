import { Alert, Button, Checkbox, Group, Loader, Select, Stack } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { ArchiveAlbumsFields } from '../albumArchive/ArchiveAlbumsFields';
import { GroupAlbumsFields } from '../albums/GroupAlbumsFields';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import { useCatalogs } from '../refinement/queries';
import { TaggingFields } from '../tagging/TaggingFields';
import type { TaggingOptions } from '../tagging/options';
import { supportsDiscovery, type EditableSourceAction, type SourceForm } from './form';
import { sourceActionLabel } from './labels';
import { ScheduleFields } from './ScheduleFields';
import classes from './SourcesPanel.module.css';

interface SourceRuleFieldsProps {
  kind: EditableSourceAction;
  form: SourceForm;
  tagging: TaggingOptions | null;
  timezone: string;
  timezones: string[];
  showErrors: boolean;
  update: (changes: Partial<SourceForm>) => void;
  updateRule: (kind: EditableSourceAction, changes: Partial<SourceForm['rules'][EditableSourceAction]>) => void;
}

export function SourceRuleFields({ kind, form, tagging, timezone, timezones, showErrors, update, updateRule }: SourceRuleFieldsProps) {
  const { t } = useTranslation();
  const rule = form.rules[kind];

  function updateOptions(changes: Partial<SourceForm>) {
    update(changes);
    updateRule(kind, { editedOptions: true });
  }

  return (
    <Stack gap="md">
      <Checkbox
        label={t('folderAutomation.enable', { action: sourceActionLabel(t, kind) })}
        description={t('folderAutomation.automaticTriggers')}
        checked={rule.enabled}
        onChange={(event) => updateRule(kind, { enabled: event.currentTarget.checked })}
      />
      <Stack gap="sm" className={classes.triggers}>
        {kind === 'scan' ? (
          <Checkbox
            label={t('folderAutomation.watch')}
            description={t('folderAutomation.watchDescription')}
            checked={form.watch}
            disabled={!rule.enabled}
            onChange={(event) => update({ watch: event.currentTarget.checked })}
          />
        ) : null}
        {supportsDiscovery(kind) ? (
          <Checkbox
            label={t(kind === 'tag' ? 'folderAutomation.tagOnDiscovery' : 'folderAutomation.organizeOnDiscovery')}
            description={kind === 'tag' ? t('folderAutomation.tagOnDiscoveryDescription')
              : kind === 'archive_music' ? t('musicArchive.automationDiscoveryScope') : undefined}
            checked={rule.onDiscovery}
            disabled={!rule.enabled}
            onChange={(event) => updateRule(kind, { onDiscovery: event.currentTarget.checked })}
          />
        ) : null}
        <ScheduleFields
          schedules={rule.schedules}
          disabled={!rule.enabled}
          timezone={timezone}
          timezones={timezones}
          showErrors={showErrors}
          onChange={(schedules) => updateRule(kind, { schedules })}
        />
      </Stack>
      {kind === 'tag' ? (
        <Stack gap="sm">
          <Select
            label={t('folderAutomation.tagScope.label')}
            allowDeselect={false}
            data={[
              { value: 'incremental', label: t('folderAutomation.tagScope.incremental') },
              { value: 'whole_directory', label: t('folderAutomation.tagScope.whole_directory') },
            ]}
            value={rule.scope}
            onChange={(scope) => {
              if (scope === 'incremental' || scope === 'whole_directory') updateRule(kind, { scope });
            }}
          />
          {tagging === null ? <PendingTaggingFields /> : (
            <TaggingFields value={tagging} onChange={(value) => updateOptions({ tagging: value })} showDecisionNotice={false} />
          )}
          <Checkbox
            label={t('folderAutomation.includeExisting')}
            description={t('folderAutomation.includeExistingDescription')}
            checked={form.includeExisting}
            disabled={!rule.enabled}
            onChange={(event) => update({ includeExisting: event.currentTarget.checked })}
          />
        </Stack>
      ) : null}
      {kind === 'archive_music' ? (
        <MusicArchiveFields value={form.musicArchive} sourceDirectory={form.directory}
          onChange={(musicArchive) => updateOptions({ musicArchive })} showErrors={showErrors} showDecisionNotice={false} />
      ) : null}
      {kind === 'group_albums' ? (
        <GroupAlbumsFields value={form.groupAlbums} onChange={(groupAlbums) => updateOptions({ groupAlbums })} showDecisionNotice={false} />
      ) : null}
      {kind === 'archive_albums' ? (
        <ArchiveAlbumsFields value={form.archiveAlbums} onChange={(archiveAlbums) => updateOptions({ archiveAlbums })} showErrors={showErrors} showDecisionNotice={false} />
      ) : null}
    </Stack>
  );
}

function PendingTaggingFields() {
  const { t } = useTranslation();
  const catalogs = useCatalogs();
  if (!catalogs.isError) return <Loader size="sm" />;
  return (
    <Alert color="red" role="alert">
      <Group justify="space-between" gap="xs">
        {t('tagging.catalogLoadFailed')}
        <Button size="compact-xs" variant="subtle" onClick={() => void catalogs.refetch()}>{t('tagging.retryCatalogs')}</Button>
      </Group>
    </Alert>
  );
}
