import { Button, Checkbox, Group, Stack, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useTranslation } from 'react-i18next';
import { DirectoryPicker } from '../library/DirectoryPicker';
import classes from './GroupAlbumsFields.module.css';
import type { GroupAlbumsForm } from './options';

interface GroupAlbumsFieldsProps {
  value: GroupAlbumsForm;
  onChange: (value: GroupAlbumsForm) => void;
  showErrors: boolean;
}

export function GroupAlbumsFields({ value, onChange, showErrors }: GroupAlbumsFieldsProps) {
  const { t } = useTranslation();
  const [destinationPickerOpened, destinationPicker] = useDisclosure(false);
  const [additionalPickerOpened, additionalPicker] = useDisclosure(false);

  const destinationText =
    value.destination === null ? '' : value.destination === '' ? t('directoryPicker.root') : `/${value.destination}`;
  const additionalText =
    value.additionalDirectory === null
      ? ''
      : value.additionalDirectory === ''
        ? t('directoryPicker.root')
        : `/${value.additionalDirectory}`;

  return (
    <Stack gap="md">
      <Group gap="xs" align="flex-end" wrap="nowrap">
        <TextInput
          flex={1}
          label={t('groupAlbums.destination')}
          description={t('groupAlbums.destinationHint')}
          placeholder={t('groupAlbums.destinationNone')}
          value={destinationText}
          readOnly
          error={showErrors && value.destination === null ? t('groupAlbums.errors.destination') : undefined}
          classNames={{ input: classes.pathInput }}
        />
        <Button variant="default" onClick={destinationPicker.open} aria-haspopup="dialog">
          {t('groupAlbums.chooseDestination')}
        </Button>
      </Group>

      <Checkbox
        label={t('groupAlbums.link')}
        description={t('groupAlbums.linkDescription')}
        checked={value.linkOtherReleases}
        onChange={(event) => onChange({ ...value, linkOtherReleases: event.currentTarget.checked })}
      />

      {value.linkOtherReleases ? (
        <Group gap="xs" align="flex-end" wrap="nowrap">
          <TextInput
            flex={1}
            label={t('groupAlbums.additional')}
            description={t('groupAlbums.additionalHint')}
            placeholder={t('groupAlbums.additionalNone')}
            value={additionalText}
            readOnly
            classNames={{ input: classes.pathInput }}
          />
          <Button variant="default" onClick={additionalPicker.open} aria-haspopup="dialog">
            {t('groupAlbums.chooseAdditional')}
          </Button>
          <Button
            variant="subtle"
            disabled={value.additionalDirectory === null}
            onClick={() => onChange({ ...value, additionalDirectory: null })}
          >
            {t('groupAlbums.clearAdditional')}
          </Button>
        </Group>
      ) : null}

      <DirectoryPicker
        opened={destinationPickerOpened}
        title={t('groupAlbums.destinationPickerTitle')}
        initialPath={value.destination ?? ''}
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
