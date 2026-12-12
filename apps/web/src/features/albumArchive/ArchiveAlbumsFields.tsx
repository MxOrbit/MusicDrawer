import { Button, Group, Radio, Stack, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useTranslation } from 'react-i18next';
import { TemplateInput } from '../archive/ArchiveFields';
import type { RememberControl } from '../archive/preferences';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { useFolderLabel } from '../shell/labels';
import classes from './ArchiveAlbumsFields.module.css';
import {
  ALBUM_FOLDER_FIELDS,
  ALBUM_FOLDER_PRESETS,
  getArchiveAlbumsErrors,
  sampleAlbumPath,
  usesReleaseDate,
  type AlbumFolderPreset,
  type ArchiveAlbumsForm,
} from './options';

interface ArchiveAlbumsFieldsProps {
  value: ArchiveAlbumsForm;
  onChange: (value: ArchiveAlbumsForm) => void;
  showErrors: boolean;
  remember?: RememberControl;
}

export function ArchiveAlbumsFields({ value, onChange, showErrors, remember }: ArchiveAlbumsFieldsProps) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const templateError = getArchiveAlbumsErrors(value).template;
  const folderLabel = useFolderLabel();

  return (
    <Stack gap="md">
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

      {usesReleaseDate(value) ? <Text size="xs" c="dimmed">{t('archiveAlbums.dateHint')}</Text> : null}

      <p className={classes.example}>
        {templateError === null
          ? t('archiveAlbums.example', { path: sampleAlbumPath(value) })
          : t('archiveAlbums.exampleUnavailable')}
      </p>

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
