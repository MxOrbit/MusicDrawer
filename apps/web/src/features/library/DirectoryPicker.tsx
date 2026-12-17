import { Alert, Anchor, Breadcrumbs, Button, Group, Loader, ScrollArea, Stack, Text, TextInput, UnstyledButton } from '@mantine/core';
import { IconArrowUp, IconFolder } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import classes from './DirectoryPicker.module.css';
import { baseName, parentPath, pathSegments } from './paths';
import { MotionModal as Modal } from '../../app/MotionModal';

interface DirectoryPickerProps {
  opened: boolean;
  title?: string;
  initialPath: string;
  onClose: () => void;
  onSelect: (path: string) => void;
}

export function DirectoryPicker({ opened, title, initialPath, onClose, onSelect }: DirectoryPickerProps) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={opened}
      onClose={onClose}
      title={title ?? t('directoryPicker.title')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      {opened ? <PickerBody initialPath={initialPath} onClose={onClose} onSelect={onSelect} /> : null}
    </Modal>
  );
}

function PickerBody({ initialPath, onClose, onSelect }: Omit<DirectoryPickerProps, 'opened' | 'title'>) {
  const { t } = useTranslation();
  const api = useApi();
  const [path, setPath] = useState(initialPath);
  const [filter, setFilter] = useState('');
  const filterInput = useRef<HTMLInputElement>(null);

  const listing = useQuery({
    queryKey: ['directories', path],
    queryFn: ({ signal }) => api.listDirectories(path, signal),
    retry: false,
  });

  function open(next: string) {
    setPath(next);
    setFilter('');
    filterInput.current?.focus();
  }

  const needle = filter.trim().toLowerCase();
  const directories = (listing.data?.directories ?? []).filter((directory) =>
    baseName(directory).toLowerCase().includes(needle),
  );
  const currentPath = listing.data?.path ?? path;

  return (
    <Stack gap="md">
      <Breadcrumbs aria-label={t('directoryPicker.breadcrumbs')} separator="/">
        <Anchor component="button" type="button" onClick={() => open('')}>
          {t('directoryPicker.root')}
        </Anchor>
        {pathSegments(currentPath).map((segment) => (
          <Anchor component="button" type="button" key={segment.path} onClick={() => open(segment.path)}>
            {segment.name}
          </Anchor>
        ))}
      </Breadcrumbs>

      <Group gap="xs" wrap="nowrap">
        <Button
          variant="default"
          leftSection={<IconArrowUp size={16} aria-hidden />}
          disabled={currentPath === ''}
          onClick={() => open(parentPath(currentPath))}
        >
          {t('directoryPicker.up')}
        </Button>
        <TextInput
          flex={1}
          aria-label={t('directoryPicker.filter')}
          placeholder={t('directoryPicker.filter')}
          value={filter}
          onChange={(event) => setFilter(event.currentTarget.value)}
          ref={filterInput}
          data-autofocus
        />
      </Group>

      <div className={classes.listing} aria-busy={listing.isFetching}>
        {listing.isPending ? (
          <Group justify="center" p="lg">
            <Loader size="sm" />
          </Group>
        ) : listing.isError ? (
          <Alert color="red" role="alert">
            <Group justify="space-between">
              <Text size="sm">{t('directoryPicker.loadFailed')}</Text>
              <Button size="compact-sm" variant="default" onClick={() => void listing.refetch()}>
                {t('directoryPicker.retry')}
              </Button>
            </Group>
          </Alert>
        ) : directories.length === 0 ? (
          <Text c="dimmed" size="sm" p="md">
            {listing.data.directories.length === 0 ? t('directoryPicker.empty') : t('directoryPicker.noMatches')}
          </Text>
        ) : (
          <ScrollArea.Autosize mah="min(50vh, 24rem)" type="auto">
            <ul className={classes.list}>
              {directories.map((directory) => (
                <li key={directory}>
                  <UnstyledButton
                    className={classes.entry}
                    onClick={() => open(directory)}
                    aria-label={t('directoryPicker.openFolder', { name: baseName(directory) })}
                  >
                    <IconFolder size={18} aria-hidden />
                    <span>{baseName(directory)}</span>
                  </UnstyledButton>
                </li>
              ))}
            </ul>
          </ScrollArea.Autosize>
        )}
      </div>

      <Group justify="flex-end">
        <Button variant="default" onClick={onClose}>
          {t('directoryPicker.cancel')}
        </Button>
        <Button
          disabled={listing.isError}
          onClick={() => {
            onSelect(currentPath);
            onClose();
          }}
        >
          {currentPath === ''
            ? t('directoryPicker.select')
            : t('directoryPicker.selectNamed', { name: baseName(currentPath) })}
        </Button>
      </Group>
    </Stack>
  );
}
