import { Alert, Button, Checkbox, Group, NativeSelect, Radio, SegmentedControl, Stack, Switch, Text, TextInput } from '@mantine/core';
import { useDisclosure } from '@mantine/hooks';
import { IconChevronDown, IconDisc, IconMusic } from '@tabler/icons-react';
import { useEffect, useId, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import { TemplateInput } from '../archive/TemplateInput';
import { ALBUM_FOLDER_FIELDS, ARCHIVE_FIELDS, type ArchiveTemplateError } from '../archive/options';
import { DirectoryPicker } from '../library/DirectoryPicker';
import { AttachmentPolicyField, UpdateCueField } from '../organization/CompanionFields';
import { useCatalogs } from '../refinement/queries';
import { useFolderLabel } from '../shell/labels';
import { CatalogOrderField } from '../tagging/CatalogOrderField';
import { MatchModeField } from '../tagging/MatchModeField';
import { isCatalogChoiceValid } from '../tagging/options';
import { PreferSourceCache } from '../tagging/PreferSourceCache';
import {
  affectsDestinationPeers, albumLayouts, albumLookupEnabled, chosenCatalogs, dispositionDirectoryError,
  effectiveConflict, effectiveMatchMode, effectiveReleaseMode, filenames, hasAdditionalDirectory, loserDispositions,
  metadataPreferences, outputModes, pathErrors, preview, supportsAlbumMetadata, supportsNamingLookup, unitStrategies,
  updateArchiveForm, usesOnlineAlbumMetadata,
  type AlbumPaths, type MusicArchiveForm, type OutputMode, type Paths,
} from './options';
import { conflictLabels, outputLabels, OutputEffects, releaseLabels } from './OutputSummary';
import { useRuleSummary } from './ArchiveSummary';
import { ArchiveScopeField } from './ArchiveScopeField';
import classes from './MusicArchiveFields.module.css';

interface MusicArchiveFieldsProps {
  value: MusicArchiveForm;
  onChange: (value: MusicArchiveForm) => void;
  showErrors: boolean;
  sourceDirectory?: string;
  scopeDirectory?: string;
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
      <MotionDisclosure id={id} open={opened}>
        <Stack gap="sm" py="xs">{children}</Stack>
      </MotionDisclosure>
    </div>
  );
}

const folderPickerLabels = {
  destination: { label: 'archive.destination', button: 'archive.chooseDestination', title: 'archive.pickerTitle' },
  additional: { label: 'groupAlbums.additional', button: 'groupAlbums.chooseAdditional', title: 'groupAlbums.additionalPickerTitle' },
  copies: { label: 'musicArchive.selection.directory', button: 'musicArchive.selection.chooseDirectory', title: 'musicArchive.selection.chooseDirectory' },
} as const;

function FolderPicker({ kind = 'destination', path, error, onChange }: {
  kind?: keyof typeof folderPickerLabels;
  path: string | null;
  error?: string;
  onChange: (path: string) => void;
}) {
  const [opened, picker] = useDisclosure(false);
  const { t } = useTranslation();
  const folder = useFolderLabel();
  const labels = folderPickerLabels[kind];
  return (
    <Group align="flex-end" gap="xs">
      <TextInput className={classes.location} readOnly label={t(labels.label)}
        value={path === null ? '' : folder(path)} error={error} />
      <Button type="button" size="xs" variant="default" aria-haspopup="dialog"
        onClick={picker.open}>{t(labels.button)}</Button>
      <DirectoryPicker opened={opened} initialPath={path ?? ''} title={t(labels.title)}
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
      <MotionDisclosure open={value !== null}>
        <Stack gap={4}>
          <Template label={t(disc ? 'musicArchive.fallbackDisc' : 'musicArchive.fallbackFolder')}
            value={value ?? ''} fields={fields} error={error} onChange={onChange} />
          <Text size="xs" c="dimmed">{t('musicArchive.fallbackHint')}</Text>
        </Stack>
      </MotionDisclosure>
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
      <MotionDisclosure open={rule.discMode === 'auto'}>
        <Text size="xs" c="dimmed">{t('musicArchive.discAutoHint')}</Text>
      </MotionDisclosure>
      <MotionDisclosure open={rule.discMode === 'custom'}>
        <Stack gap="sm">
          <Template label={t('musicArchive.discTemplate')} value={rule.discTemplate} fields={['disc']}
            error={showErrors ? errors.disc : null} onChange={(discTemplate) => update({ discTemplate })} />
          <Fallback disc fields={['disc']} value={rule.fallbackDisc} error={showErrors ? errors.fallbackDisc : null}
            onChange={(fallbackDisc) => update({ fallbackDisc })} />
        </Stack>
      </MotionDisclosure>
    </>
  );
}

