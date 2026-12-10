import { Alert, Button, Group, Loader, Modal, Stack, Tabs, Text } from '@mantine/core';
import { useQueryClient } from '@tanstack/react-query';
import { useContext, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ApiError } from '../../api/errors';
import { EditSubmitted } from './submitted';
import type { EditField, RefinementEdit, RefinementFile } from '../../api/refinement';
import { errorLabel } from '../jobs/labels';
import { AlbumEdits } from './AlbumEdits';
import { changedFields, toRefinementEdit, withEdit, withFileEdits, type FileEdits, type EditsByPath, type FieldEdit } from './edits';
import { FileForm } from './FileForm';
import { FileList } from './FileList';
import { ReleaseLookup } from './ReleaseLookup';
import { ReviewModal } from './ReviewModal';
import { useCreateRefinementJob, useRefinementFiles } from './queries';
import classes from './SelectionEditor.module.css';

interface Draft {
  revision: string;
  edits: FileEdits;
}

const draftKey = (path: string) => ['refinement', 'draft', path] as const;

export function BulkEditModal({ paths, onClose }: { paths: readonly string[]; onClose: () => void }) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={paths.length > 0}
      onClose={onClose}
      title={t('refinement.editSelected', { count: paths.length })}
      size="min(70rem, 96vw)"
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
    >
      {paths.length > 0 && <SelectionEditor paths={paths} onSaved={onClose} />}
    </Modal>
  );
}

