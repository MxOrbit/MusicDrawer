import { mkdirSync, writeFileSync } from 'node:fs';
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
  batchAlbum: 'Group Album - Group Artist',
  picksAlbum: 'Choice Album - Choice Artist',
  /** Tracks of the source folder that move, plus the one without an album tag. */
  moved: 2,
  missingTags: 1,
  withLyrics: ['Group A', 'Choice B'],
} as const;

/** A folder only the sources spec uses. Its source runs a scan, so no file changes. */
export const SOURCE_FIXTURE = { directory: 'Intake', files: 3 } as const;

export const EXPECTED_RENAME = {
  updated: TITLED_FILES + COLLISION_PAIRS,
  skipped: UNTAGGED_FILES + COLLISION_PAIRS,
  failed: BROKEN_FILES,
  missingTags: UNTAGGED_FILES,
};

export const EXPECTED_SCAN = {
  read: UNTAGGED_FILES + TITLED_FILES + COLLISION_PAIRS * 2,
  failed: BROKEN_FILES,
};

function id3TextFrame(id: string, text: string): Buffer {
  const body = Buffer.concat([Buffer.from([0]), Buffer.from(text, 'latin1')]);
  const header = Buffer.alloc(10);
  header.write(id, 0, 'latin1');
  header.writeUInt32BE(body.length, 4);
  return Buffer.concat([header, body]);
}

function syncsafe(value: number): Buffer {
  return Buffer.from([(value >> 21) & 0x7f, (value >> 14) & 0x7f, (value >> 7) & 0x7f, value & 0x7f]);
}

function id3Chunk(artist: string, title: string, album?: string): Buffer {
  const frames = Buffer.concat([
    id3TextFrame('TPE1', artist),
    id3TextFrame('TIT2', title),
    ...(album === undefined ? [] : [id3TextFrame('TALB', album)]),
  ]);
  const tag = Buffer.concat([Buffer.from([0x49, 0x44, 0x33, 3, 0, 0]), syncsafe(frames.length), frames]);
  const padded = tag.length % 2 === 0 ? tag : Buffer.concat([tag, Buffer.from([0])]);
  const header = Buffer.alloc(8);
  header.write('ID3 ', 0, 'latin1');
  header.writeUInt32LE(tag.length, 4);
  return Buffer.concat([header, padded]);
}

export function wavFile(tags?: { artist: string; title: string; album?: string }, durationMs = 1): Buffer {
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
  const chunks = [format, dataHeader, Buffer.alloc(pcmBytes), ...(tags ? [id3Chunk(tags.artist, tags.title, tags.album)] : [])];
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
  const intake = join(musicRoot, SOURCE_FIXTURE.directory);
  mkdirSync(intake, { recursive: true });
  for (let index = 0; index < SOURCE_FIXTURE.files; index += 1) {
    writeFileSync(join(intake, `intake-${index}.wav`), wavFile({ artist: 'Intake Band', title: `Intake ${index}` }));
  }
  for (let index = 0; index < BROKEN_FILES; index += 1) {
    writeFileSync(join(inbox, `broken-${index}.mp3`), 'not audio');
  }
}

function writeLyrics(directory: string, name: string): void {
  writeFileSync(join(directory, `${name}.lrc`), `[00:00.00]${name}\n`);
}

function writeGroupAlbumsFixture(musicRoot: string): void {
  const { source, picks, destination, extraFolder } = GROUP_FIXTURE;
  const mixtape = join(musicRoot, source);
  mkdirSync(mixtape, { recursive: true });
  const batchTags = { artist: 'Group Artist', album: 'Group Album' };
  writeFileSync(join(mixtape, 'g-a.wav'), wavFile({ ...batchTags, title: 'Group A' }));
  writeFileSync(join(mixtape, 'g-b.wav'), wavFile({ ...batchTags, title: 'Group B' }));
  writeFileSync(join(mixtape, 'g-loose.wav'), wavFile({ artist: 'Loose Artist', title: 'Loose' }));
  writeFileSync(join(mixtape, 'g-a.lrc'), '[00:00.00]Group A\n');

  const choices = join(musicRoot, picks);
  mkdirSync(choices, { recursive: true });
  const pickTags = { artist: 'Choice Artist', album: 'Choice Album' };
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
  writeFileSync(join(pickDirectory, 'pick-a.wav'), wavFile({ artist: picksArtists.one, title: 'Pick A' }));
  writeFileSync(join(pickDirectory, 'pick-b.wav'), wavFile({ artist: picksArtists.two, title: 'Pick B' }));
  writeFileSync(join(pickDirectory, 'pick-c.wav'), wavFile({ artist: picksArtists.one, title: 'Pick C' }));
  writeLyrics(pickDirectory, 'pick-b');
}