function PathFields({ rule, update, showErrors, children }: {
  rule: Paths | AlbumPaths;
  update: (patch: Partial<Paths>) => void;
  showErrors: boolean;
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const album = 'discMode' in rule;
  const errors = pathErrors(rule);
  const fields = album ? ALBUM_FOLDER_FIELDS : ARCHIVE_FIELDS;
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
      <MotionDisclosure open={rule.layout !== 'keep'}>
        <Stack gap="sm">
          {layoutHint ? <Text size="xs" c="dimmed">{t(`archiveAlbums.layoutDescriptions.${layoutHint}`)}</Text> : null}
          <FolderPicker path={rule.destination} onChange={(destination) => update({ destination })} />
          <MotionDisclosure open={rule.layout === 'custom'}>
            <Stack gap="sm">
              <Template label={t('archive.folderTemplate')} fields={fields} value={rule.customFolder}
                onChange={(customFolder) => update({ customFolder })} error={showErrors ? errors.folder : null} />
              <Fallback fields={fields} value={rule.fallbackFolder} error={showErrors ? errors.fallbackFolder : null}
                onChange={(fallbackFolder) => update({ fallbackFolder })} />
            </Stack>
          </MotionDisclosure>
          {children}
        </Stack>
      </MotionDisclosure>
      <NativeSelect label={t('musicArchive.name')} value={rule.filename}
        data={[
          { value: 'keep', label: t('musicArchive.keepName') },
          ...filenames.map((value) => ({ value, label: value })),
          { value: 'custom', label: t('musicArchive.custom') },
        ]}
        onChange={(event) => update({ filename: event.currentTarget.value })} />
      <MotionDisclosure open={rule.filename === 'custom'}>
        <Stack gap="sm">
          <Template label={t('archive.filenameTemplate')} value={rule.customName} fields={ARCHIVE_FIELDS}
            error={showErrors ? errors.filename : null} onChange={(customName) => update({ customName })} />
          {rule.layout === 'keep' ? <Text size="xs" c="dimmed">{t('musicArchive.renameMissing')}</Text> : (
            <NativeSelect label={t('musicArchive.nameMissing')} value={rule.skipMissingName ? 'skip' : 'keep'}
              data={[{ value: 'keep', label: t('musicArchive.nameFallback') }, { value: 'skip', label: t('musicArchive.skip') }]}
              onChange={(event) => update({ skipMissingName: event.currentTarget.value === 'skip' })} />
          )}
        </Stack>
      </MotionDisclosure>
      <MotionDisclosure open={rule.filename !== 'custom' && rule.filename !== 'keep'}>
        <Text size="xs" c="dimmed">{t(rule.layout === 'keep' ? 'musicArchive.renameMissing' : 'musicArchive.nameHint')}</Text>
      </MotionDisclosure>
    </Disclosure>
  );
}

function UnitSelectionFields({ rule, update, directoryError }: {
  rule: Paths;
  update: (patch: Partial<Paths>) => void;
  directoryError: ReturnType<typeof dispositionDirectoryError>;
}) {
  const { t } = useTranslation();
  const { output, unitSelection } = rule;
  return (
    <MotionDisclosure open={rule.layout !== 'keep'}>
      <Stack gap="xs" className={classes.selection}>
        <Radio.Group label={t('musicArchive.selection.strategyLabel')} value={unitSelection.strategy}
          onChange={(value) => {
            const strategy = unitStrategies.find((choice) => choice === value);
            if (strategy) update({ unitSelection: { ...unitSelection, strategy } });
          }}>
          <div className={classes.radioChoices}>
            {unitStrategies.filter((choice) => output !== 'link' || choice !== 'merge').map((choice) => (
              <Radio key={choice} value={choice} label={t(`musicArchive.selection.strategy.${choice}`)} />
            ))}
          </div>
        </Radio.Group>
        <MotionDisclosure open={unitSelection.strategy !== 'independent' && output === 'move'}>
          <Radio.Group label={t('musicArchive.selection.dispositionLabel')} value={unitSelection.disposition}
            description={unitSelection.disposition === 'standard_path' ? t('musicArchive.selection.standardPathHint') : undefined}
            onChange={(value) => {
              const disposition = loserDispositions.find((choice) => choice === value);
              if (disposition) update({ unitSelection: { ...unitSelection, disposition } });
            }}>
            <div className={classes.radioChoices}>
              {loserDispositions.map((choice) => (
                <Radio key={choice} value={choice} label={t(`musicArchive.selection.disposition.${choice}`)}
                  classNames={choice === 'delete' ? { label: classes.deleteChoice } : undefined} />
              ))}
            </div>
          </Radio.Group>
        </MotionDisclosure>
        <MotionDisclosure open={unitSelection.disposition === 'move_to_directory'}>
          <Stack gap={4}>
            <FolderPicker kind="copies" path={unitSelection.directory}
              error={directoryError ? t(`musicArchive.selection.${directoryError}`) : undefined}
              onChange={(directory) => update({ unitSelection: { ...unitSelection, directory } })} />
            <Text size="xs" c="dimmed">{t('musicArchive.selection.directoryHint')}</Text>
          </Stack>
        </MotionDisclosure>
      </Stack>
    </MotionDisclosure>
  );
}

