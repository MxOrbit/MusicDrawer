import { copyFileSync, mkdirSync, utimesSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export const FIXTURE_DIRECTORY = 'Inbox';
export const UNTAGGED_FILES = 520;
export const TITLED_FILES = 40;
export const COLLISION_PAIRS = 3;
export const BROKEN_FILES = 1;

export const SINGLES_DIRECTORY = 'Singles';
export const SINGLE_DURATION_MS = 3000;
export const FIXTURE_ARTIST = 'Fixture Artist';
export const FIXTURE_ALBUM = 'Fixture Album';

/** Files with an artist and title only. A track number means the provider fixture knows the recording. */
export const SINGLES = [
  { file: 'single-a.wav', title: 'Alpha', track: 1 },
  { file: 'single-b.wav', title: 'Beta', track: 2 },
  { file: 'single-c.wav', title: 'Gamma', track: 3 },
  { file: 'single-d.wav', title: 'Unlisted', track: null },
] as const;

/** Folders used by the archive specs. Their files are not read by any other spec. */
export const ARCHIVE_FIXTURE = {
  source: 'Drops',
  picks: 'Picks',
  destination: 'Shelf',
  /** Loose tracks that move: drop-a and drop-b, plus drop-c. */
  moved: 3,
  albumTracks: 1,
  missingTags: 1,
  collisions: 1,
  /** Files with a paired .lrc file in the source folder. */
  withLyrics: ['drop-a', 'drop-c'],
  artists: { a: 'Drop Artist A', b: 'Drop Artist B' },
  picksArtists: { one: 'Pick Artist 1', two: 'Pick Artist 2' },
} as const;

/** Folders used by the group-into-albums specs. Their files are not read by any other spec. */
export const GROUP_FIXTURE = {
  source: 'Mixtape',
  picks: 'Choices',
  destination: 'Albums',
  /** An existing album folder that receives links when a selection asks for one. */
  extraFolder: 'Playlist Mix',
  batchAlbum: 'Group Artist/Group Album',
  picksAlbum: 'Choice Artist/Choice Album',
  /** Tracks of the source folder that move, plus the one without an album tag. */
  moved: 2,
  missingTags: 1,
  withLyrics: ['Group A', 'Choice B'],
} as const;

/** Folders used by the archive-albums specs. Their files are not read by any other spec. */
export const ALBUM_ARCHIVE_FIXTURE = {
  /** A folder with one complete two-disc album and a folder that mixes two releases. */
  source: 'Cellar',
  /** A folder with two albums of which only one is selected completely. */
  picks: 'Stack',
  destination: 'Vault',
  picksDestination: 'Annex',
  whole: { artist: 'Cellar Artist', album: 'Cellar Album', files: ['CD1/01 One.wav', 'CD1/02 Two.wav', 'CD2/01 Three.wav', 'Unknown Disc/unknown.wav'] },
  mixedFiles: 2,
  complete: { album: 'Pair Album', artist: 'Pair Artist', files: ['pair-1.wav', 'pair-2.wav'] },
  partial: { album: 'Half Album', artist: 'Half Artist', files: ['half-1.wav', 'half-2.wav'] },
  /** Non-audio files that must travel with their album. */
  companions: ['cover.jpg', 'booklet.pdf'],
} as const;

/** Folders only the tag editor specs use. */
export const EDITOR_FIXTURE = {
  /** Two tracks match by title, one by track number, and one has no release match. */
  studio: 'Studio',
  studioFiles: ['studio-1.wav', 'studio-2.wav', 'studio-3.wav', 'studio-4.wav'],
  /** Two fully tagged files for editing single fields. */
  bench: 'Workbench',
  benchFiles: ['bench-a.wav', 'bench-b.wav'],
  benchArtist: 'Bench Artist',
  benchAlbum: 'Bench Album',
} as const;

/** A folder only the duplicates spec uses. It holds three copies of one recording and an unrelated track. */
export const DUPLICATE_FIXTURE = {
  directory: 'Echoes',
  artist: 'Echo Artist',
  /** Byte-identical to the second file. */
  first: 'echo-a.wav',
  /** Has a paired lyrics file. */
  second: 'echo-b.wav',
  secondLyrics: 'echo-b.lrc',
  translatedLyrics: ['zh', 'en', 'ja', 'ko', 'de', 'fr', 'id', 'pt', 'it', 'es', 'ru', 'hi', '繁体'].map((language) => `echo-b.${language}.lrc`),
  /** The same audio under different tags, and the newest file, so it is the recommended copy. */
  third: 'echo-c.wav',
  thirdTitle: 'Echo (retag)',
  /** A different recording that must not join the group. */
  unrelated: 'echo-other.wav',
  files: 4,
} as const;

/** A folder only the sources spec uses. Its source runs a scan, so no file changes. */
export const SOURCE_FIXTURE = { directory: 'Intake', files: 3 } as const;

export const EXPECTED_RENAME = {
  updated: TITLED_FILES + COLLISION_PAIRS * 2,
  skipped: UNTAGGED_FILES,
  failed: BROKEN_FILES,
  missingTags: UNTAGGED_FILES,
};

export const EXPECTED_SCAN = {
  read: UNTAGGED_FILES + TITLED_FILES + COLLISION_PAIRS * 2,
  failed: BROKEN_FILES,
};

function id3TextFrame(id: string, text: string, syncsafeSize = false): Buffer {
  const body = Buffer.concat([Buffer.from([0]), Buffer.from(text, 'latin1')]);
  const header = Buffer.alloc(10);
  header.write(id, 0, 'latin1');
  if (syncsafeSize) {
    syncsafe(body.length).copy(header, 4);
  } else {
    header.writeUInt32BE(body.length, 4);
  }
  return Buffer.concat([header, body]);
}

function syncsafe(value: number): Buffer {
  return Buffer.from([(value >> 21) & 0x7f, (value >> 14) & 0x7f, (value >> 7) & 0x7f, value & 0x7f]);
}

export interface WavTags {
  artist: string;
  title?: string;
  album?: string;
  albumArtist?: string;
  track?: number;
  disc?: number;
  year?: string;
  /** Album release date written as an ID3v2.4 TDRL frame. Makes the whole tag ID3v2.4. */
  releaseDate?: string;
}

function id3Chunk(tags: WavTags): Buffer {
  const v24 = tags.releaseDate !== undefined;
  const textFrame = (id: string, value: string) => id3TextFrame(id, value, v24);
  const frames = Buffer.concat([
    textFrame('TPE1', tags.artist),
    ...(tags.title === undefined ? [] : [textFrame('TIT2', tags.title)]),
    ...(tags.album === undefined ? [] : [textFrame('TALB', tags.album)]),
    ...(tags.albumArtist === undefined ? [] : [textFrame('TPE2', tags.albumArtist)]),
    ...(tags.track === undefined ? [] : [textFrame('TRCK', String(tags.track))]),
    ...(tags.disc === undefined ? [] : [textFrame('TPOS', String(tags.disc))]),
    ...(tags.year === undefined || v24 ? [] : [textFrame('TYER', tags.year)]),
    ...(tags.releaseDate === undefined ? [] : [textFrame('TDRL', tags.releaseDate)]),
  ]);
  const tag = Buffer.concat([Buffer.from([0x49, 0x44, 0x33, v24 ? 4 : 3, 0, 0]), syncsafe(frames.length), frames]);
  const padded = tag.length % 2 === 0 ? tag : Buffer.concat([tag, Buffer.from([0])]);
  const header = Buffer.alloc(8);
  header.write('ID3 ', 0, 'latin1');
  header.writeUInt32LE(tag.length, 4);
  return Buffer.concat([header, padded]);
}

export function wavFile(tags?: WavTags, durationMs = 1): Buffer {
  const pcmBytes = (durationMs * 16000) / 1000;
  const format = Buffer.alloc(24);
  format.write('fmt ', 0, 'latin1');
  format.writeUInt32LE(16, 4);
  format.writeUInt16LE(1, 8);
  format.writeUInt16LE(1, 10);
  format.writeUInt32LE(8000, 12);
  format.writeUInt32LE(16000, 16);
  format.writeUInt16LE(2, 20);
  format.writeUInt16LE(16, 22);
  const dataHeader = Buffer.alloc(8);
  dataHeader.write('data', 0, 'latin1');
  dataHeader.writeUInt32LE(pcmBytes, 4);
  const chunks = [format, dataHeader, Buffer.alloc(pcmBytes), ...(tags ? [id3Chunk(tags)] : [])];
  const body = Buffer.concat([Buffer.from('WAVE', 'latin1'), ...chunks]);
  const riff = Buffer.alloc(8);
  riff.write('RIFF', 0, 'latin1');
  riff.writeUInt32LE(body.length, 4);
  return Buffer.concat([riff, body]);
}

export function writeFixtureLibrary(musicRoot: string): void {
  const inbox = join(musicRoot, FIXTURE_DIRECTORY);
  mkdirSync(inbox, { recursive: true });
  mkdirSync(join(musicRoot, 'Archive'), { recursive: true });

  for (let index = 0; index < UNTAGGED_FILES; index += 1) {
    writeFileSync(join(inbox, `untagged-${String(index).padStart(4, '0')}.wav`), wavFile());
  }
  for (let index = 0; index < TITLED_FILES; index += 1) {
    const title = `Song ${String(index).padStart(3, '0')}`;
    writeFileSync(join(inbox, `titled-${String(index).padStart(3, '0')}.wav`), wavFile({ artist: 'Fixture Band', title }));
  }
  for (let pair = 0; pair < COLLISION_PAIRS; pair += 1) {
    const tags = { artist: 'Twin Band', title: `Twin ${pair}` };
    writeFileSync(join(inbox, `twin-${pair}-a.wav`), wavFile(tags));
    writeFileSync(join(inbox, `twin-${pair}-b.wav`), wavFile(tags));
  }
  const singles = join(musicRoot, SINGLES_DIRECTORY);
  mkdirSync(singles, { recursive: true });
  for (const single of SINGLES) {
    writeFileSync(join(singles, single.file), wavFile({ artist: FIXTURE_ARTIST, title: single.title }, SINGLE_DURATION_MS));
  }
  writeArchiveFixture(musicRoot);
  writeGroupAlbumsFixture(musicRoot);
  writeAlbumArchiveFixture(musicRoot);
  writeDuplicateFixture(musicRoot);
  writeEditorFixture(musicRoot);
  const intake = join(musicRoot, SOURCE_FIXTURE.directory);
  mkdirSync(intake, { recursive: true });
  for (let index = 0; index < SOURCE_FIXTURE.files; index += 1) {
    writeFileSync(join(intake, `intake-${index}.wav`), wavFile({ artist: 'Intake Band', title: `Intake ${index}` }));
  }
  for (let index = 0; index < BROKEN_FILES; index += 1) {
    writeFileSync(join(inbox, `broken-${index}.mp3`), 'not audio');
  }
}

function writeEditorFixture(musicRoot: string): void {
  const { studio, studioFiles, bench, benchFiles, benchArtist, benchAlbum } = EDITOR_FIXTURE;
  const studioFolder = join(musicRoot, studio);
  mkdirSync(studioFolder, { recursive: true });
  const [first, second, third, fourth] = studioFiles;
  writeFileSync(join(studioFolder, first), wavFile({ artist: FIXTURE_ARTIST, title: 'Alpha', album: FIXTURE_ALBUM }, SINGLE_DURATION_MS));
  writeFileSync(join(studioFolder, second), wavFile({ artist: FIXTURE_ARTIST, title: 'Beta' }, SINGLE_DURATION_MS));
  writeFileSync(join(studioFolder, third), wavFile({ artist: FIXTURE_ARTIST, track: 3 }, SINGLE_DURATION_MS));
  writeFileSync(join(studioFolder, fourth), wavFile({ artist: FIXTURE_ARTIST, title: 'Unlisted' }, SINGLE_DURATION_MS));

  const benchFolder = join(musicRoot, bench);
  mkdirSync(benchFolder, { recursive: true });
  benchFiles.forEach((file, index) => {
    writeFileSync(
      join(benchFolder, file),
      wavFile({ artist: benchArtist, title: `Bench ${index + 1}`, album: benchAlbum, track: index + 1 }, 5000),
    );
  });
}

function writeDuplicateFixture(musicRoot: string): void {
  const { directory, artist, first, second, secondLyrics, translatedLyrics, third, thirdTitle, unrelated } = DUPLICATE_FIXTURE;
  const folder = join(musicRoot, directory);
  mkdirSync(folder, { recursive: true });
  const durationMs = 3000;
  writeFileSync(join(folder, first), wavFile({ artist, title: 'Echo' }, durationMs));
  copyFileSync(join(folder, first), join(folder, second));
  writeFileSync(join(folder, third), wavFile({ artist, title: thirdTitle }, durationMs));
  writeFileSync(join(folder, unrelated), wavFile({ artist, title: 'Unrelated' }, durationMs * 2));
  for (const name of [secondLyrics, ...translatedLyrics]) {
    writeFileSync(join(folder, name), '[00:00.00]Echo\n');
  }
  [first, second, third].forEach((file, index) => {
    const modified = new Date(Date.UTC(2020 + index, 0, 1));
    utimesSync(join(folder, file), modified, modified);
  });
}

function writeLyrics(directory: string, name: string): void {
  writeFileSync(join(directory, `${name}.lrc`), `[00:00.00]${name}\n`);
}

function writeAlbumArchiveFixture(musicRoot: string): void {
  const { source, picks, destination, picksDestination, whole, complete, partial, companions } = ALBUM_ARCHIVE_FIXTURE;
  mkdirSync(join(musicRoot, destination), { recursive: true });
  mkdirSync(join(musicRoot, picksDestination), { recursive: true });

  const wholeFolder = join(musicRoot, source, whole.album);
  const discTags = { artist: whole.artist, albumArtist: whole.artist, album: whole.album };
  whole.files.forEach((file, index) => {
    const disc = file.startsWith('CD2') ? 2 : file.startsWith('CD1') ? 1 : undefined;
    const path = join(wholeFolder, file);
    mkdirSync(join(path, '..'), { recursive: true });
    writeFileSync(path, wavFile({ ...discTags, title: file.replace(/^.*\/\d+ /, '').replace(/\.wav$/, ''), track: index + 1, disc }));
  });
  writeLyrics(join(wholeFolder, 'CD1'), '01 One');
  for (const companion of companions) {
    writeFileSync(join(wholeFolder, companion), `${companion} of ${whole.album}`);
  }

  const mixed = join(musicRoot, source, 'Mixed Bag');
  mkdirSync(mixed, { recursive: true });
  writeFileSync(join(mixed, 'notes.txt'), 'Unassigned notes');
  writeFileSync(join(mixed, 'mixed-a.wav'), wavFile({ artist: 'Mixed A', albumArtist: 'Mixed A', album: 'Mixed Album A', title: 'Mixed A' }));
  writeFileSync(join(mixed, 'mixed-b.wav'), wavFile({ artist: 'Mixed B', albumArtist: 'Mixed B', album: 'Mixed Album B', title: 'Mixed B' }));

  for (const album of [complete, partial]) {
    const folder = join(musicRoot, picks, album.album);
    mkdirSync(folder, { recursive: true });
    album.files.forEach((file, index) => {
      writeFileSync(
        join(folder, file),
        wavFile({ artist: album.artist, albumArtist: album.artist, album: album.album, title: file.slice(0, -4), track: index + 1, releaseDate: '2020' }),
      );
    });
    writeFileSync(join(folder, companions[0]), `cover of ${album.album}`);
  }
  writeLyrics(join(musicRoot, picks, complete.album), 'pair-1');
}

function writeGroupAlbumsFixture(musicRoot: string): void {
  const { source, picks, destination, extraFolder } = GROUP_FIXTURE;
  const mixtape = join(musicRoot, source);
  mkdirSync(mixtape, { recursive: true });
  const batchTags = { artist: 'Group Artist', albumArtist: 'Group Artist', album: 'Group Album' };
  writeFileSync(join(mixtape, 'g-a.wav'), wavFile({ ...batchTags, title: 'Group A' }));
  writeFileSync(join(mixtape, 'g-b.wav'), wavFile({ ...batchTags, title: 'Group B' }));
  writeFileSync(join(mixtape, 'g-loose.wav'), wavFile({ artist: 'Loose Artist', title: 'Loose' }));
  writeFileSync(join(mixtape, 'g-a.lrc'), '[00:00.00]Group A\n');

  const choices = join(musicRoot, picks);
  mkdirSync(choices, { recursive: true });
  const pickTags = { artist: 'Choice Artist', albumArtist: 'Choice Artist', album: 'Choice Album' };
  writeFileSync(join(choices, 'c-a.wav'), wavFile({ ...pickTags, title: 'Choice A' }));
  writeFileSync(join(choices, 'c-b.wav'), wavFile({ ...pickTags, title: 'Choice B' }));
  writeFileSync(join(choices, 'c-c.wav'), wavFile({ ...pickTags, title: 'Choice C' }));
  writeFileSync(join(choices, 'c-b.lrc'), '[00:00.00]Choice B\n');

  mkdirSync(join(musicRoot, destination), { recursive: true });
  mkdirSync(join(musicRoot, extraFolder), { recursive: true });
}

function writeArchiveFixture(musicRoot: string): void {
  const { source, picks, destination, artists, picksArtists } = ARCHIVE_FIXTURE;
  const drops = join(musicRoot, source);
  mkdirSync(drops, { recursive: true });
  writeFileSync(join(drops, 'drop-a.wav'), wavFile({ artist: artists.a, title: 'Drop A' }));
  writeFileSync(join(drops, 'drop-b.wav'), wavFile({ artist: artists.b, title: 'Drop B' }));
  writeFileSync(join(drops, 'drop-c.wav'), wavFile({ artist: artists.a, title: 'Drop C' }));
  writeFileSync(join(drops, 'drop-d.wav'), wavFile({ artist: artists.b, title: 'Drop D' }));
  writeFileSync(join(drops, 'album-track.wav'), wavFile({ artist: artists.a, title: 'Album Song', album: 'Drop Album' }));
  writeFileSync(join(drops, 'untagged.wav'), wavFile());
  for (const name of ARCHIVE_FIXTURE.withLyrics) {
    writeLyrics(drops, name);
  }

  const existing = join(musicRoot, destination, artists.b);
  mkdirSync(existing, { recursive: true });
  writeFileSync(join(existing, 'drop-d.wav'), wavFile({ artist: artists.b, title: 'Already Here' }, 2));

  const pickDirectory = join(musicRoot, picks);
  mkdirSync(pickDirectory, { recursive: true });
  writeFileSync(join(pickDirectory, 'pick-a.wav'), wavFile({ artist: picksArtists.one, title: 'Pick A', album: 'Still included' }));
  writeFileSync(join(pickDirectory, 'pick-b.wav'), wavFile({ artist: picksArtists.two, title: 'Pick B' }));
  writeFileSync(join(pickDirectory, 'pick-c.wav'), wavFile({ artist: picksArtists.one, title: 'Pick C' }));
  writeLyrics(pickDirectory, 'pick-b');
}
