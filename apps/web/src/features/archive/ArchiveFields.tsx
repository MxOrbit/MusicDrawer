import { Button, Checkbox, Group, Radio, Stack, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { insertField } from '../organization/templates';
import classes from './ArchiveFields.module.css';
import type { RememberControl } from './preferences';
import {
  DEFAULT_ARCHIVE_FORM,
  ARCHIVE_FIELDS,
  FOLDER_LAYOUTS,
  getArchiveErrors,
  sampleArchivePath,
  type ArchiveForm,
  type ArchiveTemplateError,
  type FolderLayout,
} from './options';

interface ArchiveFieldsProps {
  value: ArchiveForm;
  onChange: (value: ArchiveForm) => void;
  showErrors: boolean;
  remember?: { folders: RememberControl; filename: RememberControl };
}

interface TemplateInputProps {
  label: string;
  value: string;
  fields: readonly string[];
  error: string | undefined;
  onChange: (value: string) => void;
  remember?: RememberControl & { label: string };
}

export function TemplateInput({ label, value, fields, error, onChange, remember }: TemplateInputProps) {
  const { t } = useTranslation();
  const input = useRef<HTMLInputElement>(null);

  function insert(field: string) {
    const start = input.current?.selectionStart ?? value.length;
    const end = input.current?.selectionEnd ?? value.length;
    const next = insertField(value, field, start, end);
    onChange(next.value);
    requestAnimationFrame(() => {
      input.current?.focus();
      input.current?.setSelectionRange(next.caret, next.caret);
    });
  }

  return (
    <Stack gap={6}>
      <TextInput
        label={label}
        value={value}
        onChange={(event) => onChange(event.currentTarget.value)}
        error={error}
        disabled={remember?.disabled}
        ref={input}
        classNames={{ input: classes.templateInput }}
        spellCheck={false}
        autoComplete="off"
      />
      <Group gap={4} role="group" aria-label={`${label}: ${t('templates.fieldsLabel')}`}>
        {fields.map((field) => (
          <Button
            key={field}
            type="button"
            variant="default"
            size="compact-xs"
            disabled={remember?.disabled}
            onClick={() => insert(field)}
            aria-label={`${label}: ${t('templates.insertField', { field })}`}
          >
            {`{${field}}`}
          </Button>
        ))}
      </Group>
      {remember === undefined ? null : (
        <Checkbox
          size="sm"
          mt={4}
          label={remember.label}
          checked={remember.checked}
          disabled={remember.disabled}
          onChange={(event) => remember.onChange(event.currentTarget.checked)}
        />
      )}
    </Stack>
  );
}

export function ArchiveFields({ value, onChange, showErrors, remember }: ArchiveFieldsProps) {
  const { t } = useTranslation();
  const [pickerOpened, picker] = useDisclosure(false);
  const errors = getArchiveErrors(value);

  function describe(error: ArchiveTemplateError | null): string | undefined {
    if (!showErrors || error === null) {
      return undefined;
    }
    return t(`archive.errors.${error.code}`, { field: 'field' in error ? error.field : '' });
  }

  const destinationText =
    value.destination === null ? '' : value.destination === '' ? t('directoryPicker.root') : `/${value.destination}`;
  const examplePath = sampleArchivePath(value, t('archive.destinationPlaceholder'));

  return (
    <Stack gap="md">
      <Group gap="xs" align="flex-end" wrap="nowrap">
        <TextInput
          flex={1}
          label={t('archive.destination')}
          description={t('archive.destinationHint')}
          placeholder={t('archive.destinationNone')}
          value={destinationText}
          readOnly
          error={showErrors && errors.destination ? t('archive.errors.destination') : undefined}
          classNames={{ input: classes.pathInput }}
        />
        <Button variant="default" onClick={picker.open} aria-haspopup="dialog">
          {t('archive.chooseDestination')}
        </Button>
      </Group>

      <Radio.Group
        label={t('archive.layout')}
        value={value.layout}
        onChange={(layout) => onChange({ ...value, layout: layout as FolderLayout })}
      >
        <Stack gap="xs" mt="xs">
          {FOLDER_LAYOUTS.map((layout) => (
            <Radio
              key={layout}
              value={layout}
              label={t(`archive.layouts.${layout}`)}
              description={t(`archive.layoutDescriptions.${layout}`)}
            />
          ))}
        </Stack>
      </Radio.Group>

      {value.layout === 'custom' ? (
        <TemplateInput
          label={t('archive.folderTemplate')}
          value={value.customFolders}
          fields={ARCHIVE_FIELDS}
          error={describe(errors.folders)}
          onChange={(customFolders) => onChange({ ...value, customFolders })}
          remember={remember === undefined ? undefined : { ...remember.folders, label: t('archive.rememberFolderTemplate') }}
        />
      ) : null}

      <Checkbox
        label={t('archive.renameFiles')}
        description={t('archive.renameFilesDescription')}
        checked={value.renameFiles}
        onChange={(event) => onChange({ ...value, renameFiles: event.currentTarget.checked })}
      />
      {value.renameFiles ? (
        <TemplateInput
          label={t('archive.filenameTemplate')}
          value={value.filenameTemplate}
          fields={ARCHIVE_FIELDS}
          error={describe(errors.filename)}
          onChange={(filenameTemplate) => onChange({ ...value, filenameTemplate })}
          remember={remember === undefined ? undefined : { ...remember.filename, label: t('archive.rememberFilenameTemplate') }}
        />
      ) : null}

      <Checkbox
        label={t('archive.includeAlbumTracks')}
        description={t('archive.includeAlbumTracksDescription')}
        checked={value.includeAlbumTracks}
        onChange={(event) => onChange({ ...value, includeAlbumTracks: event.currentTarget.checked })}
      />

      <p className={classes.example}>
        {errors.folders !== null || errors.filename !== null
          ? t('archive.exampleUnavailable')
          : t('archive.example', { name: 'track01.flac', path: examplePath })}
      </p>

      <Button
        variant="subtle"
        size="compact-sm"
        style={{ alignSelf: 'flex-start' }}
        onClick={() => onChange({ ...DEFAULT_ARCHIVE_FORM, destination: value.destination })}
      >
        {t('archive.reset')}
      </Button>

      <DirectoryPicker
        opened={pickerOpened}
        title={t('archive.pickerTitle')}
        initialPath={value.destination ?? ''}
        onClose={picker.close}
        onSelect={(destination) => onChange({ ...value, destination })}
      />
    </Stack>
  );
}
