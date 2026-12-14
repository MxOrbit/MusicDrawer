import { Alert, Button, Checkbox, Radio, Stack, Text, TextInput } from '@mantine/core';
import { useDidUpdate, useDisclosure } from '@mantine/hooks';
import { IconAlertTriangle, IconInfoCircle } from '@tabler/icons-react';
import { useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { AttachmentPolicyField, UpdateCueField } from '../organization/CompanionFields';
import { useFolderLabel } from '../shell/labels';
import classes from './GroupAlbumsFields.module.css';
import { RELEASE_MODES, type GroupAlbumsForm, type ReleaseMode } from './options';

interface GroupAlbumsFieldsProps {
  value: GroupAlbumsForm;
  onChange: (value: GroupAlbumsForm) => void;
  showDecisionNotice?: boolean;
}

const actionClassNames = { root: classes.action, label: classes.actionLabel };
const optionClassNames = {
  root: classes.option,
  body: classes.optionBody,
  inner: classes.optionControl,
  label: classes.optionLabel,
  description: classes.optionDescription,
};

export function GroupAlbumsFields({ value, onChange, showDecisionNotice }: GroupAlbumsFieldsProps) {
  const { t } = useTranslation();
  const [destinationPickerOpened, destinationPicker] = useDisclosure(false);
  const [additionalPickerOpened, additionalPicker] = useDisclosure(false);
  const note = useRef<HTMLDivElement>(null);
  const folderLabel = useFolderLabel();

  useDidUpdate(() => {
    note.current?.scrollIntoView({ block: 'nearest' });
  }, [value.releaseMode]);

  return (
    <Stack gap="md">
      <TextInput
        label={t('groupAlbums.destination')}
        description={t('groupAlbums.destinationHint')}
        value={folderLabel(value.destination)}
        readOnly
        classNames={{ input: classes.pathInput, wrapper: classes.pathField }}
        inputContainer={(input) => (
          <div className={classes.controls}>
            {input}
            <Button
              variant="default"
              classNames={actionClassNames}
              onClick={destinationPicker.open}
              aria-haspopup="dialog"
            >
              {t('groupAlbums.chooseDestination')}
            </Button>
          </div>
        )}
      />

      <Stack gap={4}>
        <Text size="sm" c="dimmed">{t('albumPlanning.groupPolicy')}</Text>
        <Text size="sm" c="dimmed">{t('fileOrganization.audioPolicy')}</Text>
      </Stack>

      <Radio.Group
        label={t('groupAlbums.releaseMode')}
        value={value.releaseMode}
        onChange={(releaseMode) => onChange({ ...value, releaseMode: releaseMode as ReleaseMode })}
      >
        <Stack gap="xs" mt="xs">
          {RELEASE_MODES.map((mode) => (
            <Radio
              key={mode}
              value={mode}
              classNames={optionClassNames}
              label={t(`groupAlbums.releaseModes.${mode}`)}
              description={t(`groupAlbums.releaseModeDescriptions.${mode}`)}
            />
          ))}
        </Stack>
      </Radio.Group>

      {value.releaseMode !== 'first' ? (
        <Alert
          ref={note}
          variant="light"
          color={value.releaseMode === 'copy' ? 'yellow' : 'blue'}
          icon={value.releaseMode === 'copy' ? <IconAlertTriangle aria-hidden /> : <IconInfoCircle aria-hidden />}
          role="note"
          className={classes.note}
        >
          {t(`groupAlbums.releaseModeNotes.${value.releaseMode}`)}
        </Alert>
      ) : null}

      {value.releaseMode === 'link' ? (
        <Stack gap="xs">
          <Checkbox
            label={t('groupAlbums.additionalEnable')}
            description={t('groupAlbums.additionalEnableHint')}
            checked={value.additionalDirectory !== null}
            onChange={(event) => onChange({ ...value, additionalDirectory: event.currentTarget.checked ? '' : null })}
          />
          {value.additionalDirectory === null ? null : (
            <TextInput
              label={t('groupAlbums.additional')}
              description={t('groupAlbums.additionalHint')}
              value={folderLabel(value.additionalDirectory)}
              readOnly
              classNames={{ input: classes.pathInput, wrapper: classes.pathField }}
              inputContainer={(input) => (
                <div className={classes.controls}>
                  {input}
                  <Button
                    variant="default"
                    classNames={actionClassNames}
                    onClick={additionalPicker.open}
                    aria-haspopup="dialog"
                  >
                    {t('groupAlbums.chooseAdditional')}
                  </Button>
                </div>
              )}
            />
          )}
        </Stack>
      ) : null}

      <AttachmentPolicyField
        value={value.attachmentPolicy}
        onChange={(attachmentPolicy) => onChange({ ...value, attachmentPolicy })}
        showDecisionNotice={showDecisionNotice}
      />
      <UpdateCueField value={value.updateCue} onChange={(updateCue) => onChange({ ...value, updateCue })} />

      <DirectoryPicker
        opened={destinationPickerOpened}
        title={t('groupAlbums.destinationPickerTitle')}
        initialPath={value.destination}
        onClose={destinationPicker.close}
        onSelect={(destination) => onChange({ ...value, destination })}
      />
      <DirectoryPicker
        opened={additionalPickerOpened}
        title={t('groupAlbums.additionalPickerTitle')}
        initialPath={value.additionalDirectory ?? ''}
        onClose={additionalPicker.close}
        onSelect={(additionalDirectory) => onChange({ ...value, additionalDirectory })}
      />
    </Stack>
  );
}
