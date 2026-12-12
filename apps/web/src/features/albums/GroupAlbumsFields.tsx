import { Button, Checkbox, Stack, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useTranslation } from 'react-i18next';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { useFolderLabel } from '../shell/labels';
import classes from './GroupAlbumsFields.module.css';
import type { GroupAlbumsForm } from './options';

interface GroupAlbumsFieldsProps {
  value: GroupAlbumsForm;
  onChange: (value: GroupAlbumsForm) => void;
}

const actionClassNames = { root: classes.action, label: classes.actionLabel };

export function GroupAlbumsFields({ value, onChange }: GroupAlbumsFieldsProps) {
  const { t } = useTranslation();
  const [destinationPickerOpened, destinationPicker] = useDisclosure(false);
  const [additionalPickerOpened, additionalPicker] = useDisclosure(false);

  const folderLabel = useFolderLabel();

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

      <Checkbox
        label={t('groupAlbums.link')}
        description={t('groupAlbums.linkDescription')}
        checked={value.linkOtherReleases}
        onChange={(event) => onChange({ ...value, linkOtherReleases: event.currentTarget.checked })}
      />

      {value.linkOtherReleases ? (
        <TextInput
          label={t('groupAlbums.additional')}
          description={t('groupAlbums.additionalHint')}
          value={value.additionalDirectory === null ? t('groupAlbums.additionalNone') : folderLabel(value.additionalDirectory)}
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
              <Button
                variant="subtle"
                classNames={actionClassNames}
                disabled={value.additionalDirectory === null}
                onClick={() => onChange({ ...value, additionalDirectory: null })}
              >
                {t('groupAlbums.clearAdditional')}
              </Button>
            </div>
          )}
        />
      ) : null}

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