/** Edits the files already selected by the list. Drafts are valid only for the revision they describe. */
export function SelectionEditor({ paths: initialPaths, onSaved }: { paths: readonly string[]; onSaved: () => void }) {
  const { t } = useTranslation();
  const cache = useQueryClient();
  const [paths, setPaths] = useState(() => [...new Set(initialPaths)]);
  const [drafts, setDrafts] = useState(() => Object.fromEntries(paths.map(path =>
    [path, cache.getQueryData<Draft>(draftKey(path))])));
  const [activePath, setActive] = useState<string | null>(null);
  const [excluded, setExcluded] = useState<ReadonlySet<string>>(new Set());
  const [tab, setTab] = useState<string | null>(paths.length > 1 ? 'album' : 'tags');
  const [reviewing, setReview] = useState(false);
  const { loaded, reload } = useRefinementFiles(paths);
  const submitted = useContext(EditSubmitted);
  const saving = useRef<RefinementEdit[]>([]);
  const create = useCreateRefinementJob(job => {
    for (const patch of saving.current) cache.removeQueries({ queryKey: draftKey(patch.path), exact: true });
    submitted(job.id);
    onSaved();
  });
  const ready = paths.flatMap(path => loaded[path]?.status === 'ready' ? [loaded[path].file] : []);
  const failed = paths.filter(path => loaded[path]?.status === 'error');
  const loading = paths.length - ready.length - failed.length;
  const targets = ready.filter(file => !excluded.has(file.path));
  const active = ready.find(file => file.path === activePath) ?? ready[0] ?? null;
  const edits: EditsByPath = Object.fromEntries(ready.flatMap(file => {
    const draft = drafts[file.path];
    return draft?.revision === file.revision ? [[file.path, draft.edits]] : [];
  }));
  const changed = ready.flatMap(file => {
    const fields = edits[file.path];
    const patch = fields && toRefinementEdit(file, fields);
    return patch ? [{ file, edits: fields, patch }] : [];
  });
  const multiple = initialPaths.length > 1;
  function update(next: EditsByPath) {
    const updated = { ...drafts };
    for (const file of ready) {
      const fields = next[file.path];
      if (fields && changedFields(fields).length) {
        if (fields === edits[file.path]) continue;
        const draft = { revision: file.revision, edits: fields };
        cache.setQueryData(draftKey(file.path), draft);
        updated[file.path] = draft;
      } else if (updated[file.path]) {
        cache.removeQueries({queryKey: draftKey(file.path), exact: true});
        delete updated[file.path];
      }
    }
    setDrafts(updated);
  }
  function editField(file: RefinementFile, field: EditField, edit: FieldEdit | null) {
    update(withFileEdits(edits, file.path, withEdit(file, edits[file.path] ?? {}, field, edit)));
  }
  function save(patches: RefinementEdit[]) {
    if (!patches.length || create.isPending) return;
    saving.current = patches;
    create.mutate(patches);
  }
  function toggle(path: string) {
    setExcluded(current => {
      const next = new Set(current);
      if (!next.delete(path)) next.add(path);
      return next;
    });
  }
  return (
    <Stack gap="md">
      {multiple && (
        <Text size="sm" c="dimmed">
          {t('refinement.fileSummary', { count: paths.length, changed: changed.length })}
        </Text>
      )}
      {failed.length > 0 && (
        <Alert color="yellow" title={t('refinement.unavailableTitle', { count: failed.length })}>
          {failed.map(path => (
            <Group key={path} justify="space-between">
              <Text size="sm">/{path}</Text>
              <Button variant="subtle" size="compact-xs" onClick={() => reload(path)}>{t('files.retry')}</Button>
            </Group>
          ))}
          {multiple && (
            <Button mt="xs" variant="default" size="compact-sm" onClick={() => setPaths(paths.filter(p => !failed.includes(p)))}>
              {t('refinement.removeUnavailable')}
            </Button>
          )}
        </Alert>
      )}
      {loading > 0 && (
        <Group role="status">
          <Loader size="xs" />
          <Text size="sm">{t('refinement.loadingFiles', { count: loading })}</Text>
        </Group>
      )}
      <fieldset disabled={create.isPending} className={classes.editor}>
        <div className={multiple ? classes.layout : classes.workspace}>
          {multiple && (
            <FileList
              paths={paths}
              loaded={loaded}
              edits={edits}
              activePath={active?.path ?? null}
              excluded={excluded}
              onActivate={path => {
                setActive(path);
                setTab('tags');
              }}
              onToggleIncluded={toggle}
              onToggleAll={() => setExcluded(excluded.size === 0 ? new Set(paths) : new Set())}
              onRetry={reload}
              onRemove={path => setPaths(paths.filter(p => p !== path))}
            />
          )}
          <Tabs value={tab} onChange={setTab} className={classes.workspace}>
            <Tabs.List aria-label={t('refinement.tools')}>
              {multiple && <Tabs.Tab value="album">{t('refinement.tabAlbum')}</Tabs.Tab>}
              <Tabs.Tab value="tags">{t('refinement.tabTags')}</Tabs.Tab>
              <Tabs.Tab value="lookup">{t('refinement.tabLookup')}</Tabs.Tab>
            </Tabs.List>
            {multiple && (
              <Tabs.Panel value="album" pt="sm">
                {loading === 0 && <AlbumEdits targets={targets} edits={edits} onEditsChange={update} />}
              </Tabs.Panel>
            )}
            <Tabs.Panel value="tags" pt="sm">
              {active && (
                <FileForm
                  key={active.path}
                  file={active}
                  edits={edits[active.path] ?? {}}
                  onEdit={(field, change) => editField(active, field, change)}
                  onUndoAll={() => update(withFileEdits(edits, active.path, {}))}
                />
              )}
            </Tabs.Panel>
            <Tabs.Panel value="lookup" pt="sm">
              {loading === 0 && <ReleaseLookup targets={targets} activeFile={active} edits={edits} onEditsChange={update} />}
            </Tabs.Panel>
          </Tabs>
        </div>
      </fieldset>
      {create.isError && (
        <Alert color="red" role="alert">
          {create.error instanceof ApiError ? errorLabel(t, create.error) : t('refinement.saveFailed')}
        </Alert>
      )}
      <Group className={classes.footer} justify="flex-end">
        {multiple && changed.length > 0 && (
          <Button variant="subtle" onClick={() => update({})}>{t('refinement.discardAll')}</Button>
        )}
        {multiple && (
          <Button variant="default" disabled={!changed.length} onClick={() => setReview(true)}>{t('refinement.reviewNothing')}</Button>
        )}
        <Button disabled={!changed.length || loading > 0} loading={create.isPending} onClick={() => save(changed.map(file => file.patch))}>
          {t('refinement.saveFiles', { count: changed.length || paths.length })}
        </Button>
      </Group>
      <ReviewModal
        opened={reviewing}
        onClose={() => setReview(false)}
        files={changed}
        saving={create.isPending}
        error={create.error}
        onSave={save}
      />
    </Stack>
  );
}