function AlbumMetadataFields({ rule, update }: { rule: AlbumPaths; update: (patch: Partial<AlbumPaths>) => void }) {
  const { t } = useTranslation();
  return (
    <MotionDisclosure open={supportsAlbumMetadata(rule)}>
      <Stack gap="xs" className={classes.selection}>
        <Checkbox label={t('musicArchive.selection.unify')} description={t('musicArchive.selection.unifyHint')}
          checked={rule.unifyAlbumMetadata} onChange={(event) => update({ unifyAlbumMetadata: event.currentTarget.checked })} />
        <MotionDisclosure open={rule.unifyAlbumMetadata}>
          <Radio.Group label={t('musicArchive.selection.preferenceLabel')} value={rule.albumMetadataPreference}
            description={usesOnlineAlbumMetadata(rule) ? t('musicArchive.selection.strictOnline') : undefined}
            onChange={(value) => {
              const preference = metadataPreferences.find((choice) => choice === value);
              if (preference) update({ albumMetadataPreference: preference });
            }}>
            <div className={classes.radioChoices}>
              {metadataPreferences.filter((preference) => rule.lookup || preference !== 'online').map((preference) => (
                <Radio key={preference} value={preference} label={t(`musicArchive.selection.preference.${preference}`)} />
              ))}
            </div>
          </Radio.Group>
        </MotionDisclosure>
      </Stack>
    </MotionDisclosure>
  );
}

