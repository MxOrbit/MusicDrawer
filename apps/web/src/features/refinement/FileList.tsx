import { ActionIcon, Badge, Checkbox, Group, Text, UnstyledButton } from '@mantine/core';
import { IconRefresh, IconX } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import { errorLabel } from '../jobs/labels';
import { splitFilePath } from '../library/paths';
import { changedFields, isChanged, type EditsByPath } from './edits';
import classes from './FileList.module.css';
import type { LoadedFile } from './queries';
import { VirtualRows } from './VirtualRows';

const ROW_HEIGHT = 60;

interface FileListProps {
  paths: readonly string[];
  loaded: Readonly<Record<string, LoadedFile>>;
  edits: EditsByPath;
  activePath: string | null;
  excluded: ReadonlySet<string>;
  onActivate: (path: string) => void;
  onToggleIncluded: (path: string) => void;
  onToggleAll: () => void;
  onRetry: (path: string) => void;
  onRemove: (path: string) => void;
}

/** The files being edited. A checked file takes part in album edits and release lookups. */
export function FileList({
  paths,
  loaded,
  edits,
  activePath,
  excluded,
  onActivate,
  onToggleIncluded,
  onToggleAll,
  onRetry,
  onRemove,
}: FileListProps) {
  const { t } = useTranslation();
  const includedCount = paths.filter((path) => !excluded.has(path)).length;

  return (
    <div className={classes.panel}>
      <Checkbox
        className={classes.all}
        checked={includedCount === paths.length}
        indeterminate={includedCount > 0 && includedCount < paths.length}
        onChange={onToggleAll}
        label={t('refinement.includedCount', { included: includedCount, total: paths.length })}
      />
      <VirtualRows
        items={paths}
        label={t('refinement.fileList')}
        rowHeight={ROW_HEIGHT}
        height="min(34rem, 65vh)"
        getKey={(path) => path}
        renderRow={(path) => {
          const state = loaded[path] ?? { status: 'loading' };
          const { directory, name } = splitFilePath(path);
          const changes = changedFields(edits[path] ?? {}).length;
          const failure = state.status === 'error' ? state.error : null;
          const unavailable = failure instanceof ApiError && failure.status === 404;
          return (
            <div className={classes.row} data-active={path === activePath || undefined}>
              <Checkbox
                checked={!excluded.has(path)}
                onChange={() => onToggleIncluded(path)}
                aria-label={t('refinement.includeFile', { name })}
              />
              <UnstyledButton
                className={classes.main}
                onClick={() => onActivate(path)}
                aria-current={path === activePath ? 'true' : undefined}
                aria-label={t('refinement.openFile', { name })}
                disabled={state.status === 'error'}
              >
                <span className={classes.name} title={path}>
                  {name}
                </span>
                {failure !== null ? (
                  <Text size="xs" c="red" truncate role="alert" title={path}>
                    {failure instanceof ApiError ? errorLabel(t, failure) : t('refinement.fileLoadFailed')}
                  </Text>
                ) : (
                  <Text size="xs" c="dimmed" truncate title={`/${directory}`}>
                    {state.status === 'loading' ? t('refinement.loadingFile') : directory === '' ? t('directoryPicker.root') : `/${directory}`}
                  </Text>
                )}
              </UnstyledButton>
              <Group gap={2} wrap="nowrap">
                {isChanged(edits[path]) ? (
                  <Badge size="sm" variant="light">
                    {t('refinement.changedCount', { count: changes })}
                  </Badge>
                ) : null}
                {failure !== null && !unavailable ? (
                  <ActionIcon variant="subtle" color="gray" aria-label={t('refinement.retryFile', { name })} onClick={() => onRetry(path)}>
                    <IconRefresh size={16} aria-hidden />
                  </ActionIcon>
                ) : null}
                {failure !== null ? (
                  <ActionIcon variant="subtle" color="gray" aria-label={t('refinement.removeFile', { name })} onClick={() => onRemove(path)}>
                    <IconX size={16} aria-hidden />
                  </ActionIcon>
                ) : null}
              </Group>
            </div>
          );
        }}
      />
    </div>
  );
}
