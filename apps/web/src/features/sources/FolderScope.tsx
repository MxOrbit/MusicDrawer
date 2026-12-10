import { Anchor, Stack, Text } from '@mantine/core';
import { Link } from 'react-router';
import { useTranslation } from 'react-i18next';
import type { Source } from '../../api/types';
import { sourceFolderLabel } from './labels';
import { folderScope } from './scope';
import classes from './SourcesPanel.module.css';

export function FolderScope({
  directory,
  sources,
  preview = false,
  folderHref,
}: {
  directory: string;
  sources: readonly Source[];
  preview?: boolean;
  folderHref?: (source: Source) => string;
}) {
  const { t } = useTranslation();
  const { parent, children } = folderScope(directory, sources);
  if (!preview && parent === undefined && children.length === 0) return null;

  function folder(source: Source) {
    const name = sourceFolderLabel(t, source.config.directory);
    return folderHref === undefined ? name : <Anchor component={Link} to={folderHref(source)}>{name}</Anchor>;
  }

  return (
    <Stack gap={4} className={classes.scope}>
      {parent === undefined ? (
        preview ? <Text size="sm">{t('folderAutomation.scope.standalonePreview')}</Text> : null
      ) : preview ? (
        <Text size="sm">
          {t('folderAutomation.scope.parentPreview', {
            folder: sourceFolderLabel(t, directory),
            parent: sourceFolderLabel(t, parent.config.directory),
          })}
        </Text>
      ) : (
        <div>
          <Text size="sm" fw={500}>{t('folderAutomation.scope.parent')}</Text>
          <Text size="sm" className={classes.path}>{folder(parent)}</Text>
        </div>
      )}
      {children.length === 0 ? null : (
        <div>
          <Text size="sm" fw={500}>
            {t(preview ? 'folderAutomation.scope.childrenPreview' : 'folderAutomation.scope.children')}
          </Text>
          <ul className={classes.scopeList}>
            {children.map((child) => <li key={child.id} className={classes.path}>{folder(child)}</li>)}
          </ul>
        </div>
      )}
    </Stack>
  );
}