function AlbumOptions({ rule, update, chosen, invalid }: {
  chosen: ReturnType<typeof chosenCatalogs>;
  invalid: boolean;
  rule: AlbumPaths;
  update: (patch: Partial<AlbumPaths>) => void;
}) {
  const { t } = useTranslation();
  const namingLookup = supportsNamingLookup(rule);
  const online = albumLookupEnabled(rule);
  const strict = usesOnlineAlbumMetadata(rule);
  const lookupHint = rule.unifyAlbumMetadata
    ? t(namingLookup ? 'musicArchive.selection.lookupForNamingAndMetadata' : 'musicArchive.selection.lookupForMetadata')
    : t('archiveAlbums.lookupReleaseDateHint');
  const moving = rule.output === 'move';
  const release = effectiveReleaseMode(rule);
  const releases = moving ? ['link', 'copy', 'first'] as const : [rule.output === 'copy' ? 'copy' : 'link', 'first'] as const;
  const onlineSummary = online
    ? [t(`tagging.matchModes.${effectiveMatchMode(rule)}`), rule.preferCache ? t('sourceCache.prefer') : t('sourceCache.bypassed')].join(' · ')
    : rule.lookup ? undefined : t('folderAutomation.disabled');
  return (
    <>
      {namingLookup || rule.unifyAlbumMetadata ? (
        <Disclosure label={t('musicArchive.online')} summary={onlineSummary}
          invalid={invalid}>
          <Checkbox label={t(namingLookup ? 'archiveAlbums.lookupReleaseDate' : 'musicArchive.selection.useOnline')}
            description={lookupHint}
            checked={rule.lookup} onChange={(event) => update({ lookup: event.currentTarget.checked })} />
          <MotionDisclosure open={online}>
            <Stack gap="sm">
              <CatalogOrderField value={chosen} onChange={(selected) => update({ catalogs: selected })}
                description={t('archiveAlbums.catalogOrder')} />
              <PreferSourceCache checked={rule.preferCache} onChange={(preferCache) => update({ preferCache })} />
              {strict ? <Text size="sm">{t('tagging.matchMode')} · {t('tagging.matchModes.strict')}</Text>
                : <MatchModeField context="archiveAlbums" value={rule.matchMode}
                    onChange={(matchMode) => update({ matchMode })} />}
            </Stack>
          </MotionDisclosure>
        </Disclosure>
      ) : null}
      <Disclosure label={t('musicArchive.advanced')}>
        <Checkbox label={t('musicArchive.merge')} checked={rule.merge} onChange={(event) => update({ merge: event.currentTarget.checked })} />
        <MotionDisclosure open={affectsDestinationPeers(rule)}>
          <AttachmentPolicyField value={rule.attachments} onChange={(attachments) => update({ attachments })} showDecisionNotice={false} />
        </MotionDisclosure>
        <MotionDisclosure open={!rule.merge}>
          <Text size="xs" c="dimmed">{t('musicArchive.separateHint')}</Text>
        </MotionDisclosure>
        <MotionDisclosure open={moving}>
          <Text size="xs" c="dimmed">{t('musicArchive.attachments')}</Text>
        </MotionDisclosure>
        <NativeSelect label={t('groupAlbums.releaseMode')} value={release}
          data={releases.map((value) => ({ value, label: t(releaseLabels[value]) }))}
          onChange={(event) => {
            const value = event.currentTarget.value;
            update({ releaseMode: value === 'first' ? 'first' : moving && value === 'copy' ? 'copy' : 'follow' });
          }} />
        <MotionDisclosure open={hasAdditionalDirectory(rule)}>
          <Stack gap="sm">
            <Checkbox label={t('groupAlbums.additionalEnable')} description={t('groupAlbums.additionalEnableHint')}
              checked={rule.additional !== null} onChange={(event) => update({ additional: event.currentTarget.checked ? '' : null })} />
            <MotionDisclosure open={rule.additional !== null}>
              <FolderPicker kind="additional" path={rule.additional} onChange={(additional) => update({ additional })} />
            </MotionDisclosure>
          </Stack>
        </MotionDisclosure>
      </Disclosure>
      <Text size="xs" c="dimmed">{t(rule.merge ? 'musicArchive.merge' : 'musicArchive.separate')}</Text>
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
      <MotionDisclosure open={rule.output === 'move'}>
        <Text size="xs" c="dimmed">{t('musicArchive.outputConflict')} · {t(conflictLabels[effectiveConflict(rule)])}</Text>
      </MotionDisclosure>
      <MotionDisclosure open={rule.output !== 'move'}>
        <NativeSelect size="xs" label={t('musicArchive.outputConflict')} value={rule.conflict}
          data={(['skip', 'keep_both'] as const).map((value) => ({ value, label: t(conflictLabels[value]) }))}
          onChange={(event) => update({ conflict: event.currentTarget.value === 'keep_both' ? 'keep_both' : 'skip' })} />
      </MotionDisclosure>
      <OutputEffects rule={rule} />
    </Stack>
  );
}

