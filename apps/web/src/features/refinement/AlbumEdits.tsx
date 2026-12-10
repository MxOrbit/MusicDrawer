import { Alert, Group, Stack, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { EditField, RefinementFile } from '../../api/refinement';
import { Cover } from './Cover';
import { editMany, sharedChange, sharedValue, type EditsByPath, type FieldEdit } from './edits';
import { FieldInput } from './FieldInput';
import { ALBUM_FIELDS } from './fields';

interface AlbumEditsProps {
  /** The checked files, which every change here applies to. */
  targets: readonly RefinementFile[];
  edits: EditsByPath;
  onEditsChange: (edits: EditsByPath) => void;
}

/** Edits the fields that albums share for all checked files at once. */
export function AlbumEdits({ targets, edits, onEditsChange }: AlbumEditsProps) {
  const { t } = useTranslation();
  const coverFile = targets.find((file) => file.has_cover);

  if (targets.length === 0) {
    return <Alert color="gray">{t('refinement.noTargets')}</Alert>;
  }

  function apply(field: EditField, edit: FieldEdit | null) {
    onEditsChange(editMany(targets, edits, field, edit));
  }

  return (
    <Stack gap="md">
      <Text size="sm">{t('refinement.albumEditsHint', { count: targets.length })}</Text>
      {coverFile === undefined ? null : (
        <Group gap="md" align="flex-start" wrap="nowrap">
          <Cover file={coverFile} />
          <Text size="xs" c="dimmed">
            {t('refinement.coverReadOnly')}
          </Text>
        </Group>
      )}
      <Stack gap="sm">
        {ALBUM_FIELDS.map(({ field, kind }) => {
          const shared = sharedValue(targets, edits, field);
          return (
            <FieldInput
              key={field}
              field={field}
              kind={kind}
              text={shared === undefined || shared === null ? '' : String(shared)}
              mixed={shared === undefined}
              change={sharedChange(targets, edits, field)}
              stored={null}
              onEdit={(edit) => apply(field, edit)}
              onClear={() => apply(field, { kind: 'clear' })}
              onUndo={() => apply(field, null)}
            />
          );
        })}
      </Stack>
    </Stack>
  );
}
