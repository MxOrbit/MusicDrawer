import { Alert, Button, Group, Loader, Modal, Tabs, Text, Title } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { EditField, RefinementFile } from '../../api/refinement';
import type { Job } from '../../api/types';
import { commonDirectory } from '../library/paths';
import { AlbumEdits } from './AlbumEdits';
import { isChanged, withEdit, withFileEdits, type EditsByPath, type FieldEdit } from './edits';
import classes from './EditTagsPage.module.css';
import { FileForm } from './FileForm';
import { FileList } from './FileList';
import { FilePicker } from './FilePicker';
import { useCreateRefinementJob, useRefinementFiles } from './queries';
import { ReleaseLookup } from './ReleaseLookup';
import { ReviewModal } from './ReviewModal';

/** Asks the editor to add files. The nonce makes repeated requests for the same files distinct. */
export interface EditorRequest {
  nonce: number;
  paths: readonly string[];
}

interface EditTagsPageProps {
  request: EditorRequest;
  onBack: () => void;
  onSaved: (job: Job) => void;
}

type EditorTab = 'tags' | 'album' | 'lookup';

function addPaths(current: readonly string[], added: readonly string[]): string[] {
  return [...new Set([...current, ...added])];
}

export function EditTagsPage({ request, onBack, onSaved }: EditTagsPageProps) {
  const { t } = useTranslation();
  const [paths, setPaths] = useState<string[]>(() => addPaths([], request.paths));
  const [choosing, setChoosing] = useState(request.paths.length === 0);
  const [edits, setEdits] = useState<EditsByPath>({});
  const [excluded, setExcluded] = useState<ReadonlySet<string>>(new Set());
  const [activePath, setActivePath] = useState<string | null>(null);
  const [tab, setTab] = useState<EditorTab>('tags');
  const [reviewing, review] = useDisclosure(false);
  const [discarding, discard] = useDisclosure(false);
  const heading = useRef<HTMLHeadingElement>(null);
  const handledNonce = useRef(request.nonce);

  const { loaded, reload } = useRefinementFiles(paths);
  const createJob = useCreateRefinementJob(onSaved);

  useEffect(() => {
    if (handledNonce.current === request.nonce) {
      return;
    }
    handledNonce.current = request.nonce;
    setPaths((current) => addPaths(current, request.paths));
    setChoosing(request.paths.length === 0);
  }, [request]);

  useEffect(() => {
    if (!choosing) {
      heading.current?.focus();
    }
  }, [choosing, request.nonce]);

  const readyFiles = useMemo(
    () =>
      paths.flatMap((path) => {
        const state = loaded[path];
        return state?.status === 'ready' ? [state.file] : [];
      }),
    [paths, loaded],
  );
  const targets = useMemo(() => readyFiles.filter((file) => !excluded.has(file.path)), [readyFiles, excluded]);
  const failedPaths = paths.filter((path) => loaded[path]?.status === 'error');
  const loadingCount = paths.filter((path) => (loaded[path]?.status ?? 'loading') === 'loading').length;
  const active: RefinementFile | null =
    readyFiles.find((file) => file.path === activePath) ?? readyFiles[0] ?? null;
  const changed = readyFiles.flatMap((file) => (isChanged(edits[file.path]) ? [{ file, edits: edits[file.path] ?? {} }] : []));

  function editField(file: RefinementFile, field: EditField, edit: FieldEdit | null) {
    setEdits((current) => withFileEdits(current, file.path, withEdit(file, current[file.path] ?? {}, field, edit)));
  }

  function removePath(path: string) {
    setPaths((current) => current.filter((candidate) => candidate !== path));
  }

  function toggleIncluded(path: string) {
    setExcluded((current) => {
      const next = new Set(current);
      if (!next.delete(path)) {
        next.add(path);
      }
      return next;
    });
  }

  function toggleAll() {
    setExcluded(excluded.size === 0 ? new Set(paths) : new Set());
  }

  function confirmPicker(chosen: string[]) {
    setPaths(chosen);
    setEdits((current) => Object.fromEntries(Object.entries(current).filter(([path]) => chosen.includes(path))));
    setChoosing(chosen.length === 0);
  }

  if (choosing) {
    return (
      <div className={classes.page}>
        <FilePicker
          initialPaths={paths}
          initialFolder={commonDirectory(paths)}
          onCancel={paths.length === 0 ? null : () => setChoosing(false)}
          onConfirm={confirmPicker}
        />
      </div>
    );
  }

  return (
    <section aria-labelledby="edit-heading" className={classes.page}>
      <Group justify="space-between" align="flex-start" mb="md" wrap="wrap">
        <div>
          <Title order={2} id="edit-heading" tabIndex={-1} ref={heading}>
            {t('refinement.heading')}
          </Title>
          <Text size="sm" c="dimmed" role="status">
            {loadingCount > 0
              ? t('refinement.loadingFiles', { count: loadingCount })
              : t('refinement.fileSummary', { count: paths.length, changed: changed.length })}
          </Text>
        </div>
        <Group gap="xs">
          <Button variant="subtle" onClick={onBack}>
            {t('refinement.backToJobs')}
          </Button>
          <Button variant="default" onClick={() => setChoosing(true)}>
            {t('refinement.chooseFiles')}
          </Button>
          <Button variant="default" disabled={changed.length === 0} onClick={discard.open}>
            {t('refinement.discardAll')}
          </Button>
          <Button disabled={changed.length === 0} onClick={review.open}>
            {changed.length === 0 ? t('refinement.reviewNothing') : t('refinement.reviewChanges', { count: changed.length })}
          </Button>
        </Group>
      </Group>

      {failedPaths.length === 0 ? null : (
        <Alert color="yellow" mb="md" title={t('refinement.unavailableTitle', { count: failedPaths.length })}>
          <ul className={classes.problems}>
            {failedPaths.map((path) => (
              <li key={path}>{`/${path}`}</li>
            ))}
          </ul>
          <Button size="compact-sm" variant="default" mt="xs" onClick={() => failedPaths.forEach(removePath)}>
            {t('refinement.removeUnavailable')}
          </Button>
        </Alert>
      )}

      <div className={classes.layout}>
        <FileList
          paths={paths}
          loaded={loaded}
          edits={edits}
          activePath={active?.path ?? null}
          excluded={excluded}
          onActivate={setActivePath}
          onToggleIncluded={toggleIncluded}
          onToggleAll={toggleAll}
          onRetry={reload}
          onRemove={removePath}
        />

        <Tabs value={tab} onChange={(value) => setTab(value as EditorTab)} keepMounted={false} className={classes.workspace}>
          <Tabs.List aria-label={t('refinement.tools')}>
            <Tabs.Tab value="tags">{t('refinement.tabTags')}</Tabs.Tab>
            <Tabs.Tab value="album">{t('refinement.tabAlbum')}</Tabs.Tab>
            <Tabs.Tab value="lookup">{t('refinement.tabLookup')}</Tabs.Tab>
          </Tabs.List>
          <Tabs.Panel value="tags" pt="md">
            {active === null ? (
              loadingCount > 0 ? (
                <Group justify="center" p="lg">
                  <Loader size="sm" />
                </Group>
              ) : (
                <Text c="dimmed" size="sm">
                  {t('refinement.noFileOpen')}
                </Text>
              )
            ) : (
              <FileForm
                key={active.path}
                file={active}
                edits={edits[active.path] ?? {}}
                onEdit={(field, edit) => editField(active, field, edit)}
                onUndoAll={() => setEdits((current) => withFileEdits(current, active.path, {}))}
              />
            )}
          </Tabs.Panel>
          <Tabs.Panel value="album" pt="md">
            <AlbumEdits targets={targets} edits={edits} onEditsChange={setEdits} />
          </Tabs.Panel>
          <Tabs.Panel value="lookup" pt="md" keepMounted>
            <ReleaseLookup targets={targets} activeFile={active} edits={edits} onEditsChange={setEdits} />
          </Tabs.Panel>
        </Tabs>
      </div>

      <ReviewModal
        opened={reviewing}
        files={changed}
        saving={createJob.isPending}
        error={createJob.error}
        onClose={() => {
          createJob.reset();
          review.close();
        }}
        onSave={(files) => createJob.mutate(files)}
      />

      <Modal
        opened={discarding}
        onClose={discard.close}
        title={t('refinement.discardTitle')}
        closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
        centered
      >
        <Text size="sm" mb="md">
          {t('refinement.discardBody', { count: changed.length })}
        </Text>
        <Group justify="flex-end" gap="xs">
          <Button variant="default" onClick={discard.close}>
            {t('refinement.keepEditing')}
          </Button>
          <Button
            color="red"
            onClick={() => {
              setEdits({});
              discard.close();
            }}
          >
            {t('refinement.discardAll')}
          </Button>
        </Group>
      </Modal>
    </section>
  );
}
