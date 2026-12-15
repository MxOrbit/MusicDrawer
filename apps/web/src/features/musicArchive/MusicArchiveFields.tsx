import { Alert, Button, Checkbox, Group, NativeSelect, SegmentedControl, Stack, Switch, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { IconChevronDown, IconDisc, IconMusic } from '@tabler/icons-react';
import { useEffect, useId, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { TemplateInput } from '../archive/TemplateInput';
import { ARCHIVE_FIELDS, type ArchiveTemplateError } from '../archive/options';
import type { RememberControl } from '../archive/preferences';
import { ALBUM_FOLDER_FIELDS } from '../albumArchive/options';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { AutomaticDecisionNotice } from '../organization/AutomaticDecisionNotice';
import { AttachmentPolicyField, UpdateCueField } from '../organization/CompanionFields';
import { useCatalogs } from '../refinement/queries';
import { useFolderLabel } from '../shell/labels';
import { CatalogOrderField } from '../tagging/CatalogOrderField';
import { MatchModeField } from '../tagging/MatchModeField';
import { isCatalogChoiceValid } from '../tagging/options';
import { PreferSourceCache } from '../tagging/PreferSourceCache';
import {
  affectsDestinationPeers, albumLayouts, chosenCatalogs, effectiveConflict, effectiveReleaseMode, filenames,
  hasAdditionalDirectory, outputModes, pathErrors, preview, supportsLookup, updateArchiveForm,
  type AlbumPaths, type MusicArchiveForm, type OutputMode, type Paths,
} from './options';
import { conflictLabels, outputLabels, OutputEffects, releaseLabels } from './OutputSummary';
import type { ArchiveMemory } from './useMusicArchiveForm';
import { ArchiveScopeField } from './ArchiveScopeField';
import classes from './MusicArchiveFields.module.css';

interface MusicArchiveFieldsProps {
  value: MusicArchiveForm;
  onChange: (value: MusicArchiveForm) => void;
  showErrors: boolean;
  showDecisionNotice?: boolean;
  sourceDirectory?: string;
  remember?: ArchiveMemory;
}

function Disclosure({ label, summary, children, invalid = false }: {
  label: string;
  summary?: string;
  children: ReactNode;
  invalid?: boolean;
}) {
  const [opened, toggle] = useDisclosure(false);
  const id = useId();
  const { open } = toggle;
  useEffect(() => {
    if (invalid) open();
  }, [invalid, open]);
  return (
    <div>
      <button type="button" className={classes.disclosure} aria-expanded={opened} aria-controls={id} aria-label={label}
        onClick={toggle.toggle}>
        <span>{label}</span>
        {!opened && summary ? <Text component="span" size="xs" c="dimmed" className={classes.summary}>{summary}</Text> : null}
        <IconChevronDown size={16} aria-hidden />
      </button>
      <div id={id} hidden={!opened}>{opened ? <Stack gap="sm" mt="xs" mb="xs">{children}</Stack> : null}</div>
    </div>
  );
}

function FolderPicker({ additional, path, onChange }: { additional?: boolean; path: string; onChange: (path: string) => void }) {
  const [opened, picker] = useDisclosure(false);
  const { t } = useTranslation();
  const folder = useFolderLabel();
  return (
    <Group align="flex-end" gap="xs">
      <TextInput className={classes.location} readOnly label={t(additional ? 'groupAlbums.additional' : 'archive.destination')}
        value={folder(path)} />
      <Button type="button" size="xs" variant="default" aria-haspopup="dialog"
        onClick={picker.open}>{t(additional ? 'groupAlbums.chooseAdditional' : 'archive.chooseDestination')}</Button>
      <DirectoryPicker opened={opened} initialPath={path} title={t(additional ? 'groupAlbums.additionalPickerTitle' : 'archive.pickerTitle')}
        onClose={picker.close} onSelect={onChange} />
    </Group>
  );
}

type TemplateProps = {
  label: string;
  value: string;
  onChange: (template: string) => void;
  fields: readonly string[];
  error: ArchiveTemplateError | null;
  remember?: RememberControl & { label: string };
};

function Template({ error, ...props }: TemplateProps) {
  const { t } = useTranslation();
  return <TemplateInput {...props} error={error ? t(`archive.errors.${error.code}`, { field: 'field' in error ? error.field.slice(1, -1) : '' }) : undefined} />;
}

function Fallback({ disc, fields, error, value, onChange }: {
  disc?: boolean;
  fields: readonly string[];
  error: ArchiveTemplateError | null;
  value: string | null;
  onChange: (value: string | null) => void;
}) {
  const { t } = useTranslation();
  return (
    <>
      <NativeSelect label={t(disc ? 'musicArchive.discMissing' : 'musicArchive.folderMissing')}
        value={value === null ? 'skip' : 'fallback'}
        data={[{ value: 'skip', label: t('musicArchive.skip') }, { value: 'fallback', label: t('musicArchive.fallback') }]}
        onChange={(event) => onChange(event.currentTarget.value === 'skip' ? null : '')} />
      {value !== null ? (
        <Stack gap={4}>
          <Template label={t(disc ? 'musicArchive.fallbackDisc' : 'musicArchive.fallbackFolder')}
            value={value} fields={fields} error={error} onChange={onChange} />
          <Text size="xs" c="dimmed">{t('musicArchive.fallbackHint')}</Text>
        </Stack>
      ) : null}
    </>
  );
}

function DiscFields({ rule, update, showErrors }: {
  rule: AlbumPaths;
  update: (patch: Partial<AlbumPaths>) => void;
  showErrors: boolean;
}) {
  const { t } = useTranslation();
  const errors = pathErrors(rule);
  return (
    <>
      <NativeSelect label={t('musicArchive.disc')} value={rule.discMode}
        data={[
          { value: 'auto', label: t('musicArchive.discAuto') },
          { value: 'flat', label: t('musicArchive.discFlat') },
          { value: 'custom', label: t('musicArchive.custom') },
        ]}
        onChange={(event) => update({ discMode: event.currentTarget.value as AlbumPaths['discMode'] })} />
      {rule.discMode === 'auto' ? <Text size="xs" c="dimmed">{t('musicArchive.discAutoHint')}</Text> : null}
      {rule.discMode === 'custom' ? (
        <>
          <Template label={t('musicArchive.discTemplate')} value={rule.discTemplate} fields={['disc']}
            error={showErrors ? errors.disc : null} onChange={(discTemplate) => update({ discTemplate })} />
          <Fallback disc fields={['disc']} value={rule.fallbackDisc} error={showErrors ? errors.fallbackDisc : null}
            onChange={(fallbackDisc) => update({ fallbackDisc })} />
        </>
      ) : null}
    </>
  );
}

function PathFields({ rule, update, remember, showErrors, children }: {
  rule: Paths | AlbumPaths;
  update: (patch: Partial<Paths>) => void;
  remember?: ArchiveMemory;
  showErrors: boolean;
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const album = 'discMode' in rule;
  const errors = pathErrors(rule);
  const fields = album ? ALBUM_FOLDER_FIELDS : ARCHIVE_FIELDS;
  const folderMemory = album ? remember?.album_directory_template : remember?.track_directory_template;
  const nameMemory = album ? remember?.album_filename_template : remember?.track_filename_template;
  const layouts = album ? albumLayouts.map((value) => ({ value, label: value })) : [
    { value: '{artist}', label: t('archive.layouts.artist') }, { value: '', label: t('archive.layouts.none') },
  ];
  const layoutHint = ['artist_album', 'artist_album_date', 'album_date_artist', 'album'][albumLayouts.findIndex((layout) => layout === rule.layout)];
  return (
    <Disclosure label={t('musicArchive.edit')} invalid={showErrors && Object.values(errors).some(Boolean)}>
      <NativeSelect label={t('musicArchive.folder')} value={rule.layout}
        data={[
          { value: 'keep', label: t('musicArchive.keepFolder') },
          ...layouts,
          { value: 'custom', label: t('musicArchive.custom') },
        ]}
        onChange={(event) => update({ layout: event.currentTarget.value })} />
      {rule.layout !== 'keep' ? (
        <>
          {layoutHint ? <Text size="xs" c="dimmed">{t(`archiveAlbums.layoutDescriptions.${layoutHint}`)}</Text> : null}
          <FolderPicker path={rule.destination} onChange={(destination) => update({ destination })} />
          {rule.layout === 'custom' ? (
            <>
              <Template label={t('archive.folderTemplate')} fields={fields} value={rule.customFolder}
                onChange={(customFolder) => update({ customFolder })} error={showErrors ? errors.folder : null}
                remember={folderMemory && { ...folderMemory, label: t('archive.rememberFolderTemplate') }} />
              <Fallback fields={fields} value={rule.fallbackFolder} error={showErrors ? errors.fallbackFolder : null}
                onChange={(fallbackFolder) => update({ fallbackFolder })} />
            </>
          ) : null}
          {children}
        </>
      ) : null}
      <NativeSelect label={t('musicArchive.name')} value={rule.filename}
        data={[
          { value: 'keep', label: t('musicArchive.keepName') },
          ...filenames.map((value) => ({ value, label: value })),
          { value: 'custom', label: t('musicArchive.custom') },
        ]}
        onChange={(event) => update({ filename: event.currentTarget.value })} />
      {rule.filename === 'custom' ? (
        <>
          <Template label={t('archive.filenameTemplate')} value={rule.customName} fields={ARCHIVE_FIELDS}
            error={showErrors ? errors.filename : null} onChange={(customName) => update({ customName })}
            remember={nameMemory && { ...nameMemory, label: t('archive.rememberFilenameTemplate') }} />
          {rule.layout === 'keep' ? <Text size="xs" c="dimmed">{t('musicArchive.renameMissing')}</Text> : (
            <NativeSelect label={t('musicArchive.nameMissing')} value={rule.skipMissingName ? 'skip' : 'keep'}
              data={[{ value: 'keep', label: t('musicArchive.nameFallback') }, { value: 'skip', label: t('musicArchive.skip') }]}
              onChange={(event) => update({ skipMissingName: event.currentTarget.value === 'skip' })} />
          )}
        </>
      ) : rule.filename !== 'keep' ? (
        <Text size="xs" c="dimmed">{t(rule.layout === 'keep' ? 'musicArchive.renameMissing' : 'musicArchive.nameHint')}</Text>
      ) : null}
    </Disclosure>
  );
}

function AlbumOptions({ rule, update, remember, showDecisionNotice }: {
  rule: AlbumPaths;
  update: (patch: Partial<AlbumPaths>) => void;
  remember?: ArchiveMemory;
  showDecisionNotice: boolean;
}) {
  const { t } = useTranslation();
  const catalogs = useCatalogs();
  const online = supportsLookup(rule) && rule.lookup;
  const moving = rule.output === 'move';
  const release = effectiveReleaseMode(rule);
  const releases = moving ? ['link', 'copy', 'first'] as const : [rule.output === 'copy' ? 'copy' : 'link', 'first'] as const;
  const chosen = chosenCatalogs(rule, catalogs.data);
  const onlineSummary = online
    ? [t(`tagging.matchModes.${rule.matchMode}`), rule.preferCache ? t('sourceCache.prefer') : t('sourceCache.bypassed')].join(' · ')
    : t('folderAutomation.disabled');
  return (
    <>
      {supportsLookup(rule) ? (
        <Disclosure label={t('musicArchive.online')} summary={onlineSummary}
          invalid={online && (catalogs.isError || !isCatalogChoiceValid(chosen, catalogs.data))}>
          <Checkbox label={t('archiveAlbums.lookupReleaseDate')} description={t('archiveAlbums.lookupReleaseDateHint')}
            checked={rule.lookup} onChange={(event) => update({ lookup: event.currentTarget.checked })} />
          {online ? (
            <>
              <CatalogOrderField value={chosen} onChange={(selected) => update({ catalogs: selected })}
                description={t('archiveAlbums.catalogOrder')}
                remember={remember && { ...remember.sources, label: t('archiveAlbums.rememberSources') }} />
              <PreferSourceCache checked={rule.preferCache} onChange={(preferCache) => update({ preferCache })} />
              <MatchModeField context="archiveAlbums" value={rule.matchMode} onChange={(matchMode) => update({ matchMode })} />
            </>
          ) : null}
        </Disclosure>
      ) : null}
      <Disclosure label={t('musicArchive.advanced')}>
        <Checkbox label={t('musicArchive.merge')} checked={rule.merge} onChange={(event) => update({ merge: event.currentTarget.checked })} />
        {affectsDestinationPeers(rule) ? (
          <AttachmentPolicyField value={rule.attachments} onChange={(attachments) => update({ attachments })} showDecisionNotice={false} />
        ) : null}
        {rule.merge ? null : <Text size="xs" c="dimmed">{t('musicArchive.separateHint')}</Text>}
        {moving ? <Text size="xs" c="dimmed">{t('musicArchive.attachments')}</Text> : null}
        <NativeSelect label={t('groupAlbums.releaseMode')} value={release}
          data={releases.map((value) => ({ value, label: t(releaseLabels[value]) }))}
          onChange={(event) => {
            const value = event.currentTarget.value;
            update({ releaseMode: value === 'first' ? 'first' : moving && value === 'copy' ? 'copy' : 'follow' });
          }} />
        {hasAdditionalDirectory(rule) ? (
          <>
            <Checkbox label={t('groupAlbums.additionalEnable')} description={t('groupAlbums.additionalEnableHint')}
              checked={rule.additional !== null} onChange={(event) => update({ additional: event.currentTarget.checked ? '' : null })} />
            {rule.additional !== null ? <FolderPicker additional path={rule.additional}
              onChange={(additional) => update({ additional })} /> : null}
          </>
        ) : null}
      </Disclosure>
      <Text size="xs" c="dimmed">{t(rule.merge ? 'musicArchive.merge' : 'musicArchive.separate')}</Text>
      {showDecisionNotice ? <AutomaticDecisionNotice attachments={affectsDestinationPeers(rule) && rule.attachments === 'best'} /> : null}
    </>
  );
}

function OutputFields({ rule, update }: { rule: Paths | AlbumPaths; update: (patch: Partial<Paths>) => void }) {
  const { t } = useTranslation();
  const folder = useFolderLabel();
  const id = useId();
  if (rule.layout === 'keep') return <Text size="xs">{t('musicArchive.inPlaceOutput')}</Text>;
  return (
    <Stack gap={4}>
      <Text id={id} fw={500} size="sm">{t('musicArchive.outputMode')}</Text>
      <SegmentedControl<OutputMode> fullWidth aria-labelledby={id} value={rule.output}
        classNames={{ control: classes.outputSegment, label: classes.outputLabel }}
        onChange={(output) => update({ output })}
        data={outputModes.map((mode) => ({ value: mode, label: t(outputLabels[mode]) }))} />
      <Text size="xs" c="dimmed">{t('detail.destination')} · <bdi>{folder(rule.destination)}</bdi></Text>
      {rule.output === 'move' ? (
        <Text size="xs" c="dimmed">{t('musicArchive.outputConflict')} · {t(conflictLabels[effectiveConflict(rule)])}</Text>
      ) : (
        <NativeSelect size="xs" label={t('musicArchive.outputConflict')} value={rule.conflict}
          data={(['skip', 'keep_both'] as const).map((value) => ({ value, label: t(conflictLabels[value]) }))}
          onChange={(event) => update({ conflict: event.currentTarget.value === 'keep_both' ? 'keep_both' : 'skip' })} />
      )}
      <OutputEffects rule={rule} />
    </Stack>
  );
}

function Rule({ label, rule, scope, update, children }: {
  label: string;
  rule: Paths | AlbumPaths;
  scope: string;
  update: (patch: Partial<Paths>) => void;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const album = 'discMode' in rule;
  const Icon = album ? IconDisc : IconMusic;
  const sample = Object.values(pathErrors(rule)).some(Boolean) ? null : preview(rule);
  return (
    <section role="group" className={classes.rule} aria-label={label} data-enabled={rule.enabled}>
      <Group gap="xs" wrap="nowrap">
        <Icon size={20} aria-hidden />
        <Switch label={label} labelPosition="left" checked={rule.enabled} role="switch" classNames={{ root: classes.toggle }}
          onChange={(event) => update({ enabled: event.currentTarget.checked })} />
      </Group>
      {rule.enabled ? (
        <Stack gap={6} mt={6}>
          <Text size="sm">{scope}</Text>
          <div className={classes.example} aria-live="polite">
            <Text size="xs" c="dimmed">{t(album && rule.layout !== 'keep' && rule.discMode !== 'flat' ? 'musicArchive.discExample' : 'musicArchive.example')}</Text>
            {sample === null ? t('archive.exampleUnavailable') : <code dir="ltr" translate="no">{sample.path}</code>}
            {sample?.skipped ? <Text size="xs">{t('itemStatus.skipped')} · {t('reasons.missing_tags')}</Text> : null}
          </div>
          <OutputFields rule={rule} update={update} />
          {children}
        </Stack>
      ) : null}
    </section>
  );
}

export function MusicArchiveFields({ value, onChange: commit, showErrors, showDecisionNotice = true, sourceDirectory, remember }: MusicArchiveFieldsProps) {
  const { t } = useTranslation();
  const { albums, tracks } = value;
  const onChange = (next: MusicArchiveForm) => commit(updateArchiveForm(value, next));
  const updateAlbums = (patch: Partial<AlbumPaths>) => onChange({ ...value, albums: { ...albums, ...patch } });
  const updateTracks = (patch: Partial<MusicArchiveForm['tracks']>) => onChange({ ...value, tracks: { ...tracks, ...patch } });
  const bothOff = !albums.enabled && !tracks.enabled;
  const all = !albums.enabled && tracks.includeAlbumTracks;
  return (
    <Stack gap="sm" className={classes.form}>
      {sourceDirectory !== undefined ? (
        <ArchiveScopeField form={value} sourceDirectory={sourceDirectory} onChange={onChange} />
      ) : null}
      <Rule label={t('musicArchive.albums')} rule={albums} scope={t('musicArchive.albumScope')} update={updateAlbums}>
        <PathFields rule={albums} update={updateAlbums} remember={remember} showErrors={showErrors}>
          <DiscFields rule={albums} update={updateAlbums} showErrors={showErrors} />
        </PathFields>
        {albums.layout !== 'keep' ? (
          <AlbumOptions rule={albums} update={updateAlbums} remember={remember}
            showDecisionNotice={showDecisionNotice} />
        ) : null}
      </Rule>
      <Rule label={t('musicArchive.tracks')} rule={tracks} scope={t(all ? 'musicArchive.allScope' : 'musicArchive.trackScope')} update={updateTracks}>
        {!albums.enabled ? (
          <NativeSelect label={t('musicArchive.trackRange')} value={all ? 'all' : 'loose'}
            data={[{ value: 'loose', label: t('musicArchive.trackScope') }, { value: 'all', label: t('musicArchive.allScope') }]}
            onChange={(event) => updateTracks({ includeAlbumTracks: event.currentTarget.value === 'all' })} />
        ) : null}
        <PathFields rule={tracks} update={updateTracks} remember={remember} showErrors={showErrors} />
      </Rule>
      {bothOff ? <Alert color="red" role="alert">{t('musicArchive.disabled')}</Alert> : (
        <>
          {albums.enabled && tracks.enabled ? <Text size="xs" c="dimmed">{t('musicArchive.routing')}</Text> : null}
          <UpdateCueField value={value.updateCue} onChange={(updateCue) => onChange({ ...value, updateCue })} />
        </>
      )}
    </Stack>
  );
}
