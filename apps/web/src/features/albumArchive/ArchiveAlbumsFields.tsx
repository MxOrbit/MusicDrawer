import { Button, Checkbox, Group, Radio, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useTranslation } from 'react-i18next';
import { TemplateInput } from '../archive/TemplateInput';
import type { RememberControl } from '../archive/preferences';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { useCatalogs } from '../refinement/queries';
import { AttachmentPolicyField, UpdateCueField } from '../organization/CompanionFields';
import { useFolderLabel } from '../shell/labels';
import { CatalogOrderField } from '../tagging/CatalogOrderField';
import { MatchModeField } from '../tagging/MatchModeField';
import { PreferSourceCache } from '../tagging/PreferSourceCache';
import taggingClasses from '../tagging/TaggingFields.module.css';
import classes from './ArchiveAlbumsFields.module.css';
import {
  ALBUM_FOLDER_FIELDS,
  ALBUM_FOLDER_PRESETS,
  archiveCatalogs,
  getArchiveAlbumsErrors,
  sampleAlbumPath,
  supportsAlbumLookup,
  hasOptionalDate,
  type AlbumFolderPreset,
  type ArchiveAlbumsForm,
} from './options';

interface ArchiveAlbumsFieldsProps {
  value: ArchiveAlbumsForm;
  onChange: (value: ArchiveAlbumsForm) => void;
  showErrors: boolean;
  showDecisionNotice?: boolean;
  remember?: RememberControl;
  /** Offers to keep the sources for the next job. Without it the sources belong to this form alone. */
  rememberSources?: RememberControl;
}

export function ArchiveAlbumsFields({ value, onChange, showErrors, showDecisionNotice, remember, rememberSources }: ArchiveAlbumsFieldsProps) {
  const { t } = useTranslation();
  const catalogs = useCatalogs();
  const [pickerOpened, picker] = useDisclosure(false);
  const templateError = getArchiveAlbumsErrors(value).template;
  const folderLabel = useFolderLabel();

  return (
    <Stack gap="md" className={taggingClasses.lookupSettings}>
      <Group gap="xs" align="flex-end" wrap="nowrap">
        <TextInput
          flex={1}
          label={t('archiveAlbums.destination')}
          description={t('archiveAlbums.destinationHint')}
          value={folderLabel(value.destination)}
          readOnly
          classNames={{ input: classes.pathInput }}
        />
        <Button variant="default" onClick={picker.open} aria-haspopup="dialog">
          {t('archiveAlbums.chooseDestination')}
        </Button>
      </Group>

      <Radio.Group
        label={t('archiveAlbums.layout')}
        value={value.preset}
        onChange={(preset) => onChange({ ...value, preset: preset as AlbumFolderPreset })}
      >
        <Stack gap="xs" mt="xs">
          {ALBUM_FOLDER_PRESETS.map((preset) => (
            <Radio
              key={preset}
              value={preset}
              label={t(`archiveAlbums.layouts.${preset}`)}
              description={t(`archiveAlbums.layoutDescriptions.${preset}`)}
            />
          ))}
        </Stack>
      </Radio.Group>

      {value.preset === 'custom' ? (
        <TemplateInput
          label={t('archiveAlbums.folderTemplate')}
          value={value.customTemplate}
          fields={ALBUM_FOLDER_FIELDS}
          error={
            showErrors && templateError !== null
              ? t(`archiveAlbums.errors.${templateError.code}`, { field: 'field' in templateError ? templateError.field : '' })
              : undefined
          }
          onChange={(customTemplate) => onChange({ ...value, customTemplate })}
          remember={remember === undefined ? undefined : { ...remember, label: t('archiveAlbums.rememberFolderTemplate') }}
        />
      ) : null}

      {supportsAlbumLookup(value) ? (
        <Stack gap="xs">
          <Checkbox
            label={t('archiveAlbums.lookupReleaseDate')}
            description={t('archiveAlbums.lookupReleaseDateHint')}
            checked={value.lookupAlbumInfo}
            onChange={(event) => onChange({ ...value, lookupAlbumInfo: event.currentTarget.checked })}
          />
          {value.lookupAlbumInfo ? (
            <>
              <CatalogOrderField
                value={archiveCatalogs(value, catalogs.data)}
                onChange={(selected) => onChange({ ...value, catalogs: selected })}
                description={t('archiveAlbums.catalogOrder')}
                remember={rememberSources === undefined ? undefined : { ...rememberSources, label: t('archiveAlbums.rememberSources') }}
              />
              <PreferSourceCache checked={value.preferCache} onChange={(preferCache) => onChange({ ...value, preferCache })} />
              <MatchModeField context="archiveAlbums" value={value.matchMode} onChange={(matchMode) => onChange({ ...value, matchMode })} />
            </>
          ) : null}
          {hasOptionalDate(value) ? (
            <Text size="xs" c="dimmed">{t(value.lookupAlbumInfo ? 'archiveAlbums.dateHint' : 'archiveAlbums.offlineDateHint')}</Text>
          ) : null}
        </Stack>
      ) : null}

      <p className={classes.example}>
        {templateError === null
          ? t('archiveAlbums.example', { path: sampleAlbumPath(value) })
          : t('archiveAlbums.exampleUnavailable')}
      </p>

      <Stack gap={4}>
        <Text size="sm" c="dimmed">{t('albumPlanning.archivePolicy')}</Text>
        <Text size="sm" c="dimmed">{t('fileOrganization.audioPolicy')}</Text>
      </Stack>

      <AttachmentPolicyField
        value={value.attachmentPolicy}
        onChange={(attachmentPolicy) => onChange({ ...value, attachmentPolicy })}
        showDecisionNotice={showDecisionNotice}
      />
      <UpdateCueField value={value.updateCue} onChange={(updateCue) => onChange({ ...value, updateCue })} />

      <DirectoryPicker
        opened={pickerOpened}
        title={t('archiveAlbums.pickerTitle')}
        initialPath={value.destination}
        onClose={picker.close}
        onSelect={(destination) => onChange({ ...value, destination })}
      />
    </Stack>
  );
}
