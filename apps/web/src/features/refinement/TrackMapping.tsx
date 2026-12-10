import { Alert, Badge, Button, Checkbox, Group, Select, Stack, Text } from '@mantine/core';
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { TagValues, EditField, RefinementFile } from '../../api/refinement';
import { baseName } from '../library/paths';
import { effectiveValue, withEdit, withFileEdits, type EditsByPath } from './edits';
import { RELEASE_FIELDS, tagValue } from './fields';
import {
  duplicateTracks,
  fillInOrder,
  suggestAssignment,
  trackEvidence,
  type Assignment,
  type LocalTrack,
} from './mapping';
import classes from './TrackMapping.module.css';
import { VirtualRows } from './VirtualRows';

const ROW_HEIGHT = 68;
const UNMAPPED = '';

function localTrackOf(file: RefinementFile, edits: EditsByPath): LocalTrack {
  const own = edits[file.path] ?? {};
  const text = (field: EditField) => String(effectiveValue(file, own, field) ?? '');
  const number = (field: EditField) => {
    const value = effectiveValue(file, own, field);
    return typeof value === 'number' ? value : null;
  };
  return { path: file.path, title: text('title'), artist: text('artist'), track: number('track'), disc: number('disc') };
}

function remoteLabel(remote: TagValues): string {
  const position = [remote.disc, remote.track].filter((part) => part !== null).join('-');
  return position === '' ? remote.title : `${position}  ${remote.title}`;
}

interface TrackMappingProps {
  targets: readonly RefinementFile[];
  tracks: readonly TagValues[];
  edits: EditsByPath;
  onEditsChange: (edits: EditsByPath) => void;
}

/**
 * Pairs local files with the tracks of the chosen release. Suggestions come from titles and positions only,
 * and every pairing stays visible and editable until the user applies it.
 */
export function TrackMapping({ targets, tracks, edits, onEditsChange }: TrackMappingProps) {
  const { t } = useTranslation();
  const locals = useMemo(() => targets.map((file) => localTrackOf(file, edits)), [targets, edits]);
  const [assignment, setAssignment] = useState<Assignment>(() => suggestAssignment(locals, tracks));
  const [fields, setFields] = useState<string[]>([...RELEASE_FIELDS]);
  const [appliedCount, setAppliedCount] = useState<number | null>(null);

  const duplicates = duplicateTracks(assignment);
  const mapped = assignment.filter((index) => index !== null).length;
  const unusedTracks = tracks.filter((_, index) => !assignment.includes(index)).length;
  const options = [
    { value: UNMAPPED, label: t('refinement.notMapped') },
    ...tracks.map((remote, index) => ({ value: String(index), label: remoteLabel(remote) })),
  ];

  function assign(fileIndex: number, value: string | null) {
    setAppliedCount(null);
    setAssignment((current) => current.map((existing, index) => (index === fileIndex ? (value === null || value === UNMAPPED ? null : Number(value)) : existing)));
  }

  function apply() {
    let next = edits;
    targets.forEach((file, fileIndex) => {
      const remote = tracks[assignment[fileIndex] ?? -1];
      if (remote === undefined) {
        return;
      }
      let own = next[file.path] ?? {};
      for (const field of fields as EditField[]) {
        const value = tagValue(remote, field);
        if (value !== null) {
          own = withEdit(file, own, field, { kind: 'set', value });
        }
      }
      next = withFileEdits(next, file.path, own);
    });
    onEditsChange(next);
    setAppliedCount(mapped);
  }

  return (
    <Stack gap="sm">
      <Group justify="space-between" align="flex-end">
        <Checkbox.Group value={fields} onChange={setFields} label={t('refinement.fieldsToApply')}>
          <Group gap="sm" mt={4}>
            {RELEASE_FIELDS.map((field) => (
              <Checkbox key={field} value={field} label={t(`refinement.fields.${field}`)} size="xs" />
            ))}
          </Group>
        </Checkbox.Group>
        <Button
          size="compact-sm"
          variant="default"
          onClick={() => {
            setAppliedCount(null);
            setAssignment(fillInOrder(assignment, tracks.length));
          }}
          disabled={mapped === targets.length || unusedTracks === 0}
        >
          {t('refinement.fillInOrder')}
        </Button>
      </Group>

      <VirtualRows
        items={targets}
        label={t('refinement.mappingList')}
        rowHeight={ROW_HEIGHT}
        height="min(26rem, 55vh)"
        getKey={(file) => file.path}
        renderRow={(file, index) => {
          const local = locals[index];
          const assigned = assignment[index] ?? null;
          const remote = assigned === null ? undefined : tracks[assigned];
          const evidence = local === undefined || remote === undefined ? [] : trackEvidence(local, remote);
          const name = baseName(file.path);
          return (
            <div className={classes.row}>
              <div className={classes.cell}>
                <Text size="sm" fw={600} truncate title={file.path}>
                  {name}
                </Text>
                <Text size="xs" c="dimmed" truncate>
                  {[local?.title, local?.track === null ? null : t('files.track', { track: local?.track })]
                    .filter((part) => part !== null && part !== undefined && part !== '')
                    .join(' · ') || t('refinement.noLocalTitle')}
                </Text>
              </div>
              <div className={classes.cell}>
                <Select
                  size="xs"
                  aria-label={t('refinement.mapFile', { name })}
                  data={options}
                  value={assigned === null ? UNMAPPED : String(assigned)}
                  onChange={(value) => assign(index, value)}
                  allowDeselect={false}
                  searchable
                  comboboxProps={{ withinPortal: true }}
                  error={assigned !== null && duplicates.has(assigned) ? t('refinement.assignedTwice') : undefined}
                />
                {evidence.length === 0 ? null : (
                  <Group gap={4} mt={2}>
                    {evidence.map((item) => (
                      <Badge key={item} size="xs" variant="light" color="green">
                        {t(`refinement.trackEvidence.${item}`)}
                      </Badge>
                    ))}
                  </Group>
                )}
              </div>
            </div>
          );
        }}
      />

      <Text size="xs" c="dimmed" role="status">
        {t('refinement.mappingSummary', { mapped, total: targets.length, unused: unusedTracks })}
      </Text>
      {duplicates.size > 0 ? (
        <Alert color="red" role="alert">
          {t('refinement.duplicateAssignments')}
        </Alert>
      ) : null}
      <Group justify="space-between">
        <Text size="sm" role="status" c="dimmed">
          {appliedCount === null ? null : t('refinement.applied', { count: appliedCount })}
        </Text>
        <Button disabled={mapped === 0 || duplicates.size > 0 || fields.length === 0} onClick={apply}>
          {t('refinement.applyMapped', { count: mapped })}
        </Button>
      </Group>
    </Stack>
  );
}
