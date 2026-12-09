import { describe, expect, it } from 'vitest';
import {
  ARCHIVE_FIELDS,
  DEFAULT_ARCHIVE_FORM,
  getArchiveErrors,
  parseStoredArchiveForm,
  sampleArchivePath,
  toArchiveForm,
  toArchiveOptions,
  validateFilenameTemplate,
  validateFolderTemplate,
} from './options';

describe('archive options', () => {
  it('accepts every field the server supports in both templates', () => {
    for (const field of ARCHIVE_FIELDS) {
      expect(validateFolderTemplate(`{${field}}`)).toBeNull();
      expect(validateFilenameTemplate(`{${field}}`)).toBeNull();
    }
    expect(validateFolderTemplate('{artist}/{album}')).toBeNull();
  });

  it('accepts literal templates that the server accepts', () => {
    expect(validateFilenameTemplate('Archived')).toBeNull();
    expect(validateFolderTemplate('Singles/2020')).toBeNull();
  });

  it('rejects templates the server rejects', () => {
    expect(validateFolderTemplate('')).toEqual({ code: 'empty' });
    expect(validateFolderTemplate('{artist}/')).toEqual({ code: 'invalidFolder' });
    expect(validateFolderTemplate('../x')).toEqual({ code: 'invalidFolder' });
    expect(validateFolderTemplate('a\\b')).toEqual({ code: 'pathSeparator' });
    expect(validateFolderTemplate('{genre}')).toEqual({ code: 'unknownField', field: '{genre}' });
    expect(validateFolderTemplate('a:b')).toEqual({ code: 'unsafeCharacter' });
    expect(validateFilenameTemplate('a/b')).toEqual({ code: 'pathSeparator' });
    expect(validateFilenameTemplate(' . ')).toEqual({ code: 'empty' });
    expect(validateFilenameTemplate('{title')).toEqual({ code: 'unbalanced' });
  });

  it('rejects a folder name whose fixed text exceeds the byte limit', () => {
    expect(validateFolderTemplate('x'.repeat(255))).toBeNull();
    expect(validateFolderTemplate('x'.repeat(256))).toEqual({ code: 'tooLong' });
    expect(validateFolderTemplate('é'.repeat(128))).toEqual({ code: 'tooLong' });
    expect(validateFolderTemplate(`${'x'.repeat(200)}/${'y'.repeat(200)}`)).toBeNull();
    expect(validateFilenameTemplate('x'.repeat(300))).toBeNull();
  });

  it('requires an explicit destination and checks only the templates in use', () => {
    const form = { ...DEFAULT_ARCHIVE_FORM, layout: 'artist' as const, customFolders: '', filenameTemplate: '' };
    expect(getArchiveErrors(form)).toEqual({ destination: true, folders: null, filename: null });
    expect(getArchiveErrors({ ...form, destination: '' }).destination).toBe(false);
  });

  it('converts each layout to API options', () => {
    const base = { ...DEFAULT_ARCHIVE_FORM, destination: 'Archive' };
    expect(toArchiveOptions(base)).toEqual({
      destination: 'Archive',
      directory_template: '{artist}',
      filename_template: null,
      include_album_tracks: false,
    });
    expect(toArchiveOptions({ ...base, layout: 'none', destination: '' }).directory_template).toBe('');
    expect(toArchiveOptions({ ...base, layout: 'custom', customFolders: '{artist}/{album}', renameFiles: true }))
      .toMatchObject({ directory_template: '{artist}/{album}', filename_template: '{artist} - {title}' });
  });

  it('builds a sample path from the current form', () => {
    const form = { ...DEFAULT_ARCHIVE_FORM, destination: 'Archive' };
    expect(sampleArchivePath(form, '[destination]')).toBe('/Archive/Example Artist/track01.flac');
    expect(sampleArchivePath({ ...form, destination: '', layout: 'none' }, '[destination]')).toBe('/track01.flac');
    expect(sampleArchivePath({ ...form, destination: null, renameFiles: true, filenameTemplate: '{track} {title}' }, '[destination]'))
      .toBe('/[destination]/Example Artist/01 Example Song.flac');
  });

  it('falls back to defaults for unreadable stored values', () => {
    expect(parseStoredArchiveForm('not json')).toEqual(DEFAULT_ARCHIVE_FORM);
    expect(parseStoredArchiveForm(JSON.stringify({ destination: 'A', layout: 'bogus', renameFiles: 3 }))).toEqual({
      ...DEFAULT_ARCHIVE_FORM,
      destination: 'A',
    });
  });

  it('rebuilds the form from saved options for every folder layout', () => {
    const forms = [
      { ...DEFAULT_ARCHIVE_FORM, destination: 'Shelf' },
      { ...DEFAULT_ARCHIVE_FORM, destination: '', layout: 'none' as const, renameFiles: true, filenameTemplate: '{title}' },
      { ...DEFAULT_ARCHIVE_FORM, destination: 'A/B', layout: 'custom' as const, customFolders: '{artist}/{album}', includeAlbumTracks: true },
    ];
    for (const form of forms) {
      expect(toArchiveForm(toArchiveOptions({ ...form, destination: form.destination }))).toEqual(form);
    }
  });

  it('treats omitted optional archive options as the server defaults', () => {
    expect(toArchiveForm({ destination: 'Shelf' })).toEqual({ ...DEFAULT_ARCHIVE_FORM, destination: 'Shelf' });
  });
});
