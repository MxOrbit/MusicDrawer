import { Alert, Anchor, Breadcrumbs, Button, Checkbox, Group, Loader, Stack, Text, Title, UnstyledButton } from '@mantine/core';
import { IconArrowUp, IconFolder } from '@tabler/icons-react';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { baseName, parentPath, pathSegments } from '../library/paths';
import classes from './FilePicker.module.css';
import { useRefinementFolder } from './queries';
import { VirtualRows } from './VirtualRows';

const FILE_ROW_HEIGHT = 44;

interface FilePickerProps {
  initialPaths: readonly string[];
  initialFolder: string;
  /** Present when the picker was opened from an editor that already has files. */
  onCancel: (() => void) | null;
  onConfirm: (paths: string[]) => void;
}

/** Browses the music folder and collects files across folders for the tag editor. */
export function FilePicker({ initialPaths, initialFolder, onCancel, onConfirm }: FilePickerProps) {
  const { t } = useTranslation();
  const [folder, setFolder] = useState(initialFolder);
  const [chosen, setChosen] = useState<ReadonlySet<string>>(new Set(initialPaths));
  const listing = useRefinementFolder(folder);
  const files = listing.data?.files ?? [];
  const chosenHere = files.filter((file) => chosen.has(file)).length;
  const allHere = files.length > 0 && chosenHere === files.length;

  function toggle(path: string) {
    setChosen((current) => {
      const next = new Set(current);
      if (!next.delete(path)) {
        next.add(path);
      }
      return next;
    });
  }

  function toggleAllHere() {
    setChosen((current) => {
      const next = new Set(current);
      for (const file of files) {
        if (allHere) {
          next.delete(file);
        } else {
          next.add(file);
        }
      }
      return next;
    });
  }

  return (
    <section aria-labelledby="edit-picker-heading" className={classes.panel}>
      <Title order={2} size="h3" id="edit-picker-heading" mb={4}>
        {t('refinement.pickerHeading')}
      </Title>
      <Text size="sm" c="dimmed" mb="md">
        {t('refinement.pickerHint')}
      </Text>

      <Stack gap="sm">
        <Group gap="xs" wrap="nowrap">
          <Button
            variant="default"
            leftSection={<IconArrowUp size={16} aria-hidden />}
            disabled={folder === ''}
            onClick={() => setFolder(parentPath(folder))}
          >
            {t('directoryPicker.up')}
          </Button>
          <Breadcrumbs aria-label={t('directoryPicker.breadcrumbs')} separator="/">
            <Anchor component="button" type="button" onClick={() => setFolder('')}>
              {t('directoryPicker.root')}
            </Anchor>
            {pathSegments(folder).map((segment) => (
              <Anchor component="button" type="button" key={segment.path} onClick={() => setFolder(segment.path)}>
                {segment.name}
              </Anchor>
            ))}
          </Breadcrumbs>
        </Group>

        {listing.isPending ? (
          <Group justify="center" p="lg" role="status" aria-label={t('refinement.loadingFolder')}>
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
        ) : (
          <>
            {listing.data.directories.length > 0 ? (
              <ul className={classes.folders} aria-label={t('refinement.subfolders')}>
                {listing.data.directories.map((directory) => (
                  <li key={directory}>
                    <UnstyledButton
                      className={classes.folder}
                      onClick={() => setFolder(directory)}
                      aria-label={t('directoryPicker.openFolder', { name: baseName(directory) })}
                    >
                      <IconFolder size={18} aria-hidden />
                      <span>{baseName(directory)}</span>
                    </UnstyledButton>
                  </li>
                ))}
              </ul>
            ) : null}

            {files.length === 0 ? (
              <Text size="sm" c="dimmed" py="md">
                {t('refinement.noFilesHere')}
              </Text>
            ) : (
              <>
                <Checkbox
                  checked={allHere}
                  indeterminate={chosenHere > 0 && !allHere}
                  onChange={toggleAllHere}
                  label={t('refinement.selectAllHere', { count: files.length })}
                />
                <VirtualRows
                  items={files}
                  label={t('refinement.filesHere')}
                  rowHeight={FILE_ROW_HEIGHT}
                  height="min(24rem, 50vh)"
                  getKey={(file) => file}
                  renderRow={(file) => (
                    <Checkbox
                      className={classes.fileRow}
                      checked={chosen.has(file)}
                      onChange={() => toggle(file)}
                      label={baseName(file)}
                      aria-label={t('files.selectFile', { name: baseName(file) })}
                    />
                  )}
                />
              </>
            )}
          </>
        )}

        <Group justify="space-between" mt="sm">
          <Text size="sm" fw={500} role="status">
            {chosen.size === 0 ? t('selection.none') : t('selection.summary', { count: chosen.size })}
          </Text>
          <Group gap="xs">
            <Button variant="subtle" disabled={chosen.size === 0} onClick={() => setChosen(new Set())}>
              {t('selection.clear')}
            </Button>
            {onCancel === null ? null : (
              <Button variant="default" onClick={onCancel}>
                {t('refinement.backToEditor')}
              </Button>
            )}
            <Button disabled={chosen.size === 0} onClick={() => onConfirm([...chosen])}>
              {t('refinement.editSelected', { count: chosen.size })}
            </Button>
          </Group>
        </Group>
      </Stack>
    </section>
  );
}
