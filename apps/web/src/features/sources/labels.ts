import type { TFunction } from 'i18next';
import type { EditableSourceAction } from './form';

/** Formats a source folder the way job folders are shown. */
export function sourceFolderLabel(t: TFunction, directory: string): string {
  return directory === '' ? t('directoryPicker.root') : `/${directory}`;
}

export function sourceActionLabel(t: TFunction, kind: EditableSourceAction): string {
  return kind === 'archive_music' ? t('musicArchive.title') : t(`jobKind.${kind}`);
}