function Rule({ label, rule, scope, update, children, invalid }: {
  invalid: boolean;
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
  const summary = useRuleSummary(rule);
  const id = useId();
  const [opened, { toggle, open }] = useDisclosure(false);
  useEffect(() => {
    if (invalid && rule.enabled) open();
  }, [invalid, rule.enabled, open]);
  const expanded = rule.enabled && (opened || invalid);
  return (
    <section role="group" className={classes.rule} aria-label={label} data-enabled={rule.enabled}>
      <Group gap="xs" wrap="nowrap">
        <button type="button" className={classes.ruleButton} aria-label={label} aria-expanded={expanded}
          aria-controls={id} aria-describedby={rule.enabled ? `${id}-summary` : undefined}
          disabled={!rule.enabled} aria-disabled={invalid || !rule.enabled} onClick={invalid ? undefined : toggle}>
          <Icon size={20} aria-hidden />
          <span>
            <strong>{label}</strong>
            {rule.enabled && <span id={`${id}-summary`} className={classes.ruleSummary}>{summary}</span>}
          </span>
          <IconChevronDown size={16} aria-hidden />
        </button>
        <Switch aria-label={label} checked={rule.enabled} role="switch" classNames={{ root: classes.toggle }}
          onChange={(event) => update({ enabled: event.currentTarget.checked })} />
      </Group>
      <MotionDisclosure id={id} open={expanded}>
        <Stack gap={6} pt={6}>
          <Text size="sm">{scope}</Text>
          <div className={classes.example} aria-live="polite">
            <Text size="xs" c="dimmed">{t(album && rule.layout !== 'keep' && rule.discMode !== 'flat' ? 'musicArchive.discExample' : 'musicArchive.example')}</Text>
            {sample === null ? t('archive.exampleUnavailable') : <code dir="ltr" translate="no">{sample.path}</code>}
            {sample?.skipped ? <Text size="xs">{t('itemStatus.skipped')} · {t('reasons.missing_tags')}</Text> : null}
          </div>
          <OutputFields rule={rule} update={update} />
          {children}
        </Stack>
      </MotionDisclosure>
    </section>
  );
}

export function MusicArchiveFields({ value, onChange: commit, showErrors, sourceDirectory,
  scopeDirectory = sourceDirectory }: MusicArchiveFieldsProps) {
  const { t } = useTranslation();
  const { albums, tracks } = value;
  const onChange = (next: MusicArchiveForm) => commit(updateArchiveForm(value, next));
  const updateAlbums = (patch: Partial<AlbumPaths>) => onChange({ ...value, albums: { ...albums, ...patch } });
  const updateTracks = (patch: Partial<MusicArchiveForm['tracks']>) => onChange({ ...value, tracks: { ...tracks, ...patch } });
  const catalogs = useCatalogs();
  const chosen = chosenCatalogs(albums, catalogs.data);
  const invalidCatalogs = albumLookupEnabled(albums)
    && (catalogs.isError || !isCatalogChoiceValid(chosen, catalogs.data));
  const bothOff = !albums.enabled && !tracks.enabled;
  const all = !albums.enabled && tracks.includeAlbumTracks;
  const directoryError = (rule: Paths) => {
    const error = dispositionDirectoryError(value, rule, scopeDirectory);
    return showErrors || rule.unitSelection.directory !== null ? error : null;
  };
  const invalid = (rule: Paths) => Boolean(directoryError(rule))
    || (showErrors && Object.values(pathErrors(rule)).some(Boolean));
  return (
    <Stack gap="sm" className={classes.form}>
      {sourceDirectory !== undefined ? (
        <ArchiveScopeField form={value} sourceDirectory={sourceDirectory} onChange={onChange} />
      ) : null}
      <Rule invalid={invalid(albums) || invalidCatalogs} label={t('musicArchive.albums')} rule={albums} scope={t('musicArchive.albumScope')} update={updateAlbums}>
        <UnitSelectionFields rule={albums} update={updateAlbums} directoryError={directoryError(albums)} />
        <AlbumMetadataFields rule={albums} update={updateAlbums} />
        <PathFields rule={albums} update={updateAlbums} showErrors={showErrors}>
          <DiscFields rule={albums} update={updateAlbums} showErrors={showErrors} />
        </PathFields>
        {albums.layout !== 'keep' ? (
          <AlbumOptions rule={albums} update={updateAlbums} chosen={chosen} invalid={invalidCatalogs} />
        ) : null}
      </Rule>
      <Rule invalid={invalid(tracks)} label={t('musicArchive.tracks')} rule={tracks} scope={t(all ? 'musicArchive.allScope' : 'musicArchive.trackScope')} update={updateTracks}>
        <MotionDisclosure open={!albums.enabled}>
          <NativeSelect label={t('musicArchive.trackRange')} value={all ? 'all' : 'loose'}
            data={[{ value: 'loose', label: t('musicArchive.trackScope') }, { value: 'all', label: t('musicArchive.allScope') }]}
            onChange={(event) => updateTracks({ includeAlbumTracks: event.currentTarget.value === 'all' })} />
        </MotionDisclosure>
        <UnitSelectionFields rule={tracks} update={updateTracks} directoryError={directoryError(tracks)} />
        <PathFields rule={tracks} update={updateTracks} showErrors={showErrors} />
      </Rule>
      <MotionDisclosure open={bothOff}>
        <Alert color="red" role="alert">{t('musicArchive.disabled')}</Alert>
      </MotionDisclosure>
      <MotionDisclosure open={albums.enabled && tracks.enabled}>
        <Text size="xs" c="dimmed">{t('musicArchive.routing')}</Text>
      </MotionDisclosure>
      <MotionDisclosure open={!bothOff}>
        <UpdateCueField value={value.updateCue} onChange={(updateCue) => onChange({ ...value, updateCue })} />
      </MotionDisclosure>
    </Stack>
  );
}
